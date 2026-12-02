"""Actual daemon restart acceptance for Steward's durable branch-update observation.

Run the release binary in an isolated non-root network namespace. Test
both a seeded attempt and a real Steward-issued update with a simulated
ambiguous remote outcome. Record all attempted mutations before returning.
"""
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import time
import uuid

from watcher_process_acceptance import (
    acceptance_directory,
    db_connection,
    isolated_network,
    running,
)

OLD = "a" * 40
BASE = "b" * 40
HEAD = "c" * 40
PREVIOUS_BASE = "d" * 40
KEY = "steward:update:o/r#1"
ERROR = "steward:merge_error:o/r"


def fake_gh():
    root = Path(os.environ["STEWARD_FIXTURE"])
    args = sys.argv[2:]
    stage = (root / "stage").read_text()
    fixture = json.loads((root / "fixture.json").read_text())

    def record(kind):
        (root / f"{stage}-{kind}-{uuid.uuid4().hex}").touch()

    def out(value):
        print(json.dumps(value))
        return 0

    if args[:2] == ["api", "rate_limit"]:
        print(5000)
        return 0
    if args[:2] == ["api", "user"]:
        if "--jq" in args:
            print("tester")
            return 0
        return out({"login": "tester", "id": 1, "name": "Tester"})
    if args == ["api", "repos/o/r"]:
        return out({"full_name": "o/r", "default_branch": "main", "permissions": {"push": True}})
    if args == ["api", "repos/o/r/branches/main"]:
        return out({"name": "main", "commit": {"sha": BASE}})
    if any(arg.endswith(("/update-branch", "/merge")) for arg in args):
        record("mutation")
        expected = ["api", "-X", "PUT", "repos/o/r/pulls/1/update-branch",
                    "-f", f"expected_head_sha={OLD}"]
        if stage == "submit" and args == expected:
            reservation = read_value(root, KEY)
            if (reservation and reservation["status"] == "attempted"
                    and reservation["head"] == OLD and reservation["base"] == BASE):
                record("reserved-before-put")
                print("fixture: connection lost after branch update", file=sys.stderr)
                return 1
        record("unexpected-mutation")
        return 98
    if args == ["api", "repos/o/r/pulls/1"]:
        detail = fixture["rest"]
        if stage == "foreign-author":
            detail["user"] = {"login": "other-maintainer"}
        elif stage == "foreign-head":
            detail["head"]["repo"]["full_name"] = "other-maintainer/r"
        return out(detail)
    if len(args) == 2 and args[0] == "api" and args[1].startswith("repos/o/r/pulls?state=open&"):
        record("inventory")
        if stage == "inventory-unavailable":
            print("fixture: GitHub inventory unavailable", file=sys.stderr)
            return 1
        return out([fixture["rest"]])
    if args[:4] == ["pr", "list", "-R", "o/r"]:
        record("details")
        if stage == "inventory-head-changed":
            # REST observed OLD, but enrichment now observes another HEAD.
            return out([dict(fixture["detail"], headRefOid=HEAD)])
        return out([fixture["detail"]])
    if args[:5] == ["pr", "view", "1", "-R", "o/r"]:
        return out(fixture["detail"])
    if args == ["api", f"repos/o/r/compare/{OLD}...{HEAD}"]:
        record("old-compare")
        if stage == "failure":
            print("fixture: GitHub unavailable", file=sys.stderr)
            return 1
        return out({"status": "ahead", "base_commit": {"sha": OLD},
                    "merge_base_commit": {"sha": OLD}, "ahead_by": 1, "behind_by": 0})
    if args == ["api", f"repos/o/r/compare/{BASE}...{HEAD}"]:
        record("base-compare")
        return out({"status": "ahead", "base_commit": {"sha": BASE},
                    "merge_base_commit": {"sha": BASE}, "ahead_by": 1, "behind_by": 0})
    print("unsupported fixture CLI call", file=sys.stderr)
    return 99


def read_value(root, key):
    with closing(db_connection(root)) as db:
        row = db.execute("select v from kv where k=?", (key,)).fetchone()
    return json.loads(row[0]) if row else None


def wait_for(root, process, predicate, label):
    deadline = time.monotonic() + 45
    while time.monotonic() < deadline:
        if process.poll() is not None:
            raise AssertionError(f"Apollo exited during {label}: {process.returncode}")
        if predicate():
            return
        time.sleep(0.1)
    # Retain exact gate progress for intermittent failures, without changing
    # deadlines or success predicates. The directory is a disposable fixture.
    from collections import Counter
    markers = Counter(
        entry.name.rsplit("-", 1)[0]
        for entry in root.iterdir()
        if entry.is_file() and entry.name.startswith(label + "-")
    )
    log = (root / "process.log").read_text(errors="replace")
    with closing(db_connection(root)) as db:
        policy = db.execute(
            "select auto_merge,merge_activation from rp where full='o/r'"
        ).fetchone()
    raise AssertionError(f"Timeout during {label}: record={read_value(root, KEY)}, "
                         f"merge_error={read_value(root, ERROR)}, "
                         f"scan_error={read_value(root, 'steward:error:o/r')}, "
                         f"markers={dict(sorted(markers.items()))}, policy={policy}, "
                         f"log tail={log[-4000:]}")


def scenario(source_binary, submit=False):
    with acceptance_directory(prefix="apollo-steward-") as directory:
        root = Path(directory)
        binary = root / "apollo-office"
        shutil.copy2(source_binary, binary)
        home = root / "home"
        home.mkdir()
        gh = root / "gh"
        gh.write_text(f"#!{sys.executable}\nimport runpy,sys\nsys.path.insert(0, {str(Path(__file__).resolve().parent)!r})\nsys.argv.insert(1, '--fake-gh')\nrunpy.run_path({str(Path(__file__).resolve())!r}, run_name='__main__')\n")
        gh.chmod(0o700)
        env = {"PATH": "/usr/bin:/bin", "HOME": str(home), "STEWARD_FIXTURE": str(root),
               "APOLLO_OFFICE_GH": str(gh), "APOLLO_OFFICE_FAST": "1",
               "APOLLO_OFFICE_CLAUDE": "/bin/false", "APOLLO_OFFICE_CODEX": "/bin/false",
               "APOLLO_OFFICE_OPENCODE": "/bin/false"}
        timestamp = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
        rest = {"number": 1, "state": "open", "draft": False, "updated_at": timestamp,
                "head": {"sha": HEAD, "ref": "fix", "repo": {"full_name": "o/r"}},
                "base": {"sha": BASE, "ref": "main", "repo": {"full_name": "o/r"}}}
        # Reconciliation runs before candidate selection. Deliberately keep
        # merge ineligible, even if the observed ancestry is valid.
        detail = {"number": 1, "title": "Fixture", "body": "", "url": "https://github.com/o/r/pull/1",
                  "isDraft": False, "headRefOid": HEAD, "baseRefName": "main",
                  "baseRefOid": BASE, "createdAt": timestamp, "updatedAt": timestamp,
                  "mergeStateStatus": "BLOCKED", "reviewDecision": "REVIEW_REQUIRED",
                  "statusCheckRollup": [], "files": []}
        if submit:
            # Present the stale base to the PR API but the current base to the
            # branch API. Only the owned, opted-in branch refresh is eligible.
            rest["head"]["sha"] = OLD
            rest["base"]["sha"] = PREVIOUS_BASE
            rest["user"] = {"login": "tester"}
            detail.update(headRefOid=OLD, baseRefOid=PREVIOUS_BASE,
                          mergeStateStatus="BEHIND")
        (root / "fixture.json").write_text(json.dumps({"rest": rest, "detail": detail}))
        (root / "stage").write_text("submit" if submit else "failure")
        if submit:
            capacity_dir = Path(os.environ["APOLLO_FIXTURE_CAPACITY_DIR"]).resolve(strict=True)
            # Only the disposable database lives on the bounded filesystem;
            # logs, CLI markers and the binary remain outside it.
            fs = os.statvfs(capacity_dir)
            assert fs.f_blocks * fs.f_frsize <= 8 * 1024 * 1024
            assert capacity_dir.stat().st_dev != root.stat().st_dev
            assert not list(capacity_dir.iterdir()), "capacity fixture is not empty"
            (root / "data").symlink_to(capacity_dir, target_is_directory=True)
        subprocess.run([str(binary), "--data", str(root / "data"), "status"],
                       env=env, cwd=root, check=True, capture_output=True, timeout=20)
        with closing(db_connection(root)) as db, db:
            roles = ("scout", "guard", "vet", "hunter", "repro", "fixer", "ci", "reviewer", "submit")
            db.execute("insert into kv(k,v) values('hold',?)", (json.dumps(dict.fromkeys(roles, True)),))
            db.execute("update hs set on_=0")
            db.execute("insert into rp(full,on_,hunt,iss,auto_merge,local_merge) values('o/r',1,0,0,1,0)")
            activation = db.execute("select merge_activation from rp where full='o/r'").fetchone()[0]
            assert len(activation) == 32
            if not submit:
                previous = {"head": OLD, "base": BASE, "at": 100, "status": "uncertain",
                            "merge_activation": activation, "error": "fixture: ambiguous prior attempt"}
                db.execute("insert into kv(k,v) values(?,?)", (KEY, json.dumps(previous, separators=(",", ":"), sort_keys=True)))
        if submit:
            # Exercise the actual Steward scan before the eligible update.
            # Neither an inconsistent HEAD nor a failed inventory may create
            # a job, publish a successful report or reserve a remote effect.
            scan_error = "steward:error:o/r"
            with closing(db_connection(root)) as db:
                before_jobs = db.execute("select * from jobs order by id").fetchall()
            for fault, marker in (("inventory-head-changed", "details"),
                                  ("inventory-unavailable", "inventory")):
                with closing(db_connection(root)) as db, db:
                    db.execute("delete from kv where k=?", (scan_error,))
                (root / "stage").write_text(fault)
                with running(binary, root, env) as process:
                    wait_for(root, process, lambda: read_value(root, scan_error) is not None
                             and any(root.glob(f"{fault}-{marker}-*")), fault)
                diagnostic = read_value(root, scan_error)
                assert diagnostic["error"], diagnostic
                if fault == "inventory-head-changed":
                    assert "inconsistent or duplicate details" in diagnostic["error"], diagnostic
                assert read_value(root, KEY) is None
                assert read_value(root, "steward:o/r") is None
                assert not list(root.glob(f"{fault}-mutation-*"))
                with closing(db_connection(root)) as db:
                    assert db.execute("select * from jobs order by id").fetchall() == before_jobs
            print("Steward daemon: changed HEAD and unavailable inventory rejected before reservation or mutation", flush=True)
            # A complete inventory is insufficient when its durable report
            # cannot commit. The same eligible fixture must fail closed.
            with closing(db_connection(root)) as db, db:
                db.execute("delete from kv where k=?", (scan_error,))
                db.execute("""create trigger fixture_report_failure before insert on kv
                              when new.k='steward:o/r'
                              begin select raise(abort,'fixture report failure'); end""")
            (root / "stage").write_text("report-failure")
            with running(binary, root, env) as process:
                wait_for(root, process, lambda: "fixture report failure" in
                         (read_value(root, scan_error) or {}).get("error", ""),
                         "report persistence rollback")
            assert read_value(root, KEY) is None
            assert read_value(root, "steward:o/r") is None
            assert not list(root.glob("report-failure-mutation-*"))
            with closing(db_connection(root)) as db, db:
                assert db.execute("select * from jobs order by id").fetchall() == before_jobs
                db.execute("drop trigger fixture_report_failure")
            print("F04: daemon report failure diagnosed; no routing, reservation or PUT", flush=True)

            # Prove the diagnostic does not depend on SQLite accepting a write.
            # ABORT and IGNORE both leave the report and diagnostic absent.
            for mode in ("abort", "ignore"):
                with closing(db_connection(root)) as db, db:
                    db.execute("delete from kv where k=?", (scan_error,))
                    db.execute("""create trigger fixture_report_failure before insert on kv
                                  when new.k='steward:o/r'
                                  begin select raise(abort,'fixture report failure'); end""")
                    action = ("raise(abort,'fixture diagnostic failure')"
                              if mode == "abort" else "raise(ignore)")
                    db.execute("create trigger fixture_diagnostic_failure before insert on kv "
                               "when new.k='steward:error:o/r' begin select " + action + "; end")
                stage = "diagnostic-" + mode
                (root / "stage").write_text(stage)
                log_path = root / "process.log"
                offset = len(log_path.read_bytes())
                message = b"Steward diagnostic persistence failed for o/r: report persistence"
                with running(binary, root, env) as process:
                    wait_for(root, process, lambda: message in log_path.read_bytes()[offset:],
                             stage)
                assert any(root.glob(f"{stage}-details-*"))
                assert read_value(root, scan_error) is None
                assert read_value(root, KEY) is None
                assert read_value(root, "steward:o/r") is None
                assert not list(root.glob(f"{stage}-mutation-*"))
                with closing(db_connection(root)) as db, db:
                    assert db.execute("select * from jobs order by id").fetchall() == before_jobs
                    db.execute("drop trigger fixture_report_failure")
                    db.execute("drop trigger fixture_diagnostic_failure")
                print(f"F04: diagnostic {mode} visible in process log; no reservation or PUT", flush=True)

            # Force actual ENOSPC on a dedicated 8 MiB filesystem, not the
            # runner disk. SQLite writes a 16 MiB blob during report commit.
            with closing(db_connection(root)) as db, db:
                db.execute("delete from kv where k=?", (scan_error,))
                db.execute("create table capacity_fault(payload blob)")
                db.execute("""create trigger fixture_capacity_failure after insert on kv
                              when new.k='steward:o/r'
                              begin insert into capacity_fault values(zeroblob(16777216)); end""")
            with closing(db_connection(root)) as db:
                assert db.execute("pragma wal_checkpoint(truncate)").fetchone() == (0, 0, 0)
            (root / "stage").write_text("capacity-full")
            log_path = root / "process.log"
            offset = log_path.stat().st_size

            def capacity_diagnosed():
                error = (read_value(root, scan_error) or {}).get("error", "")
                if "Steward report persistence failed:" in error and "database or disk is full" in error:
                    return True
                # When even the diagnostic cannot fit, the independent log
                # must identify report persistence and the SQLite FULL code.
                return any(
                    b"Steward diagnostic persistence failed for o/r: report persistence" in line
                    and b"DiskFull" in line
                    for line in log_path.read_bytes()[offset:].splitlines()
                )

            with running(binary, root, env) as process:
                wait_for(root, process, capacity_diagnosed, "bounded filesystem SQLITE_FULL")
            assert any(root.glob("capacity-full-details-*"))
            assert read_value(root, KEY) is None
            assert read_value(root, "steward:o/r") is None
            assert not list(root.glob("capacity-full-mutation-*"))
            with closing(db_connection(root)) as db:
                # Uncommitted WAL frames must not survive as committed data.
                assert db.execute("select count(*) from capacity_fault").fetchone() == (0,)
                assert db.execute("select * from jobs order by id").fetchall() == before_jobs
                assert db.execute("pragma wal_checkpoint(truncate)").fetchone() == (0, 0, 0)
                with db:
                    db.execute("drop trigger fixture_capacity_failure")
                    db.execute("drop table capacity_fault")
            print("F04: daemon SQLITE_FULL on bounded filesystem, diagnostic and rollback verified", flush=True)

            # The individual PR read is authoritative for branch ownership.
            # Keep the inventory eligible; only the fresh REST identity differs.
            blocked_key = "steward:update_blocked:o/r#1"
            for stage in ("foreign-author", "foreign-head"):
                with closing(db_connection(root)) as db, db:
                    db.execute("delete from kv where k=?", (blocked_key,))
                (root / "stage").write_text(stage)
                with running(binary, root, env) as process:
                    wait_for(root, process, lambda: read_value(root, blocked_key) is not None,
                             stage)
                blocked = read_value(root, blocked_key)
                assert blocked["status"] == "blocked"
                assert blocked["head"] == OLD and blocked["base"] == BASE
                assert read_value(root, KEY) is None
                assert not list(root.glob(f"{stage}-mutation-*"))
                with closing(db_connection(root)) as db:
                    assert db.execute("select * from jobs order by id").fetchall() == before_jobs
                print(f"F03: {stage} rejected without reservation or PUT", flush=True)

            # Positive control: same opted-in fixture must now reach the
            # original ambiguous PUT when the complete inventory is restored.
            (root / "stage").write_text("submit")
            with running(binary, root, env) as process:
                wait_for(root, process, lambda: (read_value(root, KEY) or {}).get("status") == "uncertain"
                         and any(root.glob("submit-reserved-before-put-*")), "ambiguous branch PUT")
            previous = read_value(root, KEY)
            assert previous["head"] == OLD and previous["base"] == BASE
            assert previous["merge_activation"] == activation
            assert len(list(root.glob("submit-mutation-*"))) == 1
            assert len(list(root.glob("submit-reserved-before-put-*"))) == 1
            assert read_value(root, scan_error) is None
            assert read_value(root, "steward:o/r") is not None
            print("F04: daemon recovered after capacity fault with exactly one authorized PUT", flush=True)
            # Age the unresolved reservation beyond the former five-minute
            # retry window, while the remote PR still presents its old HEAD.
            previous["at"] = 100
            with closing(db_connection(root)) as db, db:
                db.execute("update kv set v=? where k=?",
                           (json.dumps(previous, separators=(",", ":"), sort_keys=True), KEY))
            (root / "stage").write_text("aged-uncertain")
            before = read_value(root, "steward:o/r")["at"]
            with running(binary, root, env) as process:
                wait_for(root, process, lambda: read_value(root, "steward:o/r")["at"] > before,
                         "aged uncertain first scan")
                first = read_value(root, "steward:o/r")["at"]
                wait_for(root, process, lambda: read_value(root, "steward:o/r")["at"] > first,
                         "aged uncertain second scan")
            assert read_value(root, KEY) == previous
            assert len(list(root.glob("*-mutation-*"))) == 1
            assert not list(root.glob("*-unexpected-mutation-*"))
            print("F03: expired backoff does not replay an uncertain branch update", flush=True)
            # The fake service exposes its new HEAD only after the first
            # process has stopped; the next daemon must reconcile, not PUT.
            rest["head"]["sha"] = HEAD
            rest["base"]["sha"] = BASE
            detail.update(headRefOid=HEAD, baseRefOid=BASE, mergeStateStatus="BLOCKED")
            (root / "fixture.json").write_text(json.dumps({"rest": rest, "detail": detail}))
            (root / "stage").write_text("failure")
        with running(binary, root, env) as process:
            wait_for(root, process, lambda: read_value(root, ERROR) is not None and
                     any(root.glob("failure-old-compare-*")), "failed reconciliation")
        assert read_value(root, KEY) == previous
        diagnostic = read_value(root, ERROR)
        assert diagnostic["pr"] == 1 and diagnostic["phase"] == "reconciliation"
        assert not list(root.glob("failure-base-compare-*"))

        if submit:
            # Revocation must prevent another remote mutation, not observation
            # of the update already attempted under the former authorization.
            with closing(db_connection(root)) as db, db:
                db.execute("update rp set auto_merge=0 where full='o/r'")
        (root / "stage").write_text("recover")
        with running(binary, root, env) as process:
            wait_for(root, process, lambda: read_value(root, KEY).get("status") == "observed",
                     "restart recovery")
        observed = read_value(root, KEY)
        assert read_value(root, ERROR) is None
        assert observed["observed_head"] == HEAD
        assert observed["head"] == OLD and observed["base"] == BASE
        assert observed["merge_activation"] == activation and observed["at"] == previous["at"]
        assert len(list(root.glob("recover-old-compare-*"))) == 1
        assert len(list(root.glob("recover-base-compare-*"))) == 1

        (root / "stage").write_text("replay")
        before = read_value(root, "steward:o/r")["at"]
        with running(binary, root, env) as process:
            # Two distinct complete inventories: the second report proves
            # the previous scan (including reconciliation) returned.
            wait_for(root, process, lambda: read_value(root, "steward:o/r")["at"] > before,
                     "first replay scan")
            first = read_value(root, "steward:o/r")["at"]
            wait_for(root, process, lambda: read_value(root, "steward:o/r")["at"] > first,
                     "second replay scan")
        assert read_value(root, KEY) == observed
        assert read_value(root, ERROR) is None
        assert not list(root.glob("replay-*-compare-*"))
        assert len(list(root.glob("*-mutation-*"))) == int(submit)
        assert not list(root.glob("*-unexpected-mutation-*"))
        if submit:
            with closing(db_connection(root)) as db:
                assert db.execute("select auto_merge from rp where full='o/r'").fetchone() == (0,)
            print("F03: revoked branch update reconciled without re-enabling authorization or replay", flush=True)
        print(f"Steward daemon restart: submit={submit}, uncertain preserved, observed after recovery, replay without comparisons or mutation", flush=True)


if __name__ == "__main__":
    if len(sys.argv) > 1 and sys.argv[1] == "--fake-gh":
        raise SystemExit(fake_gh())
    isolated_network()
    if len(sys.argv) != 2:
        raise SystemExit("usage: steward_process_acceptance.py /path/to/apollo-office")
    binary = Path(sys.argv[1]).resolve(strict=True)
    # Independent temporary roots, HOME, data and ephemeral daemon ports.
    # Only submit=True uses the bounded tmpfs; no concurrent capacity writer.
    started = time.monotonic()
    with ThreadPoolExecutor(max_workers=2) as pool:
        futures = [pool.submit(scenario, binary),
                   pool.submit(scenario, binary, submit=True)]
        for future in futures:
            future.result()
    print(f"CI Steward restart scenarios elapsed_ms={int((time.monotonic() - started) * 1000)}", flush=True)
