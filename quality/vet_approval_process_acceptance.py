"""Exercise the real Vet approval worker against isolated fake providers."""
from contextlib import closing
from datetime import datetime, timezone
import http.client
import json
import os
from pathlib import Path
import shlex
import shutil
import socket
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


def fake_gh():
    root = Path(os.environ["VET_FIXTURE"])
    stage = (root / "stage").read_text()
    (root / f"{stage}-gh-invoked-{uuid.uuid4().hex}").touch()
    args = sys.argv[2:]
    operation = "unsupported"
    if args[:2] == ["api", "rate_limit"]:
        operation = "rate-limit"
    elif args[:2] == ["api", "user"]:
        operation = "user"
    elif args[:2] == ["issue", "view"]:
        operation = "issue-view"
    elif args[:2] == ["api", "--paginate"]:
        endpoint = args[-1]
        operation = "timeline" if "/timeline?" in endpoint else "paginated-api"
    elif args[:2] == ["api"] and args[-1:] == [
        "repos/o/r/pulls?state=open&sort=created&direction=asc&per_page=100"
    ]:
        operation = "open-pulls"
    (root / f"{stage}-gh-call-{operation}-{uuid.uuid4().hex}").touch()
    if any(arg in ("--method", "-X") for arg in args) or args[:2] == ["pr", "comment"]:
        (root / f"{stage}-github-mutation-{uuid.uuid4().hex}").touch()
        return 98
    if args[:2] == ["api", "rate_limit"]:
        (root / f"{stage}-gh-probe-{uuid.uuid4().hex}").touch()
        if stage == "negative-restart" or stage.endswith("-blocked"):
            print("fixture: isolated GitHub health probe is unavailable", file=sys.stderr)
            return 1
        print(5000)
        return 0
    if stage.endswith("-blocked"):
        print("fixture: GitHub data calls are forbidden until quarantine succeeds", file=sys.stderr)
        return 1
    if args[:2] == ["api", "user"]:
        print(json.dumps({"login": "tester", "id": 1, "name": "Fixture"}))
        return 0
    if args[:2] == ["issue", "view"] and args[2] in {"1", "3", "5", "6"} and args[3:5] == ["-R", "o/r"]:
        number = int(args[2])
        print(json.dumps({
            "number": number,
            "title": "Fixture issue",
            "body": "A reproducible fixture defect.",
            "author": {"login": "reporter"},
            "state": "OPEN",
            "comments": [{
                "body": "The failure is reproducible.",
                "author": {"login": "reporter"},
                "authorAssociation": "NONE",
            }],
            "assignees": [],
            "labels": [],
        }))
        return 0
    if args[:2] == ["api", "--paginate"]:
        endpoint = args[-1]
        if endpoint in (
            "repos/o/r/issues/1/timeline?per_page=100",
            "repos/o/r/issues/3/timeline?per_page=100",
            "repos/o/r/issues/5/timeline?per_page=100",
            "repos/o/r/issues/6/timeline?per_page=100",
            "repos/o/r/pulls?state=all&sort=created&direction=asc&per_page=100",
        ):
            print("[]")
            return 0
    if args[:2] == ["api"] and args[-1:] == [
        "repos/o/r/pulls?state=open&sort=created&direction=asc&per_page=100"
    ]:
        print("[]")
        return 0
    print(f"unsupported fixture GitHub CLI call: {args!r}", file=sys.stderr)
    return 99


def fake_provider():
    root = Path(os.environ["VET_FIXTURE"])
    stage = (root / "stage").read_text()
    marker = root / f"{stage}-provider-invoked-{uuid.uuid4().hex}"
    marker.touch()
    args = sys.argv[2:]
    prompt = Path(args[args.index("--system-prompt-file") + 1]).read_text()
    message = sys.stdin.read()
    if prompt.startswith("You are Guard"):
        role = "guard"
        if "c0" not in message:
            return 98
        result = {"c0": {"inj": False, "why": "fixture"}}
    elif prompt.startswith("You are Vet"):
        role = "vet"
        expected_issue = {"malformed-recovery": 3, "stale-source": 5, "stale-fresh": 6}.get(stage, 1)
        if f"#{expected_issue} Fixture issue" not in message:
            return 98
        why = {
            "stale-source": "stale snapshot approval must not be used",
            "stale-fresh": "freshly rechecked after source change",
            "malformed-recovery": "freshly rechecked defect",
        }.get(stage, "confirmed fixture defect")
        hint = {
            "stale-source": "old issue identity",
            "stale-fresh": "rechecked after fresh snapshot",
            "malformed-recovery": "rechecked after intent quarantine",
        }.get(stage, "verify with the isolated regression")
        result = {
            "ok": True,
            "opt": False,
            "cx": "simple",
            "why": why,
            "hint": hint,
        }
    else:
        return 99
    (root / f"{stage}-{role}-{uuid.uuid4().hex}").touch()
    if role == "vet" and stage in {"stale-source", "stale-fresh"}:
        (root / f"{stage}-prompt").write_text(message)
    terminal = {
        "type": "result",
        "subtype": "success",
        "is_error": False,
        "result": json.dumps(result),
        "usage": {
            "input_tokens": 10,
            "cache_creation_input_tokens": 0,
            "cache_read_input_tokens": 0,
            "output_tokens": 5,
        },
    }
    print(json.dumps(terminal), flush=True)
    if role == "vet" and stage in {"negative", "stale-source"}:
        (root / f"provider-returned-{stage}-vet").touch()
        deadline = time.monotonic() + 45
        release = root / f"{stage}-release-vet"
        while time.monotonic() < deadline and not release.exists():
            time.sleep(0.05)
        if not release.exists():
            print(f"fixture: Vet release was not received for {stage}", file=sys.stderr)
            return 1
    return 0


def query(root, sql, args=(), connection=None):
    if connection is not None:
        return connection.execute(sql, args).fetchall()
    with closing(db_connection(root)) as db:
        return db.execute(sql, args).fetchall()


def wait_for(root, process, predicate, label, timeout=45, diagnostics=None):
    def failure_details():
        if diagnostics is None:
            return None
        try:
            return diagnostics()
        except Exception as exc:
            return {"error": type(exc).__name__}

    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if process.poll() is not None:
            raise AssertionError(
                f"Apollo exited during {label}: {process.returncode}; "
                f"log={(root / 'process.log').read_text(errors='replace')[-4000:]}; "
                f"diagnostics={failure_details()}"
            )
        try:
            if predicate():
                return
        except ConnectionRefusedError:
            # The daemon binds its API after startup; retry only this transient
            # readiness race while the child remains alive.
            pass
        time.sleep(0.1)
    raise AssertionError(
        f"Timeout during {label}; calls={len(list(root.glob(label.split('-')[0] + '-provider-invoked-*')))}; "
        f"log={(root / 'process.log').read_text(errors='replace')[-4000:]}; "
        f"diagnostics={failure_details()}"
    )


def diagnostic_snapshot(root, port):
    snapshot = {}
    connection = None
    try:
        connection = db_connection(root)
        connection.execute("pragma busy_timeout=1000")
        connection.execute("begin")
    except Exception as exc:
        snapshot["database"] = {"error": type(exc).__name__}
        connection = None

    def capture(name, sql, args=()):
        if connection is None:
            snapshot[name] = {"error": "database_unavailable"}
            return
        try:
            snapshot[name] = query(root, sql, args, connection)
        except Exception as exc:
            snapshot[name] = {"error": type(exc).__name__}

    capture(
        "jobs",
        "select id, typeof(repo), hex(cast(repo as blob)), typeof(num), "
        "hex(cast(num as blob)), typeof(kind), hex(cast(kind as blob)), "
        "typeof(pr), hex(cast(pr as blob)), typeof(title), "
        "substr(hex(cast(title as blob)),1,256), typeof(url), "
        "substr(hex(cast(url as blob)),1,256), typeof(st), hex(cast(st as blob)), "
        "typeof(why), substr(hex(cast(why as blob)),1,256), typeof(d), "
        "substr(hex(cast(d as blob)),1,256), typeof(prio), "
        "hex(cast(prio as blob)), typeof(t0), hex(cast(t0 as blob)), "
        "typeof(t1), hex(cast(t1 as blob)) from jobs order by id",
    )
    capture(
        "controls",
        "select k, typeof(v), substr(hex(cast(v as blob)),1,256) from kv "
        "where k in ('hold','set','man','cired:o/r','cired:o/r@local') order by k",
    )
    capture(
        "hosts",
        "select hex(cast(id as blob)), typeof(ln), hex(cast(ln as blob)), "
        "typeof(on_), hex(cast(on_ as blob)), typeof(dk), "
        "hex(cast(dk as blob)), typeof(no), "
        "substr(hex(cast(no as blob)),1,256) from hs order by id",
    )
    capture(
        "repositories",
        "select hex(cast(full as blob)), typeof(on_), hex(cast(on_ as blob)), "
        "typeof(hunt), hex(cast(hunt as blob)), typeof(iss), hex(cast(iss as blob)) "
        "from rp order by full",
    )
    capture(
        "vet_events",
        "select hex(cast(w as blob)), j, substr(hex(cast(m as blob)),1,512) from ev "
        "where w in ('guard','vet') order by rowid desc limit 30",
    )
    capture(
        "provider_costs",
        "select hex(cast(w as blob)), hex(cast(state as blob)), usage_complete, sub, tin, tout "
        "from cost order by id desc limit 20",
    )
    capture(
        "vet_ready_intents",
        "select job, hex(cast(repo as blob)), hex(cast(kind as blob)), num, pr, "
        "substr(hex(cast(data as blob)),1,512) "
        "from vet_ready_intents order by job",
    )
    if connection is not None:
        connection.close()

    snapshot["markers"] = sorted(
        path.name
        for path in root.iterdir()
        if path.is_file()
        and (path.name.startswith("negative-") or path.name == "provider-returned-negative-vet")
    )
    try:
        api = state(root, port)
        workers = api.get("w") if isinstance(api, dict) else None
        snapshot["api_state"] = {
            "network": api.get("o", {}).get("net") if isinstance(api, dict) else None,
            "offline": api.get("o", {}).get("off") if isinstance(api, dict) else None,
            "workers": {
                name: {
                    key: workers.get(name, {}).get(key)
                    for key in ("hold", "st", "job")
                }
                for name in ("guard", "vet")
            } if isinstance(workers, dict) and all(
                isinstance(workers.get(name), dict) for name in ("guard", "vet")
            ) else None,
        }
    except Exception as exc:
        snapshot["api_state"] = {"error": type(exc).__name__}
    return snapshot


def api_request(port, method, path, payload=None):
    connection = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
    headers = {
        "Cookie": "ao=fixture-owner",
        "Origin": f"http://127.0.0.1:{port}",
        "X-AO": "1",
        "Content-Type": "application/json",
    }
    try:
        body = json.dumps(payload) if payload is not None else None
        connection.request(method, path, body=body, headers=headers)
        response = connection.getresponse()
        body = response.read()
        return response.status, body
    finally:
        connection.close()


def state(root, port):
    status, body = api_request(port, "GET", "/api/state")
    assert status == 200, (status, body[:500])
    return json.loads(body)


def set_agent_hold(port, on):
    status, body = api_request(
        port,
        "POST",
        "/api/act",
        {"a": "hold", "w": "vet", "on": on},
    )
    assert status == 200, (status, body[:500])


def wait_for_approval(root, process, expected_status, job_id=1):
    deadline = time.monotonic() + 45
    while time.monotonic() < deadline:
        if process.poll() is not None:
            raise AssertionError(
                f"Apollo exited during approval: {process.returncode}; "
                f"log={(root / 'process.log').read_text(errors='replace')[-4000:]}"
            )
        rows = query(root, "select st from jobs where id=?", (job_id,))
        approvals = query(
            root,
            "select m from ev where w='vet' and j=? and m like '%approved%'",
            (job_id,),
        )
        errors = query(
            root,
            "select m from ev where w='vet' and j=? and m like '%could not be confirmed%'",
            (job_id,),
        )
        if expected_status == "ready" and rows == [("ready",)] and approvals:
            return
        if expected_status == "vet" and errors:
            return
        if approvals and expected_status == "vet":
            raise AssertionError(f"Vet announced approval despite persistence failure: {approvals}")
        time.sleep(0.1)
    jobs = query(root, "select id,st,why from jobs")
    events = query(root, "select w,m from ev where w='vet'")
    log = (root / "process.log").read_text(errors="replace")[-4000:]
    raise AssertionError(f"Vet approval timed out: jobs={jobs}, events={events}, log={log}")


def api_state(root):
    token = "fixture-owner"
    with closing(db_connection(root)) as db, db:
        db.execute("insert into ses(id,exp) values(?,?)", (token, int(time.time() * 1000) + 600_000))
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    return port


def assert_no_repository_gh_calls(root, stage, allow_rate_limit_probe=False):
    calls = sorted(root.glob(f"{stage}-gh-call-*"))
    rate_limit_calls = [path for path in calls if "-gh-call-rate-limit-" in path.name]
    unexpected_calls = [
        path.name
        for path in calls
        if not allow_rate_limit_probe or path not in rate_limit_calls
    ]
    assert not unexpected_calls, (
        f"{stage} Vet flow must not query repository data: "
        f"{unexpected_calls}"
    )
    mutations = sorted(root.glob(f"{stage}-github-mutation-*"))
    assert not mutations, f"{stage} Vet flow must not mutate GitHub: {mutations}"
    if allow_rate_limit_probe:
        probes = sorted(root.glob(f"{stage}-gh-probe-*"))
        assert len(probes) == len(rate_limit_calls), (
            f"{stage} rate-limit calls must be classified as health probes: "
            f"calls={len(rate_limit_calls)}, probes={len(probes)}"
        )


def scenario(source_binary):
    with acceptance_directory(prefix="apollo-vet-approval-") as directory:
        root = Path(directory)
        binary = root / "apollo-office"
        shutil.copy2(source_binary, binary)
        (root / "home").mkdir()
        quality_dir = str(Path(__file__).resolve().parent)
        acceptance_script = str(Path(__file__).resolve())
        for name, mode in (("gh", "--fake-gh"), ("claude", "--fake-provider")):
            cli = root / name
            cli.write_text(
                f"#!{sys.executable}\nimport runpy,sys\n"
                f"sys.path.insert(0, {quality_dir!r})\n"
                f"sys.argv.insert(1, {mode!r})\n"
                f"runpy.run_path({acceptance_script!r}, run_name='__main__')\n"
            )
            cli.chmod(0o700)
        env = {
            "PATH": "/usr/bin:/bin",
            "HOME": str(root / "home"),
            "VET_FIXTURE": str(root),
            "APOLLO_OFFICE_GH": str(root / "gh"),
            "APOLLO_OFFICE_CLAUDE": str(root / "claude"),
            "APOLLO_OFFICE_CODEX": "/bin/false",
            "APOLLO_OFFICE_OPENCODE": "/bin/false",
            "APOLLO_OFFICE_FAST": "1",
        }
        (root / "stage").write_text("fixture-preflight")
        fake_probe = subprocess.run(
            [str(root / "gh"), "api", "rate_limit", "--jq", ".rate.remaining"],
            env=env,
            cwd=root,
            check=False,
            capture_output=True,
            text=True,
            timeout=20,
        )
        assert fake_probe.returncode == 0, (
            "fake GitHub probe wrapper failed before application startup: "
            f"exit={fake_probe.returncode}, stderr={fake_probe.stderr[-1000:]}"
        )
        assert fake_probe.stdout.strip() == "5000", fake_probe.stdout
        assert len(list(root.glob("fixture-preflight-gh-invoked-*"))) == 1
        subprocess.run(
            [str(binary), "--data", str(root / "data"), "status"],
            env=env,
            cwd=root,
            check=True,
            capture_output=True,
            timeout=20,
        )
        now = int(time.time() * 1000)
        holds = dict.fromkeys(
            ("scout", "guard", "vet", "watcher", "hunter", "repro", "fixer", "ci", "reviewer", "submit"),
            True,
        )
        holds["vet"] = True
        settings = {"md": {"guard": "cc:sonnet", "vet": "cc:sonnet"}}
        with closing(db_connection(root)) as db, db:
            db.execute("insert into kv(k,v) values('hold',?)", (json.dumps(holds),))
            db.execute("insert into kv(k,v) values('set',?)", (json.dumps(settings),))
            # Vet admission needs queue capacity; downstream workers remain held.
            db.execute(
                "insert into hs(id,ln,on_) values('local',4,1) "
                "on conflict(id) do update set ln=4,on_=1"
            )
            db.execute("insert into rp(full,on_,hunt,iss) values('o/r',1,0,1)")
            job_id = db.execute(
                "insert into jobs(repo,num,kind,title,url,st,why,d,prio,t0,t1) "
                "values('o/r',1,'fix','Fixture issue','https://github.com/o/r/issues/1','vet','',?,0,?,?) "
                "returning id",
                ("{}", now, now),
            ).fetchone()[0]
            assert job_id == 1
            db.execute(
                "insert into jobs(id,repo,num,kind,title,url,st,why,d,prio,t0,t1) "
                "values(2,'o/r',2,'fix','Malformed fixture','https://github.com/o/r/issues/2','vet','',?,0,?,?)",
                ("not-json", now - 10_000, now - 10_000),
            )
            db.execute(
                "insert into jobs(id,repo,num,kind,title,url,st,why,d,prio,t0,t1) "
                "values(4,'o/r',4,'fix','Invalid encoding','https://github.com/o/r/issues/4','vet','',?,0,?,?)",
                ("{}", now - 20_000, now - 20_000),
            )
            db.execute("update jobs set title=cast(x'FF' as text) where id=4")

        port = api_state(root)
        (root / "stage").write_text("candidate-read-error")
        with running(binary, root, env, port=port) as process:
            wait_for(
                root,
                process,
                lambda: state(root, port)["w"]["vet"]["hold"] is True,
                "candidate-read-held",
            )
            with closing(db_connection(root)) as db, db:
                db.execute("alter table jobs rename to vet_fixture_jobs")
                db.execute(
                    "create view jobs as select * from missing_vet_fixture_jobs"
                )
            set_agent_hold(port, False)
            wait_for(
                root,
                process,
                lambda: "Vet candidate inventory read failed:"
                in (root / "process.log").read_text(errors="replace"),
                "candidate-read-error",
                diagnostics=lambda: diagnostic_snapshot(root, port),
            )
            assert not list(root.glob("candidate-read-error-provider-invoked-*"))
            assert_no_repository_gh_calls(
                root, "candidate-read-error", allow_rate_limit_probe=True
            )
            assert query(root, "select st from vet_fixture_jobs where id=1") == [("vet",)]
            assert query(root, "select count(*) from cost where job=1") == [(0,)]
            assert query(root, "select count(*) from ev where w='vet' and j=1") == [(0,)]
            set_agent_hold(port, True)
            with closing(db_connection(root)) as db, db:
                db.execute("drop view jobs")
                db.execute("alter table vet_fixture_jobs rename to jobs")
            print(
                "Vet process acceptance: failed candidate read was explicit and had no provider or job effects",
                flush=True,
            )

        holds["vet"] = False
        with closing(db_connection(root)) as db, db:
            db.execute("update kv set v=? where k='hold'", (json.dumps(holds),))
        (root / "stage").write_text("negative")
        with running(binary, root, env, port=port) as process:
            wait_for(
                root,
                process,
                lambda: (root / "provider-returned-negative-vet").exists(),
                "negative-vet",
                diagnostics=lambda: diagnostic_snapshot(root, port),
            )
            with closing(db_connection(root)) as db, db:
                db.execute(
                    f"create trigger fixture_ignore_vet_ready before update of st on jobs "
                    f"when old.id={job_id} and old.st='vet' and new.st='ready' "
                    "begin select raise(ignore); end"
                )
            (root / "negative-release-vet").touch()
            wait_for_approval(root, process, "vet")
            assert query(root, "select st,title,why,d,prio from jobs where id=1") == [
                ("vet", "Fixture issue", "", "{}", 0.0)
            ]
            assert query(root, "select count(*) from vet_ready_intents where job=1") == [(1,)]
            assert query(root, "select m from ev where w='vet' and m like '%approved%'") == []
            assert len(list(root.glob("negative-guard-*"))) == 1
            assert len(list(root.glob("negative-vet-*"))) == 1
            assert len(list(root.glob("negative-provider-invoked-*"))) == 2
            assert query(root, "select w,state,usage_complete from cost where job=1 order by id") == [
                ("guard", "settled", 1),
                ("vet", "settled", 1),
            ]
            assert not list(root.glob("negative-github-mutation-*"))
            assert query(root, "select st from jobs where id=2") == [("vet",)]
            assert query(root, "select count(*) from cost where job=2") == [(0,)]
            assert query(root, "select count(*) from ev where j=2") == [(0,)]
            assert query(root, "select st from jobs where id=4") == [("vet",)]
            assert query(root, "select count(*) from cost where job=4") == [(0,)]
            assert query(root, "select count(*) from ev where j=4") == [(0,)]
            negative_state = state(root, port)
            assert not any(flow.get("a") == "vet" and flow.get("b") == "repro" for flow in negative_state["fl"])
            print("Vet process acceptance: persistence failure preserved the job and emitted no approval", flush=True)

        with closing(db_connection(root)) as db, db:
            db.execute("delete from ev where w='vet'")
            db.execute("drop trigger fixture_ignore_vet_ready")
        (root / "stage").write_text("negative-restart")
        with running(binary, root, env, port=port) as process:
            wait_for_approval(root, process, "ready")
            assert query(root, "select st from jobs where id=1") == [("ready",)]
            assert query(root, "select count(*) from vet_ready_intents where job=1") == [(0,)]
            assert query(root, "select count(*) from cost where job=1") == [(2,)]
            assert not list(root.glob("negative-restart-provider-invoked-*"))
            assert_no_repository_gh_calls(
                root, "negative-restart", allow_rate_limit_probe=True
            )
            assert len(query(root, "select m from ev where w='vet' and j=1 and m like '%approved%'")) == 1
            print("Vet process acceptance: restart completed the durable intent offline", flush=True)

        with closing(db_connection(root)) as db, db:
            malformed_at = int(time.time() * 1000)
            db.execute(
                "insert into jobs(id,repo,num,kind,title,url,st,why,d,prio,t0,t1) "
                "values(3,'o/r',3,'fix','Fixture issue','https://github.com/o/r/issues/3','vet','',?,0,?,?)",
                ("{}", malformed_at, malformed_at),
            )
            db.execute(
                "insert into vet_ready_intents("
                "job,repo,kind,num,pr,source_title,source_url,source_why,source_d,"
                "source_prio,source_t0,source_t1,title,why,data,prio,flow_target,message,created_at) "
                "select id,repo,kind,num,pr,title,url,why,d,prio,t0,t1,title,'stale approval','{}',prio,"
                "'o/r#3','stale approval',? from jobs where id=3",
                (malformed_at,),
            )
            db.execute("pragma ignore_check_constraints=on")
            db.execute("update vet_ready_intents set data='[]' where job=3")
            db.execute("pragma ignore_check_constraints=off")
            db.execute(
                "create trigger fixture_ignore_vet_quarantine before delete on vet_ready_intents "
                "when old.job=3 begin select raise(ignore); end"
            )
        (root / "stage").write_text("malformed-blocked")
        with running(binary, root, env, port=port) as process:
            wait_for(
                root,
                process,
                lambda: bool(query(
                    root,
                    "select m from ev where w='vet' and j=3 and m like '%could not be confirmed%'",
                )),
                "malformed-blocked",
            )
            assert query(root, "select st from jobs where id=3") == [("vet",)]
            assert query(root, "select data from vet_ready_intents where job=3") == [("[]",)]
            assert query(root, "select count(*) from vet_ready_intent_quarantine where job=3") == [(0,)]
            assert query(root, "select count(*) from cost where job=3") == [(0,)]
            assert_no_repository_gh_calls(
                root, "malformed-blocked", allow_rate_limit_probe=True
            )
            assert not list(root.glob("malformed-blocked-provider-invoked-*"))
            assert query(root, "select st from jobs where id=4") == [("vet",)]
            assert query(root, "select count(*) from cost where job=4") == [(0,)]
            assert query(root, "select count(*) from ev where j=4") == [(0,)]

        with closing(db_connection(root)) as db, db:
            db.execute("drop trigger fixture_ignore_vet_quarantine")
        (root / "stage").write_text("malformed-recovery")
        with running(binary, root, env, port=port) as process:
            wait_for_approval(root, process, "ready", job_id=3)
            job = query(root, "select st,title,why,d,prio from jobs where id=3")[0]
            assert job[0] == "ready" and job[1] == "Fixture issue"
            assert job[2] == "freshly rechecked defect"
            data = json.loads(job[3])
            assert data["cx"] == "simple" and data["hint"] == "rechecked after intent quarantine"
            assert data["va"] > 0 and data["body"] == "A reproducible fixture defect."
            approvals = query(root, "select m from ev where w='vet' and j=3 and m like '%approved%'")
            assert len(approvals) == 1, approvals
            assert query(root, "select count(*) from vet_ready_intents") == [(0,)]
            assert query(root, "select w,state,usage_complete from cost where job=3 order by id") == [
                ("guard", "settled", 1),
                ("vet", "settled", 1),
            ]
            assert len(list(root.glob("malformed-recovery-provider-invoked-*"))) == 2
            assert not list(root.glob("malformed-recovery-github-mutation-*"))
            quarantine = query(root, "select reason,payload,record_key from vet_ready_intent_quarantine where job=3")
            assert len(quarantine) == 1
            assert quarantine[0][0] == "malformed intent: invalid approved object"
            assert json.loads(quarantine[0][1])["data"] == "[]"
            assert isinstance(json.loads(quarantine[0][2]), list)
            assert query(root, "select count(*) from jobs where id=2 and st='vet'") == [(1,)]
            assert query(root, "select count(*) from cost where job=2") == [(0,)]
            assert query(root, "select count(*) from ev where j=2") == [(0,)]
            offline_approvals = query(root, "select m from ev where w='vet' and j=1 and m like '%approved%'")
            assert len(offline_approvals) == 1, offline_approvals
            positive_state = state(root, port)
            flows = [
                flow
                for flow in positive_state["fl"]
                if flow.get("a") == "vet" and flow.get("b") == "repro"
            ]
            assert len(flows) == 1, flows
            assert flows[0].get("k") == "o/r#3", flows
            print("Vet process acceptance: malformed intent was quarantined before fresh approval", flush=True)

        stale_at = int(time.time() * 1000)
        with closing(db_connection(root)) as db, db:
            db.execute(
                "insert into hs(id,ln,on_) values('local',4,1) "
                "on conflict(id) do update set ln=4,on_=1"
            )
            db.execute(
                "insert into jobs(id,repo,num,kind,title,url,st,why,d,prio,t0,t1) "
                "values(5,'o/r',5,'fix','Fixture issue','https://github.com/o/r/issues/5','vet','',?,0,?,?)",
                ("{}", stale_at, stale_at),
            )
        (root / "stage").write_text("stale-source")
        with running(binary, root, env, port=port) as process:
            wait_for(
                root,
                process,
                lambda: (root / "provider-returned-stale-source-vet").exists(),
                "stale-source-provider",
            )
            assert "#5 Fixture issue" in (root / "stale-source-prompt").read_text()
            assert state(root, port)["w"]["vet"]["hold"] is False
            set_agent_hold(port, True)
            assert state(root, port)["w"]["vet"]["hold"] is True
            changed_at = max(int(time.time() * 1000), stale_at + 1)
            with closing(db_connection(root)) as db, db:
                changed = db.execute(
                    "update jobs set num=6,title='Fresh fixture identity',"
                    "url='https://github.com/o/r/issues/6',why='changed during provider I/O',t1=? "
                    "where id=5 and st='vet' and num=5",
                    (changed_at,),
                )
                assert changed.rowcount == 1
            (root / "stale-source-release-vet").touch()
            wait_for(
                root,
                process,
                lambda: bool(query(
                    root,
                    "select m from ev where w='vet' and j=5 and m like '%could not be confirmed%'",
                )),
                "stale-source-rejection",
            )
            assert query(root, "select st,num,title,url,why,d,prio,t0,t1 from jobs where id=5") == [
                (
                    "vet",
                    6,
                    "Fresh fixture identity",
                    "https://github.com/o/r/issues/6",
                    "changed during provider I/O",
                    "{}",
                    0.0,
                    stale_at,
                    changed_at,
                )
            ]
            assert query(root, "select count(*) from vet_ready_intents where job=5") == [(0,)]
            assert query(root, "select m from ev where w='vet' and j=5 and m like '%approved%'") == []
            assert query(root, "select count(*) from cost where job=5 and w in ('repro','fixer')") == [(0,)]
            assert len(list(root.glob("stale-source-guard-*"))) == 1
            assert len(list(root.glob("stale-source-vet-*"))) == 1
            assert len(list(root.glob("stale-source-provider-invoked-*"))) == 2
            assert not list(root.glob("stale-source-github-mutation-*"))
            stale_state = state(root, port)
            assert not any(
                flow.get("a") == "vet"
                and flow.get("b") == "repro"
                and flow.get("k") in {"o/r#5", "o/r#6"}
                for flow in stale_state["fl"]
            )
            print("Vet process acceptance: stale provider result did not approve the changed job", flush=True)

            (root / "stage").write_text("stale-fresh")
            assert state(root, port)["w"]["vet"]["hold"] is True
            set_agent_hold(port, False)
            assert state(root, port)["w"]["vet"]["hold"] is False
            wait_for_approval(root, process, "ready", job_id=5)
            fresh_job = query(root, "select st,num,title,url,why,d from jobs where id=5")[0]
            assert fresh_job[:5] == (
                "ready",
                6,
                "Fixture issue",
                "https://github.com/o/r/issues/6",
                "freshly rechecked after source change",
            )
            fresh_data = json.loads(fresh_job[5])
            assert fresh_data["hint"] == "rechecked after fresh snapshot"
            assert "#6 Fixture issue" in (root / "stale-fresh-prompt").read_text()
            assert len(query(root, "select m from ev where w='vet' and j=5 and m like '%approved%'")) == 1
            assert query(root, "select count(*) from vet_ready_intents where job=5") == [(0,)]
            assert query(root, "select count(*) from cost where job=5 and w='vet' and state='settled'") == [(2,)]
            assert query(root, "select count(*) from cost where job=5 and w in ('repro','fixer')") == [(0,)]
            fresh_state = state(root, port)
            assert len([
                flow for flow in fresh_state["fl"]
                if flow.get("a") == "vet" and flow.get("b") == "repro" and flow.get("k") == "o/r#6"
            ]) == 1
            print("Vet process acceptance: a fresh observation approved the changed job", flush=True)


if __name__ == "__main__":
    if len(sys.argv) > 1 and sys.argv[1] == "--fake-gh":
        raise SystemExit(fake_gh())
    if len(sys.argv) > 1 and sys.argv[1] == "--fake-provider":
        raise SystemExit(fake_provider())
    isolated_network()
    if len(sys.argv) != 2:
        raise SystemExit("usage: vet_approval_process_acceptance.py /path/to/apollo-office")
    scenario(Path(sys.argv[1]).resolve(strict=True))
