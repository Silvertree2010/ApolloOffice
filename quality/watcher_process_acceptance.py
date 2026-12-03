"""Exercise the actual Watcher process across an ambiguous reply and restart.

Run the built Linux binary in a disposable network namespace without credentials.
The fake GitHub CLI models the external side effect, not the Watcher logic.
"""
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing, contextmanager
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import shutil
import signal
import sqlite3
import subprocess
import sys
import tempfile
import time
import uuid

HEAD = "a" * 40
BODY = "Fixture reply\n\n<!-- apollo-office-reply:fixture -->"


def fake_gh():
    root = Path(os.environ["WATCHER_FIXTURE"])
    args = sys.argv[2:]
    fixture = json.loads((root / "fixture.json").read_text())
    if args[:2] == ["api", "rate_limit"]:
        print(5000)
        return 0
    if args[:2] == ["api", "user"]:
        print(json.dumps({"login": "tester", "id": 1, "name": "Tester"}))
        return 0
    if args == ["api", "repos/o/r"]:
        print(json.dumps({"full_name": "o/r", "default_branch": "main", "permissions": {"push": True}}))
        return 0
    scout_phase = os.environ.get("SCOUT_PAGINATION_PHASE")
    if scout_phase:
        delta = "repos/o/r/issues?state=all&sort=created&direction=asc&per_page=100&since="
        if (args[:4] == ["api", "--paginate", "-H", "Accept: application/vnd.github+json"]
                and len(args) == 5 and args[-1].startswith(delta)):
            previous = len(list(root.glob(f"scout-{scout_phase}-delta-*")))
            (root / f"scout-{scout_phase}-delta-{uuid.uuid4().hex}").write_text(args[-1])
            if scout_phase == "probe-error":
                print("fixture: issue delta request failed", file=sys.stderr)
                return 1
            if scout_phase == "probe-invalid":
                print(json.dumps({"unexpected": []}))
                return 0
            if scout_phase == "probe-revoked":
                with closing(db_connection(root)) as db, db:
                    db.execute("update rp set iss=0 where full='o/r'")
                    db.execute("update rp set iss=1 where full='o/r'")
                    assert db.execute("select count(*) from kv where k='iscan_attempt:o/r'").fetchone() == (0,)
            rows = []
            if scout_phase == "probe-changed":
                changed = {"number": 1, "state": "open", "title": "Issue 1 delta", "body": None,
                           "html_url": "https://github.com/o/r/issues/1", "user": {"login": "tester"},
                           "updated_at": "2026-02-01T00:00:00Z", "created_at": "2026-01-01T00:00:00Z",
                           "labels": [], "assignees": []}
                closed = {"number": 2, **{key: value for key, value in changed.items() if key != "number"},
                          "state": "closed", "title": "Issue 2 closed",
                          "html_url": "https://github.com/o/r/issues/2"}
                opened = {"number": 503, **{key: value for key, value in changed.items() if key != "number"},
                          "title": "New issue", "html_url": "https://github.com/o/r/issues/503"}
                rows = [changed, closed, opened,
                        {"number": 502, "state": "closed", "pull_request": {"url": "fixture"}}]
            elif scout_phase == "delta-page-failure" and previous == 0:
                partial = {"number": 1, "state": "open", "title": "Partial delta must not apply", "body": None,
                           "html_url": "https://github.com/o/r/issues/1", "user": {"login": "tester"},
                           "updated_at": "2026-02-01T00:00:00Z", "created_at": "2026-01-01T00:00:00Z",
                           "labels": [], "assignees": []}
                print(json.dumps([partial]))
                print("fixture: later delta page failed", file=sys.stderr)
                return 1
            elif scout_phase == "delta-drift":
                title = "First delta pass" if previous == 0 else "Different delta pass"
                rows = [{"number": 1, "state": "open", "title": title, "body": None,
                         "html_url": "https://github.com/o/r/issues/1", "user": {"login": "tester"},
                         "updated_at": "2026-02-01T00:00:00Z", "created_at": "2026-01-01T00:00:00Z",
                         "labels": [], "assignees": []}]
            print(json.dumps(rows))
            return 0
        endpoint = "repos/o/r/issues?state=open&sort=created&direction=asc&per_page=100"
        if args == ["api", "--paginate", "-H", "Accept: application/vnd.github+json", endpoint]:
            previous = len(list(root.glob(f"scout-{scout_phase}-scan-*")))
            (root / f"scout-{scout_phase}-scan-{uuid.uuid4().hex}").touch()
            rows = [{"number": n, "state": "open", "title": f"Issue {n}", "body": None,
                     "html_url": f"https://github.com/o/r/issues/{n}", "user": {"login": "tester"},
                     "updated_at": "2026-01-01T00:00:00Z", "created_at": "2026-01-01T00:00:00Z",
                     "labels": [], "assignees": []} for n in range(1, 502)]
            # REST issues includes PRs; the PR must not be published as an issue.
            rows.append({"number": 502, "pull_request": {"url": "fixture"}})
            if scout_phase == "drift" and previous % 2 == 1:
                rows[500]["title"] = "Changed during inventory"
            if scout_phase == "duplicate" and previous % 2 == 1:
                rows[500] = dict(rows[0])
            if scout_phase == "missing-body":
                del rows[500]["body"]
            if scout_phase == "stale-success" and previous == 1:
                # A newer observation arrives after this scan started but
                # before its second complete, otherwise valid response.
                with closing(db_connection(root)) as db, db:
                    db.execute(
                        "update kv set v=json_set(v,'$.error',?,'$.error_at',?) where k='iscan:o/r'",
                        ("newer concurrent failure", time.time_ns() // 1_000_000),
                    )
            if scout_phase == "revoked" and previous == 1:
                with closing(db_connection(root)) as db, db:
                    db.execute("update rp set iss=0 where full='o/r'")
                    db.execute("update rp set iss=1 where full='o/r'")
                    assert db.execute("select count(*) from kv where k='iscan_attempt:o/r'").fetchone() == (0,)
            for offset in range(0, len(rows), 100):
                if scout_phase in ("page-failure", "rate-limit") and previous % 2 == 1 and offset == 500:
                    message = ("gh: API rate limit exceeded (HTTP 403)" if scout_phase == "rate-limit"
                               else "fixture: last issue page failed")
                    print(message, file=sys.stderr)
                    return 1
                print(json.dumps(rows[offset:offset + 100]))
            return 0
        if any(arg in ("--method", "-X") for arg in args) or args[:2] == ["pr", "comment"]:
            (root / f"scout-{scout_phase}-mutation-{uuid.uuid4().hex}").touch()
            return 98
    phase = os.environ.get("WATCHER_PAGINATION_PHASE")
    if phase:
        endpoint = "repos/o/r/pulls?state=open&sort=created&direction=asc&per_page=100"
        if args == ["api", "--paginate", "-H", "Accept: application/vnd.github+json", endpoint]:
            # Each invocation represents the actual gh paginated JSON stream.
            # Count requests before responding, including the failing scan.
            previous = len(list(root.glob(f"pagination-{phase}-scan-*")))
            (root / f"pagination-{phase}-scan-{uuid.uuid4().hex}").touch()
            old = fixture["pr"]["updatedAt"]
            rows = [{"number": n, "state": "open", "updated_at": old} for n in range(1, 1002)]
            if phase == "drift" and previous % 2 == 1:
                rows[-1]["updated_at"] = "2020-01-02T00:00:00Z"
            if phase == "duplicate" and previous % 2 == 1:
                rows[-1] = dict(rows[0])
            for offset in range(0, len(rows), 100):
                if phase in ("page-failure", "rate-limit") and previous % 2 == 1 and offset == 1000:
                    message = ("gh: API rate limit exceeded (HTTP 403)" if phase == "rate-limit"
                               else "fixture: last page failed")
                    print(message, file=sys.stderr)
                    return 1
                print(json.dumps(rows[offset:offset + 100]))
            return 0
        if args[:2] == ["pr", "view"] and args[2:5] in (["1001", "-R", "o/r"], ["1002", "-R", "o/r"]):
            number = int(args[2])
            (root / f"pagination-{phase}-view-{number}-{uuid.uuid4().hex}").touch()
            print(json.dumps(dict(fixture["pr"], number=number, url=f"https://github.com/o/r/pull/{number}")))
            return 0
        if "pr" in args and "list" in args and "--author" in args:
            (root / f"pagination-{phase}-legacy-list-{uuid.uuid4().hex}").touch()
            return 99
        if any(arg in ("--method", "-X") for arg in args) or args[:2] == ["pr", "comment"]:
            (root / f"pagination-{phase}-mutation-{uuid.uuid4().hex}").touch()
            return 98
    if args[:2] == ["pr", "view"] and args[2:5] == ["1", "-R", "o/r"]:
        pr = fixture["pr"]
        if args[5:] in (["--json", "number,state,headRefOid"], ["--json", "state,headRefOid"]):
            phase = os.environ.get("WATCHER_DELIVERY_PHASE", "default")
            (root / (f"delivery-read-{phase}-" + uuid.uuid4().hex)).touch()
            if phase == "wrong-number" or fixture.get("wrong_outbox_number"):
                (root / ("wrong-number-read-" + uuid.uuid4().hex)).touch()
                pr = {**pr, "number": 2}
        print(json.dumps(pr))
        return 0
    if args == ["pr", "comment", "1", "-R", "o/r", "--body-file", "-"]:
        body = sys.stdin.read()
        # Count even unexpected payloads: a failed local claim must never POST.
        if body != BODY:
            (root / ("post-" + uuid.uuid4().hex)).touch()
            return 98
        # Every POST attempt has its own record; no fixture-side deduplication.
        if fixture["accepted"]:
            temporary = root / (uuid.uuid4().hex + ".tmp")
            temporary.write_text(json.dumps([{"id": 101, "user": {"login": "tester"}, "body": body}]))
            temporary.replace(root / "remote.json")
        (root / ("post-" + uuid.uuid4().hex)).touch()
        # The caller cannot determine whether the external effect occurred.
        print("fixture: connection lost after POST", file=sys.stderr)
        return 1
    if args[:2] == ["api", "--paginate"] and args[-1] == "repos/o/r/issues/1/comments?per_page=100":
        phase = os.environ.get("WATCHER_DELIVERY_PHASE", "default")
        (root / (f"reconcile-read-{phase}-" + uuid.uuid4().hex)).touch()
        print((root / "remote.json").read_text())
        return 0
    print("unsupported fixture CLI call", file=sys.stderr)
    return 99


def isolated_network():
    interfaces = {line.split(":", 1)[0].strip() for line in Path("/proc/net/dev").read_text().splitlines()[2:]}
    if interfaces != {"lo"} or os.geteuid() == 0:
        raise RuntimeError("Requires a non-root process in a loopback-only network namespace")


def db_connection(root):
    return sqlite3.connect(root / "data/office.db", timeout=5)


def read_state(root):
    with closing(db_connection(root)) as db:
        return db.execute("select state,updated from watcher_outbox where id='fixture'").fetchone()


def wait_for(root, process, predicate, label):
    deadline = time.monotonic() + 45
    while time.monotonic() < deadline:
        if process.poll() is not None:
            raise AssertionError(f"Apollo exited during {label}: {process.returncode}")
        row = read_state(root)
        if predicate(row):
            return row
        time.sleep(0.1)
    raise AssertionError(f"Timeout during {label}; last outbox state: {read_state(root)}")


@contextmanager
def running(binary, root, env, port=0):
    with (root / "process.log").open("ab") as log:
        process_env = {**env, "APOLLO_ACCEPTANCE_ROOT": str(root.resolve())}
        process = subprocess.Popen(
            [str(binary), "--data", str(root / "data"), "--port", str(port), "--quiet"],
            env=process_env,
            cwd=root,
            stdout=log,
            stderr=log,
            start_new_session=True,
        )
        try:
            yield process
        finally:
            # Abrupt process termination, no graceful SQLite shutdown.
            try:
                os.killpg(process.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            process.wait(timeout=10)


def active_acceptance_process_groups(root: Path) -> set[int]:
    """Return live subprocess groups carrying this fixture's private marker."""
    proc_root = Path("/proc")
    if not proc_root.is_dir():
        raise RuntimeError("acceptance process cleanup requires Linux /proc")
    marker = b"APOLLO_ACCEPTANCE_ROOT=" + os.fsencode(root.resolve())
    own_group = os.getpgrp()
    groups = set()
    for entry in proc_root.iterdir():
        if not entry.name.isdecimal():
            continue
        try:
            stat = (entry / "stat").read_text(errors="replace")
            close = stat.rfind(")")
            if close < 0:
                continue
            fields = stat[close + 2 :].split()
            if len(fields) < 3 or fields[0] in {"Z", "X"}:
                continue
            group = int(fields[2])
            if group == own_group:
                continue
            environment = (entry / "environ").read_bytes().split(b"\0")
        except (FileNotFoundError, ProcessLookupError, PermissionError, ValueError):
            continue
        if marker in environment:
            groups.add(group)
    return groups


def terminate_acceptance_process_groups(root: Path) -> set[int]:
    """Kill detached CLI process groups before the fixture tree is removed."""
    deadline = time.monotonic() + 10
    terminated = set()
    while True:
        groups = active_acceptance_process_groups(root)
        if not groups:
            return terminated
        for group in groups:
            try:
                os.killpg(group, signal.SIGKILL)
            except ProcessLookupError:
                continue
            terminated.add(group)
        if time.monotonic() >= deadline:
            raise RuntimeError(f"acceptance child process groups did not exit: {sorted(groups)}")
        time.sleep(0.01)


@contextmanager
def acceptance_directory(prefix):
    with tempfile.TemporaryDirectory(prefix=prefix) as directory:
        try:
            yield directory
        finally:
            terminate_acceptance_process_groups(Path(directory))


def scenario(source_binary, accepted, cursor_restart=False):
    with acceptance_directory(prefix="apollo-watcher-") as directory:
        root = Path(directory)
        binary = root / "apollo-office"
        shutil.copy2(source_binary, binary)
        home = root / "home"
        home.mkdir()
        gh = root / "gh"
        gh.write_text(f"#!{sys.executable}\nimport runpy,sys\nsys.argv.insert(1, '--fake-gh')\nrunpy.run_path({str(Path(__file__).resolve())!r}, run_name='__main__')\n")
        gh.chmod(0o700)
        env = {"PATH": "/usr/bin:/bin", "HOME": str(home), "WATCHER_FIXTURE": str(root),
               "APOLLO_OFFICE_GH": str(gh), "APOLLO_OFFICE_FAST": "1", "APOLLO_OFFICE_CLAUDE": "/bin/false",
               "APOLLO_OFFICE_CODEX": "/bin/false", "APOLLO_OFFICE_OPENCODE": "/bin/false"}
        timestamp = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
        pr = {"number": 1, "baseRefOid": "b" * 40, "state": "OPEN", "mergedAt": None, "updatedAt": timestamp, "title": "Fixture", "url": "https://github.com/o/r/pull/1",
              "mergeable": "MERGEABLE", "headRefName": "fix", "headRepositoryOwner": {"login": "tester"}, "headRepository": {"name": "r"},
              "baseRefName": "main", "reviewDecision": "APPROVED", "headRefOid": HEAD}
        (root / "fixture.json").write_text(json.dumps({"accepted": accepted, "pr": pr}))
        (root / "remote.json").write_text("[]")
        subprocess.run([str(binary), "--data", str(root / "data"), "status"], env=env, cwd=root, check=True, capture_output=True, timeout=20)
        now = int(time.time() * 1000)
        with closing(db_connection(root)) as db, db:
            db.execute("insert into kv(k,v) values('hold',?)", (json.dumps({role: True for role in ("scout", "guard", "vet", "hunter", "repro", "fixer", "ci", "reviewer", "submit")}),))
            db.execute("update hs set on_=0")
            db.execute("insert into rp(full,on_,hunt,auto_merge) values('o/r',1,0,0)")
            db.execute("insert into prs(repo,num,st,upd,d) values('o/r',1,'open',?,?)", (timestamp, json.dumps({"seen": True, "comment_seen_at": timestamp, "watcher_head": HEAD})))
            db.execute("insert into watcher_outbox(id,repo,num,author,body,state,created,updated,source_head) values('blocked','o/r',1,'tester','must not post','pending',?,?,?)", (now, now - 1, HEAD))
            db.execute("create trigger blocked_claim before update on watcher_outbox when old.id='blocked' and new.state='uncertain' begin select raise(ignore); end")
            if cursor_restart:
                db.executemany("insert into watcher_outbox(id,repo,num,author,body,state,created,updated,source_head) values(?,'o/r',1,'tester','must not post','pending',?,?,?)",
                               [(f"blocked-{i:02}", now, now - 1, HEAD) for i in range(1, 20)])
                db.execute("create trigger blocked_rotation before update on watcher_outbox when old.id like 'blocked%' begin select raise(ignore); end")
        if cursor_restart:
            key = "watcher:delivery-cursor:pending:tester"
            def checkpoint_ready(_):
                with closing(db_connection(root)) as db:
                    row = db.execute("select v from kv where k=?", (key,)).fetchone()
                return row is not None and json.loads(row[0]) == [now - 1, "blocked-19"]
            with running(binary, root, env) as process:
                wait_for(root, process, checkpoint_ready, "first batch checkpoint")
            assert not list(root.glob("post-*"))
            with closing(db_connection(root)) as db, db:
                assert db.execute("select count(*) from watcher_outbox where state='pending' and updated=?", (now - 1,)).fetchone() == (20,)
                db.execute("create table cursor_acceptance_audit (v text not null)")
                db.execute("create trigger audit_cursor after update on kv when new.k='watcher:delivery-cursor:pending:tester' begin insert into cursor_acceptance_audit(v) values(new.v); end")
        with closing(db_connection(root)) as db, db:
            db.execute("insert into watcher_outbox(id,repo,num,author,body,state,created,updated,source_head) values('fixture','o/r',1,'tester',?,'pending',?,?,?)", (BODY, now, now, HEAD))
        if accepted and not cursor_restart:
            # Both queued rows see the wrong PR number but the exact expected HEAD.
            # A third read proves a later scheduler pass has begun.
            (root / "fixture.json").write_text(json.dumps({"accepted": accepted, "pr": pr, "wrong_outbox_number": True}))
            with running(binary, root, {**env, "WATCHER_DELIVERY_PHASE": "wrong-number"}) as process:
                wait_for(root, process, lambda row: row[0] != "pending" or (row[1] > now and len(list(root.glob("wrong-number-read-*"))) >= 3), "wrong PR number")
            assert read_state(root)[0] == "pending"
            assert not list(root.glob("post-*"))
            (root / "fixture.json").write_text(json.dumps({"accepted": accepted, "pr": pr}))
            # Isolate the faulted row: the permanently blocked control must not
            # provide the diagnostic that lets this assertion pass prematurely.
            with closing(db_connection(root)) as db, db:
                db.execute("update watcher_outbox set author='fixture-held' where id='blocked'")
            # Exercise the real rotation boundary before remote PR lookup.
            # Child CLI processes have their own process groups. Attribute
            # markers to the immutable environment of each daemon launch,
            # not the shared fixture file or deletion of older markers.
            assert len(list(root.glob("delivery-read-wrong-number-*"))) >= 3
            for label, trigger in (
                ("ignored", "create trigger fixture_rotation_fault before update on watcher_outbox "
                 "when old.id='fixture' and old.state='pending' and new.state='pending' "
                 "begin select raise(ignore); end"),
                ("timestamp", "create trigger fixture_rotation_fault after update on watcher_outbox "
                 "when old.id='fixture' and old.state='pending' and new.state='pending' and new.updated<>old.updated "
                 "begin update watcher_outbox set updated=old.updated where id=new.id; end"),
                ("body", "create trigger fixture_rotation_fault after update on watcher_outbox "
                 "when old.id='fixture' and old.state='pending' and new.state='pending' and new.updated<>old.updated "
                 "begin update watcher_outbox set body='replacement' where id=new.id; end"),
                ("head", "create trigger fixture_rotation_fault after update on watcher_outbox "
                 "when old.id='fixture' and old.state='pending' and new.state='pending' and new.updated<>old.updated "
                 "begin update watcher_outbox set source_head='bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb' where id=new.id; end"),
            ):
                with closing(db_connection(root)) as db, db:
                    db.execute("delete from ev")
                    db.execute("update watcher_outbox set updated=0 where id='fixture'")
                    db.execute(trigger)
                def rotation_rejected(row):
                    with closing(db_connection(root)) as db:
                        return row != ("pending", 0) or db.execute(
                            "select exists(select 1 from ev where w='watcher' and m like '%outbox rotation failed:%')"
                        ).fetchone() == (1,)
                phase = f"rotation-{label}"
                with running(binary, root, {**env, "WATCHER_DELIVERY_PHASE": phase}) as process:
                    wait_for(root, process, rotation_rejected, f"rotation fault {label}")
                with closing(db_connection(root)) as db, db:
                    assert db.execute("select state,updated,body,source_head from watcher_outbox where id='fixture'").fetchone() == ("pending", 0, BODY, HEAD)
                    assert db.execute("select exists(select 1 from ev where w='watcher' and m like '%outbox rotation failed:%')").fetchone() == (1,)
                    db.execute("drop trigger fixture_rotation_fault")
                reads = list(root.glob(f"delivery-read-{phase}-*"))
                assert not reads, f"unexpected delivery lookup during {phase}: {reads}"
                assert not list(root.glob("post-*"))
                assert json.loads((root / "remote.json").read_text()) == []
                print(f"Watcher rotation rollback: fault={label}, delivery reads=0, POST attempts=0", flush=True)
            for label, mutation in (
                ("body", "update watcher_outbox set body='replacement' where id=new.id"),
                ("head", "update prs set d=json_set(d,'$.watcher_head','bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb') where repo=new.repo and num=new.num"),
            ):
                with closing(db_connection(root)) as db, db:
                    db.execute("delete from ev")
                    db.execute("create trigger fixture_claim_mutation after update on watcher_outbox "
                               "when new.id='fixture' and new.state='uncertain' "
                               f"begin {mutation}; end")
                def rejected(row):
                    with closing(db_connection(root)) as db:
                        return row[0] != "pending" or db.execute(
                            "select exists(select 1 from ev where w='watcher' and m like '%outbox claim failed:%')"
                        ).fetchone() == (1,)
                with running(binary, root, {**env, "WATCHER_DELIVERY_PHASE": f"claim-{label}"}) as process:
                    wait_for(root, process, rejected, f"claim mutation {label}")
                with closing(db_connection(root)) as db, db:
                    assert db.execute("select state,body,source_head from watcher_outbox where id='fixture'").fetchone() == ("pending", BODY, HEAD)
                    assert db.execute("select json_extract(d,'$.watcher_head') from prs where repo='o/r' and num=1").fetchone() == (HEAD,)
                    assert db.execute("select exists(select 1 from ev where w='watcher' and m like '%outbox claim failed:%')").fetchone() == (1,)
                    db.execute("drop trigger fixture_claim_mutation")
                assert not list(root.glob("post-*"))
                assert json.loads((root / "remote.json").read_text()) == []
                print(f"Watcher claim rollback: mutation={label}, POST attempts=0", flush=True)
            # Positive control: after removing rotation faults, the claim
            # scenarios reached remote lookup, but still could not POST.
            for label in ("body", "head"):
                assert list(root.glob(f"delivery-read-claim-{label}-*")), label
            # Recheck all negative phases after subsequent daemon launches.
            for label in ("ignored", "timestamp", "body", "head"):
                assert not list(root.glob(f"delivery-read-rotation-{label}-*")), label
            with closing(db_connection(root)) as db, db:
                db.execute("update watcher_outbox set author='tester' where id='blocked'")
        with running(binary, root, env) as process:
            wait_for(root, process, lambda row: row[0] == "uncertain" and any(root.glob("post-*")) and (not accepted or json.loads((root / "remote.json").read_text())), "ambiguous POST")
        assert len(list(root.glob("post-*"))) == 1
        if cursor_restart:
            with closing(db_connection(root)) as db:
                first = db.execute("select v from cursor_acceptance_audit order by rowid limit 1").fetchone()
                assert first is not None and json.loads(first[0]) == [now, "fixture"], first
                assert db.execute("select count(*) from watcher_outbox where id like 'blocked%' and state='pending'").fetchone() == (20,)
        # Make the existing 10-minute reconciliation window due; do not alter state.
        with closing(db_connection(root)) as db, db:
            assert db.execute("update watcher_outbox set updated=0 where id='fixture' and state='uncertain'").rowcount == 1
        if accepted and not cursor_restart:
            # The remote comment already exists. Reject a silent mutation
            # during reconciliation, without permitting a second POST.
            with closing(db_connection(root)) as db, db:
                db.execute("delete from ev")
                db.execute("create trigger fixture_finish_mutation after update on watcher_outbox "
                           "when new.id='fixture' and new.state='sent' "
                           "begin update watcher_outbox set body='replacement' where id=new.id; end")
            def reconciliation_rejected(row):
                with closing(db_connection(root)) as db:
                    return row[0] != "uncertain" or (
                        row[1] > 0 and db.execute(
                            "select exists(select 1 from ev where w='watcher' and m like '%outbox reconciliation failed:%')"
                        ).fetchone() == (1,)
                    )
            with running(binary, root, env) as process:
                wait_for(root, process, reconciliation_rejected, "reconciliation mutation")
            with closing(db_connection(root)) as db, db:
                assert db.execute("select state,body,source_head from watcher_outbox where id='fixture'").fetchone() == ("uncertain", BODY, HEAD)
                assert db.execute("select exists(select 1 from ev where w='watcher' and m like '%outbox reconciliation failed:%')").fetchone() == (1,)
                db.execute("drop trigger fixture_finish_mutation")
                assert db.execute("update watcher_outbox set updated=0 where id='fixture' and state='uncertain'").rowcount == 1
            assert len(list(root.glob("post-*"))) == 1
            assert json.loads((root / "remote.json").read_text()) == [{"id": 101, "user": {"login": "tester"}, "body": BODY}]
            print("Watcher reconciliation rollback: exact payload preserved, POST attempts=1", flush=True)
        if not accepted and not cursor_restart:
            # No remote receipt exists. Reconciliation may read comments, but
            # neither an unsuccessful read nor a failed rotation permits POST.
            with closing(db_connection(root)) as db, db:
                db.execute("update watcher_outbox set author='fixture-held' where id='blocked'")
                original = db.execute("select * from watcher_outbox where id='fixture'").fetchone()
            for label, mutation in (
                ("body", "update watcher_outbox set body='replacement' where id=new.id"),
                ("head", "update watcher_outbox set source_head='bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb' where id=new.id"),
            ):
                phase = f"uncertain-rotation-{label}"
                with closing(db_connection(root)) as db, db:
                    db.execute("delete from ev")
                    db.execute("create trigger fixture_uncertain_rotation after update on watcher_outbox "
                               "when old.id='fixture' and old.state='uncertain' and new.state='uncertain' "
                               "and new.updated<>old.updated "
                               f"begin {mutation}; end")
                def uncertain_rotation_rejected(row):
                    with closing(db_connection(root)) as db:
                        return row != ("uncertain", 0) or db.execute(
                            "select exists(select 1 from ev where w='watcher' and m like '%outbox rotation failed:%')"
                        ).fetchone() == (1,)
                with running(binary, root, {**env, "WATCHER_DELIVERY_PHASE": phase}) as process:
                    wait_for(root, process, uncertain_rotation_rejected, phase)
                with closing(db_connection(root)) as db, db:
                    assert db.execute("select * from watcher_outbox where id='fixture'").fetchone() == original, label
                    assert db.execute("select exists(select 1 from ev where w='watcher' and m like '%outbox rotation failed:%')").fetchone() == (1,)
                    db.execute("drop trigger fixture_uncertain_rotation")
                assert list(root.glob(f"reconcile-read-{phase}-*")), label
                assert not list(root.glob(f"delivery-read-{phase}-*")), label
                assert len(list(root.glob("post-*"))) == 1
                assert json.loads((root / "remote.json").read_text()) == []
                print(f"Watcher uncertain rotation rollback: mutation={label}, reconciliation read observed, delivery reads=0, POST attempts=1", flush=True)
            with closing(db_connection(root)) as db, db:
                db.execute("update watcher_outbox set author='tester' where id='blocked'")
        with running(binary, root, {**env, "WATCHER_DELIVERY_PHASE": "restart-reconciliation"}) as process:
            wanted = "sent" if accepted else "uncertain"
            wait_for(root, process, lambda row: row[0] == wanted and row[1] > 0, "restart reconciliation")
        assert read_state(root)[0] == wanted
        assert list(root.glob("reconcile-read-restart-reconciliation-*"))
        if not accepted and not cursor_restart:
            for label in ("body", "head"):
                assert not list(root.glob(f"delivery-read-uncertain-rotation-{label}-*")), label
            with closing(db_connection(root)) as db:
                assert db.execute("select state,body,source_head from watcher_outbox where id='fixture'").fetchone() == ("uncertain", BODY, HEAD)
            assert json.loads((root / "remote.json").read_text()) == []
        with closing(db_connection(root)) as db:
            assert db.execute("select state from watcher_outbox where id='blocked'").fetchone() == ("pending",)
        assert len(list(root.glob("post-*"))) == 1
        print(f"Watcher restart: accepted={accepted}, cursor_restart={cursor_restart}, final={wanted}, POST attempts=1", flush=True)


def pagination_scenario(source_binary):
    # Exercise real aged-PR polling, not just the JSON normalizer. A PR
    # beyond the old 1000 cap must be found; an absent PR still gets a
    # direct observation, and a failed/inconsistent scan cannot skip either.
    with acceptance_directory(prefix="apollo-watcher-pagination-") as directory:
        root = Path(directory)
        binary = root / "apollo-office"
        shutil.copy2(source_binary, binary)
        home = root / "home"
        home.mkdir()
        gh = root / "gh"
        gh.write_text(f"#!{sys.executable}\nimport runpy,sys\nsys.argv.insert(1, '--fake-gh')\nrunpy.run_path({str(Path(__file__).resolve())!r}, run_name='__main__')\n")
        gh.chmod(0o700)
        env = {"PATH": "/usr/bin:/bin", "HOME": str(home), "WATCHER_FIXTURE": str(root),
               "APOLLO_OFFICE_GH": str(gh), "APOLLO_OFFICE_FAST": "1",
               "APOLLO_OFFICE_CLAUDE": "/bin/false", "APOLLO_OFFICE_CODEX": "/bin/false",
               "APOLLO_OFFICE_OPENCODE": "/bin/false"}
        old = "2020-01-01T00:00:00Z"
        base = "b" * 40
        pr = {"number": 1001, "state": "OPEN", "mergedAt": None, "updatedAt": old,
              "title": "Fixture", "url": "https://github.com/o/r/pull/1001",
              "mergeable": "MERGEABLE", "headRefName": "fix", "headRepositoryOwner": {"login": "tester"},
              "headRepository": {"name": "r"}, "baseRefName": "main", "baseRefOid": base,
              "reviewDecision": "APPROVED", "headRefOid": HEAD}
        (root / "fixture.json").write_text(json.dumps({"pr": pr}))
        subprocess.run([str(binary), "--data", str(root / "data"), "status"], env=env,
                       cwd=root, check=True, capture_output=True, timeout=20)
        with closing(db_connection(root)) as db, db:
            roles = ("scout", "guard", "vet", "hunter", "repro", "fixer", "ci", "reviewer", "submit")
            db.execute("insert into kv(k,v) values('hold',?)", (json.dumps(dict.fromkeys(roles, True)),))
            db.execute("update hs set on_=0")
            db.execute("insert into rp(full,on_,hunt,iss,auto_merge) values('o/r',1,0,0,0)")
            for number in (1001, 1002):
                db.execute("insert into prs(repo,num,st,upd,d) values('o/r',?,'open',?,?)",
                           (number, old, json.dumps({"seen": True, "comment_seen_at": old,
                                                    "watcher_head": HEAD, "watcher_base_sha": base})))

        def receipt(number):
            with closing(db_connection(root)) as db:
                row = db.execute("select v from kv where k=?", (f"ws:o/r#{number}",)).fetchone()
                return json.loads(row[0]) if row else 0

        for phase in ("stable", "page-failure", "drift", "duplicate", "rate-limit", "due"):
            # Due PRs must go directly to individual observations, without
            # spending two full paginated reads on a hint they cannot use.
            age = 7 * 3_600_000 if phase == "due" else 1000
            seed = int(time.time() * 1000) - age
            with closing(db_connection(root)) as db, db:
                for number in (1001, 1002):
                    db.execute("insert into kv(k,v) values(?,?) on conflict(k) do update set v=excluded.v",
                               (f"ws:o/r#{number}", json.dumps(seed)))
            with running(binary, root, {**env, "WATCHER_PAGINATION_PHASE": phase}) as process:
                deadline = time.monotonic() + 45
                while receipt(1002) <= seed:
                    assert process.poll() is None, f"daemon exited during {phase}"
                    if time.monotonic() > deadline:
                        raise AssertionError(f"pagination scenario timed out: {phase}")
                    time.sleep(0.1)
            scans = list(root.glob(f"pagination-{phase}-scan-*"))
            if phase == "due":
                assert not scans, phase
            else:
                assert len(scans) >= 2, phase
            assert list(root.glob(f"pagination-{phase}-view-1002-*")), phase
            if phase == "stable":
                assert receipt(1001) == seed, phase
                assert not list(root.glob(f"pagination-{phase}-view-1001-*")), phase
            else:
                assert receipt(1001) > seed, phase
                assert list(root.glob(f"pagination-{phase}-view-1001-*")), phase
            assert not list(root.glob(f"pagination-{phase}-legacy-list-*")), phase
            assert not list(root.glob(f"pagination-{phase}-mutation-*")), phase
            with closing(db_connection(root)) as db:
                assert db.execute("select num,st from prs order by num").fetchall() == [(1001, "open"), (1002, "open")]
                assert db.execute("select count(*) from jobs").fetchone() == (0,)
            print(f"Watcher pagination: {phase}, PR 1001/1002 handled without truncation or mutation", flush=True)


def scout_pagination_scenario(source_binary):
    """Actual Scout scan, atomic SQLite snapshot, no available worker lanes."""
    with acceptance_directory(prefix="apollo-scout-pagination-") as directory:
        root = Path(directory)
        binary = root / "apollo-office"
        shutil.copy2(source_binary, binary)
        (root / "home").mkdir()
        gh = root / "gh"
        gh.write_text(f"#!{sys.executable}\nimport runpy,sys\nsys.argv.insert(1, '--fake-gh')\nrunpy.run_path({str(Path(__file__).resolve())!r}, run_name='__main__')\n")
        gh.chmod(0o700)
        env = {"PATH": "/usr/bin:/bin", "HOME": str(root / "home"), "WATCHER_FIXTURE": str(root),
               "APOLLO_OFFICE_GH": str(gh), "APOLLO_OFFICE_FAST": "1",
               "APOLLO_OFFICE_CLAUDE": "/bin/false", "APOLLO_OFFICE_CODEX": "/bin/false",
               "APOLLO_OFFICE_OPENCODE": "/bin/false"}
        (root / "fixture.json").write_text(json.dumps({"pr": {}}))
        subprocess.run([str(binary), "--data", str(root / "data"), "status"], env=env,
                       cwd=root, check=True, capture_output=True, timeout=20)
        with closing(db_connection(root)) as db, db:
            roles = ("guard", "vet", "hunter", "repro", "fixer", "ci", "reviewer", "submit", "watcher")
            db.execute("insert into kv(k,v) values('hold',?)", (json.dumps(dict.fromkeys(roles, True)),))
            db.execute("update hs set on_=0")
            db.execute("insert into rp(full,on_,hunt,iss,ci,auto_merge) values('o/r',1,0,1,'true',0)")
            db.execute("insert into github_issues(repo,num,title,url,seen_at,is_open) values('o/r',900,'Existing','fixture',1,1)")
            db.execute("insert into kv(k,v) values('iscan:o/r',?)",
                       (json.dumps({"at": 1, "count": 1, "limit": None, "truncated": False, "error": None}),))

        def receipt():
            with closing(db_connection(root)) as db:
                return json.loads(db.execute("select v from kv where k='iscan:o/r'").fetchone()[0])

        for phase in ("page-failure", "drift", "duplicate", "rate-limit", "missing-body", "revoked", "stale-success", "stable"):
            # Isolate negative phases, but let the final stable scan clear the
            # concurrent failure itself. Otherwise recovery would not be proved.
            if phase != "stable":
                with closing(db_connection(root)) as db, db:
                    db.execute("update kv set v=json_set(v,'$.error',null,'$.error_at',null) where k='iscan:o/r'")
            with closing(db_connection(root)) as db:
                prior_rejections = db.execute(
                    "select count(*) from ev where w='scout' and m like '%falha ao guardar snapshot de issues%'"
                ).fetchone()[0]
            with running(binary, root, {**env, "SCOUT_PAGINATION_PHASE": phase}) as process:
                deadline = time.monotonic() + 45
                while True:
                    assert process.poll() is None, f"Scout daemon exited during {phase}"
                    scan = receipt()
                    if phase == "stable":
                        if scan["count"] == 501 and scan["at"] > 1:
                            break
                    elif phase in ("stale-success", "revoked"):
                        # Do not stop merely because the fixture wrote a
                        # receipt. Wait for the real Scout to reject the scan.
                        assert scan["count"] == 1 and scan["at"] == 1, scan
                        with closing(db_connection(root)) as db:
                            rejected = db.execute(
                                "select count(*) from ev where w='scout' and m like '%falha ao guardar snapshot de issues%'"
                            ).fetchone()[0]
                        if rejected > prior_rejections:
                            expected_error = "newer concurrent failure" if phase == "stale-success" else None
                            assert scan["error"] == expected_error, scan
                            break
                    elif scan.get("error"):
                        break
                    if time.monotonic() > deadline:
                        log = (root / "process.log").read_text(errors="replace")
                        raise AssertionError(f"Scout {phase}: {scan}; log tail: {log[-4000:]}")
                    time.sleep(0.1)
            scans = len(list(root.glob(f"scout-{phase}-scan-*")))
            if phase == "missing-body":
                # Both reads used to be unconditional. A malformed first
                # inventory must now stop before the second remote scan.
                assert scans == 1, (phase, scans)
            else:
                assert scans >= 2, (phase, scans)
            assert not list(root.glob(f"scout-{phase}-mutation-*")), phase
            with closing(db_connection(root)) as db:
                opened = db.execute("select num from github_issues where repo='o/r' and is_open=1 order by num").fetchall()
                assert db.execute("select count(*) from jobs").fetchone() == (0,)
                if phase == "stable":
                    assert opened == [(n,) for n in range(1, 502)], phase
                    assert db.execute("select is_open from github_issues where num=900").fetchone() == (0,)
                    scan = receipt()
                    assert scan["error"] is None
                    assert json.loads(db.execute("select v from kv where k='iscan_attempt:o/r'").fetchone()[0]) == scan["ticket"]
                else:
                    assert opened == [(900,)], phase
                    scan = receipt()
                    assert scan["at"] == 1 and scan["count"] == 1
                    if phase == "rate-limit":
                        assert "rate limit" in scan["error"].lower(), scan
                    if phase == "duplicate":
                        assert "duplicate" in scan["error"].lower(), scan
                    if phase == "missing-body":
                        assert "issue #501 has incomplete or invalid metadata" in scan["error"].lower(), scan
            print(f"F09 Scout pagination: {phase}, exact issue snapshot and no job/mutation", flush=True)

        # A recent, fingerprinted full snapshot permits incremental updates.
        for phase in ("probe-empty", "probe-changed", "probe-error", "probe-invalid",
                      "probe-revoked", "probe-due", "delta-page-failure", "delta-drift"):
            if phase == "probe-due":
                with closing(db_connection(root)) as db, db:
                    db.execute("update kv set v=json_set(v,'$.full_at',?) where k='iscan:o/r'",
                               (int(time.time() * 1000) - 16 * 60_000,))
            before = receipt()
            with closing(db_connection(root)) as db:
                rows_before = db.execute("select * from github_issues order by num").fetchall()
            with running(binary, root, {**env, "SCOUT_PAGINATION_PHASE": phase}) as process:
                deadline = time.monotonic() + 45
                while True:
                    assert process.poll() is None, f"Scout daemon exited during {phase}"
                    if receipt()["at"] > before["at"]:
                        break
                    if time.monotonic() > deadline:
                        raise AssertionError(f"Scout idle probe {phase}: {receipt()}")
                    time.sleep(0.1)
            deltas = list(root.glob(f"scout-{phase}-delta-*"))
            scans = list(root.glob(f"scout-{phase}-scan-*"))
            if phase in ("probe-empty", "probe-changed"):
                assert len(deltas) >= 2 and not scans, phase
                scan = receipt()
                assert scan["ticket"] != before["ticket"]
                assert scan["full_at"] == before["full_at"]
                if phase == "probe-empty":
                    assert scan["count"] == before["count"]
                    with closing(db_connection(root)) as db:
                        assert db.execute("select * from github_issues order by num").fetchall() == rows_before
                else:
                    with closing(db_connection(root)) as db:
                        assert db.execute("select title,is_open from github_issues where num=1").fetchone() == ("Issue 1 delta", 1)
                        assert db.execute("select title,is_open from github_issues where num=2").fetchone() == ("Issue 2 closed", 0)
                        assert db.execute("select title,is_open from github_issues where num=503").fetchone() == ("New issue", 1)
                        assert db.execute("select count(*) from github_issues where num=502").fetchone() == (0,)
            else:
                assert len(scans) >= 2, phase
                scan = receipt()
                assert scan["count"] == 501 and scan["error"] is None
                assert scan["full_at"] > before["full_at"], phase
                assert bool(deltas) == (phase != "probe-due"), phase
                with closing(db_connection(root)) as db:
                    assert json.loads(db.execute("select v from kv where k='iscan_attempt:o/r'").fetchone()[0]) == scan["ticket"]
                    assert db.execute("select num from github_issues where repo='o/r' and is_open=1 order by num").fetchall() == [(n,) for n in range(1, 502)], phase
                    assert db.execute("select title from github_issues where repo='o/r' and num=1").fetchone() == ("Issue 1",), phase
            assert not list(root.glob(f"scout-{phase}-mutation-*")), phase
            with closing(db_connection(root)) as db:
                assert db.execute("select count(*) from jobs").fetchone() == (0,)
            print(f"F09 idle Scout: {phase}, ticketed delta or full reconciliation", flush=True)

        before_restart = receipt()
        with running(binary, root, {**env, "SCOUT_PAGINATION_PHASE": "delta-restart"}) as process:
            deadline = time.monotonic() + 45
            while receipt()["at"] <= before_restart["at"]:
                assert process.poll() is None, "Scout daemon exited during delta restart"
                if time.monotonic() > deadline:
                    raise AssertionError(f"Scout delta restart timed out: {receipt()}")
                time.sleep(0.1)
        endpoints = [path.read_text() for path in root.glob("scout-delta-restart-delta-*")]
        expected_since = datetime.fromtimestamp(
            (before_restart["at"] - 120_000) / 1000, timezone.utc
        ).strftime("%Y-%m-%dT%H:%M:%SZ")
        assert len(endpoints) >= 2 and any(
            endpoint.endswith(f"since={expected_since}") for endpoint in endpoints
        )
        after_restart = receipt()
        assert after_restart["full_at"] == before_restart["full_at"]
        print("F09 idle Scout: delta cursor persisted and resumed after process restart", flush=True)


if __name__ == "__main__":
    if len(sys.argv) > 1 and sys.argv[1] == "--fake-gh":
        raise SystemExit(fake_gh())
    isolated_network()
    if len(sys.argv) != 2:
        raise SystemExit("usage: watcher_process_acceptance.py /path/to/apollo-office")
    binary = Path(sys.argv[1]).resolve(strict=True)
    # Each case owns its temporary HOME, database, fake CLI and process group.
    # Keep the restart sequence inside each case serial.
    with ThreadPoolExecutor(max_workers=2) as pool:
        futures = [
            pool.submit(scenario, binary, True),
            pool.submit(scenario, binary, False),
            pool.submit(scenario, binary, True, cursor_restart=True),
            pool.submit(pagination_scenario, binary),
            pool.submit(scout_pagination_scenario, binary),
        ]
        for future in futures:
            future.result()
