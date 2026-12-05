use crate::db::{now, Db};
use crate::pa;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

pub const V: &str = env!("CARGO_PKG_VERSION");
pub const WS: &[&str] = &[
    "scout", "guard", "vet", "watcher", "hunter", "repro", "fixer", "ci", "reviewer", "submit",
];

#[derive(Clone, Serialize, Default)]
pub struct Wk {
    pub st: String,
    pub say: String,
    pub job: Option<i64>,
    pub md: String,
    pub hold: bool,
    pub t: i64,
    pub mood: String,
    pub cmds: Vec<(i64, String)>,
}

#[derive(Clone, Serialize, Default)]
pub struct Of {
    pub off: bool,
    pub pause: String,
    pub man: bool,
    pub rst: i64,
    pub rl: String,
    pub warn: bool,
    pub vn: usize,
    pub net: BTreeMap<String, bool>,
}

#[derive(Clone, Serialize)]
pub struct Fl {
    pub a: String,
    pub b: String,
    pub t: i64,
    pub k: String,
}

#[derive(Default)]
pub struct Lv {
    pub w: BTreeMap<String, Wk>,
    pub o: Of,
    pub fl: Vec<Fl>,
    pub ln: HashMap<i64, String>,
    pub cil: HashMap<i64, String>,
    pub hst: HashMap<String, Value>,
}

#[derive(Clone, Default)]
pub struct Rn {
    pub h: String,
    pub dir: String,
    pub w: String,
    pub md: String,
    /// Controller-driven staged TDD: the office owns git history, so the model
    /// must not create/amend commits or move refs from its shell.
    pub staged: bool,
}

pub struct App {
    pub db: Db,
    pub dd: PathBuf,
    pub port: u16,
    pub me: PathBuf,
    pub lv: Mutex<Lv>,
    pub hc: reqwest::Client,
    pub act: Mutex<HashSet<String>>,
    // Serializes npm-cache maintenance with new work admission per host.
    pub cache_maintenance: Mutex<HashSet<String>>,
    // Blocks admission while an explicit machine setup is in flight.
    pub(crate) host_setup: Mutex<HashSet<String>>,
    // Retained setup gates need operator-visible recovery guidance.
    pub(crate) host_setup_uncertain: Mutex<HashSet<String>>,
    // Docker readiness is tied to the exact configuration that was ensured.
    pub(crate) host_ens: Mutex<HashMap<String, crate::sh::Ho>>,
    pub(crate) host_ing: Mutex<HashMap<String, crate::sh::Ho>>,
    // Hold Hunter admission when a failure counter could not be persisted.
    pub hunt_storage_holds: Mutex<HashSet<String>>,
    // A failed CI receipt write must not be mistaken for an absent hold.
    pub(crate) pending_ci_holds: Mutex<HashMap<(String, String), Value>>,
    pub lk: Mutex<HashSet<i64>>,
    pub lanes: Mutex<HashSet<String>>,
    pub sem: Mutex<HashMap<String, usize>>,
    pub runs: Mutex<HashMap<String, Rn>>,
    pub cache: Mutex<HashMap<String, (i64, Value)>>,
    pub(crate) head_observations: Mutex<HashMap<String, crate::gh::HeadObservation>>,
    // Keep a provider unavailable until its failed cooldown write is repaired.
    pending_provider_failures: Mutex<HashMap<String, (String, i64)>>,
    pub codex_usage: Mutex<Value>,
    codex_background: tokio::sync::Semaphore,
    pub vtk: Mutex<HashSet<i64>>,
    pub sw: tokio::sync::Notify,
    pub steward_wake: tokio::sync::Notify,
    pub(crate) steward_review_wake: tokio::sync::Notify,
    pub merge_in_progress: Mutex<HashSet<String>>,
    pub vk: Mutex<Option<[u8; 32]>>,
    pub quit: tokio::sync::Notify,
    pub restart: Mutex<bool>,
    pub drain: std::sync::atomic::AtomicBool,
    // Serializes new work/merge admission with the update shutdown decision.
    pub update_transition: Mutex<()>,
    pub oa: Mutex<HashMap<String, (String, String, i64)>>,
    /// Test-only queue of scripted FIXER phase responses, so the staged state
    /// machine can be driven without a real model. Each entry may carry `_files`
    /// (a path->content map written to the run dir) and `_delete` (paths removed)
    /// which are applied before the remaining JSON is returned as the model answer.
    #[cfg(test)]
    pub sim: Mutex<std::collections::VecDeque<Value>>,
}

pub type Ax = Arc<App>;

pub static CHG: tokio::sync::Notify = tokio::sync::Notify::const_new();

pub fn chg() {
    CHG.notify_waiters();
}

// Separate queue events from high-frequency UI/telemetry changes. Wakes are
// advisory: the scheduler still rechecks all durable admission gates.
pub static SCHEDULE_WAKE: tokio::sync::Notify = tokio::sync::Notify::const_new();

pub fn schedule_wake() {
    SCHEDULE_WAKE.notify_waiters();
}

#[derive(Debug)]
pub enum X {
    Drop(String),
    Back(String),
    Lim(String),
    Net(String),
    // A safe phase boundary can return its lane to the scheduler.
    Defer(String),
    Host(String, String),
    E(String),
}

impl std::fmt::Display for X {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            X::Drop(s)
            | X::Back(s)
            | X::Lim(s)
            | X::Net(s)
            | X::Defer(s)
            | X::E(s)
            | X::Host(_, s) => {
                write!(f, "{s}")
            }
        }
    }
}

pub type R<T> = Result<T, X>;

pub fn e<T>(s: impl Into<String>) -> R<T> {
    Err(X::E(s.into()))
}

pub fn drop<T>(s: impl Into<String>) -> R<T> {
    Err(X::Drop(s.into()))
}

pub fn netish(s: &str) -> bool {
    regex::Regex::new(r"(?i)could not resolve|timed out|connection (reset|refused|closed)|network is unreachable|ENOTFOUND|ECONN|EAI_AGAIN|kex_exchange|Broken pipe|ssh: connect|error connecting|Could not resolve host|TLS handshake").unwrap().is_match(s)
}

pub fn hostish(s: &str) -> bool {
    regex::Regex::new(r"(?i)container \S+ is (paused|not running|restarting)|no such container|cannot connect to the docker daemon|is the docker daemon running|machine \S+ is gone|connection closed by|kex_exchange|ssh: connect|permission denied \(publickey|host key verification failed|ssh_exchange_identification|connection timed out during banner").unwrap().is_match(s)
}

pub fn ddir(o: Option<PathBuf>) -> PathBuf {
    if let Some(p) = o.or_else(|| std::env::var_os("APOLLO_OFFICE_DATA").map(PathBuf::from)) {
        return p;
    }
    dd0()
}

pub fn dd0() -> PathBuf {
    if cfg!(windows) {
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("ApolloOffice")
    } else if cfg!(target_os = "macos") {
        dirs::data_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("ApolloOffice")
    } else {
        dirs::data_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("apollo-office")
    }
}

pub fn dset() -> Value {
    json!({
        "md": {
            "scout": "claude-haiku-5-5", "guard": "claude-haiku-5-5", "vet": "claude-haiku-5-5", "watcher": "claude-haiku-5-5",
            "repro": "claude-haiku-5-5", "repro2": "claude-sonnet-5-5", "fixer": "claude-sonnet-5-5", "hunter": "claude-sonnet-5-5",
            "reviewer": "claude-haiku-5-5", "big": "claude-opus-5-5"
        },
        "big": true,
        "hunters": 2,
        "tokday": 0,
        "budday": 0,
        "codex_hunt_reserve_percent": 15,
        "codex_forecast_deferral": false,
        "resource_profile": "manual",
        "adaptive_routing": false,
        "adaptive_support_routing": false,
        "supervised_lessons": false,
        "ntfy": "",
        "discord": "",
        "updates": false,
        "prov": {}
    })
}

pub(crate) fn valid_agent_hold_settings(value: &Value) -> bool {
    value.as_object().is_some_and(|settings| {
        WS.iter()
            .all(|worker| settings.get(*worker).map(Value::is_boolean).unwrap_or(true))
    })
}

fn load_agent_holds(db: &Db) -> (Value, bool) {
    let holds = match db.try_kg("hold") {
        Ok(Some(holds)) => holds,
        Ok(None) => json!({}),
        Err(error) => {
            eprintln!("agent holds could not be loaded: {error}");
            return (json!({}), false);
        }
    };
    let valid = valid_agent_hold_settings(&holds);
    if !valid {
        eprintln!("agent hold settings are invalid; holding all workers until repaired");
    }
    (holds, valid)
}

fn load_manual_pause(db: &Db) -> bool {
    match db.try_kg("man") {
        Ok(None) => false,
        Ok(Some(value)) => match value.as_bool() {
            Some(paused) => paused,
            None => {
                eprintln!("office pause setting is invalid; keeping the office paused");
                true
            }
        },
        Err(error) => {
            eprintln!("office pause could not be loaded: {error}");
            true
        }
    }
}

impl App {
    /// Constructs application state with a process-wide update/work admission gate.
    pub fn new(db: Db, dd: PathBuf, port: u16, me: PathBuf) -> App {
        let mut lv = Lv::default();
        let (ho, holds_valid) = load_agent_holds(&db);
        for w in WS {
            lv.w.insert(
                w.to_string(),
                Wk {
                    st: "idle".into(),
                    hold: !holds_valid || ho[*w].as_bool().unwrap_or(false),
                    t: now(),
                    ..Default::default()
                },
            );
        }
        lv.o.man = load_manual_pause(&db);
        lv.o.rl = "allowed".into();
        App {
            db,
            dd,
            port,
            me,
            lv: Mutex::new(lv),
            hc: reqwest::Client::builder()
                .user_agent(concat!("ApolloOffice/", env!("CARGO_PKG_VERSION")))
                .timeout(std::time::Duration::from_secs(30))
                .build()
                .unwrap(),
            act: Mutex::new(HashSet::new()),
            cache_maintenance: Mutex::new(HashSet::new()),
            host_setup: Mutex::new(HashSet::new()),
            host_setup_uncertain: Mutex::new(HashSet::new()),
            host_ens: Mutex::new(HashMap::new()),
            host_ing: Mutex::new(HashMap::new()),
            hunt_storage_holds: Mutex::new(HashSet::new()),
            pending_ci_holds: Mutex::new(HashMap::new()),
            lk: Mutex::new(HashSet::new()),
            lanes: Mutex::new(HashSet::new()),
            sem: Mutex::new(HashMap::new()),
            runs: Mutex::new(HashMap::new()),
            cache: Mutex::new(HashMap::new()),
            head_observations: Mutex::new(HashMap::new()),
            pending_provider_failures: Mutex::new(HashMap::new()),
            codex_usage: Mutex::new(json!({"status":"loading"})),
            codex_background: tokio::sync::Semaphore::new(1),
            vtk: Mutex::new(HashSet::new()),
            sw: tokio::sync::Notify::new(),
            steward_wake: tokio::sync::Notify::new(),
            steward_review_wake: tokio::sync::Notify::new(),
            merge_in_progress: Mutex::new(HashSet::new()),
            vk: Mutex::new(None),
            quit: tokio::sync::Notify::new(),
            restart: Mutex::new(false),
            drain: std::sync::atomic::AtomicBool::new(false),
            update_transition: Mutex::new(()),
            oa: Mutex::new(HashMap::new()),
            #[cfg(test)]
            sim: Mutex::new(std::collections::VecDeque::new()),
        }
    }

    pub fn set(&self) -> Value {
        let mut d = dset();
        let s = self.db.kg("set");
        if let Some(o) = s.as_object() {
            for (k, v) in o {
                if k == "md" {
                    if let Some(m) = v.as_object() {
                        for (a, b) in m {
                            if b.as_str().map(|x| !x.trim().is_empty()).unwrap_or(false) {
                                d["md"][a] = b.clone();
                            }
                        }
                    }
                } else {
                    d[k] = v.clone();
                }
            }
        }
        d
    }

    pub fn md(&self, w: &str) -> String {
        if crate::routing::enabled(self) {
            if matches!(w, "fixer" | "repro") {
                if let Some(md) = self.set()["opencode_authors"].as_array().and_then(|rows| {
                    rows.iter()
                        .filter_map(|v| v.as_str())
                        .find(|md| crate::routing::is_opencode(md))
                }) {
                    return md.to_string();
                }
            }
            return crate::routing::FREE[0].into();
        }
        self.set()["md"][w]
            .as_str()
            .unwrap_or("claude-sonnet-5-5")
            .to_string()
    }

    pub fn say(&self, w: &str, m: &str, j: Option<i64>) {
        let s: String = m
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(240)
            .collect();
        {
            let mut l = self.lv.lock().unwrap();
            if let Some(x) = l.w.get_mut(w) {
                x.say = s.clone();
                x.t = now();
                if j.is_some() {
                    x.job = j;
                }
            }
        }
        self.db.run(
            "insert into ev(t,w,m,j) values(?,?,?,?)",
            pa![now(), w.to_string(), s, j],
        );
    }

    pub fn st(&self, w: &str, s: &str, j: Option<i64>, mood: &str) {
        let mut l = self.lv.lock().unwrap();
        if let Some(x) = l.w.get_mut(w) {
            x.st = s.into();
            x.job = j;
            x.mood = mood.into();
            x.t = now();
        }
        chg();
    }

    pub fn cmd(&self, w: &str, s: &str) {
        if let Some(x) = self.lv.lock().unwrap().w.get_mut(w) {
            x.cmds.push((now(), s.chars().take(160).collect()));
            let n = x.cmds.len();
            if n > 5 {
                x.cmds.drain(..n - 5);
            }
        }
        chg();
    }

    pub fn stmd(&self, w: &str, md: &str) {
        if let Some(x) = self.lv.lock().unwrap().w.get_mut(w) {
            x.md = md.into();
        }
        chg();
    }

    pub fn flow(&self, a: &str, b: &str, k: &str) {
        let mut l = self.lv.lock().unwrap();
        l.fl.push(Fl {
            a: a.into(),
            b: b.into(),
            t: now(),
            k: k.into(),
        });
        while l.fl.len() > 40 {
            l.fl.remove(0);
        }
        chg();
    }

    #[cfg(test)]
    pub fn tok(&self, w: &str, i: i64, o: i64) {
        self.db.run("insert into tok(day,w,tin,tout) values(?,?,?,?) on conflict(day,w) do update set tin=tin+excluded.tin, tout=tout+excluded.tout", pa![crate::db::day(), w.to_string(), i, o]);
    }

    pub fn hold(&self, w: &str) -> bool {
        let l = self.lv.lock().unwrap();
        l.w.get(w).map(|x| x.hold).unwrap_or(false) || l.o.man || !l.o.pause.is_empty()
    }

    pub async fn held(&self, w: &str) {
        loop {
            self.tick();
            if !self.hold(w) {
                return;
            }
            let j = self.lv.lock().unwrap().w.get(w).and_then(|x| x.job);
            if self
                .lv
                .lock()
                .unwrap()
                .w
                .get(w)
                .map(|x| x.st != "sleep")
                .unwrap_or(false)
            {
                self.st(w, "sleep", j, "");
            }
            sl(5000).await;
        }
    }

    pub fn tick(&self) {
        let n = now();
        let limits = self.db.try_daily_budget_limits().ok();
        let td = limits.map_or(0, |limits| limits.token_limit);
        let used = if td > 0 {
            self.db.try_daily_token_usage(&crate::db::day()).ok()
        } else if limits.is_some() {
            Some(0)
        } else {
            None
        };
        let wh = off_hours(&self.set()["wh"]);
        let bd = limits.map_or(0.0, |limits| limits.usd_limit);
        let bu = if bd > 0.0 {
            self.db.try_usd(None).ok()
        } else if limits.is_some() {
            Some(0.0)
        } else {
            None
        };
        let free_first = crate::routing::enabled(self);
        let settings = self.set();
        // Only a Claude-only configuration needs the legacy global pause.
        // An explicitly configured alternative must remain usable.
        let mixed_providers = settings["md"].as_object().is_some_and(|models| {
            models.values().filter_map(Value::as_str).any(|md| {
                matches!(
                    crate::prov::parse(md).0,
                    "codex" | "opencode" | "nvidia" | "mistral" | "groq" | "openai" | "anthropic"
                )
            })
        });
        let mut l = self.lv.lock().unwrap();
        let p0 = l.o.pause.clone();
        if l.o.rst > 0 && l.o.rst <= n {
            l.o.rl = "allowed".into();
            l.o.rst = 0;
        }
        let lim = l.o.rl != "allowed" && l.o.rl != "allowed_warning" && l.o.rst > n;
        l.o.warn = l.o.rl == "allowed_warning";
        l.o.pause = if limits.is_none() || used.is_none() || bu.is_none() {
            "budget configuration invalid or ledger unavailable; paused until repaired".into()
        } else if lim && !free_first && !mixed_providers {
            format!(
                "Claude usage limit reached, paused until {}",
                chrono::DateTime::from_timestamp_millis(l.o.rst)
                    .map(|d| d.with_timezone(&chrono::Local).format("%H:%M").to_string())
                    .unwrap_or_default()
            )
        } else if td > 0 && used.is_some_and(|u| u >= td) {
            "daily token limit reached, paused until midnight".into()
        } else if bd > 0.0 && bu.is_some_and(|u| u >= bd) {
            format!("daily budget of ${bd:.2} reached, paused until midnight")
        } else if let Some(f) = wh {
            format!("outside working hours, resumes at {f}")
        } else {
            String::new()
        };
        let p1 = l.o.pause.clone();
        drop_(l);
        if p1 != p0 {
            self.say(
                "scout",
                if p1.is_empty() { "office resumed" } else { &p1 },
                None,
            );
        }
    }

    pub fn rl(&self, i: &Value) {
        let mut l = self.lv.lock().unwrap();
        if let Some(s) = i["status"].as_str() {
            l.o.rl = s.into();
        }
        if let Some(r) = i["resetsAt"].as_i64() {
            l.o.rst = r * 1000;
        }
        drop_(l);
        self.tick();
    }

    pub(crate) fn record_provider_failure(
        &self,
        provider: &str,
        kind: &str,
        at: i64,
    ) -> rusqlite::Result<()> {
        let mut pending = self.pending_provider_failures.lock().unwrap();
        // An older in-flight call must not replace a newer pending observation.
        if pending
            .get(provider)
            .is_some_and(|(_, previous)| *previous > at)
        {
            return Ok(());
        }
        pending.insert(provider.to_string(), (kind.to_string(), at));
        self.db.provider_failure(provider, kind, at)?;
        pending.remove(provider);
        Ok(())
    }

    /// Check and repair the process-local storage hold under the same lock
    /// as failure publication. Never admit a call while repair is uncertain.
    fn repair_provider_failure(&self, provider: &str) -> rusqlite::Result<()> {
        let mut pending = self.pending_provider_failures.lock().unwrap();
        if let Some((kind, at)) = pending.get(provider) {
            // Start the full cooldown when persistence recovers, rather than
            // allowing a long storage outage to consume the entire delay.
            self.db.provider_failure(provider, kind, now().max(*at))?;
            pending.remove(provider);
        }
        Ok(())
    }

    pub fn provider_limit(&self, model: &str) -> Option<String> {
        let provider = crate::prov::parse(model).0;
        if self.repair_provider_failure(provider).is_err() {
            return Some(format!("{provider} cooldown storage repair pending"));
        }
        let at = now();
        if provider == "cc" {
            let l = self.lv.lock().unwrap();
            if l.o.rl != "allowed" && l.o.rl != "allowed_warning" && l.o.rst > at {
                return Some(
                    "Claude usage limit is active; try another configured provider".into(),
                );
            }
        }
        if provider == "codex" {
            let usage = self.codex_usage.lock().unwrap_or_else(|e| e.into_inner());
            if crate::codex_usage::hunt_reserve_reached(&usage, at, 0.0) {
                return Some("Codex quota exhausted in a current observed window".into());
            }
        }
        match self.db.provider_cooldown(provider, at) {
            Ok(Some(v)) => Some(format!(
                "{provider} cooldown ({}) until {}",
                v["kind"].as_str().unwrap_or("unavailable"),
                chrono::DateTime::from_timestamp_millis(v["until"].as_i64().unwrap_or(at))
                    .map(|d| d
                        .with_timezone(&chrono::Local)
                        .format("%H:%M:%S")
                        .to_string())
                    .unwrap_or_default()
            )),
            Ok(None) => None,
            Err(_) => Some(format!("{provider} cooldown ledger unavailable")),
        }
    }

    /// Final provider admission serializes with failure publication, without
    /// retaining a mutex across the asynchronous provider request itself.
    pub(crate) fn admit_provider(
        &self,
        provider: &str,
        at: i64,
        lease_ms: i64,
    ) -> rusqlite::Result<crate::db::ProviderAdmission> {
        let pending = self.pending_provider_failures.lock().unwrap();
        if pending.contains_key(provider) {
            return Ok(crate::db::ProviderAdmission::Blocked);
        }
        self.db.provider_admission(provider, at, lease_ms)
    }

    /// Missing settings retain legacy defaults; unreadable or malformed
    /// settings must not silently lower an owner-configured reserve.
    pub(crate) fn codex_background_settings(&self) -> rusqlite::Result<Value> {
        use rusqlite::OptionalExtension;
        let raw: Option<String> = {
            let connection = self.db.0.lock().unwrap();
            connection
                .query_row("select v from kv where k='set'", [], |row| row.get(0))
                .optional()?
        };
        let settings = raw
            .as_deref()
            .map(crate::codex_usage::unique_json)
            .transpose()
            .map_err(|_| rusqlite::Error::InvalidQuery)?
            .unwrap_or_else(|| json!({}));
        if !settings.is_object()
            || settings
                .get("codex_hunt_reserve_percent")
                .is_some_and(|value| {
                    !value
                        .as_f64()
                        .is_some_and(|n| n.is_finite() && (0.0..=100.0).contains(&n))
                })
            || settings
                .get("codex_forecast_deferral")
                .is_some_and(|value| !value.is_boolean())
        {
            return Err(rusqlite::Error::InvalidQuery);
        }
        Ok(settings)
    }

    /// Forecasts are advisory; only explicitly opted-in background work
    /// can defer before the measured reserve threshold is reached.
    pub(crate) fn codex_background_policy_reason(&self, model: &str) -> Option<&'static str> {
        if crate::prov::parse(model).0 != "codex" {
            return None;
        }
        let Ok(settings) = self.codex_background_settings() else {
            return Some("policy_unavailable");
        };
        let reason = {
            let usage = self.codex_usage.lock().unwrap_or_else(|e| e.into_inner());
            crate::codex_usage::background_reason(&usage, now(), &settings)
        };
        reason.or_else(|| match self.db.codex_background_pending() {
            Ok(true) => Some("durable_slot_occupied"),
            Ok(false) => None,
            Err(_) => Some("durable_slot_unavailable"),
        })
    }

    fn codex_background_reason(&self, model: &str) -> Option<&'static str> {
        match self.codex_background_policy_reason(model) {
            Some("measured_reserve") => {
                Some("Codex quota reserved for fixes and independent reviews")
            }
            Some("forecast_risk") => {
                Some("Codex estimated weekly exhaustion; background work deferred")
            }
            Some("policy_unavailable") => {
                Some("Codex background quota policy unavailable; waiting for recovery")
            }
            Some("durable_slot_occupied") => {
                Some("Codex durable background slot occupied; waiting for receipt reconciliation")
            }
            Some("durable_slot_unavailable") => {
                Some("Codex durable background slot unavailable; waiting for database recovery")
            }
            _ => None,
        }
    }

    /// Observe the single background permit without acquiring or reserving it.
    pub fn codex_background_occupied(&self) -> bool {
        self.codex_background.available_permits() == 0
    }

    pub fn codex_low_priority_blocked(&self, model: &str) -> bool {
        self.codex_background_reason(model).is_some()
    }

    /// Bound concurrent low-priority calls without pretending to predict tokens.
    /// Foreground fixes and independent reviews never acquire this permit.
    pub fn reserve_codex_background(
        &self,
        model: &str,
        low_priority: bool,
    ) -> R<Option<tokio::sync::SemaphorePermit<'_>>> {
        if !low_priority || crate::prov::parse(model).0 != "codex" {
            return Ok(None);
        }
        let permit = self.codex_background.try_acquire().map_err(|_| {
            X::Lim("Codex background slot occupied; capacity reserved for priority work".into())
        })?;
        if let Some(reason) = self.codex_background_reason(model) {
            return Err(X::Lim(reason.into()));
        }
        Ok(Some(permit))
    }

    pub fn hunter_quota_blocked(self: &Arc<Self>) -> bool {
        if crate::routing::enabled(self) {
            return false;
        }
        let preferred = self.md("hunter");
        if !self.codex_low_priority_blocked(&preferred) {
            return false;
        }
        // Admission must agree with the opted-in call-level route selection.
        // The actual call still rechecks quota and provider availability.
        !matches!(
            crate::routing::adaptive_support(self, "hunter", &preferred),
            Ok(Some(_))
        )
    }

    pub fn net(&self, k: &str) -> bool {
        *self.lv.lock().unwrap().o.net.get(k).unwrap_or(&true)
    }

    pub fn note(self: &Arc<Self>, ti: &str, m: &str, p: u8) {
        let a = self.clone();
        let (ti, m) = (ti.to_string(), m.to_string());
        tokio::spawn(async move { crate::ntf::send(&a, &ti, &m, p).await });
    }
}

fn drop_<T>(_: T) {}

pub fn off_hours(w: &Value) -> Option<String> {
    if w["on"].as_bool() != Some(true) {
        return None;
    }
    let m = |s: &str| -> Option<u32> {
        let (h, mi) = s.split_once(':')?;
        Some(h.parse::<u32>().ok()? * 60 + mi.parse::<u32>().ok()?)
    };
    let (f, t) = (m(w["from"].as_str()?)?, m(w["to"].as_str()?)?);
    if f == t {
        return None;
    }
    use chrono::Timelike;
    let n = chrono::Local::now();
    let x = n.hour() * 60 + n.minute();
    let inside = if f < t {
        x >= f && x < t
    } else {
        x >= f || x < t
    };
    if inside {
        None
    } else {
        w["from"].as_str().map(String::from)
    }
}

pub fn fast() -> bool {
    std::env::var("APOLLO_OFFICE_FAST")
        .map(|v| v == "1")
        .unwrap_or(false)
}

pub async fn sl(ms: u64) {
    let ms = if fast() { (ms / 100).max(300) } else { ms };
    tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
}

#[cfg(test)]
mod provider_limit_tests {
    use super::*;

    #[test]
    fn invalid_persisted_control_settings_fail_closed_at_startup() {
        let db = Db::mem();
        db.0.lock()
            .unwrap()
            .execute_batch(
                "insert into kv(k,v) values('hold','{\"fixer\":\"true\"}'),('man','\"paused\"');",
            )
            .unwrap();
        let a = App::new(db, std::env::temp_dir(), 1, "x".into());
        assert!(WS.iter().all(|worker| a.hold(worker)));
        assert!(a.lv.lock().unwrap().o.man);

        let unreadable_db = Db::mem();
        unreadable_db
            .0
            .lock()
            .unwrap()
            .execute_batch("drop table kv")
            .unwrap();
        let unreadable = App::new(unreadable_db, std::env::temp_dir(), 1, "x".into());
        assert!(WS.iter().all(|worker| unreadable.hold(worker)));
        assert!(unreadable.lv.lock().unwrap().o.man);
    }

    #[test]
    fn claude_limit_does_not_pause_other_free_first_routes_or_remove_owner_limits() {
        let db = Db::mem();
        db.ks("set", &json!({"free_first":true,"tokday":0}));
        let a = App::new(db, std::env::temp_dir(), 1, "x".into());
        a.rl(&json!({"status":"rejected","resetsAt":now()/1000+3600}));
        assert!(a.lv.lock().unwrap().o.pause.is_empty());
        assert!(a.provider_limit("cc:sonnet").is_some());
        assert!(a.provider_limit("codex:").is_none());
        assert!(a.provider_limit("opencode:opencode/beam-free").is_none());
        assert!(!a.hold("fixer"));
        a.lv.lock().unwrap().o.man = true;
        assert!(a.hold("fixer"));
        a.lv.lock().unwrap().o.man = false;
        a.db.ks("set", &json!({"free_first":true,"tokday":1}));
        a.tok("fixture", 1, 0);
        a.tick();
        assert!(a.lv.lock().unwrap().o.pause.contains("daily token limit"));
        a.db.ks("set", &json!({"free_first":false,"tokday":0}));
        a.tick();
        assert!(a.lv.lock().unwrap().o.pause.contains("Claude usage limit"));
    }

    #[test]
    fn mixed_models_keep_non_claude_routes_available_without_enabling_fallback() {
        let db = Db::mem();
        db.ks(
            "set",
            &json!({"free_first":false,"md":{"fixer":"codex:","hunter":"codex:"}}),
        );
        let a = App::new(db, std::env::temp_dir(), 1, "x".into());
        a.rl(&json!({"status":"rejected","resetsAt":now()/1000+3600}));
        assert!(a.lv.lock().unwrap().o.pause.is_empty());
        assert!(a.provider_limit("cc:sonnet").is_some());
        assert!(a.provider_limit("claude-haiku-5-5").is_some());
        assert!(a.provider_limit("codex:").is_none());
        assert_eq!(a.md("fixer"), "codex:");
        a.lv.lock().unwrap().o.man = true;
        assert!(a.hold("fixer"));
    }

    #[test]
    fn unknown_paid_cost_pauses_configured_global_budget() {
        let a = App::new(Db::mem(), std::env::temp_dir(), 1, "x".into());
        a.db.ks("set", &json!({"budday": 1.0}));
        a.db.run(
            "insert into cost(day,repo,sub,usd) values(?,'o/r',0,null)",
            crate::pa![crate::db::day()],
        );

        a.tick();

        assert!(a.hold("fixer"));
        assert!(a.lv.lock().unwrap().o.pause.contains("ledger unavailable"));
    }

    #[test]
    fn malformed_daily_token_limit_pauses_until_configuration_is_repaired() {
        let db = Db::mem();
        db.ks("set", &json!({"tokday": "1", "budday": 0}));
        let a = App::new(db, std::env::temp_dir(), 1, "x".into());

        a.tick();

        assert!(a.hold("fixer"));
        assert!(a
            .lv
            .lock()
            .unwrap()
            .o
            .pause
            .contains("budget configuration invalid"));

        a.db.ks("set", &json!({"tokday": 1, "budday": 0}));
        a.tok("fixture", 1, 0);
        a.tick();
        assert!(a
            .lv
            .lock()
            .unwrap()
            .o
            .pause
            .contains("daily token limit reached"));

        a.db.ks("set", &json!({"tokday": 0, "budday": 0}));
        a.tick();
        assert!(a.lv.lock().unwrap().o.pause.is_empty());
    }
}

#[cfg(test)]
mod quota_reservation_tests {
    use super::*;
    #[test]
    fn failed_provider_persistence_blocks_only_that_provider_until_repaired() {
        use crate::db::ProviderAdmission;
        let a = App::new(Db::mem(), std::env::temp_dir(), 1, "x".into());
        let at = now();
        a.db.run(
            "create trigger cooldown_fault before insert on kv when new.k='provider:cooldown:codex' begin select raise(ignore); end;",
            vec![],
        );
        assert!(a.record_provider_failure("codex", "network", at).is_err());
        assert!(a.db.kg("provider:cooldown:codex").is_null());
        assert!(a
            .provider_limit("codex:")
            .unwrap()
            .contains("storage repair pending"));
        assert!(a.provider_limit("cc:sonnet").is_none());
        assert!(matches!(
            a.admit_provider("codex", at + 1, 1000).unwrap(),
            ProviderAdmission::Blocked
        ));
        assert!(matches!(
            a.admit_provider("cc", at + 1, 1000).unwrap(),
            ProviderAdmission::Ready
        ));
        // A stale observation cannot replace the held failure.
        a.record_provider_failure("codex", "quota", at - 1).unwrap();
        assert_eq!(
            a.pending_provider_failures.lock().unwrap()["codex"].0,
            "network"
        );
        a.db.run("drop trigger cooldown_fault", vec![]);
        assert!(a.provider_limit("codex:").is_some());
        let stored = a.db.kg("provider:cooldown:codex");
        assert_eq!(stored["kind"], "network");
        assert!(stored["until"].as_i64().unwrap() >= at + 30_000);
        assert!(a.pending_provider_failures.lock().unwrap().is_empty());
        assert!(matches!(
            a.admit_provider("codex", at + 1, 1000).unwrap(),
            ProviderAdmission::Blocked
        ));
        let ready = stored["until"].as_i64().unwrap();
        let ProviderAdmission::Probe(ticket) = a.admit_provider("codex", ready, 1000).unwrap()
        else {
            panic!("expected recovery probe");
        };
        assert!(a
            .db
            .finish_provider_probe("codex", &ticket, ready + 1, true)
            .unwrap());
        assert!(a.provider_limit("codex:").is_none());
    }

    #[test]
    fn opt_in_forecast_defers_only_codex_background_and_recovers() {
        let a = App::new(Db::mem(), std::env::temp_dir(), 1, "x".into());
        let t = now();
        *a.codex_usage.lock().unwrap() = json!({
            "status":"ok","updated_at":t,
            "weekly":{"remaining":60.0,"resets_at":t/1000+86400},
            "weekly_forecast":{"status":"at_risk","estimated":true,
                "method":"recent_24h","observed_hours":4.0,
                "projected_exhaust_at":t/1000+7200}
        });
        assert!(!a.codex_low_priority_blocked("codex:"));
        a.db.ks("set", &json!({"codex_forecast_deferral":true}));
        assert!(a.codex_low_priority_blocked("codex:"));
        assert!(!a.codex_low_priority_blocked("cc:sonnet"));
        assert!(a.provider_limit("codex:").is_none());
        assert!(a.reserve_codex_background("codex:", true).is_err());
        assert!(a
            .reserve_codex_background("codex:", false)
            .unwrap()
            .is_none());
        assert!(a
            .reserve_codex_background("cc:sonnet", true)
            .unwrap()
            .is_none());
        a.codex_usage.lock().unwrap()["weekly_forecast"]["status"] = json!("on_track");
        assert!(a
            .reserve_codex_background("codex:", true)
            .unwrap()
            .is_some());
        a.codex_usage.lock().unwrap()["weekly_forecast"]["status"] = json!("at_risk");
        a.codex_usage.lock().unwrap()["status"] = json!("stale");
        assert!(!a.codex_low_priority_blocked("codex:"));
    }

    #[test]
    fn concurrent_codex_background_reservation_preserves_priority_and_recovers() {
        let a = App::new(Db::mem(), std::env::temp_dir(), 1, "x".into());
        let t = now();
        *a.codex_usage.lock().unwrap() = json!({
            "status":"ok","updated_at":t,
            "five_hour":{"remaining":60,"resets_at":t/1000+3600},
            "weekly":{"remaining":70,"resets_at":t/1000+86400}
        });
        let start = std::sync::Barrier::new(3);
        let acquired = std::sync::Barrier::new(3);
        let release = std::sync::Barrier::new(3);
        let winners = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..2 {
                scope.spawn(|| {
                    start.wait();
                    let permit = a.reserve_codex_background("codex:", true);
                    if matches!(&permit, Ok(Some(_))) {
                        winners.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                    acquired.wait();
                    release.wait();
                    std::mem::drop(permit);
                });
            }
            start.wait();
            acquired.wait();
            // Always release the workers before asserting to avoid a deadlock
            // in the test itself if the observed invariant is broken.
            let occupied = a.codex_background_occupied();
            let priority = matches!(a.reserve_codex_background("codex:", false), Ok(None));
            let other = matches!(a.reserve_codex_background("cc:sonnet", true), Ok(None));
            let third = a.reserve_codex_background("codex:", true).is_err();
            release.wait();
            assert!(occupied && priority && other && third);
        });
        assert_eq!(winners.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(!a.codex_background_occupied());

        a.db.ks("set", &json!({"codex_hunt_reserve_percent":65}));
        assert!(a.reserve_codex_background("codex:", true).is_err());
        assert!(!a.codex_background_occupied());
        a.db.ks("set", &json!({"codex_hunt_reserve_percent":10}));
        assert!(a
            .reserve_codex_background("codex:", true)
            .unwrap()
            .is_some());
        a.codex_usage.lock().unwrap()["status"] = json!("stale");
        assert!(a
            .reserve_codex_background("codex:", true)
            .unwrap()
            .is_some());
        assert!(!a.codex_background_occupied());
    }

    #[test]
    fn unreadable_codex_reserve_policy_cannot_release_background_capacity() {
        let a = App::new(Db::mem(), std::env::temp_dir(), 1, "x".into());
        let t = now();
        *a.codex_usage.lock().unwrap() = json!({
            "status":"ok","updated_at":t,
            "five_hour":{"remaining":60,"resets_at":t/1000+3600}
        });
        // Legacy absence permits the usual default, not an invented reserve.
        assert!(a
            .reserve_codex_background("codex:", true)
            .unwrap()
            .is_some());
        a.db.try_ks("set", &json!({"codex_hunt_reserve_percent":80}))
            .unwrap();
        assert_eq!(
            a.codex_background_policy_reason("codex:"),
            Some("measured_reserve")
        );
        for malformed in [
            json!(null),
            json!([]),
            json!({"codex_hunt_reserve_percent":"80"}),
            json!({"codex_hunt_reserve_percent":-1}),
            json!({"codex_hunt_reserve_percent":101}),
            json!({"codex_forecast_deferral":"true"}),
        ] {
            a.db.try_ks("set", &malformed).unwrap();
            assert_eq!(
                a.codex_background_policy_reason("codex:"),
                Some("policy_unavailable")
            );
            assert!(a.reserve_codex_background("codex:", true).is_err());
            assert!(!a.codex_background_occupied());
            assert!(a
                .reserve_codex_background("codex:", false)
                .unwrap()
                .is_none());
            assert!(a
                .reserve_codex_background("cc:sonnet", true)
                .unwrap()
                .is_none());
        }
        a.db.run("update kv set v='{' where k='set'", crate::pa![]);
        assert!(a.reserve_codex_background("codex:", true).is_err());
        assert!(!a.codex_background_occupied());
        a.db.run("alter table kv rename to unavailable_kv", crate::pa![]);
        assert_eq!(
            a.codex_background_policy_reason("codex:"),
            Some("policy_unavailable")
        );
        assert!(a.reserve_codex_background("codex:", true).is_err());
        assert!(!a.codex_background_occupied());
        a.db.run("alter table unavailable_kv rename to kv", crate::pa![]);
        a.db.run("delete from kv where k='set'", crate::pa![]);
        a.db.try_ks("set", &json!({"codex_hunt_reserve_percent":10}))
            .unwrap();
        assert!(a
            .reserve_codex_background("codex:", true)
            .unwrap()
            .is_some());
        assert!(!a.codex_background_occupied());
    }

    #[test]
    fn duplicate_codex_reserve_settings_cannot_release_background_capacity() {
        let a = App::new(Db::mem(), std::env::temp_dir(), 1, "x".into());
        let t = now();
        *a.codex_usage.lock().unwrap() = json!({
            "status":"ok","updated_at":t,
            "five_hour":{"remaining":60,"resets_at":t/1000+3600}
        });
        a.db.try_ks("set", &json!({"codex_hunt_reserve_percent":10}))
            .unwrap();
        assert!(a
            .reserve_codex_background("codex:", true)
            .unwrap()
            .is_some());
        for raw in [
            r#"{"codex_hunt_reserve_percent":80,"codex_hunt_reserve_percent":10}"#,
            r#"{"codex_hunt_reserve_percent":10,"codex_hunt_reserve_percent":80}"#,
            r#"{"codex_forecast_deferral":true,"codex_forecast_deferral":false}"#,
            r#"{"codex_hunt_reserve_percent":80,"\u0063odex_hunt_reserve_percent":10}"#,
        ] {
            a.db.run(
                "update kv set v=? where k='set'",
                crate::pa![raw.to_string()],
            );
            assert_eq!(
                a.codex_background_policy_reason("codex:"),
                Some("policy_unavailable")
            );
            assert!(a.reserve_codex_background("codex:", true).is_err());
            assert!(!a.codex_background_occupied());
            assert!(a
                .reserve_codex_background("codex:", false)
                .unwrap()
                .is_none());
        }
        a.db.try_ks("set", &json!({"codex_hunt_reserve_percent":10}))
            .unwrap();
        assert!(a
            .reserve_codex_background("codex:", true)
            .unwrap()
            .is_some());
        assert!(!a.codex_background_occupied());
    }

    #[test]
    fn durable_codex_slot_is_visible_to_admission_and_releases_after_settlement() {
        let a = App::new(Db::mem(), std::env::temp_dir(), 1, "x".into());
        a.db.ks("set", &json!({"tokday":0,"budday":0}));
        let receipt = a
            .db
            .reserve_provider_usage(None, String::new(), "hunter".into(), "codex:".into(), true)
            .unwrap();
        assert_eq!(
            a.codex_background_policy_reason("codex:"),
            Some("durable_slot_occupied")
        );
        assert!(a.reserve_codex_background("codex:", true).is_err());
        assert!(!a.codex_background_occupied());
        assert!(a
            .reserve_codex_background("codex:", false)
            .unwrap()
            .is_none());
        assert!(a
            .reserve_codex_background("cc:sonnet", true)
            .unwrap()
            .is_none());
        a.db.finish_provider_usage(&receipt, [0; 4], None, true)
            .unwrap();
        assert!(a
            .reserve_codex_background("codex:", true)
            .unwrap()
            .is_some());
        a.db.run("alter table cost rename to unavailable_cost", crate::pa![]);
        assert_eq!(
            a.codex_background_policy_reason("codex:"),
            Some("durable_slot_unavailable")
        );
        assert!(a.reserve_codex_background("codex:", true).is_err());
        assert!(!a.codex_background_occupied());
        a.db.run("alter table unavailable_cost rename to cost", crate::pa![]);
        assert!(a
            .reserve_codex_background("codex:", true)
            .unwrap()
            .is_some());
    }

    #[test]
    fn codex_background_slot_preserves_foreground_and_other_providers() {
        let a = App::new(Db::mem(), std::env::temp_dir(), 1, "x".into());
        let t = now();
        *a.codex_usage.lock().unwrap() = json!({"status":"ok","updated_at":t,"five_hour":{"remaining":80,"resets_at":t/1000+3600}});
        let permit = a.reserve_codex_background("codex:", true).unwrap();
        assert!(permit.is_some());
        assert!(a.reserve_codex_background("codex:", true).is_err());
        assert!(a
            .reserve_codex_background("codex:", false)
            .unwrap()
            .is_none());
        assert!(a
            .reserve_codex_background("cc:sonnet", true)
            .unwrap()
            .is_none());
        std::mem::drop(permit);
        a.codex_usage.lock().unwrap()["five_hour"]["remaining"] = json!(10);
        assert!(a.reserve_codex_background("codex:", true).is_err());
        a.codex_usage.lock().unwrap()["five_hour"]["remaining"] = json!(80);
        assert!(a
            .reserve_codex_background("codex:", true)
            .unwrap()
            .is_some());
    }

    #[test]
    fn hunter_admission_respects_explicit_support_fallback() {
        let a = Arc::new(App::new(Db::mem(), std::env::temp_dir(), 1, "x".into()));
        let t = now();
        *a.codex_usage.lock().unwrap() = json!({"status":"ok","updated_at":t,"five_hour":{"remaining":10,"resets_at":t/1000+3600}});
        a.db.ks(
            "set",
            &json!({"md":{"hunter":"codex:","fixer":"cc:sonnet"}}),
        );
        assert!(a.hunter_quota_blocked());
        a.db.ks(
            "set",
            &json!({"adaptive_support_routing":true,"md":{"hunter":"codex:","fixer":"cc:sonnet"}}),
        );
        assert!(!a.hunter_quota_blocked());
        a.db.provider_failure("cc", "network", t).unwrap();
        assert!(a.hunter_quota_blocked());
        a.db.ks("set",&json!({"adaptive_support_routing":true,"md":{"hunter":"codex:","fixer":"ollama:local","reviewer":"cc:sonnet"}}));
        assert!(a.hunter_quota_blocked());
    }

    #[test]
    fn codex_reserve_and_exhaustion_distinguish_priority_and_staleness() {
        let a = App::new(Db::mem(), std::env::temp_dir(), 1, "x".into());
        let t = now();
        *a.codex_usage.lock().unwrap() = json!({"status":"ok","updated_at":t,"five_hour":{"remaining":10,"resets_at":t/1000+3600}});
        assert!(a.codex_low_priority_blocked("codex:"));
        assert!(!a.codex_low_priority_blocked("cc:sonnet"));
        assert!(a.provider_limit("codex:").is_none());
        a.codex_usage.lock().unwrap()["five_hour"]["remaining"] = json!(0);
        assert!(a.provider_limit("codex:").is_some());
        a.codex_usage.lock().unwrap()["status"] = json!("stale");
        assert!(a.provider_limit("codex:").is_none());
        assert!(!a.codex_low_priority_blocked("codex:"));
        a.db.provider_failure("cc", "network", t).unwrap();
        assert!(a.provider_limit("cc:sonnet").is_some());
        assert!(a.provider_limit("codex:").is_none());
    }
}
