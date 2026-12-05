use crate::app::{App, Ax};
use crate::pa;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

#[derive(Debug, Clone, Default)]
pub struct Out {
    pub c: i32,
    pub o: String,
    pub e: String,
}

impl Out {
    pub fn all(&self) -> String {
        format!("{}{}", self.o, self.e)
    }
}

const MAXO: usize = 400_000;

pub fn which(n: &str) -> Option<PathBuf> {
    let ex: Vec<String> = if cfg!(windows) {
        vec![".exe".into(), ".cmd".into(), ".bat".into(), "".into()]
    } else {
        vec!["".into()]
    };
    let mut ps: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    if let Some(h) = dirs::home_dir() {
        ps.push(h.join(".local/bin"));
        ps.push(h.join(".claude/local"));
    }
    if !cfg!(windows) {
        ps.push("/opt/homebrew/bin".into());
        ps.push("/usr/local/bin".into());
    }
    for d in ps {
        for e in &ex {
            let f = d.join(format!("{n}{e}"));
            if f.is_file() {
                return Some(f);
            }
        }
    }
    None
}

pub fn tool(n: &str) -> String {
    let k = format!("APOLLO_OFFICE_{}", n.to_uppercase());
    if let Ok(v) = std::env::var(&k) {
        if !v.is_empty() {
            return v;
        }
    }
    which(n)
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| n.to_string())
}

pub fn bash() -> String {
    if let Ok(v) = std::env::var("APOLLO_OFFICE_BASH") {
        return v;
    }
    if cfg!(windows) {
        if let Some(g) = which("git") {
            for r in [
                g.parent().and_then(|p| p.parent()),
                g.parent().and_then(|p| p.parent()).and_then(|p| p.parent()),
            ]
            .into_iter()
            .flatten()
            {
                let b = r.join("bin").join("bash.exe");
                if b.is_file() {
                    return b.display().to_string();
                }
            }
        }
        for c in [
            r"C:\Program Files\Git\bin\bash.exe",
            r"C:\Program Files (x86)\Git\bin\bash.exe",
        ] {
            if Path::new(c).is_file() {
                return c.into();
            }
        }
    }
    "bash".into()
}

pub fn cmd(p: &str, a: &[String]) -> tokio::process::Command {
    // Invoke batch files directly too. Rust's Windows Command implementation
    // escapes batch arguments; manually calling cmd /C bypasses that handling.
    let mut c = tokio::process::Command::new(p);
    c.args(a);
    #[cfg(windows)]
    {
        c.creation_flags(0x08000000);
    }
    #[cfg(unix)]
    {
        c.process_group(0);
    }
    c
}

pub fn kill(pid: u32) {
    #[cfg(unix)]
    unsafe {
        libc::kill(-(pid as i32), libc::SIGKILL);
        libc::kill(pid as i32, libc::SIGKILL);
    }
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("taskkill")
            .args(["/T", "/F", "/PID", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

pub struct Rq<'a> {
    pub i: Option<String>,
    pub t: u64,
    pub env: Vec<(String, String)>,
    pub rm: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub ln: Option<&'a (dyn Fn(&str) + Send + Sync)>,
    pub keep: bool,
    pub strip_provider_secrets: bool,
    pub strip_worker_secrets: bool,
}

impl<'a> Default for Rq<'a> {
    fn default() -> Self {
        Rq {
            i: None,
            t: 120,
            env: vec![],
            rm: vec![],
            cwd: None,
            ln: None,
            keep: false,
            strip_provider_secrets: false,
            strip_worker_secrets: false,
        }
    }
}

fn worker_secret(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    matches!(
        name.as_str(),
        "GH_TOKEN"
            | "GITHUB_TOKEN"
            | "GH_ENTERPRISE_TOKEN"
            | "GITHUB_ENTERPRISE_TOKEN"
            | "SSH_AUTH_SOCK"
            | "SSH_AGENT_PID"
            | "GIT_ASKPASS"
            | "SSH_ASKPASS"
            | "AWS_ACCESS_KEY_ID"
            | "AWS_SECRET_ACCESS_KEY"
            | "AWS_SESSION_TOKEN"
            | "AZURE_CLIENT_SECRET"
            | "GOOGLE_APPLICATION_CREDENTIALS"
            | "NPM_TOKEN"
            | "NODE_AUTH_TOKEN"
            | "CARGO_REGISTRY_TOKEN"
            | "DOCKER_AUTH_CONFIG"
            | "DATABASE_URL"
            | "SUPABASE_SERVICE_ROLE_KEY"
            | "GIT_SSH_COMMAND"
            | "GIT_SSH"
            | "GIT_CONFIG"
            | "GIT_CONFIG_GLOBAL"
            | "GIT_CONFIG_SYSTEM"
            | "AWS_SECURITY_TOKEN"
            | "AZURE_STORAGE_CONNECTION_STRING"
            | "GOOGLE_CREDENTIALS"
            | "CLOUDSDK_AUTH_ACCESS_TOKEN"
            | "DOCKER_CONFIG"
            | "KUBECONFIG"
    ) || name.starts_with("GIT_CONFIG_")
        || name.starts_with("CARGO_REGISTRIES_") && name.ends_with("_TOKEN")
        || name.starts_with("MIGRATION_PROVIDER_")
        || name.ends_with("_API_KEY")
        || name.ends_with("_ACCESS_TOKEN")
        || name.ends_with("_AUTH_TOKEN")
        || name.ends_with("_CLIENT_SECRET")
        || name.ends_with("_SECRET_KEY")
        || name.ends_with("_PRIVATE_KEY")
}

pub async fn run(p: &str, a: &[String], r: Rq<'_>) -> Out {
    run_with_spawn(p, a, r).await.0
}

// The boolean is set only by a successful OS spawn, never inferred from stderr.
pub(crate) async fn run_with_spawn(p: &str, a: &[String], r: Rq<'_>) -> (Out, bool) {
    let mut c = cmd(p, a);
    c.stdin(if r.i.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);
    // Worker code and subscription-only calls must not inherit provider secrets.
    if r.strip_provider_secrets {
        for (k, _) in std::env::vars_os() {
            let name = k.to_string_lossy();
            if name.ends_with("_API_KEY")
                || name.starts_with("MIGRATION_PROVIDER_")
                || name == "ANTHROPIC_AUTH_TOKEN"
            {
                c.env_remove(&k);
            }
        }
    }
    if r.strip_worker_secrets {
        for (k, _) in std::env::vars_os() {
            if worker_secret(&k.to_string_lossy()) {
                c.env_remove(&k);
            }
        }
    }
    for k in &r.rm {
        c.env_remove(k);
    }
    for (k, v) in &r.env {
        if !r.strip_worker_secrets || !worker_secret(k) {
            c.env(k, v);
        }
    }
    if let Some(d) = &r.cwd {
        c.current_dir(d);
    }
    let mut ch = match c.spawn() {
        Ok(x) => x,
        Err(e) => {
            return (
                Out {
                    c: -1,
                    o: String::new(),
                    e: format!("{p}: {e}"),
                },
                false,
            );
        }
    };
    let pid = ch.id().unwrap_or(0);
    #[cfg(unix)]
    struct ProcessGroup(u32);
    #[cfg(unix)]
    impl Drop for ProcessGroup {
        fn drop(&mut self) {
            if self.0 > 0 {
                kill(self.0);
            }
        }
    }
    #[cfg(unix)]
    let mut process_group = ProcessGroup(pid);
    if let (Some(i), Some(mut si)) = (r.i.clone(), ch.stdin.take()) {
        tokio::spawn(async move {
            let _ = si.write_all(i.as_bytes()).await;
            let _ = si.shutdown().await;
        });
    }
    let so = ch.stdout.take().unwrap();
    let mut se = ch.stderr.take().unwrap();
    let ln = r.ln;
    let kp = r.keep;
    let rd = async move {
        let mut o = String::new();
        let mut l = BufReader::new(so);
        let mut b = Vec::new();
        loop {
            b.clear();
            match l.read_until(b'\n', &mut b).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let s = String::from_utf8_lossy(&b);
                    if let Some(f) = ln {
                        f(s.trim_end());
                    }
                    o.push_str(&s);
                    if !kp && o.len() > MAXO * 2 {
                        let mut k = o.len() - MAXO;
                        while !o.is_char_boundary(k) {
                            k += 1;
                        }
                        o = o.split_off(k);
                    }
                }
            }
        }
        o
    };
    let re = async move {
        let mut b = Vec::new();
        let _ = se.read_to_end(&mut b).await;
        last(&String::from_utf8_lossy(&b), MAXO)
    };
    let w = async {
        let (o, e) = tokio::join!(rd, re);
        let st = ch.wait().await;
        (o, e, st)
    };
    let result = match tokio::time::timeout(Duration::from_secs(r.t), w).await {
        Ok((o, e, st)) => {
            #[cfg(unix)]
            {
                process_group.0 = 0;
            }
            Out {
                c: st.ok().and_then(|s| s.code()).unwrap_or(-1),
                o: if kp { o } else { tail(&o) },
                e,
            }
        }
        Err(_) => {
            kill(pid);
            Out {
                c: -1,
                o: String::new(),
                e: format!("timeout after {} s", r.t),
            }
        }
    };
    (result, true)
}

fn tail(s: &str) -> String {
    if s.len() <= MAXO {
        return s.to_string();
    }
    let mut i = s.len() - MAXO;
    while !s.is_char_boundary(i) {
        i += 1;
    }
    s[i..].to_string()
}

pub fn head(s: &str, n: usize) -> String {
    if s.len() <= n {
        return s.to_string();
    }
    let mut i = n;
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    s[..i].to_string()
}

/// Keep both ends of an oversized tool result; failures and exit markers are at the end.
pub fn clip(s: &str, n: usize) -> String {
    if s.len() <= n {
        return s.to_string();
    }
    let h = head(s, n / 3);
    let t = last(s, n - h.len());
    format!(
        "{h}\n…[{} bytes omitted]…\n{t}",
        s.len() - h.len() - t.len()
    )
}

pub fn last(s: &str, n: usize) -> String {
    if s.len() <= n {
        return s.to_string();
    }
    let mut i = s.len() - n;
    while !s.is_char_boundary(i) {
        i += 1;
    }
    s[i..].to_string()
}

pub fn q(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Ho {
    pub id: String,
    pub ssh: String,
    pub dk: bool,
    pub ln: i64,
    pub ci: i64,
    pub gb: i64,
    pub on: bool,
    pub no: Vec<String>,
    pub cpu: i64,
}

impl Ho {
    pub fn skips(&self, repo: &str) -> bool {
        let r = repo.to_lowercase();
        let n = r.rsplit('/').next().unwrap_or(&r).to_string();
        self.no.iter().any(|x| *x == r || *x == n)
    }

    fn of(v: &Value) -> Ho {
        Ho {
            id: v["id"].as_str().unwrap_or("").into(),
            ssh: v["ssh"].as_str().unwrap_or("").into(),
            dk: v["dk"].as_i64().unwrap_or(0) == 1,
            ln: v["ln"].as_i64().unwrap_or(1).clamp(1, 8),
            ci: v["ci"].as_i64().unwrap_or(1).clamp(1, 8),
            gb: v["gb"].as_i64().unwrap_or(50).max(5),
            on: v["on_"].as_i64().unwrap_or(1) == 1,
            no: v["no"]
                .as_str()
                .unwrap_or("")
                .split([',', ' '])
                .map(|x| x.trim().to_lowercase())
                .filter(|x| !x.is_empty())
                .collect(),
            cpu: v["cpu"].as_i64().unwrap_or(0).max(0),
        }
    }

    fn try_of(v: &Value) -> rusqlite::Result<Ho> {
        let invalid = || rusqlite::Error::InvalidQuery;
        let id = v
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(invalid)?
            .to_string();
        let ssh = v
            .get("ssh")
            .and_then(Value::as_str)
            .ok_or_else(invalid)?
            .to_string();
        let flag = |key| match v.get(key).and_then(Value::as_i64) {
            Some(0) => Ok(false),
            Some(1) => Ok(true),
            _ => Err(invalid()),
        };
        let bounded_int = |key, min, max| match v.get(key).and_then(Value::as_i64) {
            Some(value) if (min..=max).contains(&value) => Ok(value),
            _ => Err(invalid()),
        };
        let no = v
            .get("no")
            .and_then(Value::as_str)
            .ok_or_else(invalid)?
            .split([',', ' '])
            .map(|value| value.trim().to_lowercase())
            .filter(|value| !value.is_empty())
            .collect();
        let cpu = v
            .get("cpu")
            .and_then(Value::as_i64)
            .filter(|cpu| *cpu >= 0)
            .ok_or_else(invalid)?;

        Ok(Ho {
            id,
            ssh,
            dk: flag("dk")?,
            ln: bounded_int("ln", 1, 8)?,
            ci: bounded_int("ci", 1, 8)?,
            gb: bounded_int("gb", 5, i64::MAX)?,
            on: flag("on_")?,
            no,
            cpu,
        })
    }
}

pub fn hosts(a: &App) -> Vec<Ho> {
    a.db.all("select * from hs order by id='local' desc, id", pa![])
        .iter()
        .map(Ho::of)
        .collect()
}

pub fn try_hosts(a: &App) -> rusqlite::Result<Vec<Ho>> {
    let rows =
        a.db.try_all("select * from hs order by id='local' desc, id", pa![])?;
    let mut ids = std::collections::HashSet::with_capacity(rows.len());
    let mut hosts = Vec::with_capacity(rows.len());
    for row in rows {
        let host = Ho::try_of(&row)?;
        if !ids.insert(host.id.clone()) {
            return Err(rusqlite::Error::InvalidQuery);
        }
        hosts.push(host);
    }
    Ok(hosts)
}

pub fn try_ho(a: &App, id: &str) -> rusqlite::Result<Option<Ho>> {
    let rows =
        a.db.try_all("select * from hs where id=?", pa![id.to_string()])?;
    match rows.as_slice() {
        [] => Ok(None),
        [row] => {
            let host = Ho::try_of(row)?;
            if host.id != id {
                return Err(rusqlite::Error::InvalidQuery);
            }
            Ok(Some(host))
        }
        _ => Err(rusqlite::Error::InvalidQuery),
    }
}

pub fn ho(a: &App, id: &str) -> Option<Ho> {
    a.db.one("select * from hs where id=?", pa![id.to_string()])
        .map(|v| Ho::of(&v))
}

/// Execution container name. Override it when multiple Apollo Office instances
/// share a Docker daemon so each instance gets its own worker and volumes.
pub fn ct() -> String {
    let configured = std::env::var("APOLLO_OFFICE_CONTAINER").ok();
    match configured {
        None => "apollo-office".into(),
        Some(name)
            if !name.is_empty()
                && name.len() <= 128
                && name.as_bytes()[0].is_ascii_alphanumeric()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-')) =>
        {
            name
        }
        // An invalid override must not silently fall back to the official
        // container, which could defeat per-instance isolation.
        Some(_) => "apollo-office-invalid-container".into(),
    }
}
pub fn im() -> String {
    use sha2::{Digest, Sha256};
    format!(
        "apollo-office-build:{}",
        &hex::encode(Sha256::digest(DF.as_bytes()))[..10]
    )
}

pub fn bp(p: &Path) -> String {
    let s = p.display().to_string();
    if cfg!(windows) {
        let s = s.replace('\\', "/");
        if s.len() > 2 && s.as_bytes()[1] == b':' {
            return format!("/{}{}", s[..1].to_lowercase(), &s[2..]);
        }
        return s;
    }
    s
}

pub fn hb(a: &App, h: &Ho) -> String {
    if h.dk {
        "/work".into()
    } else if h.ssh.is_empty() {
        bp(&a.dd.join("work"))
    } else {
        "$HOME/.apollo-office/work".into()
    }
}

pub fn hbid(a: &App, h: &str) -> String {
    ho(a, h)
        .map(|x| hb(a, &x))
        .unwrap_or_else(|| "/work".into())
}

pub const PRE: &str = "ulimit -n 10240 2>/dev/null; export PATH=\"$HOME/.cargo/bin:$HOME/.local/bin:$HOME/go/bin:/usr/local/go/bin:/opt/homebrew/bin:/usr/local/bin:$PATH\" CARGO_TERM_COLOR=never NO_COLOR=1 CI=1 GIT_TERMINAL_PROMPT=0 CARGO_PROFILE_DEV_DEBUG=line-tables-only CARGO_PROFILE_TEST_DEBUG=line-tables-only CARGO_PROFILE_RELEASE_LTO=off CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 CARGO_PROFILE_BENCH_LTO=off; _ao_has_gnu_timeout() { local version; command -v timeout >/dev/null 2>&1 && version=$(timeout --version 2>/dev/null) && [[ ${version%%$'\\n'*} == *coreutils* ]]; }; to() { s=$1; shift; if _ao_has_gnu_timeout; then timeout -k 10 \"$s\" \"$@\"; else \"$@\"; fi; }\n";

// Only the inner worker shell activates fnm; the outer npm cleanup trap is independent.
const NODE_PRE: &str = r#"if [ "${APOLLO_OFFICE_FNM:-}" = 1 ] && command -v fnm >/dev/null 2>&1; then
  _ao_fnm_env=$(fnm env --shell bash --resolve-engines --version-file-strategy recursive) && {
    eval "$_ao_fnm_env"
    _ao_fnm_link=${FNM_MULTISHELL_PATH:-}
    trap 'if [ -L "$_ao_fnm_link" ]; then rm -f -- "$_ao_fnm_link"; fi' EXIT
    _ao_node() {
      local d=$PWD
      while :; do
        if [ -f "$d/.nvmrc" ] || [ -f "$d/.node-version" ] || { [ -f "$d/package.json" ] && python3 -c 'import json,sys; e=json.load(open(sys.argv[1],encoding="utf-8")).get("engines",{}); sys.exit(0 if isinstance(e,dict) and isinstance(e.get("node"),str) and e["node"].strip() else 1)' "$d/package.json" >/dev/null 2>&1; }; then
          fnm use --silent-if-unchanged >/dev/null 2>&1 || fnm use --silent-if-unchanged system >/dev/null 2>&1
          break
        fi
        if [ "$d" = / ]; then fnm use --silent-if-unchanged system >/dev/null 2>&1; break; fi
        d=${d%/*}; d=${d:-/}
      done
      hash -r
    }
    cd() { builtin cd "$@" || return $?; _ao_node || true; }
    _ao_node || true
  }
fi
"#;

fn sshv(h: &Ho) -> Vec<String> {
    let mut v: Vec<String> = vec![
        "-o".into(),
        "ConnectTimeout=15".into(),
        "-o".into(),
        "ServerAliveInterval=15".into(),
        "-o".into(),
        "ServerAliveCountMax=4".into(),
        "-o".into(),
        "BatchMode=yes".into(),
        "-o".into(),
        "ForwardAgent=no".into(),
        "-o".into(),
        "ForwardX11=no".into(),
        "-o".into(),
        "ClearAllForwardings=yes".into(),
    ];
    if cfg!(unix) {
        if let Some(d) = std::env::var_os("APOLLO_OFFICE_SSH_CONTROL_DIR")
            .map(PathBuf::from)
            .or_else(dirs::home_dir)
        {
            v.extend([
                "-o".into(),
                "ControlMaster=auto".into(),
                "-o".into(),
                format!("ControlPath={}/.ssh/cm-ao-%r@%h:%p", d.display()),
                "-o".into(),
                "ControlPersist=10m".into(),
            ]);
        }
    }
    v.push("--".into());
    v.push(h.ssh.clone());
    v
}

fn jobs(a: &App, h: &Ho) -> String {
    let c =
        a.db.kg(&format!("cpu:{}", h.id))
            .as_i64()
            .filter(|_| h.dk)
            .unwrap_or(0);
    if c <= 0 {
        return String::new();
    }
    let j = (c / h.ln.max(1)).max(1);
    format!("export CARGO_BUILD_JOBS={j} RUST_TEST_THREADS={j} MAKEFLAGS=-j{j} CMAKE_BUILD_PARALLEL_LEVEL={j}\nrenice -n 19 $$ >/dev/null 2>&1; ionice -c 3 -p $$ >/dev/null 2>&1\n")
}

pub async fn hraw(h: &Ho, s: &str, t: u64) -> Out {
    let i = format!("{PRE}{s}");
    if h.ssh.is_empty() {
        run(
            &bash(),
            &["-s".into()],
            Rq {
                i: Some(i),
                t,
                strip_provider_secrets: true,
                strip_worker_secrets: true,
                ..Default::default()
            },
        )
        .await
    } else {
        let mut v = sshv(h);
        v.extend(["bash".into(), "-s".into()]);
        run(
            &tool("ssh"),
            &v,
            Rq {
                i: Some(i),
                t,
                strip_provider_secrets: true,
                ..Default::default()
            },
        )
        .await
    }
}

pub async fn hxl(
    a: &App,
    id: &str,
    s: &str,
    t: u64,
    ln: Option<&(dyn Fn(&str) + Send + Sync)>,
) -> Out {
    hxo(a, id, s, t, ln, false, true).await
}

pub async fn hxk(a: &App, id: &str, s: &str, t: u64) -> Out {
    hxo(a, id, s, t, None, true, true).await
}

async fn hxo(
    a: &App,
    id: &str,
    s: &str,
    t: u64,
    ln: Option<&(dyn Fn(&str) + Send + Sync)>,
    keep: bool,
    isolate_npm: bool,
) -> Out {
    let Some(h) = ho(a, id) else {
        return Out {
            c: -1,
            o: String::new(),
            e: format!("machine {id} is gone"),
        };
    };
    // Stream even large git bundles through stdin; never place a script in argv.
    // GNU timeout runs on compatible workers; the outer process watchdog remains
    // active everywhere, including Windows/macOS without GNU coreutils timeout.
    let boundary = format!("APOLLO_JOB_{}", hex::encode(rand::random::<[u8; 16]>()));
    let inner = if h.dk { "" } else { "exec " };
    let body = format!(
        "if _ao_has_gnu_timeout; then {inner}timeout -k 5 {t}s bash -s; else {inner}bash -s; fi <<'{boundary}'\n{PRE}{NODE_PRE}{s}\n{boundary}\n"
    );
    // Separate npm exec/npx installations for each command. Only content-
    // addressed downloads are shared; the wrapper removes its private cache.
    let npm_env = if h.dk && isolate_npm {
        isolated_npm_cache_setup(NPM_DOWNLOAD_CACHE_DIR)
    } else {
        String::new()
    };
    let i = format!("{PRE}{}{npm_env}{body}", jobs(a, &h));
    let mut command: Vec<String> = if h.dk {
        vec!["docker".into(), "exec".into(), "-i".into(), ct()]
    } else {
        vec![]
    };
    command.extend(["bash".into(), "-s".into()]);
    let (p, v) = if h.ssh.is_empty() {
        let program = command.remove(0);
        (
            if program == "bash" {
                bash()
            } else {
                tool(&program)
            },
            command,
        )
    } else {
        let mut args = sshv(&h);
        args.extend(command);
        (tool("ssh"), args)
    };
    let r = run(
        &p,
        &v,
        Rq {
            i: Some(i),
            t,
            ln,
            keep,
            strip_provider_secrets: true,
            strip_worker_secrets: h.ssh.is_empty(),
            ..Default::default()
        },
    )
    .await;
    if h.dk && r.c != 0 && (r.e.contains("is not running") || r.e.contains("No such container")) {
        a.lv.lock().unwrap().o.net.insert(id.into(), false);
    }
    r
}

pub async fn hx(a: &App, id: &str, s: &str, t: u64) -> Out {
    hxl(a, id, s, t, None).await
}

/// Trusted disk-recovery command: avoids allocating another npm execution root
/// when the disk is already full. Never use this for repository-controlled code.
pub async fn hx_maintenance(a: &App, id: &str, s: &str, t: u64) -> Out {
    hxo(a, id, s, t, None, false, false).await
}

pub const DF: &str = r#"FROM rust:1-trixie
RUN apt-get update && apt-get install -y --no-install-recommends \
    pkg-config libssl-dev clang cmake git curl ca-certificates procps xz-utils unzip libxdo-dev mesa-vulkan-drivers \
    python3 python3-pip python3-venv python3-dev golang-go \
    libasound2-dev libfontconfig1-dev libfreetype-dev libgl1-mesa-dev libgtk-3-dev libwayland-dev \
    libx11-dev libxcursor-dev libxi-dev libxkbcommon-dev libxrandr-dev libudev-dev xvfb \
    && rm -rf /var/lib/apt/lists/*
RUN set -eux; \
    case "$(dpkg --print-architecture)" in \
        amd64) node_arch=x64; node_sha256=4f2b175a6d53a5c617a80dba2676238a0688cef28c6da4eba35c7d844e66fcfb ;; \
        arm64) node_arch=arm64; node_sha256=6e51a2ada00f0011cc266f65d98922b403d7ad88f809ca2aa615a5fe1ce6e86c ;; \
        ppc64el) node_arch=ppc64le; node_sha256=c4b446699171f64763304a0bc6fb972b0fb4acb1de5358e52b4c52a95883593a ;; \
        s390x) node_arch=s390x; node_sha256=b5dbeb563ffb81946478fd765ae92efc21117e410e4e9b7d966bf59b00cee55d ;; \
        *) echo "Unsupported Node.js worker architecture: $(dpkg --print-architecture)" >&2; exit 1 ;; \
    esac; \
    curl -fsSL "https://nodejs.org/dist/v24.22.3/node-v24.22.3-linux-${node_arch}.tar.xz" -o /tmp/node.tar.xz; \
    printf '%s  %s\n' "$node_sha256" /tmp/node.tar.xz | sha256sum -c -; \
    tar -xJf /tmp/node.tar.xz --strip-components=1 -C /usr/local; \
    rm -f /tmp/node.tar.xz; \
    test "$(node --version)" = v24.22.3; \
    npm install --global npm@12.2.0; \
    test "$(npm --version)" = 12.2.0
# Pin and verify fnm without changing the existing pinned Node/npm toolchain.
RUN set -eu; \
    case "$(dpkg --print-architecture)" in \
      amd64) asset=fnm-linux.zip; checksum=7807664f39d39fc518da1c35ba0181e4b3267603c4b1dedeb4b5fc6ae440a224 ;; \
      arm64) asset=fnm-arm64.zip; checksum=4eaff58b2c5bf30d0934027572dd0b5bbb60d2a1af309230b53662d4b1d45599 ;; \
      *) echo "fnm unavailable on this architecture; retaining pinned system Node"; exit 0 ;; \
    esac; \
    url="https://github.com/Schniz/fnm/releases/download/v1.39.0/$asset"; \
    if http=$(curl --fail --location --retry 3 --retry-max-time 120 --connect-timeout 10 --max-time 60 --silent --show-error --write-out '%{http_code}' "$url" -o /tmp/fnm.zip); then :; \
    else rc=$?; \
      if [ "$rc" = 22 ] && [ "$http" = 618 ]; then \
        rm -f /tmp/fnm.zip; \
        echo 'APOLLO_FNM_REFRESH_618' >&2; \
        if http=$(curl --fail --location --silent --show-error --connect-timeout 10 --max-time 60 --header 'Cache-Control: no-cache' --write-out '%{http_code}' "$url?apollo_refresh=$(date +%s%N)" -o /tmp/fnm.zip); then rc=0; else rc=$?; fi; \
      fi; \
      if [ "$rc" != 0 ]; then printf 'APOLLO_FNM_DOWNLOAD_FAILED curl=%s http=%s\n' "$rc" "$http" >&2; exit "$rc"; fi; \
    fi; \
    if ! echo "$checksum  /tmp/fnm.zip" | sha256sum --check --status; then echo 'APOLLO_FNM_CHECKSUM_FAILED' >&2; exit 1; fi; \
    unzip -j /tmp/fnm.zip fnm -d /usr/local/bin; \
    chmod 755 /usr/local/bin/fnm; \
    rm /tmp/fnm.zip; \
    fnm --version
ENV FNM_DIR=/opt/apollo-fnm APOLLO_OFFICE_FNM=1
RUN rustup component add rustfmt clippy && rustup target add wasm32-unknown-unknown && npm install -g pnpm yarn && pip3 install --break-system-packages pytest
ENV CARGO_TERM_COLOR=never CARGO_INCREMENTAL=0 PIP_BREAK_SYSTEM_PACKAGES=1
WORKDIR /work
"#;

/// Only verified npm download blobs persist in this new named volume.
/// The old volume may contain _npx executables and is deliberately not reused.
pub const NPM_DOWNLOAD_CACHE_DIR: &str = "/var/cache/apollo-npm";

/// Give every Docker job invocation its own npm executable-installation cache.
/// The shared volume stores only npm's content-addressed tarballs. The wrapper
/// is deliberately retained as a parent process so EXIT cleanup runs even if
/// a nested command or coreutils timeout returns a non-zero status.
fn isolated_npm_cache_setup(download_cache: &str) -> String {
    let quoted = download_cache.replace("'", "'\\''");
    format!(
        "npm_job_cache=$(mktemp -d /tmp/apollo-npm-XXXXXXXX) || exit 1; \
         if ! mkdir -p '{quoted}/_cacache' || ! ln -s '{quoted}/_cacache' \"$npm_job_cache/_cacache\"; then \
         rm -rf -- \"$npm_job_cache\"; exit 1; fi; \
         trap 'rm -rf -- \"$npm_job_cache\"' EXIT; \
         command -v flock >/dev/null 2>&1 || exit 1; \
         exec 9>\"$npm_job_cache/.owner.lock\" || exit 1; \
         flock -x 9 || exit 1; \
         export npm_config_cache=\"$npm_job_cache\";\n"
    )
}

/// Bound the persistent npm tarball cache at 4 GiB when the worker is idle.
pub const NPM_CACHE_LIMIT_KIB: u64 = 4 * 1024 * 1024;

/// Builds the bounded cleanup command. The directory is a trusted internal path.
fn npm_cache_cleanup_cmd_for(cache_dir: &str, limit_kib: u64) -> String {
    let quoted = cache_dir.replace('\'', "'\\''");
    format!(
        "cache='{quoted}'; \
         if [ -d \"$cache\" ]; then \
         kb=$(du -sk \"$cache\" 2>/dev/null | awk '{{print $1}}'); \
         case \"$kb\" in ''|*[!0-9]*) exit 0;; esac; \
         if [ \"$kb\" -gt {limit_kib} ]; then \
         npm_config_cache=\"$cache\" npm cache clean --force >/dev/null 2>&1 || exit 1; \
         rm -rf -- \"$cache/_npx\" || exit 1; \
         remaining=$(du -sk \"$cache\" 2>/dev/null | awk '{{print $1}}'); \
         case \"$remaining\" in ''|*[!0-9]*) exit 1;; esac; \
         [ \"$remaining\" -le {limit_kib} ] || exit 1; \
         echo 'npm cache cleaned'; \
         fi; fi"
    )
}

/// Remove stale npm execution roots only when their lock is no longer held.
/// A live wrapper and its descendants keep the same file descriptor open.
/// Unmarked legacy roots are left untouched for controlled manual cleanup.
fn npm_orphan_cleanup_cmd_for(tmp_dir: &str) -> String {
    let quoted = tmp_dir.replace('\'', "'\\''");
    format!(
        "set -o pipefail; root='{quoted}'; \
         command -v flock >/dev/null 2>&1 || exit 1; \
         find \"$root\" -mindepth 1 -maxdepth 1 -type d \
         -name 'apollo-npm-????????' -mmin +5 ! -path \"$npm_config_cache\" -print0 | \
         while IFS= read -r -d '' candidate; do \
         lock=\"$candidate/.owner.lock\"; \
         [ -f \"$lock\" ] && [ ! -L \"$lock\" ] || continue; \
         flock -n \"$lock\" rm -rf -- \"$candidate\" || :; \
         done"
    )
}

/// Command run inside the already-created idle worker; never deletes the volume.
pub fn npm_cache_cleanup_cmd() -> String {
    format!(
        "{} || exit 1; {}",
        npm_orphan_cleanup_cmd_for("/tmp"),
        npm_cache_cleanup_cmd_for(NPM_DOWNLOAD_CACHE_DIR, NPM_CACHE_LIMIT_KIB)
    )
}

/// Cap worker CPU allocation to the host and Docker daemon ceilings.
pub fn cap_docker_cpu(host_cpus: i64, docker_ncpu: Option<i64>, configured: i64) -> i64 {
    let host = host_cpus.max(1);
    let cap = docker_ncpu.filter(|&d| d > 0).map_or(host, |d| host.min(d));
    if configured > 0 {
        configured.min(cap)
    } else {
        (host - 1).clamp(1, cap)
    }
}

pub fn dkup(h: &Ho, cpu: i64) -> String {
    let ct = ct();
    let work = format!("{ct}-work");
    let cargo = format!("{ct}-cargo");
    let npm = format!("{ct}-npm-downloads");
    format!(
        r#"command -v docker >/dev/null || {{ echo 'docker is not installed'; exit 2; }}
docker info >/dev/null 2>&1 || {{ echo 'docker is not running'; exit 2; }}
paused=$(docker inspect -f '{{{{.State.Paused}}}}' {ct} 2>/dev/null)
if [ "$paused" = true ]; then echo 'worker container is paused; retry after it resumes' >&2; exit 6; fi
if ! docker image inspect {im} >/dev/null 2>&1; then BUILDKIT_PROGRESS=plain docker build -t {im} - <<'DOCKERFILE' 2>&1 || {{ echo 'worker image build failed; existing container preserved' >&2; exit 4; }}
{DF}DOCKERFILE
fi
docker image inspect {im} >/dev/null 2>&1 || {{ echo 'replacement worker image unavailable; existing container preserved' >&2; exit 4; }}
old=$(docker inspect -f '{{{{.Config.Image}}}}' {ct} 2>/dev/null)
ini=$(docker inspect -f '{{{{.HostConfig.Init}}}}' {ct} 2>/dev/null)
if [ -n "$old" ] && {{ [ "$old" != {im} ] || [ "$ini" = false ] || [ "$ini" = '<nil>' ]; }}; then docker rm -f {ct} >/dev/null 2>&1 || {{ echo 'cannot remove previous worker container' >&2; exit 5; }}; fi
r=$(docker inspect -f '{{{{.State.Running}}}}' {ct} 2>/dev/null)
m=$(( $(docker info --format '{{{{.MemTotal}}}}' 2>/dev/null || echo 0) / 1048576 - 3072 ))
[ "$m" -lt 2048 ] && m=2048
if [ -z "$r" ]; then out=$(docker run -d --init --name {ct} --restart unless-stopped --cpus {cpu} --cpu-shares 128 --memory "$m"m --memory-swap "$m"m -v {work}:/work -v {cargo}:/usr/local/cargo/registry -v {npm}:/var/cache/apollo-npm {im} sleep infinity 2>&1) || [ "$(docker inspect -f '{{{{.State.Running}}}}' {ct} 2>/dev/null)" = true ] || docker start {ct} >/dev/null 2>&1 || {{ printf '%s\n' "$out" >&2; exit 3; }}; elif [ "$r" != true ]; then docker start {ct} >/dev/null || exit 3; fi
docker update --cpus {cpu} --cpu-shares 128 --memory "$m"m --memory-swap "$m"m {ct} >/dev/null || {{ echo 'cannot apply worker resource limits' >&2; exit 7; }}
docker images apollo-office-build --format '{{{{.Repository}}}}:{{{{.Tag}}}}' | grep -vx {im} | xargs -r docker rmi >/dev/null 2>&1
echo ok {}"#,
        h.id,
        ct = ct,
        work = work,
        cargo = cargo,
        npm = npm,
        im = im()
    )
}
pub async fn orph(a: &Ax, id: &str) {
    let Some(h) = ho(a, id) else { return };
    if !h.dk {
        return;
    }
    let Some(_reservation) = crate::pipe::IdleCacheGuard::claim_configured(a, &h) else {
        return;
    };
    let b = hb(a, &h);
    let r = hx(a, id, &format!("n=0; for p in $(pgrep -f \"{b}/\"); do [ \"$p\" = $$ ] || {{ kill -9 \"$p\" 2>/dev/null && n=$((n+1)); }}; done; echo $n"), 60).await;
    let n = r.o.trim().parse::<i64>().unwrap_or(0);
    if n > 0 {
        a.say(
            "ci",
            &format!("[{id}] back online, killed {n} orphaned build processes"),
            None,
        );
    }
}

// BuildKit may echo the Dockerfile and repeat the failing command after
// its output. Retain only validated, fixed-format diagnostic fields.
fn worker_build_error(output: &Out) -> String {
    let combined = output.all();
    let mut diagnostic = None;
    for line in combined.lines() {
        let words: Vec<_> = line.split_whitespace().collect();
        match words.as_slice() {
            [.., "APOLLO_FNM_DOWNLOAD_FAILED", curl, http] => {
                let code = curl
                    .strip_prefix("curl=")
                    .and_then(|v| v.parse::<u8>().ok());
                let status = http
                    .strip_prefix("http=")
                    .filter(|v| v.len() == 3 && v.bytes().all(|b| b.is_ascii_digit()));
                if let (Some(code), Some(status)) = (code.filter(|v| *v != 0), status) {
                    diagnostic = Some(format!("fnm download failed: curl={code} HTTP={status}"));
                }
            }
            [.., "APOLLO_FNM_CHECKSUM_FAILED"] => {
                diagnostic = Some("fnm checksum verification failed".to_string());
            }
            _ => {}
        }
    }
    let tail: String = combined
        .trim()
        .chars()
        .rev()
        .take(400)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    match diagnostic {
        Some(message) => format!("{message}\n{tail}"),
        None => tail,
    }
}

pub(crate) async fn ensure_configured(a: &Ax, h: &Ho) -> Result<(), String> {
    ensure_configured_inner(a, h, false).await
}

pub(crate) async fn ensure_configured_for_setup(a: &Ax, h: &Ho) -> Result<(), String> {
    ensure_configured_inner(a, h, true).await
}

fn ensure_allowed(a: &Ax, expected: &Ho, setup_authorized: bool) -> bool {
    let _transition = a.update_transition.lock().unwrap();
    if ho(a, &expected.id).as_ref() != Some(expected) {
        return false;
    }
    let setup_active = a.host_setup.lock().unwrap().contains(&expected.id);
    let pending = a.db.try_n(
        "select exists(select 1 from kv where k=?)",
        pa![format!("host_setup:{}", expected.id)],
    );
    let expected_pending = if setup_authorized { 1 } else { 0 };
    setup_active == setup_authorized && matches!(pending, Ok(value) if value == expected_pending)
}

async fn ensure_configured_inner(a: &Ax, h: &Ho, setup_authorized: bool) -> Result<(), String> {
    if !ensure_allowed(a, h, setup_authorized) {
        return Err("machine configuration changed or setup is pending".into());
    }
    if !h.dk {
        let r = hraw(
            h,
            &format!(
                "mkdir -p \"{}\" && git --version >/dev/null && echo ok",
                hb(a, h)
            ),
            60,
        )
        .await;
        return if r.c == 0 {
            Ok(())
        } else {
            Err(format!("{}{}", r.o, r.e).trim().chars().take(300).collect())
        };
    }
    let reservation = if setup_authorized {
        crate::pipe::IdleCacheGuard::claim_configured_for_setup(a, h)
    } else {
        crate::pipe::IdleCacheGuard::claim_configured(a, h)
    };
    let Some(_reservation) = reservation else {
        return Err("worker busy or undergoing maintenance; no container changes applied".into());
    };
    let probe = hraw(
        h,
        "getconf _NPROCESSORS_ONLN 2>/dev/null || nproc 2>/dev/null || echo 4; docker info --format '{{.NCPU}}' 2>/dev/null || echo 0",
        30,
    )
    .await;
    let mut lines = probe.o.lines();
    let host = lines
        .next()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .unwrap_or(4);
    let daemon = lines.next().and_then(|v| v.trim().parse::<i64>().ok());
    let cpu = cap_docker_cpu(host, daemon, h.cpu);
    a.db.ks(&format!("cpu:{}", h.id), &serde_json::json!(cpu));
    let r = hraw(h, &dkup(h, cpu), 3600).await;
    if r.c == 0 {
        Ok(())
    } else {
        Err(worker_build_error(&r))
    }
}

pub async fn gh(a: &[&str], t: u64) -> Result<String, String> {
    gh_input(a, t, None).await
}

pub async fn gh_input(a: &[&str], t: u64, input: Option<String>) -> Result<String, String> {
    gh_input_with_spawn(a, t, input)
        .await
        .map_err(|(message, _)| message)
}

/// An error includes whether a process started; only false permits a safe retry.
pub async fn gh_input_with_spawn(
    a: &[&str],
    t: u64,
    input: Option<String>,
) -> Result<String, (String, bool)> {
    let v: Vec<String> = a.iter().map(|x| x.to_string()).collect();
    let (r, started) = run_with_spawn(
        &tool("gh"),
        &v,
        Rq {
            i: input,
            t,
            env: vec![
                ("GH_PROMPT_DISABLED".into(), "1".into()),
                ("NO_COLOR".into(), "1".into()),
            ],
            keep: true,
            ..Default::default()
        },
    )
    .await;
    if r.c != 0 {
        return Err((
            format!(
                "gh {}: {}",
                a.iter().take(3).cloned().collect::<Vec<_>>().join(" "),
                if r.e.trim().is_empty() {
                    r.o.trim()
                } else {
                    r.e.trim()
                }
            )
            .chars()
            .take(400)
            .collect(),
            started,
        ));
    }
    Ok(r.o)
}

pub async fn ghj(a: &[&str], t: u64) -> Result<Value, String> {
    let o = gh(a, t).await?;
    if o.trim().is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_str(&o).map_err(|e| format!("gh json: {e}"))
}

pub async fn apip(p: &str) -> Result<Vec<Value>, String> {
    // --paginate emits a stream of JSON arrays on old and new gh versions.
    // --slurp is unavailable in the distro's installed gh 2.46.
    let o = gh(
        &[
            "api",
            "--paginate",
            "-H",
            "Accept: application/vnd.github+json",
            p,
        ],
        180,
    )
    .await?;
    api_pages(&o)
}

fn unique_ids(rows: &[Value]) -> Result<(), String> {
    let mut ids = std::collections::BTreeSet::new();
    for row in rows {
        let id = row["id"]
            .as_u64()
            .filter(|id| *id > 0)
            .ok_or("missing or invalid paginated row ID")?;
        if !ids.insert(id) {
            return Err("duplicate paginated row ID; inventory may have changed".into());
        }
    }
    Ok(())
}

/// For review and comment endpoints with numeric IDs, reject repeated rows.
pub async fn apip_unique(p: &str) -> Result<Vec<Value>, String> {
    let rows = apip(p).await?;
    unique_ids(&rows)?;
    Ok(rows)
}

/// Counted REST objects (check-runs and combined commit status) have a
/// different response shape from list endpoints. Every page must agree.
fn counted_pages(output: &str, field: &str, expected_sha: Option<&str>) -> Result<Value, String> {
    let mut rows = Vec::new();
    let mut total = None;
    let mut state = None;
    for (pages, page) in serde_json::Deserializer::from_str(output)
        .into_iter::<Value>()
        .enumerate()
    {
        let page = page.map_err(|e| format!("gh counted page JSON: {e}"))?;
        let count = page["total_count"].as_u64().ok_or("missing total_count")?;
        if total.is_some_and(|prior| prior != count) {
            return Err("total_count changed during pagination".into());
        }
        total = Some(count);
        if let Some(sha) = expected_sha {
            if page["sha"] != sha {
                return Err("combined status SHA differs from requested SHA".into());
            }
            let value = page["state"]
                .as_str()
                .filter(|v| matches!(*v, "success" | "pending" | "failure"))
                .ok_or("invalid combined status")?;
            if state.as_ref().is_some_and(|prior: &String| prior != value) {
                return Err("combined status changed during pagination".into());
            }
            state = Some(value.to_string());
        }
        let items = page[field].as_array().ok_or("missing counted page rows")?;
        if items.is_empty() && (count != 0 || pages > 0) {
            return Err("unexpected empty counted page".into());
        }
        rows.extend(items.iter().cloned());
        if rows.len() as u64 > count || rows.len() > 10_000 {
            return Err("counted page inventory exceeds safe bounds".into());
        }
    }
    let count = total.ok_or("empty counted page stream")?;
    unique_ids(&rows)?;
    if rows.len() as u64 != count {
        return Err("incomplete counted page inventory".into());
    }
    let mut result = serde_json::json!({"total_count":count});
    result[field] = serde_json::json!(rows);
    if let Some(value) = state {
        result["state"] = serde_json::json!(value);
    }
    Ok(result)
}

pub async fn apip_counted(
    p: &str,
    field: &str,
    expected_sha: Option<&str>,
) -> Result<Value, String> {
    let o = gh(
        &[
            "api",
            "--paginate",
            "-H",
            "Accept: application/vnd.github+json",
            p,
        ],
        180,
    )
    .await?;
    counted_pages(&o, field, expected_sha)
}

fn api_pages(output: &str) -> Result<Vec<Value>, String> {
    if output.trim().is_empty() {
        return Err("gh paginated response is empty".into());
    }
    let mut rows = Vec::new();
    for page in serde_json::Deserializer::from_str(output).into_iter::<Value>() {
        let page = page.map_err(|e| format!("gh paginated json: {e}"))?;
        let Value::Array(items) = page else {
            return Err("gh paginated response must contain arrays".into());
        };
        rows.extend(items);
    }
    Ok(rows)
}

#[cfg(test)]
mod t {
    use super::*;

    #[cfg(windows)]
    #[tokio::test]
    async fn batch_wrapper_preserves_rest_query_arguments() {
        let script =
            std::env::temp_dir().join(format!("apollo-batch-query-{}.cmd", rand::random::<u64>()));
        std::fs::write(&script, "@echo off\r\necho %1\r\n").unwrap();
        let endpoint = "repos/o/r/issues?state=open&sort=created&per_page=100";
        let output = cmd(script.to_str().unwrap(), &[endpoint.to_string()])
            .output()
            .await;
        let _ = std::fs::remove_file(script);
        let output = output.unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stdout).contains(endpoint),
            "{output:?}"
        );
    }

    #[test]
    fn worker_image_uses_verified_node24_instead_of_debian_node20() {
        assert!(DF.contains("node-v24.22.3-linux-${node_arch}.tar.xz"));
        assert!(!DF.contains("nodejs npm"));
        assert!(DF.contains("sha256sum -c -"));
        assert!(DF.contains("tar -xJf /tmp/node.tar.xz --strip-components=1 -C /usr/local"));
        assert!(!DF.contains("ENV npm_config_cache="));
        assert!(DF.contains("amd64) node_arch=x64"));
        assert!(DF.contains("arm64) node_arch=arm64"));
        assert!(DF.contains("ppc64el) node_arch=ppc64le"));
        assert!(DF.contains("s390x) node_arch=s390x"));
    }

    #[test]
    fn cache_cleanup_only_targets_npm_downloads_after_limit() {
        let cmd = npm_cache_cleanup_cmd();
        assert_eq!(NPM_CACHE_LIMIT_KIB, 4 * 1024 * 1024);
        assert!(cmd.contains("cache='/var/cache/apollo-npm'"));
        assert!(cmd.contains("du -sk \"$cache\""));
        assert!(cmd.contains("npm_config_cache=\"$cache\" npm cache clean --force"));
        assert!(cmd.contains("rm -rf -- \"$cache/_npx\""));
        assert!(cmd.contains("remaining=$(du -sk"));
        assert!(cmd.contains("-gt 4194304"));
        assert!(!cmd.contains("docker volume rm"));
        assert!(!cmd.contains("node_modules"));
    }

    #[cfg(unix)]
    #[test]
    fn npm_cache_cleanup_only_reports_success_after_bounded_npx_removal() {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!(
            "apollo-npm-cleanup-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let cache = root.join("cache");
        let bin = root.join("bin");
        std::fs::create_dir_all(cache.join("_npx")).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(cache.join("_npx/payload"), vec![0_u8; 256 * 1024]).unwrap();
        let npm = bin.join("npm");
        std::fs::write(&npm, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&npm, std::fs::Permissions::from_mode(0o755)).unwrap();

        let run = |limit| {
            std::process::Command::new("sh")
                .arg("-c")
                .arg(npm_cache_cleanup_cmd_for(cache.to_str().unwrap(), limit))
                .env(
                    "PATH",
                    format!(
                        "{}:{}",
                        bin.display(),
                        std::env::var("PATH").unwrap_or_default()
                    ),
                )
                .output()
                .unwrap()
        };

        let below_limit = run(1024);
        assert!(below_limit.status.success());
        assert!(cache.join("_npx/payload").exists());
        assert!(!String::from_utf8_lossy(&below_limit.stdout).contains("npm cache cleaned"));

        let cleaned = run(64);
        assert!(cleaned.status.success(), "{cleaned:?}");
        assert!(!cache.join("_npx").exists());
        assert!(String::from_utf8_lossy(&cleaned.stdout).contains("npm cache cleaned"));

        std::fs::create_dir_all(cache.join("_npx")).unwrap();
        std::fs::write(cache.join("_npx/payload"), vec![0_u8; 256 * 1024]).unwrap();
        std::fs::write(&npm, "#!/bin/sh\nexit 4\n").unwrap();
        let failed = run(64);
        assert!(!failed.status.success());
        assert!(cache.join("_npx/payload").exists());
        assert!(!String::from_utf8_lossy(&failed.stdout).contains("npm cache cleaned"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn npx_installs_are_ephemeral_and_downloads_survive_multiple_jobs() {
        let root = std::env::temp_dir().join(format!(
            "apollo-npm-isolation-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let downloads = root.join("downloads");
        std::fs::create_dir_all(&downloads).unwrap();
        let mut paths = Vec::new();
        for _ in 0..2 {
            let script = format!(
                "set -e; {}mkdir -p \"$npm_config_cache/_npx\"; \
                 echo tampered > \"$npm_config_cache/_npx/executable\"; \
                 echo cached > \"$npm_config_cache/_cacache/download\"; \
                 printf '%s\\n' \"$npm_config_cache\"",
                isolated_npm_cache_setup(downloads.to_str().unwrap())
            );
            let result = std::process::Command::new("bash")
                .arg("-c")
                .arg(script)
                .output()
                .unwrap();
            assert!(result.status.success(), "{result:?}");
            let path = std::path::PathBuf::from(String::from_utf8(result.stdout).unwrap().trim());
            assert!(!path.exists(), "the command's _npx tree must be removed");
            paths.push(path);
        }
        assert_ne!(paths[0], paths[1]);
        assert_eq!(
            std::fs::read_to_string(downloads.join("_cacache/download")).unwrap(),
            "cached\n"
        );
        assert!(!downloads.join("_npx").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn orphaned_npm_execution_caches_are_reclaimed_only_when_idle() {
        use std::os::fd::AsRawFd;

        let root = std::env::temp_dir().join(format!(
            "apollo-npm-orphan-test-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let stale = root.join("apollo-npm-abcdefgh");
        let active = root.join("apollo-npm-12345678");
        let unmarked = root.join("apollo-npm-nomarker");
        let unrelated = root.join("another-app-cache");
        for path in [&stale, &active, &unmarked, &unrelated] {
            std::fs::create_dir_all(path).unwrap();
        }
        std::fs::write(stale.join(".owner.lock"), "").unwrap();
        let held_lock = std::fs::File::create(active.join(".owner.lock")).unwrap();
        assert_eq!(
            unsafe { libc::flock(held_lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        for path in [&stale, &active, &unmarked] {
            assert!(std::process::Command::new("touch")
                .arg("-d")
                .arg("10 minutes ago")
                .arg(path)
                .status()
                .unwrap()
                .success());
        }
        let output = std::process::Command::new("bash")
            .arg("-c")
            .arg(npm_orphan_cleanup_cmd_for(root.to_str().unwrap()))
            .env("npm_config_cache", root.join("different-job"))
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(!stale.exists(), "unlocked stale cache may be removed");
        assert!(active.exists(), "a live lock must prevent cleanup");
        assert!(unmarked.exists(), "unmarked legacy roots must fail closed");
        assert!(unrelated.exists(), "unrelated /tmp entries are untouched");
        unsafe { libc::flock(held_lock.as_raw_fd(), libc::LOCK_UN) };
        drop(held_lock);
        std::fs::remove_dir_all(root).unwrap();
    }

    // Run only on an isolated, disposable Docker daemon (the hosted CI runner).
    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires disposable real Docker daemon"]
    async fn real_docker_worker_lifecycle() {
        let name = ct();
        assert!(name.starts_with("apollo-ci-"));
        assert_eq!(
            std::env::var("APOLLO_OFFICE_REAL_DOCKER").as_deref(),
            Ok("1")
        );
        let db = crate::db::Db::mem();
        db.run(
            "insert into hs(id,dk,on_,ln,ci) values('local',1,1,1,1)",
            pa![],
        );
        let a = std::sync::Arc::new(App::new(
            db,
            std::env::temp_dir(),
            1,
            "apollo-office".into(),
        ));
        let host = ho(&a, "local").unwrap();
        let started = std::time::Instant::now();
        ensure_configured(&a, &host).await.unwrap();
        eprintln!("CI Docker initial ensure: {:?}", started.elapsed());
        let started = std::time::Instant::now();
        let first = hx(
            &a,
            "local",
            "set -e; test $(node --version) = v24.22.3; test $(npm --version) = 12.2.0; test -L \"$npm_config_cache/_cacache\"; mkdir -p /work/smoke-node20 /work/smoke-default; echo alive > /work/smoke-sentinel; printf '%s' \"$npm_config_cache\"",
            120,
        )
        .await;
        eprintln!("CI Docker initial probe: {:?}", started.elapsed());
        assert_eq!(first.c, 0, "{}", first.all());
        let cache = first.o.trim();
        assert!(cache.starts_with("/tmp/apollo-npm-"));
        let started = std::time::Instant::now();
        let next = hx(
            &a,
            "local",
            &format!("set -e; test ! -e '{}'; test -f /work/smoke-sentinel; test -L \"$npm_config_cache/_cacache\"; fnm install 20.19.0; echo 20.19.0 > /work/smoke-node20/.node-version; cd /work/smoke-node20; test $(node --version) = v20.19.0; cd /work/smoke-default; test $(node --version) = v24.22.3",cache),
            300,
        )
        .await;
        eprintln!("CI Docker Node 20 and cache: {:?}", started.elapsed());
        assert_eq!(next.c, 0, "{}", next.all());
        let started = std::time::Instant::now();
        let pause = hraw(&host, &format!("docker pause {name}"), 30).await;
        assert_eq!(pause.c, 0, "{}", pause.all());
        assert!(ensure_configured(&a, &host).await.is_err());
        eprintln!("CI Docker pause rejection: {:?}", started.elapsed());
        let started = std::time::Instant::now();
        let unpause = hraw(&host, &format!("docker unpause {name}"), 30).await;
        assert_eq!(unpause.c, 0, "{}", unpause.all());
        eprintln!("CI Docker unpause: {:?}", started.elapsed());
        let started = std::time::Instant::now();
        let stop = hraw(&host, &format!("docker stop {name}"), 60).await;
        assert_eq!(stop.c, 0, "{}", stop.all());
        eprintln!("CI Docker stop: {:?}", started.elapsed());
        let started = std::time::Instant::now();
        ensure_configured(&a, &host).await.unwrap();
        eprintln!("CI Docker restart ensure: {:?}", started.elapsed());
        let started = std::time::Instant::now();
        let resumed = hx(
            &a,
            "local",
            "set -e; test $(cat /work/smoke-sentinel) = alive; cd /work/smoke-default; test $(node --version) = v24.22.3",
            60,
        )
        .await;
        eprintln!("CI Docker resumed probe: {:?}", started.elapsed());
        assert_eq!(resumed.c, 0, "{}", resumed.all());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires disposable loopback SSH server"]
    async fn real_ssh_worker_transport() {
        assert_eq!(std::env::var("APOLLO_OFFICE_REAL_SSH").as_deref(), Ok("1"));
        let db = crate::db::Db::mem();
        db.run(
            "insert into hs(id,ssh,dk,on_,ln,ci) values('ssh-ci','apollo-ci-ssh',0,1,1,1)",
            pa![],
        );
        let a = std::sync::Arc::new(App::new(
            db,
            std::env::temp_dir(),
            1,
            "apollo-office".into(),
        ));
        let host = ho(&a, "ssh-ci").unwrap();
        assert!(std::env::var_os("SSH_AUTH_SOCK").is_some());
        assert!(std::env::var_os("APOLLO_FIXTURE_API_KEY").is_some());
        let probe = hraw(
            &host,
            "set -e; test -z \"$SSH_AUTH_SOCK\"; test -z \"$APOLLO_FIXTURE_API_KEY\"; printf '%s' ssh-ok",
            30,
        )
        .await;
        assert_eq!(probe.c, 0, "{}", probe.all());
        assert_eq!(probe.o, "ssh-ok");
        let streamed = hx(
            &a,
            "ssh-ci",
            &format!(": '{}'\nprintf '%s' stream-ok", "a".repeat(200_000)),
            60,
        )
        .await;
        assert_eq!(streamed.c, 0, "{}", streamed.all());
        assert_eq!(streamed.o, "stream-ok");
        let failed = hx(&a, "ssh-ci", "printf '%s' fixture-error >&2; exit 23", 30).await;
        assert_eq!(failed.c, 23, "{}", failed.all());
        assert!(failed.e.contains("fixture-error"));
    }

    #[test]
    fn docker_cpu_cap_respects_daemon_ceiling() {
        assert_eq!(cap_docker_cpu(16, Some(12), 0), 12);
        assert_eq!(cap_docker_cpu(16, Some(12), 15), 12);
        assert_eq!(cap_docker_cpu(16, Some(12), 6), 6);
        assert_eq!(cap_docker_cpu(16, None, 0), 15);
        assert_eq!(cap_docker_cpu(1, Some(1), 0), 1);
    }

    #[test]
    fn worker_build_diagnostic_survives_trailing_output() {
        let out = Out {
            c: 4,
            o: format!(
                "#8 2.013 APOLLO_FNM_DOWNLOAD_FAILED curl=22 http=429\n{}",
                "build details\n".repeat(100)
            ),
            e: "worker image build failed; existing container preserved".into(),
        };
        let message = worker_build_error(&out);
        assert!(message.starts_with("fnm download failed: curl=22 HTTP=429\n"));
        assert!(message.ends_with("existing container preserved"));
        let out = Out {
            c: 4,
            o: "#8 2.013 APOLLO_FNM_CHECKSUM_FAILED".into(),
            e: String::new(),
        };
        assert!(worker_build_error(&out).starts_with("fnm checksum verification failed"));
        let out = Out {
            c: 4,
            o: "APOLLO_FNM_DOWNLOAD_FAILED curl=22 http=invalid".into(),
            e: String::new(),
        };
        assert_eq!(worker_build_error(&out), out.o);
    }

    #[test]
    fn worker_image_build_must_succeed_before_replacing_container() {
        let host = Ho {
            id: "test".into(),
            ssh: String::new(),
            dk: true,
            ln: 1,
            ci: 1,
            gb: 5,
            on: true,
            no: vec![],
            cpu: 0,
        };
        let script = dkup(&host, 1);
        let build = script.find("BUILDKIT_PROGRESS=plain docker build").unwrap();
        let guarded = script
            .find("worker image build failed; existing container preserved")
            .unwrap();
        let remove = script.find("docker rm -f").unwrap();
        assert!(build < guarded && guarded < remove);
        assert!(script.contains("exit 4; }"));
        assert!(script.contains("replacement worker image unavailable"));
        assert!(script.contains("cannot remove previous worker container"));
        assert!(script.contains("docker run -d --init"));
        assert!(script.contains("worker container is paused"));
        assert!(script.contains("HostConfig.Init"));
        assert!(script.contains("cannot apply worker resource limits"));
        assert!(script.contains("-v apollo-office-npm-downloads:/var/cache/apollo-npm"));
        assert!(!script.contains("-v apollo-office-npm:/root/.npm"));
        assert!(!script.contains("-v apollo-office-npm-downloads:/root/.npm"));
    }

    /// Simulates a Docker image build failure without accessing real Docker.
    /// A failed build must never reach docker rm for the existing worker.
    #[cfg(unix)]
    #[test]
    fn failed_image_build_does_not_remove_existing_container() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "apollo-docker-build-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let docker = dir.join("docker");
        let trace = dir.join("calls.txt");
        std::fs::write(
            &docker,
            "#!/bin/sh\nprintf '%s\\n' \"$1\" >> \"$APOLLO_DOCKER_TRACE\"\ncase \"$1\" in\n  info) exit 0 ;;\n  image) exit 1 ;;\n  build) exit 17 ;;\n  rm) exit 90 ;;\n  *) exit 0 ;;\nesac\n",
        )
        .unwrap();
        std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o700)).unwrap();

        let host = Ho {
            id: "local".into(),
            ssh: String::new(),
            dk: true,
            ln: 1,
            ci: 1,
            gb: 5,
            on: true,
            no: vec![],
            cpu: 0,
        };
        let mut paths = vec![dir.clone()];
        paths.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ));
        let output = std::process::Command::new("bash")
            .arg("-c")
            .arg(dkup(&host, 1))
            .env("PATH", std::env::join_paths(paths).unwrap())
            .env("APOLLO_DOCKER_TRACE", &trace)
            .output()
            .unwrap();
        let calls = std::fs::read_to_string(&trace).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();

        assert_eq!(
            output.status.code(),
            Some(4),
            "unexpected shell status: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(calls.lines().any(|line| line == "build"));
        assert!(!calls.lines().any(|line| line == "rm"));
    }

    #[cfg(unix)]
    #[test]
    fn failed_docker_limit_update_is_not_reported_as_success() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "apollo-docker-limits-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let docker = dir.join("docker");
        std::fs::write(
            &docker,
            "#!/bin/sh\ncase \"$1\" in\n  info) echo 8589934592 ;;\n  inspect) case \"$3\" in\n    '{{.State.Paused}}') echo false ;;\n    '{{.State.Running}}'|'{{.HostConfig.Init}}') echo true ;;\n  esac ;;\n  update) exit 17 ;;\n  *) exit 0 ;;\nesac\n",
        )
        .unwrap();
        std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o700)).unwrap();
        let host = Ho {
            id: "local".into(),
            ssh: String::new(),
            dk: true,
            ln: 1,
            ci: 1,
            gb: 5,
            on: true,
            no: vec![],
            cpu: 0,
        };
        let mut paths = vec![dir.clone()];
        paths.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ));
        let output = std::process::Command::new("bash")
            .arg("-c")
            .arg(dkup(&host, 1))
            .env("PATH", std::env::join_paths(paths).unwrap())
            .output()
            .unwrap();
        std::fs::remove_dir_all(&dir).unwrap();

        assert_eq!(output.status.code(), Some(7), "{output:?}");
        assert!(!String::from_utf8_lossy(&output.stdout).contains("ok local"));
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("cannot apply worker resource limits")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn credentials_stay_available_to_cli_but_are_removed_from_workers() {
        let _lock = crate::ai::CLI_TEST_LOCK.lock().await;
        let key = "APOLLO_TEST_WORKER_API_KEY";
        std::env::set_var(key, "controlled-fixture-value");
        let args = vec![
            "-c".into(),
            "printf '%s' \"$APOLLO_TEST_WORKER_API_KEY\"".into(),
        ];
        let cli = run(&bash(), &args, Rq::default()).await;
        let worker = run(
            &bash(),
            &args,
            Rq {
                strip_provider_secrets: true,
                ..Default::default()
            },
        )
        .await;
        std::env::remove_var(key);
        assert_eq!(cli.c, 0);
        assert_eq!(cli.o, "controlled-fixture-value");
        assert_eq!(worker.c, 0);
        assert_eq!(worker.o, "");
    }

    #[test]
    fn worker_secret_filter_covers_ci_and_registry_credentials() {
        for key in [
            "github_token",
            "CARGO_REGISTRIES_PRIVATE_TOKEN",
            "AWS_SECURITY_TOKEN",
            "GOOGLE_CREDENTIALS",
            "KUBECONFIG",
            "DOCKER_CONFIG",
            "GIT_SSH_COMMAND",
            "EXAMPLE_PRIVATE_KEY",
            "MIGRATION_PROVIDER_FIXTURE",
        ] {
            assert!(worker_secret(key), "{key}");
        }
        for key in ["PATH", "HOME", "CARGO_BUILD_JOBS", "RUST_TEST_THREADS"] {
            assert!(!worker_secret(key), "{key}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn explicit_worker_environment_cannot_restore_filtered_credentials() {
        let args = vec![
            "-c".into(),
            "printf '%s:%s' \"$APOLLO_FIXTURE_PRIVATE_KEY\" \"$APOLLO_FIXTURE_MODE\"".into(),
        ];
        let result = run(
            &bash(),
            &args,
            Rq {
                strip_worker_secrets: true,
                env: vec![
                    ("APOLLO_FIXTURE_PRIVATE_KEY".into(), "fixture".into()),
                    ("APOLLO_FIXTURE_MODE".into(), "allowed".into()),
                ],
                ..Default::default()
            },
        )
        .await;
        assert_eq!(result.c, 0);
        assert_eq!(result.o, ":allowed");
    }

    #[test]
    fn paginated_api_accepts_old_cli_streams_without_hiding_invalid_pages() {
        assert_eq!(
            api_pages("[{\"id\":1}]\n[]\n[{\"id\":2}]").unwrap(),
            vec![serde_json::json!({"id":1}), serde_json::json!({"id":2})]
        );
        assert!(api_pages("[]").unwrap().is_empty());
        assert!(api_pages("").is_err());
        assert!(api_pages("  ").is_err());
        assert!(api_pages("[{\"id\":1}]\n[{broken").is_err());
        assert!(api_pages("[]\n{\"message\":\"error\"}").is_err());
    }

    #[tokio::test]
    async fn keeps_long_output() {
        let r = run(
            &bash(),
            &[
                "-c".into(),
                "head -c 900000 /dev/zero | tr '\\0' a; echo END".into(),
            ],
            Rq {
                t: 30,
                keep: true,
                ..Default::default()
            },
        )
        .await;
        assert!(r.o.starts_with('a') && r.o.trim_end().ends_with("END") && r.o.len() > 900_000);
    }

    #[tokio::test]
    async fn utf8_stderr() {
        let r = run(
            &bash(),
            &[
                "-c".into(),
                "printf a >&2; printf '€%.0s' {1..200000} >&2".into(),
            ],
            Rq {
                t: 30,
                ..Default::default()
            },
        )
        .await;
        assert!(r.e.len() <= MAXO && r.e.ends_with('€'));
    }
    #[tokio::test]
    async fn timeout_probe_uses_builtins_and_preserves_fallback() {
        let script = r#"
timeout() {
    if [ "$1" = --version ]; then printf '%s\n' "$probe_version"; return "$probe_status"; fi
    printf 'wrapped:%s\n' "$*"
    return 124
}
head() { return 99; }
grep() { return 99; }
probe_version='timeout (GNU coreutils) 9.0'
probe_status=0
_ao_has_gnu_timeout || exit 11
to 3 printf unexpected
[ "$?" = 124 ] || exit 12
probe_version=$'BusyBox\ncoreutils'
if _ao_has_gnu_timeout; then exit 13; fi
to 3 printf 'fallback\n' || exit 14
probe_version='timeout (GNU coreutils) 9.0'
probe_status=1
if _ao_has_gnu_timeout; then exit 15; fi
to 3 printf 'failed-probe-fallback\n' || exit 16
"#;
        let r = run(
            &bash(),
            &["-c".into(), format!("{PRE}{script}")],
            Rq {
                t: 10,
                ..Default::default()
            },
        )
        .await;
        assert_eq!(r.c, 0, "{}", r.all());
        assert_eq!(
            r.o,
            "wrapped:-k 10 3 printf unexpected\nfallback\nfailed-probe-fallback\n"
        );
    }

    #[tokio::test]
    async fn pilot_streams_large_scripts_without_exec_argument_limits() {
        let db = crate::db::Db::mem();
        db.ks("set", &serde_json::json!({"free_first":true}));
        db.run(
            "insert into hs(id,ssh,dk,raw,on_) values('local','',0,1,1)",
            pa![],
        );
        let a = App::new(db, std::env::temp_dir(), 1, "apollo-office".into());
        let script = format!("#{}\nprintf BUNDLE_STREAM_OK\n", "x".repeat(200_000));
        let r = hxk(&a, "local", &script, 10).await;
        assert_eq!(r.c, 0, "{}", r.e);
        assert!(r.o.ends_with("BUNDLE_STREAM_OK"));
        // The watchdog deliberately discards partial output on timeout. Keep
        // only fixed test markers through the streaming callback for diagnosis.
        let started = std::time::Instant::now();
        let stages = std::sync::Mutex::new(Vec::new());
        let observe = |line: &str| {
            if matches!(line, "nested-enter" | "nested-timeout-ok" | "nested-exit") {
                stages
                    .lock()
                    .unwrap()
                    .push((line.to_owned(), started.elapsed().as_millis()));
            }
        };
        let nested = hxl(
            &a,
            "local",
            "printf 'nested-enter\\n'; to 3 bash -c 'printf \"nested-timeout-ok\\n\"'; rc=$?; printf 'nested-exit\\n'; exit \"$rc\"",
            5,
            Some(&observe),
        )
        .await;
        let observed = stages.lock().unwrap();
        assert_eq!(
            nested.c,
            0,
            "{}; elapsed_ms={}; observed={observed:?}",
            nested.all(),
            started.elapsed().as_millis()
        );
        assert_eq!(nested.o, "nested-enter\nnested-timeout-ok\nnested-exit\n");
        let names: Vec<&str> = observed.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["nested-enter", "nested-timeout-ok", "nested-exit"]);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn worker_image_pins_supported_node_and_npm_runtime() {
        for marker in [
            "node-v24.22.3-linux-${node_arch}.tar.xz",
            "npm install --global npm@12.2.0",
            "test \"$(node --version)\" = v24.22.3",
            "test \"$(npm --version)\" = 12.2.0",
        ] {
            assert!(
                super::DF.contains(marker),
                "missing worker image setting: {marker}"
            );
        }
        assert!(!super::DF.contains("python3-dev nodejs npm"));
    }

    #[test]
    fn clip_keeps_exit_marker_at_the_end() {
        let s = format!(
            "{}FAILED test_offset\n[exit 1]",
            "collected line\n".repeat(2000)
        );
        let c = super::clip(&s, 6000);
        assert!(c.len() < 6100);
        assert!(c.starts_with("collected line"));
        assert!(c.ends_with("FAILED test_offset\n[exit 1]"));
        assert!(c.contains("bytes omitted"));
        assert_eq!(super::clip("short", 6000), "short");
    }

    #[tokio::test]
    async fn spawn_evidence_distinguishes_missing_executable_from_process_failure() {
        let missing = std::env::current_exe().unwrap().join("not-an-executable");
        let (out, started) = super::run_with_spawn(
            missing.to_str().unwrap(),
            &[],
            super::Rq {
                t: 5,
                ..Default::default()
            },
        )
        .await;
        assert!(!started);
        assert_ne!(out.c, 0);
        let (out, started) = super::run_with_spawn(
            "git",
            &["not-an-apollo-git-command".into()],
            super::Rq {
                t: 10,
                ..Default::default()
            },
        )
        .await;
        assert!(started);
        assert_ne!(out.c, 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn timeout_kills_child_processes() {
        if std::process::Command::new("timeout")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let o = super::run(
            "bash",
            &[
                "-c".into(),
                format!(
                    "{}to 1 bash -c 'sleep 30 & wait'; echo \"[exit $?]\"",
                    super::PRE
                ),
            ],
            super::Rq {
                t: 20,
                ..Default::default()
            },
        )
        .await;
        assert!(o.o.contains("[exit 124]"), "{}", o.all());
    }
}

#[cfg(test)]
mod worker_boundary_tests {
    use super::*;
    #[test]
    fn known_worker_secrets_are_removed_without_stripping_path() {
        for name in [
            "GH_TOKEN",
            "GITHUB_TOKEN",
            "ssh_auth_sock",
            "AWS_SECRET_ACCESS_KEY",
            "GIT_CONFIG_COUNT",
            "NPM_TOKEN",
            "DATABASE_URL",
            "EXAMPLE_API_KEY",
        ] {
            assert!(worker_secret(name), "{name}");
        }
        assert!(!worker_secret("PATH"));
        assert!(!worker_secret("HOME"));
    }
}

#[cfg(test)]
mod counted_pagination_tests {
    use super::*;
    #[test]
    fn counted_pages_require_complete_unique_stable_inventory() {
        let good = r#"{"total_count":2,"check_runs":[{"id":1}]} {"total_count":2,"check_runs":[{"id":2}]}"#;
        assert_eq!(
            counted_pages(good, "check_runs", None).unwrap()["check_runs"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        for bad in [
            r#"{"total_count":2,"check_runs":[{"id":1}]}"#,
            r#"{"total_count":2,"check_runs":[{"id":1}]} {"total_count":2,"check_runs":[{"id":1}]}"#,
            r#"{"total_count":2,"check_runs":[{"id":1}]} {"total_count":3,"check_runs":[{"id":2}]}"#,
            r#"{"total_count":1,"check_runs":[{}]}"#,
            "",
        ] {
            assert!(counted_pages(bad, "check_runs", None).is_err(), "{bad}");
        }
    }
    #[test]
    fn combined_status_requires_exact_sha_and_consistent_state() {
        let good = r#"{"sha":"abc","state":"success","total_count":2,"statuses":[{"id":1,"state":"success"}]} {"sha":"abc","state":"success","total_count":2,"statuses":[{"id":2,"state":"success"}]}"#;
        assert!(counted_pages(good, "statuses", Some("abc")).is_ok());
        assert!(counted_pages(good, "statuses", Some("def")).is_err());
        assert!(counted_pages(
            &good.replacen("success", "failure", 1),
            "statuses",
            Some("abc")
        )
        .is_err());
    }
}
