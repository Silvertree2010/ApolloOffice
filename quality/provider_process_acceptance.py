"""F06: run real Watcher/Guard calls via isolated fake subscription CLIs."""
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from datetime import datetime, timedelta, timezone
import json
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import sys
import time
import uuid

from watcher_inbox_acceptance import github, query, pending, run_stage, event
from watcher_process_acceptance import (
    HEAD,
    acceptance_directory,
    db_connection,
    isolated_network,
    terminate_acceptance_process_groups,
)


def provider(name):
    root = Path(os.environ["WATCHER_FIXTURE"])
    args = sys.argv[2:]
    # Codex usage polling is not inference. Refuse unsupported CLI modes.
    if name == "codex" and (not args or args[0] != "exec"):
        return 99
    stage = (root / "stage").read_text()
    (root / f"{stage}-call-{name}-{uuid.uuid4().hex}").touch()
    message = sys.stdin.read()
    if name == "cc":
        prompt = Path(args[args.index("--system-prompt-file") + 1]).read_text()
    else:
        prompt = message
    usage = {} if stage == "missing-usage" else {
        "input_tokens": 10,
        "cache_creation_input_tokens": 0,
        "cache_read_input_tokens": 0,
        "output_tokens": 5,
    }
    if prompt.startswith("You are Guard") and "i201" in message:
        role = "guard"
        result = {"i201": {"inj": False, "why": "fixture"}}
    elif prompt.startswith("You are Watcher") and "Fixture requested change" in message:
        role = "watcher"
        result = {"act": True, "change": "Correct fixture bug", "draft": "", "reply": ""}
    else:
        return 98
    (root / f"{stage}-{name}-{role}").touch()
    if stage == "crash-reservation":
        # The daemon is killed only after this real CLI dispatch and the
        # committed receipt are observed. Never emit a terminal event here.
        time.sleep(60)
        return 97
    if stage == "fallback":
        # Observe the durable admission while the real provider call is live.
        rows = query(root, "select v from kv where k=?", (f"provider:cooldown:{name}",))
        record = json.loads(rows[0][0]) if rows else None
        (root / f"fallback-{name}-{role}-probe.json").write_text(json.dumps(record))
    if name == "cc":
        print(json.dumps({"type": "result", "subtype": "success", "is_error": False,
                          "result": json.dumps(result), "usage": usage}), flush=True)
    else:
        # Exercise actual JSONL and last-message-file consumption by the daemon.
        if role == "watcher" and stage == "codex-file-without-terminal":
            Path(args[args.index("-o") + 1]).write_text(json.dumps(result))
            return 0
        print(json.dumps({"type": "item.completed", "item": {"type": "agent_message",
                          "text": json.dumps(result)}}), flush=True)
        codex_usage = {} if stage == "missing-usage" else {
            "input_tokens": 10,
            "cached_input_tokens": 0,
            "output_tokens": 5,
        }
        terminal = {"type": "turn.completed", "usage": codex_usage}
        if role == "watcher":
            if stage == "codex-missing-terminal":
                return 0
            if stage == "codex-failed-terminal":
                print(json.dumps({"type": "turn.failed", "error": {"message": "fixture failure"}}), flush=True)
                return 0
            if stage == "codex-duplicate-terminal":
                print(json.dumps(terminal), flush=True)
            if stage == "codex-failed-exit":
                print(json.dumps(terminal), flush=True)
                return 1
            if stage == "codex-fatal-after-terminal":
                print(json.dumps(terminal), flush=True)
                print(json.dumps({"type": "error", "message": "fixture fatal"}), flush=True)
                return 0
        print(json.dumps(terminal), flush=True)
    return 0


def isolated_failure_fixture(root, env, stage):
    target = root / "codex-failures" / stage
    target.mkdir(parents=True)
    shutil.copytree(root / "data", target / "data")
    for name in ("fixture.json", "remote.json", "gh", "claude", "codex"):
        shutil.copy2(root / name, target / name)
    (target / "home").mkdir()
    (target / "stage").write_text("init")
    stage_env = dict(env)
    stage_env.update({
        "WATCHER_FIXTURE": str(target),
        "HOME": str(target / "home"),
        "APOLLO_OFFICE_GH": str(target / "gh"),
        "APOLLO_OFFICE_CLAUDE": str(target / "claude"),
        "APOLLO_OFFICE_CODEX": str(target / "codex"),
    })
    return target, stage_env


def token_budget_acceptance(binary, root, env, primary, alternate):
    budget_root, budget_env = isolated_failure_fixture(root, env, "token-budget")
    settings = json.loads(query(budget_root, "select v from kv where k='set'")[0][0])
    local_date = datetime.now().astimezone().date()
    budget_days = [
        local_date.isoformat(),
        (local_date + timedelta(days=1)).isoformat(),
    ]
    with closing(db_connection(budget_root)) as db, db:
        db.execute("delete from kv where k in (?,?)",
                   (f"provider:cooldown:{primary}", f"provider:cooldown:{alternate}"))
        settings["tokday"] = 1
        settings["budday"] = 0
        db.execute("update kv set v=? where k='set'", (json.dumps(settings),))
        db.executemany(
            "insert into tok(day,w,tin,tout) values(?,?,1,0)",
            [(day, "budget-fixture") for day in budget_days],
        )

    cost_before = query(budget_root, "select count(*) from cost")[0][0]

    def assert_paused_without_effects(stage, diagnostic):
        run_stage(
            binary,
            budget_root,
            budget_env,
            stage,
            lambda: any(
                diagnostic in row[0]
                for row in query(budget_root, "select m from ev where w='scout'")
            ) or bool(list(budget_root.glob(f"{stage}-call-*"))),
        )
        assert pending(budget_root)
        assert any(
            diagnostic in row[0]
            for row in query(budget_root, "select m from ev where w='scout'")
        )
        assert not list(budget_root.glob(f"{stage}-call-*"))
        assert query(budget_root, "select count(*) from cost") == [(cost_before,)]
        assert query(budget_root, "select count(*) from jobs") == [(0,)]
        assert query(budget_root, "select count(*) from cm") == [(0,)]
        assert query(budget_root, "select count(*) from watcher_outbox") == [(0,)]
        assert query(budget_root, "select analysis_ticket from watcher_retry") == [(None,)]
        assert not list(budget_root.glob(f"{stage}-post-*"))

    assert_paused_without_effects("token-budget-exhausted", "daily token limit reached")
    settings["tokday"] = "1"
    with closing(db_connection(budget_root)) as db, db:
        db.execute("update kv set v=? where k='set'", (json.dumps(settings),))
    assert_paused_without_effects(
        "token-budget-malformed", "budget configuration invalid"
    )

    settings["tokday"] = 64
    with closing(db_connection(budget_root)) as db, db:
        db.execute("update kv set v=? where k='set'", (json.dumps(settings),))
    run_stage(
        binary,
        budget_root,
        budget_env,
        "token-budget-repaired",
        lambda: query(budget_root, "select state from watcher_inbox") == [("done",)],
    )
    calls = list(budget_root.glob("token-budget-repaired-call-*"))
    assert len(calls) == 2, calls
    assert query(
        budget_root,
        "select w,state,usage_complete from cost order by id",
    ) == [("guard", "settled", 1), ("watcher", "settled", 1)]
    assert query(
        budget_root,
        "select w,tin+tcw+tcr+tout from cost order by id",
    ) == [("guard", 15), ("watcher", 15)]
    repaired_settings = json.loads(
        query(budget_root, "select v from kv where k='set'")[0][0]
    )
    assert repaired_settings["tokday"] == 64
    seeded_days = query(
        budget_root,
        "select day,tin+tout from tok where w='budget-fixture' order by day",
    )
    assert seeded_days == [(day, 1) for day in sorted(budget_days)], seeded_days
    usage_by_day = query(
        budget_root,
        "select day,sum(tin+tout) from tok "
        "where w in ('budget-fixture','guard','watcher') group by day order by day",
    )
    daily_totals = [total for _, total in usage_by_day]
    assert len(usage_by_day) == 2, usage_by_day
    assert sum(daily_totals) == 32, usage_by_day
    assert all(0 < total <= 64 for total in daily_totals), usage_by_day
    print(
        f"F04 token budget: exhausted and malformed settings blocked dispatch; repaired settings recovered {primary}",
        flush=True,
    )


def assert_receipt_restart_blocked(binary, root, env, stage):
    """Prove a restart attempts admission but does not dispatch or settle."""
    before = query(root, "select * from cost order by id")
    tokens = query(root, "select * from tok order by day,w")
    assert before, "the negative control requires a persisted receipt"
    try:
        run_stage(
            binary, root, env, stage,
            lambda: (
                pending(root)
                and event(root, "provider usage ledger unavailable")
                and query(root, "select analysis_ticket from watcher_retry") == [(None,)]
            ) or bool(list(root.glob(f"{stage}-call-*"))),
        )
    finally:
        terminate_acceptance_process_groups(root)
    assert not list(root.glob(f"{stage}-call-*")), "duplicate provider dispatch"
    assert event(root, "provider usage ledger unavailable")
    assert pending(root)
    assert query(root, "select analysis_ticket from watcher_retry") == [(None,)]
    assert query(root, "select * from cost order by id") == before
    assert query(root, "select * from tok order by day,w") == tokens
    for table in ("jobs", "cm", "watcher_outbox"):
        assert query(root, f"select count(*) from {table}") == [(0,)], table
    assert not list(root.glob("post-*"))


def crash_reservation_acceptance(binary, root, env, primary, alternate, model):
    crash_root, crash_env = isolated_failure_fixture(root, env, "crash-reservation")
    settings = json.loads(query(crash_root, "select v from kv where k='set'")[0][0])
    settings.update({"adaptive_support_routing": False, "free_first": False,
                     "tokday": 0, "budday": 0})
    with closing(db_connection(crash_root)) as db, db:
        db.execute("delete from kv where k in (?,?)",
                   (f"provider:cooldown:{primary}", f"provider:cooldown:{alternate}"))
        db.execute("update kv set v=? where k='set'", (json.dumps(settings),))
    assert query(crash_root, "select count(*) from cost") == [(0,)]
    stage = "crash-reservation"
    expected = [("guard", "o/r", model, "reserved", 0)]
    try:
        run_stage(
            binary, crash_root, crash_env, stage,
            lambda: (crash_root / f"{stage}-{primary}-guard").exists()
            and query(crash_root,
                      "select w,repo,md,state,usage_complete from cost") == expected,
        )
    finally:
        # CLI children have their own process groups. Cleanup must also cover
        # this nested fixture root, not just the parent acceptance directory.
        terminate_acceptance_process_groups(crash_root)
    assert pending(crash_root)
    assert len(list(crash_root.glob(f"{stage}-call-{primary}-*"))) == 1
    assert not list(crash_root.glob(f"{stage}-call-{alternate}-*"))
    assert query(crash_root, "select w,repo,md,state,usage_complete from cost") == expected
    assert query(crash_root, "select count(*) from tok") == [(0,)]
    assert_receipt_restart_blocked(binary, crash_root, crash_env, "restart-reserved")
    print(f"F07 receipt crash: {primary} reserved receipt survives SIGKILL; no duplicate dispatch", flush=True)


def scenario(source_binary, primary, alternate, free_first=False):
    with acceptance_directory(prefix="apollo-provider-") as directory:
        root = Path(directory)
        binary = root / "apollo-office"
        shutil.copy2(source_binary, binary)
        (root / "home").mkdir()
        for name, mode in [("gh", "--fake-gh"), ("claude", "--fake-cc"), ("codex", "--fake-codex")]:
            cli = root / name
            cli.write_text(f"#!/bin/sh\nexec {shlex.quote(sys.executable)} {shlex.quote(str(Path(__file__).resolve()))} {mode} \"$@\"\n")
            cli.chmod(0o700)
        env = {"PATH": "/usr/bin:/bin", "HOME": str(root / "home"), "WATCHER_FIXTURE": str(root),
               "APOLLO_OFFICE_GH": str(root / "gh"), "APOLLO_OFFICE_CLAUDE": str(root / "claude"),
               "APOLLO_OFFICE_CODEX": str(root / "codex"), "APOLLO_OFFICE_OPENCODE": "/bin/false",
               "APOLLO_OFFICE_FAST": "1",
               "APOLLO_OFFICE_FREE_APPROVALS": str(root / "absent-free-approvals.json")}
        timestamp = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
        pr = {"number": 1, "baseRefOid": "b" * 40, "state": "OPEN", "mergedAt": None,
              "updatedAt": timestamp, "title": "Fixture", "url": "https://github.com/o/r/pull/1",
              "mergeable": "MERGEABLE", "headRefName": "fix", "headRepositoryOwner": {"login": "tester"},
              "headRepository": {"name": "r"}, "baseRefName": "main", "reviewDecision": "APPROVED",
              "headRefOid": HEAD, "body": "Fixture", "files": [{"path": "fixture.txt"}], "changedFiles": 1}
        (root / "fixture.json").write_text(json.dumps({"accepted": False, "pr": pr}))
        (root / "remote.json").write_text(json.dumps([{"id": 201, "user": {"login": "maintainer", "id": 2},
            "author_association": "MEMBER", "body": "Fixture requested change", "created_at": timestamp,
            "updated_at": timestamp}]))
        (root / "stage").write_text("init")
        subprocess.run([str(binary), "--data", str(root / "data"), "status"],
                       env=env, cwd=root, check=True, capture_output=True, timeout=20)
        models = {"cc": "cc:sonnet", "codex": "codex:"}
        settings = {"md": {"guard": models[primary], "watcher": models[primary], "fixer": models[alternate]}}
        now = int(time.time() * 1000)
        cooldown = json.dumps({"kind": "network", "at": now, "count": 1, "until": now + 3_600_000})
        with closing(db_connection(root)) as db, db:
            db.execute("insert into kv(k,v) values('hold',?)", (json.dumps(dict.fromkeys(
                ("scout", "vet", "hunter", "repro", "fixer", "ci", "reviewer", "submit"), True)),))
            db.execute("update hs set on_=0")
            db.execute("insert into rp(full,on_,hunt,auto_merge) values('o/r',1,0,0)")
            db.execute("insert into prs(repo,num,st,upd,d) values('o/r',1,'open',?,?)",
                       (timestamp, json.dumps({"seen": True, "comment_seen_at": "previous", "watcher_head": HEAD})))
            db.execute("insert into kv(k,v) values('set',?) on conflict(k) do update set v=excluded.v",
                       (json.dumps(settings),))
            db.execute("insert into kv(k,v) values(?,?)", (f"provider:cooldown:{primary}", cooldown))

        def no_dispatch(stage):
            run_stage(binary, root, env, stage,
                      lambda: pending(root) and event(root, "processing deferred")
                      and query(root, "select analysis_ticket from watcher_retry") == [(None,)])
            assert not list(root.glob(f"{stage}-call-*"))
            assert query(root, "select count(*) from jobs") == [(0,)]
            assert query(root, "select count(*) from cm") == [(0,)]
            assert query(root, "select count(*) from watcher_outbox") == [(0,)]

        no_dispatch("legacy")
        settings["adaptive_support_routing"] = True
        if free_first:
            settings["free_first"] = True
        with closing(db_connection(root)) as db, db:
            db.execute("update kv set v=? where k='set'", (json.dumps(settings),))
            db.execute("insert into kv(k,v) values(?,?)", (f"provider:cooldown:{alternate}", cooldown))
        no_dispatch("both-blocked")
        if not free_first:
            crash_reservation_acceptance(binary, root, env, primary, alternate, models[primary])
            token_budget_acceptance(binary, root, env, primary, alternate)
        if free_first:
            assert event(root, "free-first attempts exhausted")
            assert query(root, "select count(*) from kv where k like 'adaptive:support:%'") == [(0,)]
            attempts = [json.loads(row[0]) for row in query(root, "select v from kv where k like 'routing:%'")]
            assert {row["model"] for row in attempts if row["role"] == "guard"} == {
                "nvidia:nvidia/nemotron-3-super-120b-a12b", "mistral:ministral-14b-latest",
                "codex:", "cc:sonnet"
            }, attempts
            assert query(root, "select count(*) from cost where sub=0") == [(0,)]
        with closing(db_connection(root)) as db, db:
            db.execute("delete from kv where k=?", (f"provider:cooldown:{alternate}",))
        # A usable alternative must not bypass the budget of a support call
        # merely because Watcher has not created a job yet.
        with closing(db_connection(root)) as db, db:
            db.execute("update rp set bud=1.0 where full='o/r'")
            db.execute("insert into cost(day,repo,sub,usd) values(date('now'),'o/r',0,1.0)")
        no_dispatch("repo-budget")
        assert event(root, "o/r reached its daily budget")
        assert query(root, "select v from kv where k=?", (f"provider:cooldown:{primary}",)) == [(cooldown,)]
        assert query(root, "select v from kv where k=?", (f"provider:cooldown:{alternate}",)) == []
        with closing(db_connection(root)) as db, db:
            db.execute("delete from cost where repo='o/r' and sub=0 and usd=1.0")
        print(f"F06 owner repo budget: {primary} -> {alternate} deferred before any provider call", flush=True)
        if alternate == "codex" and not free_first:
            for stage in ("codex-missing-terminal", "codex-file-without-terminal",
                          "codex-failed-terminal", "codex-duplicate-terminal",
                          "codex-failed-exit", "codex-fatal-after-terminal"):
                failure_root, failure_env = isolated_failure_fixture(root, env, stage)
                incomplete_usage = stage in {
                    "codex-missing-terminal", "codex-file-without-terminal",
                    "codex-failed-terminal", "codex-duplicate-terminal",
                }
                expected_receipt = [("uncertain", 0)] if incomplete_usage else [("settled", 1)]
                run_stage(binary, failure_root, failure_env, stage,
                          lambda: (failure_root / f"{stage}-codex-watcher").exists()
                          and pending(failure_root)
                          and query(failure_root,
                                    "select state,usage_complete from cost where repo='o/r' and w='watcher' and md='codex:'") == expected_receipt
                          and query(failure_root, "select analysis_ticket from watcher_retry") == [(None,)])
                assert (failure_root / f"{stage}-codex-guard").exists()
                assert len(list(failure_root.glob(f"{stage}-call-codex-*"))) == 2
                assert not list(failure_root.glob(f"{stage}-call-{primary}-*"))
                assert query(failure_root, "select count(*) from jobs") == [(0,)]
                assert query(failure_root, "select count(*) from cm") == [(0,)]
                assert query(failure_root, "select count(*) from watcher_outbox") == [(0,)]
                assert query(failure_root, "select v from kv where k=?", (f"provider:cooldown:{primary}",)) == [(cooldown,)]
                assert not list(failure_root.glob("post-*"))
                print(f"F06 Codex process: {stage} rejected; usage={expected_receipt[0][0]}, no acknowledgement", flush=True)
        # The previous process may have died during a recovery probe. A
        # live lease must block another inference even after daemon restart.
        at = int(time.time() * 1000)
        old_ticket = "a" * 32
        recovery_key = f"provider:cooldown:{alternate}"
        recovery = {"kind": "network", "at": at - 120_000, "count": 1,
                    "until": at - 60_000, "probe_ticket": old_ticket,
                    "probe_until": at + 3_600_000}
        with closing(db_connection(root)) as db, db:
            db.execute("insert into kv(k,v) values(?,?) on conflict(k) do update set v=excluded.v",
                       (recovery_key, json.dumps(recovery)))
        no_dispatch("probe-active")
        assert json.loads(query(root, "select v from kv where k=?", (recovery_key,))[0][0]) == recovery
        # Advance only the fixture lease deadline; do not delete the cooldown
        # or bypass actual production probe admission.
        recovery["probe_until"] = at - 1
        with closing(db_connection(root)) as db, db:
            db.execute("update kv set v=? where k=?", (json.dumps(recovery), recovery_key))
        if not free_first:
            # A provider answer with incomplete usage cannot be acknowledged or
            # retried through another configured route. Re-enable the primary
            # only for this isolated failure probe, then restore its cooldown.
            with closing(db_connection(root)) as db, db:
                db.execute("delete from kv where k=?", (f"provider:cooldown:{primary}",))
            run_stage(binary, root, env, "missing-usage",
                      lambda: pending(root) and event(root, "provider usage is incomplete")
                      and query(root, "select analysis_ticket from watcher_retry") == [(None,)])
            assert len(list(root.glob(f"missing-usage-call-{primary}-*"))) == 1
            assert not list(root.glob(f"missing-usage-call-{alternate}-*"))
            assert query(root, "select count(*) from jobs") == [(0,)]
            assert query(root, "select count(*) from cm") == [(0,)]
            assert query(root, "select count(*) from watcher_outbox") == [(0,)]
            assert query(root, "select count(*) from cost where state='uncertain' and usage_complete=0 and md=?",
                         (models[primary],)) == [(1,)]
            assert_receipt_restart_blocked(binary, root, env, "restart-uncertain")
            with closing(db_connection(root)) as db, db:
                db.execute("insert into kv(k,v) values(?,?) on conflict(k) do update set v=excluded.v",
                           (f"provider:cooldown:{primary}", cooldown))
            print(f"F04 provider usage: {primary} incomplete usage persisted across restart; no acknowledgement or duplicate dispatch", flush=True)
        run_stage(binary, root, env, "fallback",
                  lambda: query(root, "select state from watcher_inbox") == [("done",)])
        guard_probe = json.loads((root / f"fallback-{alternate}-guard-probe.json").read_text())
        assert guard_probe["kind"] == "network" and guard_probe["until"] == recovery["until"]
        assert len(guard_probe["probe_ticket"]) == 32 and guard_probe["probe_ticket"] != old_ticket
        assert guard_probe["probe_until"] > at
        assert json.loads((root / f"fallback-{alternate}-watcher-probe.json").read_text()) is None
        assert query(root, "select v from kv where k=?", (recovery_key,)) == []
        print(f"F06 provider recovery: {alternate} live lease survived restart; expired lease replaced and healthy probe cleared", flush=True)
        assert len(list(root.glob(f"fallback-call-{alternate}-*"))) == 2
        assert not list(root.glob(f"fallback-call-{primary}-*"))
        assert (root / f"fallback-{alternate}-guard").exists()
        assert (root / f"fallback-{alternate}-watcher").exists()
        if free_first:
            assert query(root, "select count(*) from kv where k like 'adaptive:support:%'") == [(0,)]
            attempts = [json.loads(row[0]) for row in query(root, "select v from kv where k like 'routing:%'")]
            for role in ("guard", "watcher"):
                assert any(row["role"] == role and row["model"] == models[alternate]
                           for row in attempts), attempts
            assert all(row["model"] in {
                "nvidia:nvidia/nemotron-3-super-120b-a12b", "mistral:ministral-14b-latest",
                "codex:", "cc:sonnet"
            } for row in attempts), attempts
        else:
            for role in ("guard", "watcher"):
                route = json.loads(query(root, "select v from kv where k=?", (f"adaptive:support:{role}",))[0][0])
                assert route["preferred"] == models[primary] and route["model"] == models[alternate], route
        assert query(root, "select v from kv where k=?", (f"provider:cooldown:{primary}",)) == [(cooldown,)]
        assert query(root, "select kind,json_extract(d,'$.source_head') from jobs") == [("review", HEAD)]
        assert query(root, "select id from cm") == [("o/r:i201",)]
        assert not list(root.glob("post-*"))
        assert query(root, "select count(*) from cost where sub=0") == [(0,)]
        mode = "free-first" if free_first else "normal"
        print(f"F06 provider process: {mode} {primary} -> {alternate}; legacy and both-blocked dispatch nothing", flush=True)


if __name__ == "__main__":
    if len(sys.argv) > 1 and sys.argv[1] == "--fake-gh":
        raise SystemExit(github())
    if len(sys.argv) > 1 and sys.argv[1] in ("--fake-cc", "--fake-codex"):
        raise SystemExit(provider(sys.argv[1].removeprefix("--fake-")))
    isolated_network()
    if len(sys.argv) != 2:
        raise SystemExit("usage: provider_process_acceptance.py /path/to/apollo-office")
    binary = Path(sys.argv[1]).resolve(strict=True)
    # Each scenario owns a disposable HOME, DB, CLI and daemon process.
    # Preserve its restart order; bound parallelism across independent cases.
    with ThreadPoolExecutor(max_workers=2) as pool:
        futures = [
            pool.submit(scenario, binary, "cc", "codex"),
            pool.submit(scenario, binary, "codex", "cc"),
            pool.submit(scenario, binary, "cc", "codex", free_first=True),
            pool.submit(scenario, binary, "codex", "cc", free_first=True),
        ]
        for future in futures:
            future.result()
