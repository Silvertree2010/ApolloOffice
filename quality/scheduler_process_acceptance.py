"""F05: verify durable queued cancellation using the actual release daemon.

No workers, repositories, credentials or external services are available.
The shared harness kills the process group with SIGKILL between launches.
"""
from contextlib import closing
import http.client
import json
from pathlib import Path
import shutil
import shlex
import socket
import subprocess
import sys
import time

from watcher_process_acceptance import (
    acceptance_directory,
    db_connection,
    isolated_network,
    running,
)


def snapshot(root):
    with closing(db_connection(root)) as db:
        jobs = db.execute("select id,st,d,why,t1 from jobs order by id").fetchall()
        schedule = db.execute("select * from job_schedule order by job").fetchall()
        intents = db.execute("select k,v from kv where k like 'submit_publication:%' order by k").fetchall()
        audit = db.execute("select job from cancellation_audit order by rowid").fetchall()
    return jobs, schedule, intents, audit


def wait_for(root, process, predicate, label, observe=None):
    deadline = time.monotonic() + 45
    while time.monotonic() < deadline:
        if process.poll() is not None:
            raise AssertionError(f"daemon exited during {label}: {process.returncode}")
        if predicate():
            return
        time.sleep(0.1)
    log = (root / "process.log").read_text(errors="replace")
    try:
        observed = snapshot(root) if observe is None else observe()
    except Exception as error:
        observed = f"diagnostic snapshot unavailable: {error!r}"
    raise AssertionError(f"{label}: {observed}; log tail: {log[-4000:]}")


def scenario(source_binary):
    with acceptance_directory(prefix="apollo-scheduler-") as directory:
        root = Path(directory)
        binary = root / "apollo-office"
        shutil.copy2(source_binary, binary)
        home = root / "home"
        home.mkdir()
        gh = root / "gh"
        gh.write_text("#!/bin/sh\ncase \"$1 $2\" in\n"
                      " 'api user') echo '{\"login\":\"tester\",\"id\":1}';;\n"
                      " 'api rate_limit') echo 5000;;\n"
                      " *) exit 99;;\nesac\n")
        gh.chmod(0o700)
        env = {"PATH": "/usr/bin:/bin", "HOME": str(home), "APOLLO_OFFICE_FAST": "1",
               "APOLLO_OFFICE_GH": str(gh), "APOLLO_OFFICE_CLAUDE": "/bin/false",
               "APOLLO_OFFICE_CODEX": "/bin/false", "APOLLO_OFFICE_OPENCODE": "/bin/false"}
        subprocess.run([str(binary), "--data", str(root / "data"), "status"],
                       env=env, cwd=root, check=True, capture_output=True, timeout=20)
        future = int(time.time() * 1000) + 3_600_000
        with closing(db_connection(root)) as db, db:
            roles = ("scout", "guard", "vet", "hunter", "repro", "fixer", "ci", "reviewer", "submit")
            db.execute("insert into kv(k,v) values('hold',?)", (json.dumps(dict.fromkeys(roles, True)),))
            db.execute("update hs set on_=0")
            assert db.execute("select count(*) from rp").fetchone() == (0,)
            db.executemany("insert into jobs(id,repo,num,kind,st,d,t0,t1) values(?,'fixture/r',?,'fix',?,?,1,1)", [
                (1, 1, "ready", '{"deferred_checkpoint":"prep","h":"local","rp":true}'),
                (2, 2, "submit", '{"ap":true,"h":"local","deferred_checkpoint":"submit"}'),
                (3, 3, "submit", '{"ap":true,"h":"local"}'),
                (4, 4, "ready", '{"ap":true}'),
                (5, 5, "ready", '{}'),
                (6, 6, "ready", '{}'),
            ])
            db.executemany("insert into kv(k,v) values(?,?)", [
                ("kill:1", "true"), ("kill:2", "true"), ("kill:3", "true"),
                ("kill:4", "false"), ("kill:5", '"invalid"'),
                ("submit_publication:3", '{"uncertain":true}'),
            ])
            # Realistic update receipts from the F04 publication protocol.
            # Both existing-PR kinds must survive cancellation and restart.
            # Approved jobs without an intent are the cancellation controls.
            for job, kind, protected in ((7, "review", True), (8, "rebase", True),
                                         (9, "review", False), (10, "rebase", False)):
                data = {"ap": not protected, "head": "fixture/r", "br": f"fix-{job}",
                        "old": "a" * 40, "mn": "main", "ci_tree": "b" * 40,
                        "ci_verified_at": 1, "publish_tree": "b" * 40}
                db.execute("insert into jobs(id,repo,num,kind,st,d,pr,t0,t1) values(?,'fixture/r',?,?,'submit',?,?,1,1)",
                           (job, job, kind, json.dumps(data), job))
                db.execute("insert into kv(k,v) values(?, 'true')", (f"kill:{job}",))
                if protected:
                    publication = {"operation": "update", "job": job, "kind": kind,
                                   "head": data["head"], "branch": data["br"], "source": data["old"],
                                   "base_branch": "main", "base_sha": "c" * 40,
                                   "head_sha": "d" * 40, "tree": data["publish_tree"]}
                    checkpoint = {"repo": "fixture/r", "title": "Fixture", "publication": publication,
                                  "auto_merge": False, "number": job}
                    db.execute("insert into kv(k,v) values(?,?)",
                               (f"submit_publication:{job}", json.dumps(checkpoint)))
            for job, key in ((11, "fork_intent"), (12, "fix_push_intent")):
                data = {"ap": True, "h": "local", key: {"uncertain": True}}
                db.execute("insert into jobs(id,repo,num,kind,st,d,t0,t1) "
                           "values(?,'fixture/r',?,'fix','submit',?,1,1)",
                           (job, job, json.dumps(data)))
                db.execute("insert into kv(k,v) values(?, 'true')", (f"kill:{job}",))
            db.executemany("insert into job_schedule(job,manual_priority,retry_after,retry_reason,admitted_at) values(?,1,?,'offline',42)",
                           [(i, future) for i in range(1, 13)])
            db.execute("create table cancellation_audit(job integer not null)")
            db.execute("create trigger audit_cancel after update on jobs when new.st='drop' and old.st<>'drop' begin insert into cancellation_audit values(new.id); end")
            db.execute("create trigger fail_cancel before update on jobs when new.id=2 and new.st='drop' begin select raise(ignore); end")
        before = snapshot(root)
        with running(binary, root, env) as process:
            wait_for(root, process,
                     lambda: "queued cancellation settlement unavailable" in (root / "process.log").read_text(errors="replace"),
                     "injected settlement rollback")
        assert snapshot(root) == before, "partial cancellation or lost evidence after fault"
        with closing(db_connection(root)) as db, db:
            db.execute("drop trigger fail_cancel")
            # A later write silently corrupts an earlier settled row. The
            # whole-batch readback, not just affected-row counts, must detect it.
            db.execute("create trigger fail_cancel after update on jobs when new.id=2 and new.st='drop' "
                       "begin update jobs set why='fixture corruption' where id=1; end")
        (root / "process.log").unlink()
        with running(binary, root, env) as process:
            wait_for(root, process,
                     lambda: "queued cancellation settlement unavailable" in (root / "process.log").read_text(errors="replace"),
                     "cross-row settlement rollback")
        assert snapshot(root) == before, "silent mutation escaped the batch readback"
        with closing(db_connection(root)) as db, db:
            db.execute("drop trigger fail_cancel")

        with running(binary, root, env) as process:
            wait_for(root, process, lambda: snapshot(root)[3] == [(1,), (2,), (9,), (10,)], "restart settlement")
        after = snapshot(root)
        assert after[1:] == (before[1], before[2], [(1,), (2,), (9,), (10,)])
        assert [row[1] for row in after[0]] == ["drop", "drop", "submit", "ready", "ready", "ready",
                                               "submit", "submit", "drop", "drop", "submit", "submit"]
        assert [row[2] for row in after[0]] == [row[2] for row in before[0]]
        assert all(after[0][i][3] == "dropped by the owner" for i in (0, 1, 8, 9))
        assert after[0][2:8] == before[0][2:8]
        assert after[0][10:] == before[0][10:]

        # A new cancellation proves the next daemon actually executed a pass;
        # earlier cancellations must not be replayed or rewrite their evidence.
        with closing(db_connection(root)) as db, db:
            db.execute("insert into kv(k,v) values('kill:6','true')")
        with running(binary, root, env) as process:
            wait_for(root, process, lambda: snapshot(root)[3] == [(1,), (2,), (9,), (10,), (6,)], "replay with new cancellation")
        replay = snapshot(root)
        assert replay[0][:5] == after[0][:5]
        assert replay[0][5][1:4] == ("drop", "{}", "dropped by the owner")
        assert replay[1:3] == before[1:3]
        assert replay[0][6:] == after[0][6:]
        assert replay[3] == [(1,), (2,), (9,), (10,), (6,)]
        print("F05 scheduler daemon: rollback, cross-row readback, SIGKILL restart, preserved review/rebase intents and deadlines, no replay", flush=True)

def lane_deferral_scenario(source_binary):
    """Run two real jobs through a single lane with a failing GitHub probe."""
    with acceptance_directory(prefix="apollo-lane-deferral-") as directory:
        root = Path(directory)
        binary = root / "apollo-office"
        shutil.copy2(source_binary, binary)
        home = root / "home"
        home.mkdir()
        gh = root / "gh"
        gh.write_text("#!/bin/sh\ncase \"$1 $2\" in\n"
                      " 'api user') echo '{\"login\":\"tester\",\"id\":1}';;\n"
                      " *) exit 99;;\nesac\n")
        gh.chmod(0o700)
        env = {"PATH": "/usr/bin:/bin", "HOME": str(home), "APOLLO_OFFICE_FAST": "1",
               "APOLLO_OFFICE_GH": str(gh), "APOLLO_OFFICE_CLAUDE": "/bin/false",
               "APOLLO_OFFICE_CODEX": "/bin/false", "APOLLO_OFFICE_OPENCODE": "/bin/false"}
        subprocess.run([str(binary), "--data", str(root / "data"), "status"],
                       env=env, cwd=root, check=True, capture_output=True, timeout=20)
        at = int(time.time() * 1000)
        candidates = {}
        for job, name in ((1, "a"), (2, "b")):
            checkout = root / "data" / "work" / f"fixture__{name}"
            checkout.mkdir(parents=True, exist_ok=True)

            def git(*args):
                return subprocess.run(["git", "-C", str(checkout), *args], env=env,
                                      check=True, capture_output=True, text=True, timeout=10).stdout.strip()

            git("init", "-q", "-b", "candidate")
            (checkout / "candidate.txt").write_text(f"candidate {name}")
            git("add", "candidate.txt")
            git("-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
                "commit", "-qm", "candidate")
            candidates[job] = (checkout, git("rev-parse", "HEAD"))
        with closing(db_connection(root)) as db, db:
            roles = ("scout", "guard", "vet", "watcher", "hunter", "ci", "reviewer")
            db.execute("insert into kv(k,v) values('hold',?) on conflict(k) do update set v=excluded.v",
                       (json.dumps(dict.fromkeys(roles, True)),))
            db.execute("insert into kv(k,v) values('set',?) on conflict(k) do update set v=excluded.v",
                       (json.dumps({"resource_profile": "manual", "hunters": 0}),))
            db.execute("update hs set on_=0")
            db.execute("insert into hs(id,ssh,ln,ci,dk,on_) values('local','',1,1,0,1) "
                       "on conflict(id) do update set ssh='',ln=1,ci=1,dk=0,on_=1")
            db.executemany("insert into rp(full,on_,ci,hunt,maxo,maxd,bud) values(?,1,'true',0,0,0,0)",
                           [("fixture/a",), ("fixture/b",)])
            for job, name in ((1, "a"), (2, "b")):
                data = {"h": "local", "br": "candidate", "rp": True,
                        "ap": True, "base": candidates[job][1]}
                db.execute("insert into jobs(id,repo,num,kind,st,d,t0,t1) "
                           "values(?,?,?,'fix','ready',?,?,?)",
                           (job, f"fixture/{name}", job, json.dumps(data), at + job, at + job))
                db.execute("insert into job_schedule(job,retry_after) values(?,0)", (job,))
            # This audit is committed with the real admission receipt. It
            # distinguishes a lane actually running from a queued state alone.
            db.execute("create table lane_admission_audit(job integer, admitted integer)")
            db.execute("create table cancellation_audit(job integer not null)")
            db.execute("create trigger audit_lane after update on job_schedule "
                       "when new.retry_after=0 and new.admitted_at>0 "
                       "and (old.admitted_at<>new.admitted_at or old.retry_after<>0) "
                       "begin insert into lane_admission_audit values(new.job,new.admitted_at); end")

        def state():
            with closing(db_connection(root)) as db:
                rows = db.execute("select j.id,j.st,j.d,s.retry_after,s.retry_reason,s.admitted_at "
                                  "from jobs j join job_schedule s on s.job=j.id order by j.id").fetchall()
                admissions = db.execute("select job,admitted from lane_admission_audit order by rowid").fetchall()
                return rows, admissions

        def check_waiting(rows, expected_counts):
            assert len(rows) == 2, rows
            for row, count in zip(rows, expected_counts):
                job, status, raw, deadline, reason, admitted = row
                data = json.loads(raw)
                assert status == "ready" and deadline > admitted > 0, row
                assert reason.startswith("network unavailable:") and "gh" in reason, row
                assert data["deferred_count"] == count, data
                assert data["deferred_checkpoint"] == "prep", data
                assert data["h"] == "local" and data["br"] == "candidate", data
                assert data["ap"] is True and data["rp"] is True, data
                checkout, head = candidates[job]
                actual = subprocess.run(["git", "-C", str(checkout), "rev-parse", "HEAD"],
                                        env=env, check=True, capture_output=True, text=True,
                                        timeout=10).stdout.strip()
                assert actual == head == data["base"], (job, actual, data)
                assert (checkout / "candidate.txt").read_text() == f"candidate {'a' if job == 1 else 'b'}"
            with closing(db_connection(root)) as db:
                assert db.execute("select count(*) from cost").fetchone() == (0,)
                assert db.execute("select count(*) from kv where k like 'submit_publication:%'").fetchone() == (0,)

        def both_deferred():
            rows, admissions = state()
            return len(admissions) >= 2 and all(row[3] > row[5] > 0 for row in rows)

        with running(binary, root, env) as process:
            wait_for(root, process, both_deferred, "both jobs deferred through single lane")
        first, admissions = state()
        assert [row[0] for row in admissions] == [1, 2], admissions
        check_waiting(first, (1, 1))
        assert admissions[1][1] < first[0][3], "B must use the lane before A's retry deadline"

        # Explicit fixture clock/deadline control, not a production backoff
        # change: A is due and B remains ineligible throughout restart.
        with closing(db_connection(root)) as db, db:
            restart_at = int(time.time() * 1000)
            db.execute("update job_schedule set retry_after=? where job=1", (restart_at - 1,))
            db.execute("update job_schedule set retry_after=? where job=2", (restart_at + 120_000,))
        before_restart, _ = state()

        def a_deferred_again():
            rows, admissions = state()
            return len(admissions) >= 3 and rows[0][3] > rows[0][5] > first[0][5]

        with running(binary, root, env) as process:
            wait_for(root, process, a_deferred_again, "A readmitted after SIGKILL and due deadline")
            after, replay = state()
            assert [row[0] for row in replay] == [1, 2, 1], replay
            assert after[1] == before_restart[1], "B must not be replayed before its deadline"
            check_waiting(after, (2, 1))

            # A direct SQLite change emits no in-process scheduler wake.
            # Let this deadline expire naturally with the same daemon alive:
            # no manual requeue, no restart and no forced admission.
            with closing(db_connection(root)) as db, db:
                deadline = int(time.time() * 1000) + 2_000
                db.execute("update job_schedule set retry_after=? where job=2", (deadline,))

            def b_deferred_again():
                rows, admissions = state()
                return len(admissions) >= 4 and rows[1][3] > rows[1][5] > after[1][5]

            wait_for(root, process, b_deferred_again, "B natural retry deadline without explicit wake")
            final, final_admissions = state()
            assert [row[0] for row in final_admissions] == [1, 2, 1, 2], final_admissions
            assert final_admissions[-1][1] >= deadline, final_admissions
            assert final[0] == after[0], "A must not be replayed before its deadline"
            check_waiting(final, (2, 2))
        print("F05 lane daemon: A deferred, B admitted on the same lane, SIGKILL and due A readmission; natural B deadline without explicit wake; trees preserved", flush=True)


def publication_recovery_scenario(source_binary, unknown_number=False):
    """Recover a known or missing publication number without a new write."""
    with acceptance_directory(prefix="apollo-publication-recovery-") as directory:
        root = Path(directory)
        binary = root / "apollo-office"
        shutil.copy2(source_binary, binary)
        home = root / "home"
        home.mkdir()
        gh = root / "gh"
        gh.write_text("#!/bin/sh\n"
                      'root=$(dirname "$0")\n'
                      'case "$1 $2" in\n'
                      " 'api user') echo '{\"login\":\"tester\",\"id\":1}';;\n"
                      " 'api rate_limit') echo 5000;;\n"
                      " 'api --paginate')\n"
                      '   [ "$5" = "repos/fixture/recovery/pulls?state=open&sort=created&direction=asc&per_page=100" ] || exit 99;\n'
                      '   printf "inventory:%s\\n" "$(cat "$root/stage")" >> "$root/reads";\n'
                      '   [ "$(cat "$root/stage")" = healthy ] || exit 99;\n'
                      '   printf "["; cat "$root/remote.json"; printf "]";;\n'
                      " 'api repos/fixture/recovery/pulls/12')\n"
                      '   printf "%s\\n" "$(cat "$root/stage")" >> "$root/reads";\n'
                      '   [ "$(cat "$root/stage")" = healthy ] || exit 99;\n'
                      '   cat "$root/remote.json";;\n'
                      ' *) printf "%s\\n" "$*" >> "$root/unexpected"; exit 99;;\n'
                      "esac\n")
        gh.chmod(0o700)
        env = {"PATH": "/usr/bin:/bin", "HOME": str(home), "APOLLO_OFFICE_FAST": "1",
               "APOLLO_OFFICE_GH": str(gh), "APOLLO_OFFICE_CLAUDE": "/bin/false",
               "APOLLO_OFFICE_CODEX": "/bin/false", "APOLLO_OFFICE_OPENCODE": "/bin/false"}
        subprocess.run([str(binary), "--data", str(root / "data"), "status"],
                       env=env, cwd=root, check=True, capture_output=True, timeout=20)
        (root / "stage").write_text("offline")
        repo = "fixture/recovery"
        sha = "a" * 40
        publication = {"job": 1, "test_cmd": "true", "tests": ["regression"],
                       "branch": "candidate", "head": repo, "head_sha": sha,
                       "base_branch": "main"}
        at = int(time.time() * 1000)
        checkpoint = {"repo": repo, "title": "Fixture", "publication": publication,
                      "auto_merge": False, "number": None if unknown_number else 12}
        if unknown_number:
            checkpoint["identity"] = {"job": 1, "repo": repo, "num": 1, "kind": "fix", "pr": None, "t0": at}
        receipt = json.dumps(checkpoint, sort_keys=True, separators=(",", ":"))
        remote = {"id": 123, "number": 12, "state": "open", "html_url": f"https://github.com/{repo}/pull/12",
                  "base": {"repo": {"full_name": repo}, "ref": "main"},
                  "head": {"repo": {"full_name": repo}, "ref": "candidate", "sha": sha}}
        (root / "remote.json").write_text(json.dumps(remote))
        data = {"ap": True, "h": "local", "br": "candidate", "ci_infra_attempts": 2}
        with closing(db_connection(root)) as db, db:
            roles = ("scout", "guard", "vet", "watcher", "hunter", "ci", "reviewer", "steward")
            db.execute("insert into kv(k,v) values('hold',?) on conflict(k) do update set v=excluded.v",
                       (json.dumps(dict.fromkeys(roles, True)),))
            db.execute("insert into kv(k,v) values('set',?) on conflict(k) do update set v=excluded.v",
                       (json.dumps({"resource_profile": "manual", "hunters": 0}),))
            db.execute("update hs set on_=0")
            db.execute("insert into hs(id,ssh,ln,ci,dk,on_) values('local','',1,1,0,1) "
                       "on conflict(id) do update set ssh='',ln=1,ci=1,dk=0,on_=1")
            db.execute("insert into rp(full,on_,ci,hunt,maxo,maxd,bud,merge) values(?,1,'true',0,0,0,0,0)",
                       (repo,))
            db.execute("insert into jobs(id,repo,num,kind,title,url,st,d,t0,t1) "
                       "values(1,?,1,'fix','Fixture','','submit',?,?,?)",
                       (repo, json.dumps(data), at, at))
            db.execute("insert into kv(k,v) values('submit_publication:1',?)", (receipt,))
            db.execute("insert into job_schedule(job,retry_after) values(1,0)")
            db.execute("create table finish_audit(job integer not null)")
            db.execute("create trigger audit_finish after update on jobs "
                       "when new.st='done' and old.st<>'done' "
                       "begin insert into finish_audit values(new.id); end")

        def state():
            with closing(db_connection(root)) as db:
                row = db.execute("select j.st,j.d,j.pr,j.why,s.retry_after,s.retry_reason,s.admitted_at "
                                 "from jobs j join job_schedule s on s.job=j.id where j.id=1").fetchone()
                return (row, db.execute("select v from kv where k='submit_publication:1'").fetchone(),
                        db.execute("select repo,num,st,d from prs order by num").fetchall(),
                        db.execute("select repo,number,job,charged from ci_pr_budget").fetchall(),
                        db.execute("select job from finish_audit").fetchall())

        def deferred():
            row = state()[0]
            reason = "PR creation inventory unavailable" if unknown_number else "published PR verification unavailable"
            return row[4] > row[6] > 0 and reason in row[5]

        with running(binary, root, env) as process:
            wait_for(root, process, deferred, "offline publication reconciliation", observe=state)
        waiting = state()
        assert waiting[0][0] == "submit" and waiting[0][2] is None
        assert waiting[1:] == ((receipt,), [], [], [])
        saved = json.loads(waiting[0][1])
        assert saved["ap"] is True and saved["ci_infra_attempts"] == 2
        assert saved["deferred_checkpoint"] == "submit"
        expected_reads = ["inventory:offline"] if unknown_number else ["offline"]
        assert (root / "reads").read_text().splitlines() == expected_reads

        # Restore availability and expire only the fixture retry deadline.
        (root / "stage").write_text("healthy")
        with closing(db_connection(root)) as db, db:
            db.execute("update job_schedule set retry_after=0 where job=1")

        with running(binary, root, env) as process:
            wait_for(root, process, lambda: state()[0][0] == "done",
                     "healthy publication reconciliation", observe=state)
        done = state()
        assert done[0][2:5] == (12, remote["html_url"], 0), done
        assert done[0][5] == "" and done[0][6] > waiting[0][6]
        assert json.loads(done[0][1])["published_sha"] == sha
        assert json.loads(done[0][1])["ap"] is True
        checkpoint["number"] = 12
        final_receipt = json.dumps(checkpoint, sort_keys=True, separators=(",", ":"))
        assert done[1] == (final_receipt,)
        assert len(done[2]) == 1 and done[2][0][:3] == (repo, 12, "open"), done
        assert json.loads(done[2][0][3])["head_sha"] == sha
        assert done[3:] == ([(repo, 12, 1, 2)], [(1,)])
        expected_reads.extend(["inventory:healthy", "inventory:healthy"] if unknown_number else [])
        expected_reads.append("healthy")
        assert (root / "reads").read_text().splitlines() == expected_reads
        # The fake CLI never permits remote writes. Detect attempts as well.
        unexpected = (root / "unexpected").read_text().splitlines() if (root / "unexpected").exists() else []
        assert not any(line.startswith(("pr create", "pr merge", "api -X", "api --method"))
                       or " -X " in line or " --method " in line for line in unexpected), unexpected
        print(f"F05 publication daemon ({'missing number' if unknown_number else 'known number'}): offline defer, SIGKILL, healthy read-only reconciliation, one completion and retained CI debt", flush=True)


def startup_recovery_scenario(source_binary):
    """Test the startup transaction before the daemon can dispatch any work."""
    with acceptance_directory(prefix="apollo-startup-recovery-") as directory:
        root = Path(directory)
        binary = root / "apollo-office"
        shutil.copy2(source_binary, binary)
        (root / "home").mkdir()
        env = {"PATH": "/usr/bin:/bin", "HOME": str(root / "home"),
               "APOLLO_OFFICE_FAST": "1", "APOLLO_OFFICE_GH": "/bin/false",
               "APOLLO_OFFICE_CLAUDE": "/bin/false", "APOLLO_OFFICE_CODEX": "/bin/false",
               "APOLLO_OFFICE_OPENCODE": "/bin/false"}
        command = [str(binary), "--data", str(root / "data")]
        subprocess.run([*command, "status"], env=env, cwd=root, check=True,
                       capture_output=True, timeout=20)
        future = int(time.time() * 1000) + 3_600_000
        roles = ("scout", "guard", "vet", "watcher", "hunter", "repro",
                 "fixer", "ci", "reviewer", "submit")
        with closing(db_connection(root)) as db, db:
            db.execute("insert into kv(k,v) values('hold',?)",
                       (json.dumps(dict.fromkeys(roles, True)),))
            db.execute("update hs set on_=0")
            db.executemany(
                "insert into jobs(id,repo,num,kind,st,d,prio,t0,t1) "
                "values(?,'fixture/r',?,'fix',?,?,0,1,1)",
                [(1, 1, "ci", '{"h":"local","br":"fix-1","ci_infra_attempts":2}'),
                 (2, 2, "fix", '{"h":"local","opaque":"keep"}'),
                 (3, 3, "submit", '{"ap":true,"h":"local","br":"fix-3"}'),
                 (4, 4, "submit", '{"ap":false,"h":"local","br":"fix-4"}')])
            db.execute("insert into kv(k,v) values('submit_publication:4',?)",
                       ('{"uncertain":true}',))
            db.executemany(
                "insert into job_schedule(job,manual_priority,retry_after,retry_reason,admitted_at) "
                "values(?,1,?,'offline',42)", [(i, future) for i in range(1, 5)])
            # Db::open legitimately retires retry receipts without an open PR.
            # Seed the parent inventory before the receipt so status does not
            # mistake this fixture for an orphan left by a closed PR.
            stamp = "2026-01-01T00:00:00Z"
            head = "a" * 40
            db.execute("insert into prs(repo,num,st,upd,d) values('fixture/r',1,'open',?,?)",
                       (stamp, json.dumps({"watcher_head": head})))
            db.execute(
                "insert into watcher_retry(repo,num,head,snapshot,attempts,next_attempt_at,analysis_ticket) "
                "values('fixture/r',1,?,?,3,?,'stale-ticket')", (head, stamp, future))

        def state():
            with closing(db_connection(root)) as db:
                return (
                    db.execute("select id,st,d,prio,t0,t1 from jobs order by id").fetchall(),
                    db.execute("select * from job_schedule order by job").fetchall(),
                    db.execute("select k,v from kv where k like 'submit_publication:%' order by k").fetchall(),
                    db.execute("select * from watcher_retry order by repo,num").fetchall(),
                )

        before = state()
        # Opening the database for status is not a recovery operation.
        subprocess.run([*command, "status"], env=env, cwd=root, check=True,
                       capture_output=True, timeout=20)
        observed = state()
        assert observed == before, ("status modified recovery evidence", before, observed)
        # The second recovered row mutates a previously recovered row.
        # Startup must roll back both jobs and the earlier ticket reset.
        with closing(db_connection(root)) as db, db:
            db.execute("create trigger corrupt_recovery after update on jobs "
                       "when new.id=2 and new.st='ready' "
                       "begin update jobs set d='{}' where id=1; end")
        failed = subprocess.run([*command, "--port", "0", "--quiet"], env=env, cwd=root,
                                capture_output=True, text=True, timeout=20)
        assert failed.returncode != 0, failed
        assert "job recovery failed; workers not started" in failed.stderr, failed.stderr
        observed = state()
        assert observed == before, ("startup failure lost recovery evidence", before, observed)
        with closing(db_connection(root)) as db, db:
            db.execute("drop trigger corrupt_recovery")

        with running(binary, root, env) as process:
            deadline = time.monotonic() + 45
            while state()[0][0][1] != "ready":
                assert process.poll() is None, "recovery daemon exited"
                if time.monotonic() >= deadline:
                    raise AssertionError(f"startup recovery timed out: {state()}")
                time.sleep(0.1)
        after = state()
        assert [row[1] for row in after[0]] == ["ready", "ready", "submit", "submit"]
        for index, flag in ((0, "rs"), (1, "rp")):
            expected = json.loads(before[0][index][2])
            expected[flag] = True
            assert json.loads(after[0][index][2]) == expected
            assert after[0][index][3] == -2
            assert after[0][index][4] == before[0][index][4]
            assert after[0][index][5] > before[0][index][5]
        assert after[0][2:] == before[0][2:]
        assert after[1:3] == before[1:3]
        assert after[3] == [(*before[3][0][:-1], None)]
        print("F04 startup daemon: status read-only, failed startup rollback, "
              "resume checkpoints and publication intents retained", flush=True)


def profile_scenario(source_binary):
    # The namespace has only loopback; no real GitHub or provider access.
    with acceptance_directory(prefix="apollo-profiles-") as directory:
        root = Path(directory)
        binary = root / "apollo-office"
        shutil.copy2(source_binary, binary)
        (root / "home").mkdir()
        gh = root / "gh"
        gh.write_text("#!/bin/sh\ncase \"$1 $2\" in\n"
                      " 'api user') echo '{\"login\":\"tester\",\"id\":1}';;\n"
                      " 'api rate_limit') echo 5000;;\n"
                      " *) exit 99;;\nesac\n")
        gh.chmod(0o700)
        env = {"PATH": "/usr/bin:/bin", "HOME": str(root / "home"), "APOLLO_OFFICE_FAST": "1",
               "APOLLO_OFFICE_GH": str(gh), "APOLLO_OFFICE_CLAUDE": "/bin/false",
               "APOLLO_OFFICE_CODEX": "/bin/false", "APOLLO_OFFICE_OPENCODE": "/bin/false"}
        subprocess.run([str(binary), "--data", str(root / "data"), "status"],
                       env=env, cwd=root, check=True, capture_output=True, timeout=20)
        # A synthetic owner session is valid only inside this disposable database.
        token = "fixture-profile-owner"
        settings = {"resource_profile": "manual", "hunters": 5, "tokday": 1000,
                    "budday": 0.01, "free_first": True,
                    "md": {"fixer": "codex:", "reviewer": "cc:sonnet"}}
        roles = ("scout", "guard", "vet", "watcher", "hunter", "repro",
                 "fixer", "ci", "reviewer", "submit")
        holds = dict.fromkeys(roles, True)
        with closing(db_connection(root)) as db, db:
            db.execute("insert into ses(id,exp) values(?,?)",
                       (token, int(time.time() * 1000) + 600_000))
            db.execute("insert into kv(k,v) values('hold',?) on conflict(k) do update set v=excluded.v",
                       (json.dumps(holds),))
            db.execute("insert into kv(k,v) values('set',?) on conflict(k) do update set v=excluded.v",
                       (json.dumps(settings),))
            db.execute("update hs set on_=0")
            db.execute("insert into hs(id,ln,ci,on_) values('local',5,4,1) "
                       "on conflict(id) do update set ln=5,ci=4,on_=1")
            assert db.execute("select count(*) from rp").fetchone() == (0,)
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            port = sock.getsockname()[1]

        def request(path, payload=None, expected=200):
            conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
            headers = {"Cookie": "ao=" + token, "Origin": f"http://127.0.0.1:{port}",
                       "X-AO": "1", "Content-Type": "application/json"}
            try:
                conn.request("GET" if payload is None else "POST", path,
                             None if payload is None else json.dumps(payload), headers)
                response = conn.getresponse()
                body = response.read()
                assert response.status == expected, (path, response.status, body[:500])
                return json.loads(body) if expected == 200 else None
            finally:
                conn.close()

        def ready():
            try:
                return request("/api/cfg")["set"]["resource_profile"] in (
                    "manual", "economic", "balanced", "performance", "night")
            except OSError:
                return False

        def verify(profile, lane_cap, ci_cap, hunter_cap, original):
            configured = request("/api/cfg")["set"]
            assert configured["resource_profile"] == profile
            for key in ("hunters", "tokday", "budday", "free_first", "md"):
                assert configured[key] == original[key], (profile, key)
            state = request("/api/state")["ops"]["resources"]
            assert state["profile"] == profile and state["hunter_cap"] == hunter_cap
            local = next(host for host in state["hosts"] if host["id"] == "local")
            assert local["configured_lanes"] == 5 and local["configured_ci"] == 4
            assert 0 <= local["effective_lanes"] <= lane_cap, local
            assert 0 <= local["effective_ci"] <= ci_cap, local
            assert 1 <= local["completion_ci_floor"] <= 4, local
            if profile == "manual":
                assert local["effective_lanes"] == 5 and local["effective_ci"] == 4
            assert local["active"] == 0 and local["active_ci"] == 0
            with closing(db_connection(root)) as db:
                assert json.loads(db.execute("select v from kv where k='hold'").fetchone()[0]) == holds
                assert db.execute("select count(*) from jobs").fetchone() == (0,)
                assert db.execute("select count(*) from cost").fetchone() == (0,)

        with running(binary, root, env, port=port) as process:
            wait_for(root, process, ready, "profile API startup")
            original = request("/api/cfg")["set"]
            verify("manual", 5, 4, 5, original)
            for profile, lanes, ci, hunters in (
                ("economic", 3, 2, 1), ("balanced", 5, 4, 5),
                ("performance", 5, 4, 5), ("night", 1, 1, 0),
            ):
                request("/api/set", {"resource_profile": profile})
                verify(profile, lanes, ci, hunters, original)
            request("/api/set", {"resource_profile": "unrecognized"})
            verify("night", 1, 1, 0, original)
            with closing(db_connection(root)) as db, db:
                db.execute("""create trigger reject_profile_update before update on kv
                              when old.k='set' begin select raise(abort,'fixture profile failure'); end""")
            request("/api/set", {"resource_profile": "performance"}, expected=409)
            verify("night", 1, 1, 0, original)
            with closing(db_connection(root)) as db, db:
                db.execute("drop trigger reject_profile_update")

        with running(binary, root, env, port=port) as process:
            wait_for(root, process, ready, "profile API restart")
            verify("night", 1, 1, 0, original)
            request("/api/set", {"resource_profile": "manual"})
            verify("manual", 5, 4, 5, original)
        print("F14: real profile API transitions, invalid input, rollback and restart; configured limits and models preserved", flush=True)


def quota_policy_scenario(source_binary):
    """Real read-only Codex RPC, forecast history, owner API and restart."""
    with acceptance_directory(prefix="apollo-quota-policy-") as directory:
        root = Path(directory)
        binary = root / "apollo-office"
        shutil.copy2(source_binary, binary)
        (root / "home").mkdir()
        codex = root / "codex"
        response_file = root / "quota.json"
        # This CLI accepts only the actual read-only handshake. No inference.
        script = """import json,sys
from pathlib import Path
assert sys.argv[1:] == ["app-server"], sys.argv
assert json.loads(input())["method"] == "initialize"
print(json.dumps({"id":1,"result":{}}), flush=True)
assert json.loads(input())["method"] == "initialized"
assert json.loads(input()) == {"id":2,"method":"account/rateLimits/read"}
print(json.dumps({"id":2,"result":json.loads(Path(sys.argv[0]).with_name("quota.json").read_text())}), flush=True)
"""
        program = root / "rpc.py"
        program.write_text(script)
        codex.write_text(f"#!/bin/sh\nexec {shlex.quote(sys.executable)} {shlex.quote(str(program))} \"$@\"\n")
        codex.chmod(0o700)
        env = {"PATH": "/usr/bin:/bin", "HOME": str(root / "home"), "APOLLO_OFFICE_FAST": "1",
               "APOLLO_OFFICE_GH": "/bin/false", "APOLLO_OFFICE_CLAUDE": "/bin/false",
               "APOLLO_OFFICE_CODEX": str(codex), "APOLLO_OFFICE_OPENCODE": "/bin/false"}
        subprocess.run([str(binary), "--data", str(root / "data"), "status"],
                       env=env, cwd=root, check=True, capture_output=True, timeout=20)
        at = int(time.time() * 1000)
        reset = at // 1000 + 86400
        def quota(used, reset_at):
            response_file.write_text(json.dumps({"rateLimits": {"limitId": "codex",
                "primary": {"usedPercent": 10, "windowDurationMins": 300,
                            "resetsAt": at // 1000 + 3600},
                "secondary": {"usedPercent": used, "windowDurationMins": 10080,
                              "resetsAt": reset_at}}}))
        quota(50, reset)
        token = "fixture-quota-owner"
        settings = {"codex_hunt_reserve_percent": 15, "tokday": 1000, "budday": 0.01,
                    "md": {"fixer": "codex:", "reviewer": "cc:sonnet"}}
        with closing(db_connection(root)) as db, db:
            db.execute("insert into ses(id,exp) values(?,?)", (token, at + 600_000))
            db.execute("insert into kv(k,v) values('hold',?) on conflict(k) do update set v=excluded.v",
                       (json.dumps(dict.fromkeys(("scout", "guard", "vet", "watcher", "hunter",
                                                  "repro", "fixer", "ci", "reviewer", "submit"), True)),))
            db.execute("insert into kv(k,v) values('set',?) on conflict(k) do update set v=excluded.v",
                       (json.dumps(settings),))
            db.execute("insert into kv(k,v) values('codex_weekly_usage_history_v1',?)",
                       (json.dumps({"reset_at": reset, "samples": [[at-14400000, 20], [at-7200000, 35]],
                                    "observed_at": at-7200000, "observed_used": 35}),))
            db.execute("update hs set on_=0")
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            port = sock.getsockname()[1]

        def request(path, payload=None):
            conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
            try:
                conn.request("GET" if payload is None else "POST", path,
                             None if payload is None else json.dumps(payload),
                             {"Cookie": "ao=" + token, "Origin": f"http://127.0.0.1:{port}",
                              "X-AO": "1", "Content-Type": "application/json"})
                response = conn.getresponse()
                body = response.read()
                assert response.status == 200, (path, response.status, body[:500])
                return json.loads(body)
            finally:
                conn.close()

        def observed():
            try:
                return request("/api/state")["codex_usage"]["status"] == "ok"
            except OSError:
                return False

        def verify(reason, enabled):
            state = request("/api/state")["codex_usage"]
            policy = state["background_policy"]
            assert policy["reason"] == reason and policy["forecast_enabled"] is enabled, state
            assert policy["fresh"] is True and policy["scope"] == "codex_background", policy
            configured = request("/api/cfg")["set"]
            assert configured["codex_forecast_deferral"] is enabled
            for key in ("codex_hunt_reserve_percent", "tokday", "budday", "md"):
                assert configured[key] == original[key], key
            with closing(db_connection(root)) as db:
                assert db.execute("select count(*) from jobs").fetchone() == (0,)
                assert db.execute("select count(*) from cost").fetchone() == (0,)
            return state

        with running(binary, root, env, port=port) as process:
            wait_for(root, process, observed, "quota RPC startup")
            original = request("/api/cfg")["set"]
            for key in ("codex_hunt_reserve_percent", "tokday", "budday"):
                assert original[key] == settings[key], key
            for role, model in settings["md"].items():
                assert original["md"][role] == model, role
            assert verify(None, False)["weekly_forecast"]["status"] == "at_risk"
            request("/api/set", {"codex_forecast_deferral": True})
            assert verify("forecast_risk", True)["weekly"]["remaining"] == 50
        # A new quota window invalidates the historical forecast after restart.
        quota(5, reset + 3600)
        with running(binary, root, env, port=port) as process:
            wait_for(root, process, observed, "quota RPC reset")
            assert verify(None, True)["weekly_forecast"]["status"] == "insufficient"
            request("/api/set", {"codex_forecast_deferral": False})
            verify(None, False)
        # Measured reserve still applies even with the forecast option disabled.
        quota(95, reset + 3600)
        with running(binary, root, env, port=port) as process:
            wait_for(root, process, observed, "quota RPC measured reserve")
            assert verify("measured_reserve", False)["weekly"]["remaining"] == 5
        print("F07: actual daemon quota RPC, owner opt-in, restart/reset and measured reserve; no inference or jobs", flush=True)


def report_admission_scenario(source_binary):
    """F04: exercise authenticated report admission via HTTP, not SQL alone."""
    from concurrent.futures import ThreadPoolExecutor
    import hashlib
    import threading

    with acceptance_directory(prefix="apollo-report-admission-") as directory:
        root = Path(directory)
        binary = root / "apollo-office"
        shutil.copy2(source_binary, binary)
        (root / "home").mkdir()
        env = {"PATH": "/usr/bin:/bin", "HOME": str(root / "home"),
               "APOLLO_OFFICE_FAST": "1", "APOLLO_OFFICE_GH": "/bin/false",
               "APOLLO_OFFICE_CLAUDE": "/bin/false", "APOLLO_OFFICE_CODEX": "/bin/false",
               "APOLLO_OFFICE_OPENCODE": "/bin/false"}
        subprocess.run([str(binary), "--data", str(root / "data"), "status"],
                       env=env, cwd=root, check=True, capture_output=True, timeout=20)
        token = "ao_fixture_report_admission_not_a_real_secret"
        roles = ("scout", "guard", "vet", "watcher", "hunter", "repro",
                 "fixer", "ci", "reviewer", "submit")
        with closing(db_connection(root)) as db, db:
            db.execute("insert into kv(k,v) values('hold',?)",
                       (json.dumps(dict.fromkeys(roles, True)),))
            db.execute("insert into kv(k,v) values('api',?)",
                       (json.dumps({"h": hashlib.sha256(token.encode()).hexdigest(), "t0": 1}),))
            db.execute("update hs set on_=0")
            db.execute("insert into rp(full,on_,hunt,auto_merge) values('fixture/r',1,0,0)")
            db.execute("create trigger report_fault before insert on jobs begin select raise(ignore); end")
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            port = sock.getsockname()[1]

        def request(path, payload=None):
            conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
            try:
                conn.request("GET" if payload is None else "POST", path,
                             None if payload is None else json.dumps(payload),
                             {"Authorization": "Bearer " + token,
                              "Content-Type": "application/json"})
                response = conn.getresponse()
                body = response.read()
                return response.status, json.loads(body) if response.status == 200 else body
            finally:
                conn.close()

        def ready():
            try:
                return request("/v1/repos")[0] == 200
            except OSError:
                return False

        def submit(issue):
            return request("/v1/report", {"repo": "fixture/r", "issue": issue})

        def rows():
            with closing(db_connection(root)) as db:
                return db.execute("select id,num,st,d from jobs order by id").fetchall()

        with running(binary, root, env, port) as process:
            wait_for(root, process, ready, "report API startup")
            assert submit(1)[0] == 409
            assert rows() == []
            with closing(db_connection(root)) as db, db:
                db.execute("drop trigger report_fault")
            for issue in range(1, 20):
                status, result = submit(issue)
                assert status == 200 and result["new"] is True, (status, result)
            barrier = threading.Barrier(2)

            def compete(issue):
                barrier.wait(timeout=5)
                return submit(issue)

            with ThreadPoolExecutor(max_workers=2) as pool:
                results = list(pool.map(compete, (20, 21)))
            assert sorted(status for status, _ in results) == [200, 429], results
            saved = rows()
            assert len(saved) == 20
            winner = next(result for status, result in results if status == 200)
            winning_issue = next(row[1] for row in saved if row[0] == winner["id"])
            assert submit(winning_issue) == (200, {"id": winner["id"], "new": False})
            assert rows() == saved
        with running(binary, root, env, port) as process:
            wait_for(root, process, ready, "report API restart")
            assert rows() == saved
            assert submit(winning_issue) == (200, {"id": winner["id"], "new": False})
            assert submit(22)[0] == 429
            with closing(db_connection(root)) as db, db:
                db.execute("update rp set on_=0 where full='fixture/r'")
            assert submit(winning_issue)[0] == 400
            assert rows() == saved
        print("F04 report HTTP: ignored insert rejected; concurrent cap, duplicate, SIGKILL/restart and revocation confirmed", flush=True)


if __name__ == "__main__":
    isolated_network()
    if len(sys.argv) != 2:
        raise SystemExit("usage: scheduler_process_acceptance.py /path/to/apollo-office")
    binary = Path(sys.argv[1]).resolve(strict=True)
    scenario(binary)
    lane_deferral_scenario(binary)
    publication_recovery_scenario(binary)
    publication_recovery_scenario(binary, unknown_number=True)
    startup_recovery_scenario(binary)
    profile_scenario(binary)
    quota_policy_scenario(binary)
    report_admission_scenario(binary)
