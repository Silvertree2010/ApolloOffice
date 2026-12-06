use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn sh(d: &Path, c: &str) {
    let b = if cfg!(windows) {
        r"C:\Program Files\Git\bin\bash.exe"
    } else {
        "bash"
    };
    let o = Command::new(b)
        .arg("-c")
        .arg(c)
        .current_dir(d)
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "{c}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
}

#[cfg(windows)]
fn wrap(d: &Path, n: &str, py: &Path) -> PathBuf {
    let f = d.join(format!("{n}.cmd"));
    std::fs::write(&f, format!("@python \"{}\" %*\r\n", py.display())).unwrap();
    f
}

#[cfg(unix)]
fn wrap(d: &Path, n: &str, py: &Path) -> PathBuf {
    let f = d.join(n);
    std::fs::write(
        &f,
        format!("#!/bin/sh\nexec python3 \"{}\" \"$@\"\n", py.display()),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o755)).unwrap();
    f
}

fn furl(p: &Path) -> String {
    let s = p.display().to_string().replace('\\', "/");
    if s.starts_with('/') {
        format!("file://{s}/")
    } else {
        format!("file:///{s}/")
    }
}

// Diagnostics for the intermittent repo-registration timeout. Only count
// the two fake CLI endpoints used by registration, never print arguments.
fn repo_fixture_progress(root: &Path) -> String {
    let mut counts = [(0usize, 0usize); 2];
    if let Ok(entries) = std::fs::read_dir(root.join("calls")) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            let Ok(raw) = std::fs::read(&path) else {
                continue;
            };
            let Ok(args) = serde_json::from_slice::<Vec<String>>(&raw) else {
                continue;
            };
            if args.first().map(String::as_str) != Some("api") {
                continue;
            }
            let index = match args.get(1).map(String::as_str) {
                Some("repos/o/r") => 0,
                Some("repos/o/r/contents/") => 1,
                _ => continue,
            };
            counts[index].0 += 1;
            if path
                .file_stem()
                .is_some_and(|id| root.join("finished").join(id).is_file())
            {
                counts[index].1 += 1;
            }
        }
    }
    format!(
        "fake metadata started/exit-handler={:?}; contents started/exit-handler={:?}",
        counts[0], counts[1]
    )
}

struct K(Child);
impl Drop for K {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn public_repo() {
    full_run(false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn private_repo() {
    full_run(true).await;
}

// Write directly to stderr so successful libtest cases emit measurements
// without disabling capture for every test or exposing fixture diagnostics.
fn e2e_timing(case: &str, stage: &str, started: Instant) -> Instant {
    use std::io::Write as _;
    let now = Instant::now();
    let _ = writeln!(
        std::io::stderr().lock(),
        "CI E2E timing case={case} stage={stage} elapsed_ms={}",
        now.duration_since(started).as_millis()
    );
    now
}

async fn full_run(pv: bool) {
    let case = if pv { "private" } else { "public" };
    let total = Instant::now();
    let phase = total;
    let t =
        PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("e2e-{}-{pv}", std::process::id()));
    let _ = std::fs::remove_dir_all(&t);
    std::fs::create_dir_all(&t).unwrap();
    let rm = t.join("remotes");
    let fk = t.join("ghd");
    std::fs::create_dir_all(rm.join("o")).unwrap();
    std::fs::create_dir_all(&fk).unwrap();
    let seed = t.join("seed");
    std::fs::create_dir_all(seed.join("t")).unwrap();
    std::fs::write(seed.join("add.sh"), "add() { echo $(( $1 - $2 )); }\n").unwrap();
    std::fs::write(
        seed.join("t/run.sh"),
        "e=0\nfor f in t/*_test.sh; do bash \"$f\" || e=1; done\nexit $e\n",
    )
    .unwrap();
    std::fs::write(seed.join("t/zero_test.sh"), "source ./add.sh\n[ \"$(add 0 0)\" = 0 ] && echo 'ok 1 - zero' || { echo 'not ok 1 - zero'; exit 1; }\n").unwrap();
    sh(&seed, "git init -q -b main . && git -c user.name=t -c user.email=t@t add -A && git -c user.name=t -c user.email=t@t commit -q -m init");
    sh(
        &rm.join("o"),
        &format!(
            "git clone -q --bare \"{}\" r.git",
            seed.display().to_string().replace('\\', "/")
        ),
    );
    std::fs::write(fk.join("issues.json"), json!([{"number": 1, "title": "add subtracts instead of adding", "body": "`add 2 3` prints -1, expected 5.", "author": {"login": "someone"}, "updatedAt": "2026-01-01T00:00:00Z", "labels": [], "assignees": [], "url": "https://github.com/o/r/issues/1"}]).to_string()).unwrap();
    let td = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests");
    let gw = wrap(&t, "gh", &td.join("fake-gh.py"));
    let cw = wrap(&t, "claude", &td.join("fake-claude.py"));
    let gitw = wrap(&t, "git-f05", &td.join("fake-git-f05.py"));
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let data = t.join("data");
    let exe = env!("CARGO_BIN_EXE_apollo-office");
    let envs = [
        ("APOLLO_OFFICE_GH", gw.display().to_string()),
        ("APOLLO_OFFICE_CLAUDE", cw.display().to_string()),
        ("APOLLO_OFFICE_REMOTE", furl(&rm)),
        ("APOLLO_OFFICE_FAST", "1".into()),
        ("FAKE_GH_DIR", fk.display().to_string()),
        ("FAKE_GH_PRIVATE", if pv { "1".into() } else { "0".into() }),
        ("APOLLO_OFFICE_GIT", gitw.display().to_string()),
        ("FAKE_GH_FORK", if pv { "0".into() } else { "1".into() }),
        (
            "FAKE_GH_FAIL_RECEIPT_ONCE",
            if pv { "1".into() } else { "0".into() },
        ),
        (
            "FAKE_GH_FAIL_CREATION_RECEIPT",
            if pv { "1".into() } else { "0".into() },
        ),
    ];
    let spawn_server = || {
        K(Command::new(exe)
            .args([
                "--data",
                &data.display().to_string(),
                "--port",
                &port.to_string(),
                "--quiet",
            ])
            .envs(envs.iter().cloned())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap())
    };
    let mut server = spawn_server();
    let phase = e2e_timing(case, "fixture_setup", phase);
    let o = format!("http://127.0.0.1:{port}");
    let c = reqwest::Client::builder()
        // All fixture HTTP requests are loopback; never use a host proxy.
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(2))
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let started = Instant::now();
    loop {
        assert!(
            server.0.try_wait().unwrap().is_none(),
            "Apollo Office exited before becoming ready"
        );
        if let Ok(response) = c.get(format!("{o}/api/state")).send().await {
            assert_eq!(response.status().as_u16(), 401);
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "Apollo Office did not become ready"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let l = Command::new(exe)
        .args(["--data", &data.display().to_string(), "login-link"])
        .output()
        .unwrap();
    assert!(
        l.status.success(),
        "login-link command failed: {}",
        String::from_utf8_lossy(&l.stderr)
    );
    let l = String::from_utf8_lossy(&l.stdout)
        .lines()
        .find(|x| x.starts_with("http"))
        .unwrap()
        .trim()
        .to_string();
    let r = c.post(&l).header("origin", &o).send().await.unwrap();
    assert_eq!(r.status().as_u16(), 303);
    let ck = r
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let get = |p: &str| {
        let c = c.clone();
        let u = format!("{o}{p}");
        let ck = ck.clone();
        async move {
            c.get(u)
                .header("cookie", ck)
                .send()
                .await
                .unwrap()
                .json::<Value>()
                .await
                .unwrap()
        }
    };
    let post = |p: &str, b: Value| {
        let c = c.clone();
        let u = format!("{o}{p}");
        let ck = ck.clone();
        let o = o.clone();
        let fixture = fk.clone();
        let op = b["op"].as_str().unwrap_or("").to_string();
        let endpoint = p.to_string();
        async move {
            let started = Instant::now();
            c.post(u)
                .header("cookie", ck)
                .header("origin", o)
                .header("x-ao", "1")
                .json(&b)
                .send()
                .await
                .unwrap_or_else(|error| {
                    panic!(
                        "POST {endpoint} op={op} after {:?}: {error}; {}",
                        started.elapsed(),
                        repo_fixture_progress(&fixture)
                    )
                })
                .json::<Value>()
                .await
                .unwrap()
        }
    };
    assert_eq!(
        c.get(format!("{o}/api/state"))
            .send()
            .await
            .unwrap()
            .status()
            .as_u16(),
        401
    );
    assert_eq!(
        c.post(format!("{o}/api/act"))
            .header("cookie", &ck)
            .header("origin", "http://evil.example")
            .header("x-ao", "1")
            .json(&json!({"a": "pause", "on": true}))
            .send()
            .await
            .unwrap()
            .status()
            .as_u16(),
        403
    );
    let phase = e2e_timing(case, "readiness_auth", phase);
    let h = post(
        "/api/host",
        json!({"op": "set", "id": "local", "dk": false}),
    )
    .await;
    assert!(h["error"].is_string(), "direct mode must need confirmation");
    let h = post(
        "/api/host",
        json!({"op": "set", "id": "local", "dk": false, "raw": true, "ln": 1}),
    )
    .await;
    assert_eq!(h["ok"], true, "{h}");
    let a = post("/api/repo", json!({"op": "add", "full": "o/r"})).await;
    assert_eq!(a["full"], "o/r", "{a}");
    post(
        "/api/repo",
        json!({"op": "set", "full": "o/r", "ci": "bash t/run.sh", "hunt": false}),
    )
    .await;
    let phase = e2e_timing(case, "registration", phase);
    let t0 = Instant::now();
    let jid = loop {
        let s = get("/api/state").await;
        if let Some(j) = s["q"]
            .as_array()
            .unwrap()
            .iter()
            .find(|j| j["st"] == "approve")
        {
            break j["id"].as_i64().unwrap();
        }
        if let Some(j) = s["dn"]
            .as_array()
            .unwrap()
            .iter()
            .find(|j| j["st"] == "drop")
        {
            panic!("dropped: {j}\n{}", s["ev"]);
        }
        assert!(
            t0.elapsed() < Duration::from_secs(240),
            "no approval in time: {}",
            s["ev"]
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    };
    let j = get(&format!("/api/job?id={jid}")).await;
    let pb = j["pb"].as_str().unwrap();
    assert!(pb.starts_with("Fixes #1"), "{pb}");
    assert!(
        pb.contains("`adds two numbers`: fails on `main` without the fix"),
        "{pb}"
    );
    assert!(pb.contains("`bash t/run.sh` passes."), "{pb}");
    assert!(pb.contains("Generated with AI by [ApolloOffice]"), "{pb}");
    assert!(
        j["df"]
            .as_str()
            .unwrap()
            .contains("+add() { echo $(( $1 + $2 )); }"),
        "{}",
        j["df"]
    );
    let phase = e2e_timing(case, "pipeline_to_approval", phase);
    let r = post(
        "/api/act",
        json!({"a": "approve", "id": jid, "pt": "Make add sum its arguments"}),
    )
    .await;
    assert!(r["error"].is_null(), "{r}");
    // Concurrent network probes can defer submission with 30/60/120s
    // backoffs. Private fixtures also inject a receipt failure and may
    // need the next 240s retry. Keep bounded deadlines and all assertions.
    let submission_timeout = Duration::from_secs(if pv { 540 } else { 300 });
    let t0 = Instant::now();
    // Read through a separate SQLite connection: the candidate intent must
    // be durable before the fixture releases the original push process.
    let read_job = || -> (String, Value) {
        let db = rusqlite::Connection::open_with_flags(
            data.join("office.db"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        db.busy_timeout(Duration::from_secs(2)).unwrap();
        let (state, raw): (String, String) = db
            .query_row("select st,d from jobs where id=?", [jid], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap();
        (state, serde_json::from_str(&raw).unwrap())
    };
    let interrupted_intent = if !pv {
        while !fk.join("push-receipt-fault").is_file() {
            assert!(server.0.try_wait().unwrap().is_none());
            assert!(
                t0.elapsed() < submission_timeout,
                "push was never dispatched"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let (state, before) = read_job();
        assert_eq!(state, "submit");
        assert_eq!(before["ap"], true);
        assert!(before["published_sha"].is_null());
        let intent = before["fix_push_intent"].clone();
        assert_eq!(intent["publication"]["job"], jid);
        assert_eq!(intent["publication"]["head"], "tester/r");
        let branch = intent["publication"]["branch"].as_str().unwrap();
        let head = Command::new("git")
            .args([
                "--git-dir",
                &rm.join("tester/r.git").display().to_string(),
                "rev-parse",
                &format!("refs/heads/{branch}"),
            ])
            .output()
            .unwrap();
        assert!(head.status.success());
        assert_eq!(
            intent["publication"]["head_sha"],
            String::from_utf8_lossy(&head.stdout).trim()
        );
        assert!(!fk.join("prs.json").is_file());
        assert!(!fk.join("push-receipt-released").exists());
        // Child::kill is SIGKILL on Unix and TerminateProcess on Windows.
        // No graceful shutdown or persisted result may precede the restart.
        server.0.kill().unwrap();
        assert!(!server.0.wait().unwrap().success());
        let (state, after) = read_job();
        assert_eq!(state, "submit");
        assert_eq!(after["fix_push_intent"], intent);
        assert_eq!(after["ap"], true);
        assert!(after["published_sha"].is_null());
        std::fs::write(fk.join("push-receipt-released"), "").unwrap();
        assert!(!fk.join("push-receipt-gate-timed-out").exists());
        server = spawn_server();
        let restarted = Instant::now();
        loop {
            assert!(server.0.try_wait().unwrap().is_none());
            if let Ok(response) = c
                .get(format!("{o}/api/state"))
                .header("cookie", &ck)
                .send()
                .await
            {
                assert_eq!(response.status().as_u16(), 200);
                break;
            }
            assert!(restarted.elapsed() < Duration::from_secs(30));
            assert!(t0.elapsed() < submission_timeout);
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Some(intent)
    } else {
        None
    };
    loop {
        let s = get("/api/state").await;
        if let Some(x) = s["dn"].as_array().unwrap().iter().find(|x| x["id"] == jid) {
            assert_eq!(x["st"], "done", "{x}\n{}", s["ev"]);
            break;
        }
        assert!(
            t0.elapsed() < submission_timeout,
            "not submitted: {}",
            s["ev"]
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let phase = e2e_timing(case, "submission_and_recovery", phase);
    let ps: Value =
        serde_json::from_str(&std::fs::read_to_string(fk.join("prs.json")).unwrap()).unwrap();
    assert_eq!(ps.as_array().unwrap().len(), 1);
    let calls: Vec<Vec<String>> = std::fs::read_dir(fk.join("calls"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .map(|path| {
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap_or_else(|error| {
                panic!("invalid CLI call record {}: {error}", path.display())
            })
        })
        .collect();
    assert_eq!(
        calls
            .iter()
            .filter(|args| args.starts_with(&["pr".into(), "create".into()]))
            .count(),
        1,
        "retry must not create another PR"
    );
    if pv {
        let creation_fault: Value = serde_json::from_str(
            &std::fs::read_to_string(fk.join("creation-receipt-fault.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(creation_fault["number"], 100);
        assert!(
            std::fs::read_dir(fk.join("creation-recovery-inventories"))
                .unwrap()
                .count()
                >= 2,
            "lost creation response must be reconciled by two subsequent inventories"
        );
        let fault: Value =
            serde_json::from_str(&std::fs::read_to_string(fk.join("receipt-fault.json")).unwrap())
                .unwrap();
        assert_eq!(fault["main_advanced"], true);
        assert!(
            calls
                .iter()
                .filter(|args| args.starts_with(&["api".into(), "repos/o/r/pulls/100".into()]))
                .count()
                >= 2,
            "recovery must verify the original PR again"
        );
    }
    if !pv {
        assert_eq!(
            calls
                .iter()
                .filter(|args| args.starts_with(&[
                    "api".into(),
                    "-X".into(),
                    "POST".into(),
                    "repos/o/r/forks".into(),
                ]))
                .count(),
            1,
            "fork creation must not be replayed"
        );
        assert!(fk.join("fork-receipt-fault.json").is_file());
        assert_eq!(
            std::fs::read_dir(fk.join("push-dispatches"))
                .unwrap()
                .count(),
            1,
            "push must not be dispatched twice, even if a retry would be a no-op"
        );
        assert!(fk.join("push-receipt-fault").is_file());
        assert!(fk.join("push-observation-fault").is_file());
        assert!(fk.join("push-recovery-observed").is_file());
        assert!(!fk.join("push-receipt-gate-timed-out").exists());
        let (state, finished) = read_job();
        assert_eq!(state, "done");
        assert_eq!(finished["ap"], true);
        let original = interrupted_intent.as_ref().unwrap();
        assert_eq!(
            finished["published_sha"],
            original["publication"]["head_sha"]
        );
        let db = rusqlite::Connection::open_with_flags(
            data.join("office.db"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let jobs: i64 = db
            .query_row(
                "select count(*) from jobs where repo='o/r' and kind='fix' and num=1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(jobs, 1, "restart must not queue a duplicate fix");
    }
    assert_eq!(ps[0]["head_repo"], if pv { "o/r" } else { "tester/r" });
    assert_eq!(ps[0]["base"], "main");
    assert_eq!(ps[0]["title"], "Make add sum its arguments");
    let submitted_body = ps[0]["body"].as_str().unwrap();
    assert!(submitted_body.starts_with("Fixes #1"), "{submitted_body}");
    assert!(submitted_body.contains("\n\n"), "{submitted_body}");
    assert!(
        submitted_body.contains("`bash t/run.sh` passes."),
        "{submitted_body}"
    );
    let br = ps[0]["head"].as_str().unwrap().to_string();
    assert!(br.starts_with("fix/1-"), "{br}");
    let published = rm.join(if pv { "o/r.git" } else { "tester/r.git" });
    if !pv {
        let source_branch = Command::new("git")
            .args([
                "--git-dir",
                &rm.join("o/r.git").display().to_string(),
                "show-ref",
                "--verify",
                "--quiet",
                &format!("refs/heads/{br}"),
            ])
            .status()
            .unwrap();
        assert_eq!(source_branch.code(), Some(1), "source must not be pushed");
    }
    let o = Command::new("git")
        .args([
            "--git-dir",
            &published.display().to_string(),
            "log",
            "-1",
            "--format=%B",
            &br,
        ])
        .output()
        .unwrap();
    let m = String::from_utf8_lossy(&o.stdout).to_string();
    assert!(
        m.starts_with("fix: Make add sum its arguments\n\nFixes #1"),
        "{m}"
    );
    assert!(
        m.contains("Co-Authored-By: Claude Sonnet 5.5 <noreply@anthropic.com>"),
        "{m}"
    );
    assert!(
        m.contains("Co-Authored-By: Claude Haiku 5.5 <noreply@anthropic.com>"),
        "{m}"
    );
    let o = Command::new("git")
        .args([
            "--git-dir",
            &published.display().to_string(),
            "show",
            &format!("{br}:add.sh"),
        ])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&o.stdout).contains("$1 + $2"));
    let s = get("/api/state").await;
    assert_eq!(s["pr"][0]["num"], 100);
    e2e_timing(case, "verification", phase);
    e2e_timing(case, "total", total);
}
