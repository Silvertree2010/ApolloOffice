"""F05: verify durable queued cancellation using the actual release daemon.

No workers, repositories, credentials or external services are available.
The shared harness kills the process group with SIGKILL between launches.
"""
from contextlib import closing
import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time

from watcher_process_acceptance import db_connection, isolated_network, running


def snapshot(root):
    with closing(db_connection(root)) as db:
        jobs = db.execute("select id,st,d,why,t1 from jobs order by id").fetchall()
        schedule = db.execute("select * from job_schedule order by job").fetchall()
        intents = db.execute("select k,v from kv where k like 'submit_publication:%'").fetchall()
        audit = db.execute("select job from cancellation_audit order by rowid").fetchall()
    return jobs, schedule, intents, audit


def wait_for(root, process, predicate, label):
    deadline = time.monotonic() + 45
    while time.monotonic() < deadline:
        if process.poll() is not None:
            raise AssertionError(f"daemon exited during {label}: {process.returncode}")
        if predicate():
            return
        time.sleep(0.1)
    log = (root / "process.log").read_text(errors="replace")
    raise AssertionError(f"{label}: {snapshot(root)}; log tail: {log[-4000:]}")


def scenario(source_binary):
    with tempfile.TemporaryDirectory(prefix="apollo-scheduler-") as directory:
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
            db.executemany("insert into job_schedule(job,manual_priority,retry_after,retry_reason,admitted_at) values(?,1,?,'offline',42)",
                           [(i, future) for i in range(1, 7)])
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

        with running(binary, root, env) as process:
            wait_for(root, process, lambda: snapshot(root)[3] == [(1,), (2,)], "restart settlement")
        after = snapshot(root)
        assert after[1:] == (before[1], before[2], [(1,), (2,)])
        assert [row[1] for row in after[0]] == ["drop", "drop", "submit", "ready", "ready", "ready"]
        assert [row[2] for row in after[0]] == [row[2] for row in before[0]]
        assert all(row[3] == "dropped by the owner" for row in after[0][:2])
        assert after[0][2:] == before[0][2:]

        # A new cancellation proves the next daemon actually executed a pass;
        # earlier cancellations must not be replayed or rewrite their evidence.
        with closing(db_connection(root)) as db, db:
            db.execute("insert into kv(k,v) values('kill:6','true')")
        with running(binary, root, env) as process:
            wait_for(root, process, lambda: snapshot(root)[3] == [(1,), (2,), (6,)], "replay with new cancellation")
        replay = snapshot(root)
        assert replay[0][:5] == after[0][:5]
        assert replay[0][5][1:4] == ("drop", "{}", "dropped by the owner")
        assert replay[1:3] == before[1:3]
        assert replay[3] == [(1,), (2,), (6,)]
        print("F05 scheduler daemon: rollback, SIGKILL restart, preserved deadlines and uncertain intent, no replay", flush=True)


if __name__ == "__main__":
    isolated_network()
    if len(sys.argv) != 2:
        raise SystemExit("usage: scheduler_process_acceptance.py /path/to/apollo-office")
    scenario(Path(sys.argv[1]).resolve(strict=True))
