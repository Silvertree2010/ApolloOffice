#[cfg(all(test, unix))]
pub static CLI_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
use crate::app::{Ax, Rn, R, X};
use crate::sh::{run, tool, Rq};
use rust_embed::RustEmbed;
use serde_json::{json, Value};
use std::sync::Mutex;
use std::time::Duration;

#[derive(RustEmbed)]
#[folder = "prompts/"]
struct Pr;

pub fn p(n: &str) -> String {
    Pr::get(&format!("{n}.md"))
        .map(|f| String::from_utf8_lossy(&f.data).to_string())
        .unwrap_or_default()
}

pub fn wrap(id: &str, t: &str) -> String {
    let n: String = hex::encode(rand::random::<[u8; 4]>());
    let t = t.replace(&format!("untrusted-{n}"), "untrusted");
    format!("<untrusted-{n} id=\"{id}\">\n{t}\n</untrusted-{n}>")
}

pub fn pj(t: &str) -> Value {
    let re = regex::Regex::new(r"(?s)```(?:json)?\s*(.*?)```").unwrap();
    let s = re
        .captures(t)
        .map(|c| c[1].to_string())
        .unwrap_or_else(|| t.to_string());
    let (Some(a), Some(b)) = (s.find('{'), s.rfind('}')) else {
        return Value::Null;
    };
    if b < a {
        return Value::Null;
    }
    serde_json::from_str(&s[a..=b]).unwrap_or(Value::Null)
}

pub fn by_id(js: &Value, ids: &[String]) -> Option<Value> {
    let o = js.as_object()?;
    if ids.iter().all(|i| o.contains_key(i)) {
        return Some(js.clone());
    }
    let v: Vec<&Value> = o.values().collect();
    if v.len() != ids.len() || !v.iter().all(|x| x.is_object()) {
        return None;
    }
    Some(Value::Object(
        ids.iter().cloned().zip(v.into_iter().cloned()).collect(),
    ))
}

#[derive(Clone)]
pub struct Ask {
    pub w: &'static str,
    pub md: String,
    pub sys: String,
    pub p: String,
    pub job: Option<i64>,
    pub repo: Option<String>,
    pub turns: u32,
    pub ef: Option<&'static str>,
    pub t: u64,
    pub rn: Option<Rn>,
}

impl Ask {
    pub fn new(w: &'static str, md: String, sys: String, p: String) -> Ask {
        Ask {
            w,
            md,
            sys,
            p,
            job: None,
            repo: None,
            turns: 1,
            ef: None,
            t: 1800,
            rn: None,
        }
    }
}

pub fn mname(md: &str) -> String {
    let s = md.trim_start_matches("claude-");
    let mut ps: Vec<&str> = s.split('-').collect();
    if ps.is_empty() {
        return md.into();
    }
    let f = ps.remove(0);
    let n: Vec<&str> = ps
        .into_iter()
        .take_while(|x| x.chars().all(|c| c.is_ascii_digit()) && x.len() < 4)
        .collect();
    let mut c = f.chars();
    let f = c
        .next()
        .map(|x| x.to_uppercase().collect::<String>() + c.as_str())
        .unwrap_or_default();
    if n.is_empty() {
        format!("Claude {f}")
    } else {
        format!("Claude {f} {}", n.join("."))
    }
}

const LIM: &str = r"(?i)usage limit|rate.?limit|limit reached|429|overloaded";

pub async fn ask(a: &Ax, o: Ask) -> R<(String, Value)> {
    // The scheduler owns retry deadlines and checkout checkpoints. Sleeping
    // here would keep a lane occupied by work that cannot dispatch.
    owner_admission(a, o.job, o.repo.as_deref())?;
    // Coding/reproduction retries are controlled by the pipeline, where actual
    // verification failures (rather than just provider errors) are available.
    if !crate::routing::enabled(a) || matches!(o.w, "fixer" | "repro" | "reviewer") {
        let mut o = o;
        if let Some(decision) = crate::routing::adaptive_support(a, o.w, &o.md)? {
            let model = decision["model"]
                .as_str()
                .ok_or_else(|| X::E("support route missing model".into()))?;
            a.db.ks(&format!("adaptive:support:{}", o.w), &decision);
            a.say(
                o.w,
                &format!("adaptive support: {} -> {model}", o.md),
                o.job,
            );
            o.md = model.to_string();
        }
        return ask1(a, o).await;
    }
    let mut feedback = String::new();
    for (attempt, md) in crate::routing::plan_for(a, o.w).into_iter().enumerate() {
        let mut q = o.clone();
        q.md = md.clone();
        q.p.push_str(&feedback);
        crate::routing::event(a, o.job, o.w, attempt, &md, &feedback);
        match ask1(a, q).await {
            Ok(v) if !v.1.is_null() || o.w == "test" => return Ok(v),
            Ok(_) => {
                feedback =
                    "\nPrevious attempt returned no valid JSON. Return the requested JSON schema."
                        .into()
            }
            Err(X::Back(e)) => return Err(X::Back(e)),
            Err(X::Drop(e)) => return Err(X::Drop(e)),
            Err(X::Defer(e)) => return Err(X::Defer(e)),
            Err(e) => {
                feedback = format!(
                    "\nPrevious attempt failed: {}",
                    crate::sh::head(&e.to_string(), 1000)
                )
            }
        }
    }
    Err(X::E(format!("free-first attempts exhausted: {feedback}")))
}

pub fn rbud(a: &Ax, j: Option<i64>) -> Option<String> {
    match job_repo(a, j?) {
        Ok(repo) => repo_budget(a, &repo),
        Err(reason) => Some(reason),
    }
}

/// Repository of a provider job. A failed read is reported as a database
/// condition, never as a missing job or a changed repository.
fn job_repo(a: &Ax, id: i64) -> Result<String, String> {
    match a.db.try_job_repo(id) {
        Ok(Some(repo)) => Ok(repo),
        Ok(None) => Err("provider job context unavailable".into()),
        Err(error) => Err(format!(
            "provider job context read failed; waiting for database recovery: {error}"
        )),
    }
}

/// Confirms that the job still belongs to `repo` before provider admission.
/// A missing or reassigned job is a context change; a failed read is not.
fn job_repo_matches(a: &Ax, id: i64, repo: &str) -> Result<(), String> {
    match a.db.try_job_repo(id) {
        Ok(Some(current)) if current == repo => Ok(()),
        Ok(_) => Err("provider repository context changed".into()),
        Err(error) => Err(format!(
            "provider job context read failed; waiting for database recovery: {error}"
        )),
    }
}

fn repo_budget(a: &Ax, r: &str) -> Option<String> {
    let rows = match a
        .db
        .try_all("select bud from rp where full=?", crate::pa![r.to_string()])
    {
        Ok(rows) => rows,
        Err(_) => {
            return Some(format!(
                "{r}: budget configuration unavailable; waiting for database recovery"
            ))
        }
    };
    let Some(b) = rows.first().and_then(|row| row["bud"].as_f64()) else {
        return Some(format!("{r}: budget configuration unavailable"));
    };
    if b <= 0.0 {
        return None;
    }
    match a.db.try_usd(Some(r)) {
        Ok(used) if used < b => return None,
        Ok(_) => {}
        Err(_) => {
            return Some(format!(
                "{r}: cost ledger unavailable; waiting for database recovery"
            ))
        }
    }
    Some(format!(
        "{r} reached its daily budget of ${b:.2}, waiting until midnight"
    ))
}

#[derive(Clone, Copy, Debug, Default)]
struct UsageSnapshot {
    tokens: [i64; 4],
    complete: bool,
    seen: bool,
}

fn non_negative_count(value: &Value, key: &str) -> Option<i64> {
    value.get(key)?.as_i64().filter(|count| *count >= 0)
}

fn optional_non_negative_count(value: &Value, key: &str) -> Option<i64> {
    match value.get(key) {
        None | Some(Value::Null) => Some(0),
        Some(value) => value.as_i64().filter(|count| *count >= 0),
    }
}

fn claude_usage(value: &Value) -> Option<[i64; 4]> {
    Some([
        non_negative_count(value, "input_tokens")?,
        optional_non_negative_count(value, "cache_creation_input_tokens")?,
        optional_non_negative_count(value, "cache_read_input_tokens")?,
        non_negative_count(value, "output_tokens")?,
    ])
}

fn codex_usage(value: &Value) -> Option<[i64; 4]> {
    let input = non_negative_count(value, "input_tokens")?;
    let cached = optional_non_negative_count(value, "cached_input_tokens")?;
    if cached > input {
        return None;
    }
    Some([
        input - cached,
        0,
        cached,
        non_negative_count(value, "output_tokens")?,
    ])
}

fn api_usage(provider: &str, format: &str, value: &Value) -> Option<[i64; 4]> {
    if value["usage_unavailable"] == true {
        return None;
    }
    if format == "anthropic" {
        return claude_usage(&value["usage"]);
    }
    if provider == "ollama" {
        return Some([
            non_negative_count(value, "prompt_eval_count")?,
            0,
            0,
            non_negative_count(value, "eval_count")?,
        ]);
    }
    let usage = &value["usage"];
    let input = non_negative_count(usage, "prompt_tokens")?;
    let cached = optional_non_negative_count(&usage["prompt_tokens_details"], "cached_tokens")?;
    if cached > input {
        return None;
    }
    Some([
        input - cached,
        0,
        cached,
        non_negative_count(usage, "completion_tokens")?,
    ])
}

fn observed_usage(tokens: Option<[i64; 4]>) -> UsageSnapshot {
    UsageSnapshot {
        tokens: tokens.unwrap_or([0; 4]),
        complete: tokens.is_some(),
        seen: true,
    }
}

fn reserve_cost(a: &Ax, request: &Ask) -> R<crate::db::ProviderUsageReceipt> {
    reserve_cost_with_class(a, request, None)
}

fn reserve_cost_with_class(
    a: &Ax,
    request: &Ask,
    codex_class: Option<bool>,
) -> R<crate::db::ProviderUsageReceipt> {
    let repo = match (&request.repo, request.job) {
        (Some(repo), Some(job)) => {
            job_repo_matches(a, job, repo).map_err(X::Defer)?;
            repo.clone()
        }
        (Some(repo), None) => repo.clone(),
        (None, Some(job)) => job_repo(a, job).map_err(X::Defer)?,
        (None, None) => String::new(),
    };
    let subscription = matches!(crate::prov::parse(&request.md).0, "cc" | "codex");
    let result = if let Some(class) = codex_class {
        a.db.reserve_provider_usage_checked(
            request.job,
            repo,
            request.w.to_string(),
            request.md.clone(),
            subscription,
            Some(class),
        )
    } else {
        a.db.reserve_provider_usage(
            request.job,
            repo,
            request.w.to_string(),
            request.md.clone(),
            subscription,
        )
    };
    result.map_err(|error| {
        eprintln!("provider usage reservation failed: {error}");
        X::Defer("provider usage ledger unavailable; waiting for database recovery".into())
    })
}

fn record_provider_failure_after_uncertain_usage(a: &Ax, provider: &str, error: &X) {
    let kind = match error {
        X::Lim(_) => Some("quota"),
        X::Net(_) => Some("network"),
        _ => None,
    };
    if let Some(kind) = kind {
        if let Err(storage_error) = a.record_provider_failure(provider, kind, crate::db::now()) {
            eprintln!("provider failure persistence failed after uncertain usage: {storage_error}");
        }
    }
}

fn persist_cost(
    a: &Ax,
    receipt: &crate::db::ProviderUsageReceipt,
    usage: UsageSnapshot,
    reported_usd: Option<f64>,
) -> R<()> {
    let usd = match reported_usd {
        Some(value) => Some(value),
        None => crate::prov::px(a, &receipt.model).and_then(|prices| {
            if prices
                .iter()
                .any(|price| !price.is_finite() || *price < 0.0)
            {
                return None;
            }
            let total = (0..4)
                .map(|index| usage.tokens[index] as f64 * prices[index])
                .sum::<f64>()
                / 1e6;
            (total.is_finite() && total >= 0.0).then_some(total)
        }),
    };
    a.db.finish_provider_usage(receipt, usage.tokens, usd, usage.complete)
        .map_err(|error| {
            eprintln!("provider usage ledger finalization failed: {error}");
            X::Defer("provider usage ledger unavailable; waiting for database recovery".into())
        })?;

    if !usage.complete {
        a.tick();
        return Ok(());
    }
    if receipt.subscription {
        return Ok(());
    }

    let day = &receipt.day;
    let global_budget = a.set()["budday"].as_f64().unwrap_or(0.0);
    if global_budget > 0.0 {
        match a.db.try_usd(None) {
            Ok(used) if used >= global_budget && a.db.kg("bud.n").as_str() != Some(day) => {
                a.db.ks("bud.n", &json!(day));
                a.note(
                    "Budget reached",
                    &format!("The daily budget of ${global_budget:.2} is used up. The office pauses until midnight."),
                    4,
                );
                a.tick();
            }
            Err(_) => a.tick(),
            _ => {}
        }
    }
    if receipt.repo.is_empty() {
        return Ok(());
    }
    let key = format!("bud.n:{}", receipt.repo);
    if matches!(repo_budget(a, &receipt.repo), Some(reason) if reason.contains("reached its daily budget"))
        && a.db.kg(&key).as_str() != Some(day)
    {
        a.db.ks(&key, &json!(day));
        a.note(
            "Budget reached",
            &format!(
                "{} used up its daily budget. Its jobs wait until midnight.",
                receipt.repo
            ),
            4,
        );
    }
    Ok(())
}

fn record_cost(
    a: &Ax,
    receipt: &crate::db::ProviderUsageReceipt,
    usage: UsageSnapshot,
    reported_usd: Option<f64>,
) -> R<()> {
    persist_cost(a, receipt, usage, reported_usd)?;
    if usage.complete {
        Ok(())
    } else {
        Err(X::Defer(
            "provider usage is incomplete; the attempt needs reconciliation".into(),
        ))
    }
}

#[cfg(test)]
fn cost(a: &Ax, request: &Ask, tokens: [i64; 4], usd: Option<f64>) {
    let receipt = reserve_cost(a, request).expect("test provider usage reservation");
    record_cost(
        a,
        &receipt,
        UsageSnapshot {
            tokens,
            complete: true,
            seen: true,
        },
        usd,
    )
    .expect("test provider usage finalization");
}

// Recheck owner policy for each actual provider attempt, not just at the
// beginning of a multi-provider plan. A local deferral is not a provider fault.
fn owner_admission(a: &Ax, job: Option<i64>, repo: Option<&str>) -> R<()> {
    a.tick();
    {
        let live = a.lv.lock().unwrap();
        if live.o.man {
            return Err(X::Defer("office manually paused".into()));
        }
        if !live.o.pause.is_empty() {
            return Err(X::Defer(live.o.pause.clone()));
        }
    }
    if let Some(repo) = repo {
        if let Some(id) = job {
            job_repo_matches(a, id, repo).map_err(X::Defer)?;
        }
        if let Some(reason) = repo_budget(a, repo) {
            return Err(X::Defer(reason));
        }
    } else if let Some(reason) = rbud(a, job) {
        return Err(X::Defer(reason));
    }
    Ok(())
}

// A missing or malformed job cannot prove that a new Codex call is
// foreground work. Read the actual payload instead of Job::of defaults.
fn codex_low_priority(a: &Ax, o: &Ask) -> R<bool> {
    if crate::prov::parse(&o.md).0 != "codex" {
        return Ok(false);
    }
    if o.w == "hunter" {
        return Ok(true);
    }
    if !matches!(o.w, "fixer" | "repro") {
        return Ok(false);
    }
    let Some(id) = o.job else {
        return Ok(false);
    };
    let unavailable = || X::Defer("Codex work classification unavailable".into());
    let raw: String =
        a.db.0
            .lock()
            .unwrap()
            .query_row("select d from jobs where id=?", [id], |row| row.get(0))
            .map_err(|_| unavailable())?;
    crate::db::codex_job_classification(&raw).map_err(|_| unavailable())
}

pub async fn ask1(a: &Ax, mut o: Ask) -> R<(String, Value)> {
    owner_admission(a, o.job, o.repo.as_deref())?;
    crate::routing::validate(a, &o.md)?;
    if let Some(reason) = a.provider_limit(&o.md) {
        return Err(X::Lim(reason));
    }
    let low_priority = codex_low_priority(a, &o)?;
    let _codex_background = a.reserve_codex_background(&o.md, low_priority)?;
    if crate::routing::enabled(a) && crate::routing::is_free(&o.md) {
        o.t = o.t.min(240);
        o.turns = o.turns.min(24);
    }
    a.stmd(o.w, &o.md);
    if let Some(r) = o.rn.as_mut() {
        r.w = o.w.to_string();
        r.md = o.md.clone();
    }
    let provider = crate::prov::parse(&o.md).0;
    let lease_ms =
        o.t.saturating_mul(1000)
            .saturating_add(60_000)
            .min(3_660_000) as i64;
    let probe = match a.admit_provider(provider, crate::db::now(), lease_ms) {
        Ok(crate::db::ProviderAdmission::Ready) => None,
        Ok(crate::db::ProviderAdmission::Probe(ticket)) => Some(ticket),
        Ok(crate::db::ProviderAdmission::Blocked) => {
            return Err(X::Lim(format!(
                "{provider} recovery probe or cooldown active"
            )));
        }
        Err(error) => {
            return Err(X::E(format!(
                "provider admission ledger unavailable: {error}"
            )))
        }
    };
    let mut dispatched = false;
    let result = match provider {
        "cc" => cc(a, o, &mut dispatched).await,
        "codex" => {
            let class =
                (matches!(o.w, "fixer" | "repro") && o.job.is_some()).then_some(low_priority);
            codex(a, o, &mut dispatched, class).await
        }
        _ => api(a, o, &mut dispatched).await,
    };
    // Only actual provider-call failures update cooldowns. A preflight refusal
    // must never extend the deadline on every retry.
    let kind = if dispatched {
        match &result {
            Err(X::Lim(_)) => Some("quota"),
            Err(X::Net(_)) => Some("network"),
            _ => None,
        }
    } else {
        None
    };
    if let Some(kind) = kind {
        if let Err(error) = a.record_provider_failure(provider, kind, crate::db::now()) {
            eprintln!("provider cooldown persistence failed: {error}");
        }
    } else if let Some(ticket) = probe {
        let at = crate::db::now();
        let resolution = if dispatched {
            a.db.finish_provider_probe(provider, &ticket, at, result.is_ok())
        } else {
            a.db.release_provider_probe(provider, &ticket, at)
        };
        if let Err(error) = resolution {
            eprintln!("provider recovery persistence failed: {error}");
        }
    }
    result
}

fn reg(a: &Ax, rn: &Rn) -> (String, std::path::PathBuf) {
    let tk = hex::encode(rand::random::<[u8; 16]>());
    a.runs.lock().unwrap().insert(tk.clone(), rn.clone());
    let tf = a.dd.join("run").join(format!("{tk}.tok"));
    let _ = std::fs::create_dir_all(tf.parent().unwrap());
    let _ = std::fs::write(&tf, &tk);
    (tk, tf)
}

pub async fn cctok(a: &Ax) -> R<Option<String>> {
    let t = crate::vault::get(a, "cc").map_err(X::E)?;
    if !t.is_empty() {
        return Ok(Some(t));
    }
    let kc = a.set()["prov"]["cc"]["kc"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_string();
    if kc.is_empty() {
        return Ok(None);
    }
    let r = run(
        "security",
        &[
            "find-generic-password".into(),
            "-s".into(),
            kc.clone(),
            "-w".into(),
        ],
        Rq {
            t: 15,
            ..Default::default()
        },
    )
    .await;
    if r.c != 0 || r.o.trim().is_empty() {
        return Err(X::E(format!(
            "Claude Code token not found in keychain item {kc}"
        )));
    }
    Ok(Some(r.o.trim().to_string()))
}

// A result body is data, not proof of a successful provider invocation.
fn record_claude_terminal(status: &mut Option<bool>, event: &Value) {
    let success = event["subtype"] == "success" && event["is_error"].as_bool() == Some(false);
    // Exactly one terminal result is expected. A duplicate cannot turn a
    // previous failure (or an ambiguous stream) into a successful verdict.
    *status = Some(status.is_none() && success);
}

fn claude_result(
    txt: String,
    error: &str,
    terminal: Option<bool>,
    exit: i32,
) -> R<(String, Value)> {
    if terminal != Some(true) || exit != 0 || txt.trim().is_empty() {
        if regex::Regex::new(LIM).unwrap().is_match(error) {
            return Err(X::Lim(crate::sh::head(error.trim(), 200)));
        }
        if crate::app::netish(error) {
            return Err(X::Net(crate::sh::head(error.trim(), 200)));
        }
        return Err(X::E(format!(
            "claude did not complete successfully (exit {exit}, terminal {terminal:?}): {}",
            crate::sh::head(error.trim(), 300)
        )));
    }
    let js = pj(&txt);
    Ok((txt, js))
}

async fn cc(a: &Ax, o: Ask, dispatched: &mut bool) -> R<(String, Value)> {
    let e0 = a.dd.join("empty");
    let rd = a.dd.join("run");
    let sf = rd.join(format!("sys-{}.md", hex::encode(rand::random::<[u8; 8]>())));
    let sfs = sf.display().to_string();
    let md = crate::prov::parse(&o.md).1;
    let mut av: Vec<String> = vec![
        "-p",
        "--model",
        &md,
        "--setting-sources",
        "project",
        "--strict-mcp-config",
        "--no-session-persistence",
        "--system-prompt-file",
        &sfs,
        "--output-format",
        "stream-json",
        "--verbose",
        "--max-turns",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    av.push(o.turns.to_string());
    // Worker Claude (provider cc) corre sempre em esforço baixo — escolha do
    // owner (claude-opus-4-8 low) para equilibrar custo/velocidade. O esforço da
    // etapa é ignorado aqui; os provedores não-cc mantêm o seu esforço próprio.
    let _ = o.ef;
    av.extend(["--effort".into(), "low".into()]);
    let mut tk = String::new();
    let mut mf = None;
    a.st(o.w, "work", o.job, "");
    let txt = Mutex::new(String::new());
    let err = Mutex::new(String::new());
    let terminal = Mutex::new(None);
    let us = Mutex::new(UsageSnapshot::default());
    let reported_usd = Mutex::new(None::<f64>);
    let ax = a.clone();
    let w = o.w;
    let j = o.job;
    let ln = |l: &str| {
        let Ok(d) = serde_json::from_str::<Value>(l) else {
            return;
        };
        match d["type"].as_str().unwrap_or("") {
            "rate_limit_event" => ax.rl(&d["rate_limit_info"]),
            "assistant" => {
                for c in d["message"]["content"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
                {
                    if c["type"] == "text" {
                        let s = c["text"].as_str().unwrap_or("").trim().to_string();
                        if !s.is_empty() && !s.starts_with("```") && !s.starts_with('{') {
                            ax.say(w, &s, j);
                        }
                    } else if c["type"] == "tool_use" {
                        ax.say(
                            w,
                            &format!(
                                "→ {} {}",
                                c["name"]
                                    .as_str()
                                    .unwrap_or("")
                                    .replace("mcp__office__", ""),
                                crate::sh::head(&c["input"].to_string(), 160)
                            ),
                            j,
                        );
                    }
                }
            }
            "result" => {
                *txt.lock().unwrap() = d["result"].as_str().unwrap_or("").to_string();
                let mut usage = us.lock().unwrap();
                if usage.seen {
                    usage.complete = false;
                } else {
                    *usage = observed_usage(claude_usage(&d["usage"]));
                    *reported_usd.lock().unwrap() = d["total_cost_usd"].as_f64();
                }
                let mut status = terminal.lock().unwrap();
                record_claude_terminal(&mut status, &d);
                if *status != Some(true) {
                    *err.lock().unwrap() = format!(
                        "{} {}",
                        d["subtype"].as_str().unwrap_or(""),
                        d["result"].as_str().unwrap_or("")
                    );
                }
            }
            _ => {}
        }
    };
    let rm: Vec<String> = [
        "CLAUDECODE",
        "CLAUDE_CODE_CHILD_SESSION",
        "CLAUDE_PID",
        "CLAUDE_CODE_SESSION_ID",
        "CLAUDE_CODE_ENTRYPOINT",
        "CLAUDE_CODE_EXECPATH",
        "CLAUDE_CODE_SESSION_ATTENDED",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    let mut env = vec![
        ("CLAUDE_CODE_DISABLE_AUTO_MEMORY".into(), "1".into()),
        ("MCP_TOOL_TIMEOUT".into(), "3600000".into()),
        ("DISABLE_AUTOUPDATER".into(), "1".into()),
        ("DISABLE_TELEMETRY".into(), "1".into()),
    ];
    match cctok(a).await {
        Ok(Some(t)) => env.push(("CLAUDE_CODE_OAUTH_TOKEN".into(), t)),
        Ok(None) => {}
        Err(e) => return Err(e),
    }
    let receipt = reserve_cost(a, &o)?;
    let _ = std::fs::create_dir_all(&e0);
    let _ = std::fs::create_dir_all(&rd);
    let _ = std::fs::write(&sf, &o.sys);
    if let Some(rn) = &o.rn {
        let (t, tf) = reg(a, rn);
        tk = t;
        let f = a.dd.join("run").join(format!("{tk}.json"));
        let _ = std::fs::write(&f, json!({"mcpServers": {"office": {"type": "stdio", "command": a.me.display().to_string(), "args": ["mcp", a.port.to_string(), format!("@{}", tf.display())]}}}).to_string());
        av.extend([
            "--mcp-config".into(),
            f.display().to_string(),
            "--tools".into(),
            "".into(),
            "--allowedTools".into(),
            "mcp__office".into(),
        ]);
        mf = Some((f, tf));
    } else {
        av.extend(["--tools".into(), "".into()]);
    }
    let (r, spawned) = crate::sh::run_with_spawn(
        &tool("claude"),
        &av,
        Rq {
            i: Some(o.p.clone()),
            t: o.t,
            env,
            rm,
            cwd: Some(e0),
            ln: Some(&ln),
            keep: false,
            strip_provider_secrets: crate::routing::enabled(a),
            strip_worker_secrets: false,
        },
    )
    .await;
    *dispatched = spawned;
    if !tk.is_empty() {
        a.runs.lock().unwrap().remove(&tk);
    }
    let _ = std::fs::remove_file(&sf);
    if let Some((f, tf)) = mf {
        let _ = std::fs::remove_file(f);
        let _ = std::fs::remove_file(tf);
    }
    let usage = *us.lock().unwrap();
    let reported_usd = *reported_usd.lock().unwrap();
    let txt = txt.into_inner().unwrap();
    let er = format!(
        "{} {}",
        err.into_inner().unwrap(),
        crate::sh::last(&r.e, 500)
    );
    let result = if spawned {
        claude_result(txt, &er, terminal.into_inner().unwrap(), r.c)
    } else {
        Err(X::E(format!(
            "claude process could not start: {}",
            crate::sh::head(er.trim(), 300)
        )))
    };
    if spawned {
        if !usage.complete {
            if let Err(error) = &result {
                record_provider_failure_after_uncertain_usage(a, "cc", error);
            }
        }
        record_cost(a, &receipt, usage, reported_usd)?;
    } else {
        record_cost(a, &receipt, observed_usage(Some([0; 4])), None)?;
    }
    result
}

// A completed agent message (or --output-last-message file) is not a
// successful turn receipt. Top-level error is fatal in the exec JSONL
// protocol; item-level errors remain ordinary tool diagnostics.
fn record_codex_terminal(terminal: &mut Option<bool>, event: &Value) {
    match event["type"].as_str() {
        Some("turn.completed") => *terminal = Some(terminal.is_none()),
        Some("turn.failed" | "error") => *terminal = Some(false),
        _ => {}
    }
}

fn codex_result(txt: String, error: &str, terminal: Option<bool>, exit: i32) -> R<(String, Value)> {
    if terminal != Some(true) || exit != 0 || txt.trim().is_empty() {
        if txt.trim().is_empty() && regex::Regex::new(LIM).unwrap().is_match(error) {
            return Err(X::Lim(crate::sh::head(error.trim(), 200)));
        }
        if crate::app::netish(error) {
            return Err(X::Net(crate::sh::head(error.trim(), 200)));
        }
        return Err(X::E(format!(
            "codex did not complete successfully (exit {exit}, terminal {terminal:?}): {}",
            crate::sh::last(error.trim(), 300)
        )));
    }
    let js = pj(&txt);
    Ok((txt, js))
}

async fn codex(a: &Ax, o: Ask, dispatched: &mut bool, class: Option<bool>) -> R<(String, Value)> {
    let md = crate::prov::parse(&o.md).1;
    let rd =
        a.dd.join("run")
            .join(format!("cx-{}", hex::encode(rand::random::<[u8; 8]>())));
    let mut av: Vec<String> = [
        "exec",
        "--json",
        "--skip-git-repo-check",
        "--ephemeral",
        "--ignore-user-config",
        "--ignore-rules",
        "-s",
        "read-only",
        "--color",
        "never",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    for f in [
        "shell_tool",
        "unified_exec",
        "browser_use",
        "browser_use_external",
        "computer_use",
        "image_generation",
        "hooks",
    ] {
        av.extend(["--disable".into(), f.into()]);
    }
    av.extend(["-C".into(), rd.display().to_string()]);
    for c in [
        "approval_policy=\"never\"",
        "apps._default.enabled=false",
        "include_apply_patch_tool=false",
        "tools.web_search=false",
    ] {
        av.extend(["-c".into(), c.into()]);
    }
    let lf = rd.join("last.txt");
    av.extend(["-o".into(), lf.display().to_string()]);
    let mut tk = String::new();
    if !md.is_empty() {
        av.extend(["-m".into(), md]);
    }
    if let Some(e) = o.ef {
        av.extend(["-c".into(), format!("model_reasoning_effort=\"{e}\"")]);
    }
    a.st(o.w, "work", o.job, "");
    let txt = Mutex::new(String::new());
    let err = Mutex::new(String::new());
    let terminal = Mutex::new(None);
    let us = Mutex::new(UsageSnapshot::default());
    let ax = a.clone();
    let (w, j) = (o.w, o.job);
    let ln = |l: &str| {
        let Ok(d) = serde_json::from_str::<Value>(l) else {
            return;
        };
        record_codex_terminal(&mut terminal.lock().unwrap(), &d);
        match d["type"].as_str().unwrap_or("") {
            "item.completed" | "item.started" => {
                let it = &d["item"];
                match it["type"].as_str().unwrap_or("") {
                    "agent_message" if d["type"] == "item.completed" => {
                        let t = it["text"].as_str().unwrap_or("").to_string();
                        if !t.trim().starts_with('{') && !t.trim().starts_with("```") {
                            ax.say(w, &t, j);
                        }
                        *txt.lock().unwrap() = t;
                    }
                    "mcp_tool_call" if d["type"] == "item.started" => ax.say(
                        w,
                        &format!(
                            "→ {} {}",
                            it["tool"].as_str().unwrap_or(""),
                            crate::sh::head(&it["arguments"].to_string(), 160)
                        ),
                        j,
                    ),
                    _ => {}
                }
            }
            "turn.completed" => {
                let mut usage = us.lock().unwrap();
                if usage.seen {
                    usage.complete = false;
                } else {
                    *usage = observed_usage(codex_usage(&d["usage"]));
                }
            }
            "turn.failed" | "error" => {
                let m = d["error"]["message"]
                    .as_str()
                    .or(d["message"].as_str())
                    .unwrap_or("")
                    .to_string();
                err.lock().unwrap().push_str(&format!(" {m}"));
            }
            _ => {}
        }
    };
    let receipt = reserve_cost_with_class(a, &o, class)?;
    let _ = std::fs::create_dir_all(&rd);
    if let Some(rn) = &o.rn {
        let (t, tf) = reg(a, rn);
        tk = t;
        av.extend([
            "-c".into(),
            format!(
                "mcp_servers.office.command={}",
                json!(a.me.display().to_string())
            ),
        ]);
        av.extend([
            "-c".into(),
            format!(
                "mcp_servers.office.args={}",
                json!(["mcp", a.port.to_string(), format!("@{}", tf.display())])
            ),
        ]);
        for c in [
            "mcp_servers.office.tool_timeout_sec=3600",
            "mcp_servers.office.default_tools_approval_mode=\"approve\"",
        ] {
            av.extend(["-c".into(), c.into()]);
        }
    }
    av.push("-".into());
    let (r, spawned) = crate::sh::run_with_spawn(
        &tool("codex"),
        &av,
        Rq {
            i: Some(format!("{}\n\n---\n\n{}", o.sys, o.p)),
            t: o.t,
            strip_provider_secrets: crate::routing::enabled(a),
            cwd: Some(rd.clone()),
            ln: Some(&ln),
            ..Default::default()
        },
    )
    .await;
    *dispatched = spawned;
    if !tk.is_empty() {
        a.runs.lock().unwrap().remove(&tk);
    }
    let mut txt = txt.into_inner().unwrap();
    if txt.trim().is_empty() {
        txt = std::fs::read_to_string(&lf).unwrap_or_default();
    }
    let _ = std::fs::remove_dir_all(&rd);
    let usage = *us.lock().unwrap();
    let er = format!(
        "{} {}",
        err.into_inner().unwrap(),
        crate::sh::last(&r.e, 500)
    );
    let result = if spawned {
        codex_result(txt, &er, terminal.into_inner().unwrap(), r.c)
    } else {
        Err(X::E(format!(
            "codex process could not start: {}",
            crate::sh::head(er.trim(), 300)
        )))
    };
    if spawned {
        if !usage.complete {
            if let Err(error) = &result {
                record_provider_failure_after_uncertain_usage(a, "codex", error);
            }
        }
        record_cost(a, &receipt, usage, None)?;
    } else {
        record_cost(a, &receipt, observed_usage(Some([0; 4])), None)?;
    }
    result
}

fn prepare_post(
    a: &Ax,
    u: &str,
    h: &[(&'static str, String)],
    b: &Value,
    t: Duration,
) -> R<(reqwest::Client, reqwest::Request)> {
    #[cfg(unix)]
    let bridge_client = if u == "unix://apollo-opencode/chat/completions" {
        // A private local socket avoids exposing an inference server over TCP.
        let default = std::env::var_os("HOME")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join(".local/state/apollo-opencode/bridge.sock");
        let socket = std::env::var_os("APOLLO_OFFICE_OPENCODE_SOCKET")
            .map(std::path::PathBuf::from)
            .unwrap_or(default);
        Some(
            reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .unix_socket(socket)
                .build()
                .map_err(|e| X::E(e.to_string()))?,
        )
    } else {
        None
    };
    #[cfg(not(unix))]
    let bridge_client: Option<reqwest::Client> = None;
    let (client, url) = if let Some(ref c) = bridge_client {
        (c, "http://localhost/chat/completions")
    } else {
        (&a.hc, u)
    };
    let mut payload = b.clone();
    if bridge_client.is_some() {
        payload["timeout_seconds"] = json!(t.as_secs().clamp(1, 120));
    }
    let mut q = client.post(url).timeout(t).json(&payload);
    for (k, v) in h {
        if !v.is_empty() {
            q = q.header(*k, v);
        }
    }
    let request = q
        .build()
        .map_err(|_| X::E("could not construct provider request".into()))?;
    if !matches!(request.url().scheme(), "http" | "https") {
        return Err(X::E("unsupported provider request scheme".into()));
    }
    Ok((client.clone(), request))
}

async fn post(
    client: &reqwest::Client,
    request: reqwest::Request,
    t: Duration,
    dispatched: &mut bool,
) -> R<Value> {
    *dispatched = true;
    let r = client.execute(request).await.map_err(|e| {
        if e.is_timeout() {
            X::E(format!("request timed out after {} s", t.as_secs()))
        } else {
            X::Net(crate::sh::head(&e.to_string(), 200))
        }
    })?;
    let st = r.status().as_u16();
    let tx = r.text().await.unwrap_or_default();
    let m = serde_json::from_str::<Value>(&tx)
        .ok()
        .and_then(|v| {
            v["error"]["message"]
                .as_str()
                .or(v[0]["error"]["message"].as_str())
                .map(String::from)
        })
        .unwrap_or_else(|| crate::sh::head(&tx, 300));
    if st == 429
        || st == 529
        || st == 402
        || m.to_lowercase().contains("quota")
        || m.to_lowercase().contains("credit balance")
    {
        return Err(X::Lim(format!("{st} {}", crate::sh::head(&m, 200))));
    }
    if st >= 500 {
        return Err(X::Net(format!("HTTP {st}: {}", crate::sh::head(&m, 200))));
    }
    if st >= 400 {
        return Err(X::E(format!("HTTP {st}: {m}")));
    }
    serde_json::from_str(&tx).map_err(|e| X::E(format!("unreadable answer: {e}")))
}

struct AccountedPost<'a> {
    provider: &'a str,
    format: &'a str,
    url: &'a str,
    headers: &'a [(&'static str, String)],
    body: &'a Value,
    timeout: Duration,
}

async fn post_accounted(
    a: &Ax,
    request: &Ask,
    post_request: AccountedPost<'_>,
    dispatched: &mut bool,
) -> R<Value> {
    // Request construction is local: reject before creating a durable receipt.
    // Once execute starts, failures remain ambiguous even if no reply arrives.
    let (client, prepared) = prepare_post(
        a,
        post_request.url,
        post_request.headers,
        post_request.body,
        post_request.timeout,
    )?;
    let receipt = reserve_cost(a, request)?;
    match post(&client, prepared, post_request.timeout, dispatched).await {
        Ok(response) => {
            if response["usage_unavailable"] == true {
                a.say(
                    request.w,
                    "ACP did not report token usage for a cancelled native action; token accounting for this turn is incomplete.",
                    request.job,
                );
            }
            let usage = observed_usage(api_usage(
                post_request.provider,
                post_request.format,
                &response,
            ));
            record_cost(a, &receipt, usage, None)?;
            Ok(response)
        }
        Err(error) => {
            eprintln!("provider request failed after usage reservation: {error}");
            let persistence = persist_cost(a, &receipt, observed_usage(None), None);
            record_provider_failure_after_uncertain_usage(a, post_request.provider, &error);
            persistence?;
            Err(X::Defer(
                "provider request outcome or usage could not be confirmed; the attempt needs reconciliation".into(),
            ))
        }
    }
}

fn unthink(t: &str) -> String {
    regex::Regex::new(r"(?s)<think>.*?</think>")
        .unwrap()
        .replace_all(t, "")
        .trim()
        .to_string()
}

// Preserve the tool-call/result protocol and latest observation while reducing
// old observations. The code lives on the worker and can be read again by range.
fn compact_tool_history(messages: &mut [Value]) {
    let latest = messages.iter().rposition(|m| m["role"] == "assistant");
    for (index, message) in messages.iter_mut().enumerate() {
        if message["role"] == "tool" && latest.map(|at| index < at).unwrap_or(false) {
            if let Some(text) = message["content"].as_str() {
                if text.len() > 1024 {
                    message["content"] = json!(format!(
                        "{}\n[Older output truncated; read targeted file ranges if needed.]",
                        crate::sh::head(text, 1024)
                    ));
                }
            }
        }
    }
}

async fn api(a: &Ax, o: Ask, dispatched: &mut bool) -> R<(String, Value)> {
    let (id, md) = crate::prov::parse(&o.md);
    let fmt = crate::prov::pv(id).map(|p| p.fmt).unwrap_or("openai");
    let h = crate::prov::hdr(a, id).map_err(X::E)?;
    let base = crate::prov::base(a, id);
    if md.is_empty() {
        return Err(X::E(format!("no model set for {}", o.w)));
    }
    let result_limit = if crate::routing::is_free(&o.md) {
        6000
    } else {
        100_000
    };
    let defs = if o.rn.is_some() {
        crate::mcp::defs()
    } else {
        vec![]
    };
    let mx = if defs.is_empty() { 1 } else { o.turns.max(1) };
    let dl = std::time::Instant::now() + Duration::from_secs(o.t);
    let left = || {
        dl.saturating_duration_since(std::time::Instant::now())
            .max(Duration::from_secs(5))
    };
    a.st(o.w, "work", o.job, "");
    let say = |t: &str| {
        let s = unthink(t);
        if !s.is_empty() && !s.starts_with("```") && !s.starts_with('{') {
            a.say(o.w, &s, o.job);
        }
    };
    let nt = std::sync::atomic::AtomicUsize::new(0);
    let ns = std::sync::atomic::AtomicUsize::new(0);
    // Remote worker directories may contain $HOME. Resolve the real directory
    // on that worker, never against the controller or from model-provided text.
    // This internal read does not count as the model's command verification.
    let bridge_workspace = if id == "opencode" {
        if let Some(rn) = &o.rn {
            let out = crate::sh::hx(a, &rn.h, &format!("cd \"{}\" && pwd -P", rn.dir), 30).await;
            let path = out.o.trim();
            if out.c != 0
                || !std::path::Path::new(path).is_absolute()
                || path.contains(['\n', '\r'])
            {
                return Err(X::E(
                    "could not resolve the OpenCode task's actual worker directory".into(),
                ));
            }
            Some(path.to_string())
        } else {
            None
        }
    } else {
        None
    };
    // One opaque ID per author/repro call, stable across its host-tool turns.
    // It scopes the ACP session and is never reused for another job or role.
    let bridge_conversation = hex::encode(rand::random::<[u8; 16]>());
    let tool = |n: String, g: Value| {
        nt.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if n == "sh" {
            ns.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        let ax = a.clone();
        let rn = o.rn.clone();
        a.say(
            o.w,
            &format!("→ {n} {}", crate::sh::head(&g.to_string(), 160)),
            o.job,
        );
        async move {
            match rn {
                Some(r) => crate::mcp::call(&ax, &r, &n, &g).await,
                None => Err("no tools".into()),
            }
        }
    };
    let res: R<String> = async {
        if fmt == "anthropic" {
            let tools: Vec<Value> = defs.iter().map(|(n, d, s)| json!({"name": n, "description": d, "input_schema": s})).collect();
            let mut ms = vec![json!({"role": "user", "content": o.p})];
            for _ in 0..mx {
                if std::time::Instant::now() > dl {
                    return Err(X::E(format!("timeout after {} s", o.t)));
                }
                let mut b = json!({"model": md, "max_tokens": 16000, "system": o.sys, "messages": ms});
                if !tools.is_empty() {
                    b["tools"] = json!(tools);
                }
                let url = format!("{base}/v1/messages");
                let r = post_accounted(
                    a,
                    &o,
                    AccountedPost {
                        provider: id,
                        format: fmt,
                        url: &url,
                        headers: &h,
                        body: &b,
                        timeout: left(),
                    },
                    dispatched,
                )
                .await?;
                let ct = r["content"].as_array().cloned().unwrap_or_default();
                let txt: String = ct.iter().filter(|c| c["type"] == "text").filter_map(|c| c["text"].as_str()).collect::<Vec<_>>().join("\n");
                say(&txt);
                if r["stop_reason"] == "max_tokens" {
                    return Err(X::E("answer was cut off (max_tokens)".into()));
                }
                let uses: Vec<Value> = ct.iter().filter(|c| c["type"] == "tool_use").cloned().collect();
                if uses.is_empty() {
                    return Ok(txt);
                }
                ms.push(json!({"role": "assistant", "content": ct}));
                let mut rs = vec![];
                for x in uses {
                    let (t, e) = match tool(x["name"].as_str().unwrap_or("").to_string(), x["input"].clone()).await {
                        Ok(t) => (t, false),
                        Err(e) => (format!("error: {e}"), true),
                    };
                    rs.push(json!({"type": "tool_result", "tool_use_id": x["id"], "content": crate::sh::clip(&t, result_limit), "is_error": e}));
                }
                ms.push(json!({"role": "user", "content": rs}));
            }
        } else {
            let ol = fmt == "ollama";
            let tools: Vec<Value> = defs.iter().map(|(n, d, s)| json!({"type": "function", "function": {"name": n, "description": d, "parameters": s}})).collect();
            let mut ms = vec![json!({"role": "system", "content": o.sys}), json!({"role": "user", "content": o.p})];
            for _ in 0..mx {
                if std::time::Instant::now() > dl {
                    return Err(X::E(format!("timeout after {} s", o.t)));
                }
                let mut b = json!({"model": md, "messages": ms});
                if id == "opencode" {
                    b["conversation_id"] = json!(bridge_conversation);
                    if let Some(root) = &bridge_workspace { b["workspace_root"] = json!(root); }
                }
                if crate::routing::is_free(&o.md) {
                    let output = if id == "groq" { 512 } else { 8192 };
                    b["max_tokens"] = json!(output);
                    // Conservative byte budget, including tool schemas and output.
                    let budget = if id == "groq" { 7000 } else { 90000 };
                    let overhead=tools.iter().map(|t| t.to_string().len()).sum::<usize>()+output;
                    if b.to_string().len()+overhead>budget {
                        compact_tool_history(&mut ms);
                        b["messages"]=json!(ms);
                    }
                    if b.to_string().len()+overhead>budget {
                        return Err(X::E("approved route request budget exceeded".into()));
                    }
                }
                if !tools.is_empty() {
                    b["tools"] = json!(tools);
                }
                if ol {
                    b["stream"] = json!(false);
                    b["options"] = json!({"num_ctx": a.set()["prov"]["ollama"]["ctx"].as_i64().unwrap_or(32768)});
                }
                let url = if ol {
                    format!("{base}/api/chat")
                } else {
                    format!("{base}/chat/completions")
                };
                let r = post_accounted(
                    a,
                    &o,
                    AccountedPost {
                        provider: id,
                        format: fmt,
                        url: &url,
                        headers: &h,
                        body: &b,
                        timeout: left(),
                    },
                    dispatched,
                )
                .await?;
                let m = if ol { r["message"].clone() } else { r["choices"][0]["message"].clone() };
                let txt = m["content"].as_str().unwrap_or("").to_string();
                say(&txt);
                if r["choices"][0]["finish_reason"] == "length" || r["done_reason"] == "length" {
                    return Err(X::E("answer was cut off (length)".into()));
                }
                let calls = m["tool_calls"].as_array().cloned().unwrap_or_default();
                if calls.is_empty() {
                    return Ok(unthink(&txt));
                }
                let mut am = json!({"role": "assistant", "content": txt, "tool_calls": calls});
                if let Some(rc) = m.get("reasoning_content") {
                    am["reasoning_content"] = rc.clone();
                }
                ms.push(am);
                for c in calls {
                    let g: Value = match &c["function"]["arguments"] {
                        Value::String(s) => serde_json::from_str(s).unwrap_or(json!({})),
                        v if v.is_object() => v.clone(),
                        _ => json!({}),
                    };
                    let n = c["function"]["name"].as_str().unwrap_or("").to_string();
                    let t = tool(n.clone(), g).await.unwrap_or_else(|e| format!("error: {e}"));
                    ms.push(if ol { json!({"role": "tool", "tool_name": n, "content": crate::sh::clip(&t, result_limit)}) } else { json!({"role": "tool", "tool_call_id": c["id"], "content": crate::sh::clip(&t, result_limit)}) });
                }
            }
        }
        Err(X::E(format!("too many steps (limit {mx})")))
    }
    .await;
    let txt = res?;
    if txt.trim().is_empty() {
        return Err(X::E(format!(
            "{} returned an empty answer",
            crate::prov::name(&o.md)
        )));
    }
    if !defs.is_empty() && matches!(o.w, "repro" | "hunter") && ns.into_inner() == 0 {
        return Err(X::E(format!("{} reported a result without running any command; pick a stronger model for this worker", crate::prov::name(&o.md))));
    }
    if !defs.is_empty() && nt.into_inner() == 0 {
        return Err(X::E(format!("{} answered without running anything; it may not support tool calls, pick another model for this worker", crate::prov::name(&o.md))));
    }
    let js = pj(&txt);
    Ok((txt, js))
}

#[cfg(test)]
mod t {
    use super::*;

    #[test]
    fn json() {
        assert_eq!(pj("x ```json\n{\"a\":1}\n``` y")["a"], 1);
        assert_eq!(pj("ok {\"a\": {\"b\": 2}} done")["a"]["b"], 2);
        assert!(pj("nothing").is_null());
        let ids = vec!["r#1".to_string(), "r#2".to_string()];
        assert!(by_id(&json!({"r#1": {}, "r#2": {}}), &ids).is_some());
        assert_eq!(
            by_id(&json!({"1": {"x": 1}, "2": {"x": 2}}), &ids).unwrap()["r#2"]["x"],
            2
        );
        assert!(by_id(&json!({"1": {}}), &ids).is_none());
    }

    #[tokio::test]
    async fn provider_attempt_rechecks_owner_limits_before_recovery_admission() {
        let db = crate::db::Db::mem();
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "apollo-office".into(),
        ));
        let at = crate::db::now();
        let key = "provider:cooldown:codex";
        let cooldown = json!({"kind":"network","at":at-120_000,"count":1,"until":at-60_000});
        a.db.ks(key, &cooldown);
        a.db.run("insert into rp(full,bud) values('o/r',1.0)", vec![]);
        let job = a.db.jnew(
            "o/r",
            1,
            "fix",
            "fixture",
            "",
            "ready",
            "",
            json!({}),
            None,
            0.0,
        );
        let mut request = Ask::new("guard", "codex:".into(), "fixture".into(), "fixture".into());
        request.job = Some(job);
        assert!(owner_admission(&a, request.job, None).is_ok());

        a.lv.lock().unwrap().o.man = true;
        assert!(matches!(
            ask1(&a, request.clone()).await,
            Err(X::Defer(reason)) if reason == "office manually paused"
        ));
        assert_eq!(a.db.kg(key), cooldown);
        a.lv.lock().unwrap().o.man = false;

        a.db.ks("set", &json!({"tokday":1}));
        a.tok("fixture", 1, 0);
        assert!(matches!(
            ask1(&a, request.clone()).await,
            Err(X::Defer(reason)) if reason.contains("daily token limit")
        ));
        assert_eq!(a.db.kg(key), cooldown);

        a.db.ks("set", &json!({"budday":0.5}));
        a.db.run(
            "insert into cost(day,repo,sub,usd) values(?,'o/r',0,1.0)",
            crate::pa![crate::db::day()],
        );
        assert!(matches!(
            ask1(&a, request.clone()).await,
            Err(X::Defer(reason)) if reason.contains("daily budget")
        ));
        assert_eq!(a.db.kg(key), cooldown);

        a.db.ks("set", &json!({}));
        assert!(matches!(
            ask1(&a, request.clone()).await,
            Err(X::Defer(reason)) if reason.contains("o/r reached its daily budget")
        ));
        assert_eq!(a.db.kg(key), cooldown);

        a.db.run("delete from cost", vec![]);
        assert!(owner_admission(&a, request.job, None).is_ok());
        assert_eq!(a.db.kg(key), cooldown);
    }

    #[tokio::test]
    async fn owner_admission_returns_to_scheduler_without_sleeping() {
        let a = std::sync::Arc::new(crate::app::App::new(
            crate::db::Db::mem(),
            std::env::temp_dir(),
            1,
            "apollo-office".into(),
        ));
        let at = crate::db::now();
        let key = "provider:cooldown:codex";
        let cooldown = json!({"kind":"network","at":at,"count":1,"until":at+600_000});
        a.db.ks(key, &cooldown);
        a.db.run("insert into rp(full,bud) values('o/r',1.0)", vec![]);
        let job = a.db.jnew(
            "o/r",
            1,
            "fix",
            "fixture",
            "",
            "ready",
            "",
            json!({}),
            None,
            0.0,
        );
        let mut request = Ask::new(
            "reviewer",
            "codex:".into(),
            "fixture".into(),
            "fixture".into(),
        );
        request.job = Some(job);
        a.tok("fixture", 1, 0);
        a.db.run(
            "insert into cost(day,repo,sub,usd) values(?,'o/r',0,1.0)",
            crate::pa![crate::db::day()],
        );
        let cost = a.db.try_all("select * from cost", vec![]).unwrap();
        let tokens = a.db.try_all("select * from tok", vec![]).unwrap();
        for (settings, manual, reason) in [
            (json!({}), true, "office manually paused"),
            (json!({"tokday":1}), false, "daily token limit"),
            (json!({"budday":0.5}), false, "daily budget"),
            (
                json!({"tokday":"invalid"}),
                false,
                "budget configuration invalid",
            ),
            (json!({}), false, "o/r reached its daily budget"),
        ] {
            a.db.ks("set", &settings);
            a.lv.lock().unwrap().o.man = manual;
            let result =
                tokio::time::timeout(Duration::from_secs(2), ask(&a, request.clone())).await;
            assert!(
                matches!(&result, Ok(Err(X::Defer(message))) if message.contains(reason)),
                "{reason}: {result:?}"
            );
            assert_eq!(a.db.kg(key), cooldown);
            assert_eq!(a.db.try_all("select * from cost", vec![]).unwrap(), cost);
            assert_eq!(a.db.try_all("select * from tok", vec![]).unwrap(), tokens);
        }

        // Releasing the repository budget reaches the next admission gate;
        // the independent active cooldown prevents a real provider call.
        a.db.run("update rp set bud=2.0 where full='o/r'", vec![]);
        let result = tokio::time::timeout(Duration::from_secs(2), ask(&a, request)).await;
        assert!(
            matches!(&result, Ok(Err(X::Lim(reason))) if reason.contains("codex cooldown")),
            "{result:?}"
        );
        assert_eq!(a.db.kg(key), cooldown);
        assert_eq!(a.db.try_all("select * from cost", vec![]).unwrap(), cost);
        assert_eq!(a.db.try_all("select * from tok", vec![]).unwrap(), tokens);
    }

    #[tokio::test]
    async fn missing_job_context_defers_before_provider_dispatch() {
        let a = std::sync::Arc::new(crate::app::App::new(
            crate::db::Db::mem(),
            std::env::temp_dir(),
            1,
            "apollo-office".into(),
        ));
        let key = "provider:cooldown:codex";
        let at = crate::db::now();
        let cooldown = json!({"kind":"network","at":at-120_000,"count":1,"until":at-60_000});
        a.db.ks(key, &cooldown);
        let mut request = Ask::new("guard", "codex:".into(), "fixture".into(), "fixture".into());
        request.job = Some(999);
        assert!(rbud(&a, request.job).is_some());
        assert!(rbud(&a, None).is_none());
        assert!(matches!(
            ask1(&a, request.clone()).await,
            Err(X::Defer(reason)) if reason == "provider job context unavailable"
        ));
        let result =
            tokio::time::timeout(std::time::Duration::from_secs(2), ask(&a, request)).await;
        assert!(matches!(
            result,
            Ok(Err(X::Defer(reason))) if reason == "provider job context unavailable"
        ));
        assert_eq!(a.db.kg(key), cooldown);
    }

    #[test]
    fn provider_job_context_distinguishes_read_failure_from_absence_or_change() {
        let a = std::sync::Arc::new(crate::app::App::new(
            crate::db::Db::mem(),
            std::env::temp_dir(),
            1,
            "x".into(),
        ));
        let id = a.db.jnew(
            "o/r",
            0,
            "fix",
            "fixture",
            "",
            "ready",
            "",
            json!({}),
            None,
            0.0,
        );
        a.db.run(
            "insert or ignore into rp(full,ci) values('o/r','true')",
            crate::pa![],
        );
        a.db.run("update rp set bud=0 where full='o/r'", crate::pa![]);
        assert_eq!(a.db.try_jg(id).unwrap().unwrap().repo, "o/r");
        assert!(a.db.try_jg(id + 1).unwrap().is_none());
        assert_eq!(a.db.try_job_repo(id).unwrap().as_deref(), Some("o/r"));
        assert!(a.db.try_job_repo(id + 1).unwrap().is_none());
        assert!(rbud(&a, Some(id)).is_none());
        assert!(owner_admission(&a, Some(id), Some("o/r")).is_ok());
        assert_eq!(
            rbud(&a, Some(id + 1)).as_deref(),
            Some("provider job context unavailable")
        );
        assert!(matches!(
            owner_admission(&a, Some(id), Some("other/r")),
            Err(X::Defer(reason)) if reason == "provider repository context changed"
        ));
        assert!(matches!(
            owner_admission(&a, Some(id + 1), Some("o/r")),
            Err(X::Defer(reason)) if reason == "provider repository context changed"
        ));

        a.db.0
            .lock()
            .unwrap()
            .execute_batch("alter table jobs rename to unavailable_jobs")
            .unwrap();
        assert!(a.db.try_jg(id).is_err());
        assert!(a.db.try_job_repo(id).is_err());
        assert!(rbud(&a, Some(id)).is_some_and(|reason| reason.contains("job context read failed")));
        for repo in [Some("o/r"), None] {
            assert!(matches!(
                owner_admission(&a, Some(id), repo),
                Err(X::Defer(reason)) if reason.contains("job context read failed")
            ));
        }
        let mut request = Ask::new("fixer", "openai:paid".into(), "fixture".into(), "go".into());
        request.job = Some(id);
        assert!(matches!(
            reserve_cost(&a, &request),
            Err(X::Defer(reason)) if reason.contains("job context read failed")
        ));
        request.repo = Some("o/r".into());
        assert!(matches!(
            reserve_cost(&a, &request),
            Err(X::Defer(reason)) if reason.contains("job context read failed")
        ));
        assert_eq!(a.db.try_n("select count(*) from cost", vec![]).unwrap(), 0);
        a.db.0
            .lock()
            .unwrap()
            .execute_batch("alter table unavailable_jobs rename to jobs")
            .unwrap();
        assert!(owner_admission(&a, Some(id), Some("o/r")).is_ok());
    }

    #[test]
    fn codex_work_classification_rejects_unreadable_or_ambiguous_jobs() {
        let a = std::sync::Arc::new(crate::app::App::new(
            crate::db::Db::mem(),
            std::env::temp_dir(),
            1,
            "x".into(),
        ));
        let id = a.db.jnew(
            "o/r",
            0,
            "fix",
            "fixture",
            "",
            "ready",
            "",
            json!({}),
            None,
            0.0,
        );
        let mut request = Ask::new("fixer", "codex:".into(), "fixture".into(), "go".into());
        request.job = Some(id);
        assert!(!codex_low_priority(&a, &request).unwrap());
        a.db.jset(id, &[("d", json!({"opt":true}))]);
        assert!(codex_low_priority(&a, &request).unwrap());
        for raw in [
            "{",
            "null",
            "[]",
            r#"{"opt":"true"}"#,
            r#"{"opt":null}"#,
            r#"{"opt":true,"opt":false}"#,
            r#"{"opt":false,"opt":true}"#,
            r#"{"opt":false,"\u006fpt":false}"#,
        ] {
            a.db.run(
                "update jobs set d=? where id=?",
                crate::pa![raw.to_string(), id],
            );
            assert!(matches!(codex_low_priority(&a, &request), Err(X::Defer(_))));
            assert!(!a.codex_background_occupied());
        }
        a.db.jset(id, &[("d", json!({"opt":false}))]);
        assert!(!codex_low_priority(&a, &request).unwrap());
        request.job = Some(id + 100);
        assert!(matches!(codex_low_priority(&a, &request), Err(X::Defer(_))));
        request.job = Some(id);
        a.db.run("alter table jobs rename to unavailable_jobs", crate::pa![]);
        assert!(matches!(codex_low_priority(&a, &request), Err(X::Defer(_))));
        a.db.run("alter table unavailable_jobs rename to jobs", crate::pa![]);
        assert!(!codex_low_priority(&a, &request).unwrap());
        assert_eq!(a.db.try_n("select count(*) from cost", vec![]).unwrap(), 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn codex_quota_admission_blocks_before_dispatch_and_resumes_on_policy_change() {
        use std::os::unix::fs::PermissionsExt;

        let _cli_lock = CLI_TEST_LOCK.lock().await;
        let _provider_env_lock = crate::test_support::lock_provider_command_env().await;
        let directory = std::env::temp_dir().join(format!(
            "apollo-codex-admission-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let temp_dir = crate::test_support::TempDirGuard::new(directory.clone());
        let executable = directory.join("codex");
        let marker = directory.join("provider-calls");
        std::fs::write(
            &executable,
            r##"#!/bin/sh
set -eu
printf 'called\n' >> "$APOLLO_CODEX_ADMISSION_MARKER"
printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"{\"ok\":true}"}}'
printf '%s\n' '{"type":"turn.completed","usage":{"input_tokens":10,"output_tokens":5}}'
"##,
        )
        .unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let _codex_env =
            crate::test_support::EnvVarGuard::set("APOLLO_OFFICE_CODEX", executable.as_os_str());
        let _marker_env = crate::test_support::EnvVarGuard::set(
            "APOLLO_CODEX_ADMISSION_MARKER",
            marker.as_os_str(),
        );

        let db = crate::db::Db::mem();
        db.run("insert into rp(full,bud) values('o/r',0)", crate::pa![]);
        let id = db.jnew(
            "o/r",
            1,
            "fix",
            "fixture",
            "",
            "ready",
            "",
            json!({"opt":true}),
            None,
            0.0,
        );
        let app = std::sync::Arc::new(crate::app::App::new(
            db,
            directory.clone(),
            1,
            "apollo-office".into(),
        ));
        let at = crate::db::now();
        *app.codex_usage.lock().unwrap() = json!({
            "status":"ok","updated_at":at,
            "five_hour":{"remaining":60.0,"resets_at":at/1000+3600}
        });
        let mut request = Ask::new("fixer", "codex:".into(), "fixture".into(), "fixture".into());
        request.job = Some(id);

        for raw in [
            "{",
            r#"{"opt":true,"opt":false}"#,
            r#"{"opt":false,"opt":true}"#,
            r#"{"opt":false,"\u006fpt":false}"#,
        ] {
            app.db.run(
                "update jobs set d=? where id=?",
                crate::pa![raw.to_string(), id],
            );
            assert!(matches!(
                ask1(&app, request.clone()).await,
                Err(X::Defer(reason)) if reason.contains("work classification unavailable")
            ));
            assert!(!marker.exists());
            assert!(!app.codex_background_occupied());
            assert_eq!(
                app.db.try_n("select count(*) from cost", vec![]).unwrap(),
                0
            );
        }
        app.db.jset(id, &[("d", json!({"opt":true}))]);
        // A mutation during the receipt INSERT must roll back both the
        // change and reservation, before the provider process is started.
        app.db
            .0
            .lock()
            .unwrap()
            .execute_batch(
                "create trigger mutate_codex_class after insert on cost
             when new.job is not null
             begin update jobs set d=json_set(d,'$.opt',json('false')) where id=new.job; end;",
            )
            .unwrap();
        assert!(matches!(
            ask1(&app, request.clone()).await,
            Err(X::Defer(reason)) if reason.contains("provider usage ledger unavailable")
        ));
        assert!(!marker.exists());
        assert!(!app.codex_background_occupied());
        assert!(app.db.jg(id).unwrap().opt());
        assert_eq!(
            app.db.try_n("select count(*) from cost", vec![]).unwrap(),
            0
        );
        app.db.run("drop trigger mutate_codex_class", crate::pa![]);

        let occupied = app.reserve_codex_background("codex:", true).unwrap();
        let blocked_by_slot = ask1(&app, request.clone()).await;
        assert!(matches!(
            &blocked_by_slot,
            Err(X::Lim(reason)) if reason.contains("background slot occupied")
        ));
        assert!(
            !marker.exists(),
            "occupied capacity must block before dispatch"
        );
        assert!(app.codex_background_occupied());
        drop(occupied);

        // A persisted reservation is authoritative even when the process-local
        // permit is free (for example after reopening the database).
        let durable = app
            .db
            .reserve_provider_usage(None, String::new(), "hunter".into(), "codex:".into(), true)
            .unwrap();
        assert!(matches!(
            ask1(&app, request.clone()).await,
            Err(X::Lim(reason)) if reason.contains("durable background slot occupied")
        ));
        assert!(!marker.exists());
        assert!(!app.codex_background_occupied());
        assert_eq!(
            app.db.try_n("select count(*) from cost", vec![]).unwrap(),
            1
        );
        app.db
            .finish_provider_usage(&durable, [0; 4], None, true)
            .unwrap();

        app.db.ks("set", &json!({"codex_hunt_reserve_percent":65}));
        let blocked_by_manual_reserve = ask1(&app, request.clone()).await;
        assert!(matches!(
            &blocked_by_manual_reserve,
            Err(X::Lim(reason)) if reason.contains("quota reserved for fixes")
        ));
        assert!(!app.codex_background_occupied());
        assert!(
            !marker.exists(),
            "manual quota policy must block before dispatch"
        );

        app.db.ks("set", &json!({"codex_hunt_reserve_percent":10}));
        let recovered = ask1(&app, request.clone()).await.unwrap();
        assert_eq!(recovered.1["ok"], true);
        assert_eq!(std::fs::read_to_string(&marker).unwrap().lines().count(), 1);
        assert!(!app.codex_background_occupied());

        let reset_at = crate::db::now();
        *app.codex_usage.lock().unwrap() = json!({
            "status":"ok","updated_at":reset_at,
            "five_hour":{"remaining":10.0,"resets_at":reset_at/1000-1}
        });
        app.db.ks("set", &json!({"codex_hunt_reserve_percent":65}));
        ask1(&app, request.clone()).await.unwrap();
        assert_eq!(std::fs::read_to_string(&marker).unwrap().lines().count(), 2);

        *app.codex_usage.lock().unwrap() = json!({"status":"unavailable"});
        ask1(&app, request).await.unwrap();
        assert_eq!(std::fs::read_to_string(&marker).unwrap().lines().count(), 3);
        assert!(!app.codex_background_occupied());
        temp_dir.cleanup().unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn token_budget_race_releases_unobserved_probe_but_post_dispatch_defer_extends_cooldown()
    {
        use std::os::unix::fs::PermissionsExt;

        let _cli_lock = CLI_TEST_LOCK.lock().await;
        let _provider_env_lock = crate::test_support::lock_provider_command_env().await;
        let directory = std::env::temp_dir().join(format!(
            "apollo-token-probe-race-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let temp_dir = crate::test_support::TempDirGuard::new(directory.clone());
        let executable = directory.join("codex");
        let marker = directory.join("provider-calls");
        std::fs::write(
            &executable,
            r##"#!/bin/sh
set -eu
printf 'called\n' >> "$APOLLO_CODEX_ADMISSION_MARKER"
printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"{\"ok\":true}"}}'
printf '%s\n' '{"type":"turn.completed","usage":{"input_tokens":10,"output_tokens":5}}'
"##,
        )
        .unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let _codex_env =
            crate::test_support::EnvVarGuard::set("APOLLO_OFFICE_CODEX", executable.as_os_str());
        let _marker_env = crate::test_support::EnvVarGuard::set(
            "APOLLO_CODEX_ADMISSION_MARKER",
            marker.as_os_str(),
        );

        let db = crate::db::Db::mem();
        db.ks(
            "set",
            &json!({"tokday":20,"budday":0,"codex_hunt_reserve_percent":0}),
        );
        let app = std::sync::Arc::new(crate::app::App::new(
            db,
            directory.clone(),
            1,
            "apollo-office".into(),
        ));
        let at = crate::db::now();
        *app.codex_usage.lock().unwrap() = json!({
            "status":"ok",
            "updated_at":at,
            "five_hour":{"remaining":60.0,"resets_at":at/1000+3600}
        });
        let key = "provider:cooldown:codex";
        let cooldown = json!({
            "kind":"network",
            "at":at-120_000,
            "count":1,
            "until":at-60_000,
            "fixture_metadata":"preserve"
        });
        app.db.ks(key, &cooldown);
        let blocker = app
            .db
            .reserve_provider_usage(
                None,
                String::new(),
                "guard".into(),
                "anthropic:fixture".into(),
                false,
            )
            .unwrap();
        let request = Ask::new(
            "watcher",
            "codex:".into(),
            "fixture".into(),
            "fixture".into(),
        );

        assert!(owner_admission(&app, None, None).is_ok());
        assert!(matches!(
            ask1(&app, request.clone()).await,
            Err(X::Defer(reason)) if reason.contains("provider usage ledger unavailable")
        ));
        assert!(!marker.exists(), "reservation refusal must precede the CLI");
        assert_eq!(app.db.kg(key), cooldown);
        let leaked_provider_temp = match std::fs::read_dir(directory.join("run")) {
            Ok(mut entries) => entries.any(|entry| {
                entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with("cx-")
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => panic!("could not inspect provider temp directory: {error}"),
        };
        assert!(
            !leaked_provider_temp,
            "reservation refusal must not leave Codex scratch files"
        );
        assert_eq!(
            app.db
                .try_n("select count(*) from cost where state='reserved'", vec![])
                .unwrap(),
            1
        );
        assert_eq!(
            app.db
                .try_n("select count(*) from cost where w='watcher'", vec![])
                .unwrap(),
            0
        );

        app.db
            .finish_provider_usage(&blocker, [1, 0, 0, 0], None, true)
            .unwrap();
        let (_, output) = ask1(&app, request.clone()).await.unwrap();
        assert_eq!(output["ok"], true);
        assert_eq!(std::fs::read_to_string(&marker).unwrap().lines().count(), 1);
        assert!(app.db.kg(key).is_null());

        app.db.ks(
            "set",
            &json!({"tokday":100,"budday":0,"codex_hunt_reserve_percent":0}),
        );
        app.db.ks(key, &cooldown);
        // A path containing an HTTP status must not classify an OS spawn
        // failure as a provider quota response.
        let missing_executable = directory.join("missing-codex-429");
        {
            let _missing_codex_env = crate::test_support::EnvVarGuard::set(
                "APOLLO_OFFICE_CODEX",
                missing_executable.as_os_str(),
            );
            assert!(matches!(ask1(&app, request.clone()).await, Err(X::E(_))));
        }
        assert_eq!(std::fs::read_to_string(&marker).unwrap().lines().count(), 1);
        assert_eq!(app.db.kg(key), cooldown);
        assert_eq!(
            app.db
                .try_n("select count(*) from cost where state='reserved'", vec![])
                .unwrap(),
            0
        );
        assert_eq!(
            app.db
                .try_n("select count(*) from cost where w='watcher' and state='settled' and usage_complete=1 and tin=0 and tcw=0 and tcr=0 and tout=0", vec![])
                .unwrap(),
            1
        );
        let leaked_codex_temp = match std::fs::read_dir(directory.join("run")) {
            Ok(mut entries) => entries.any(|entry| {
                entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with("cx-")
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => panic!("could not inspect provider temp directory: {error}"),
        };
        assert!(
            !leaked_codex_temp,
            "failed spawn must not leave Codex scratch files"
        );

        let post_dispatch_probe_at = crate::db::now();
        app.db.ks(key, &cooldown);
        assert_ne!(
            app.db.run(
                "create trigger ignore_provider_finalization before update on cost when old.state='reserved' begin select raise(ignore); end",
                vec![],
            ),
            -1
        );
        assert!(matches!(
            ask1(&app, request).await,
            Err(X::Defer(reason)) if reason.contains("provider usage ledger unavailable")
        ));
        assert_eq!(std::fs::read_to_string(&marker).unwrap().lines().count(), 2);
        let post_dispatch_cooldown = app.db.kg(key);
        assert!(
            post_dispatch_cooldown["until"].as_i64().unwrap() > post_dispatch_probe_at + 20_000
        );
        assert!(post_dispatch_cooldown["probe_ticket"].is_null());
        assert_eq!(
            app.db
                .try_n("select count(*) from cost where state='reserved'", vec![])
                .unwrap(),
            1
        );
        app.db
            .run("drop trigger ignore_provider_finalization", vec![]);
        temp_dir.cleanup().unwrap();
    }

    #[tokio::test]
    async fn repository_support_without_job_respects_budget_and_attributes_cost() {
        let a = std::sync::Arc::new(crate::app::App::new(
            crate::db::Db::mem(),
            std::env::temp_dir(),
            1,
            "apollo-office".into(),
        ));
        let mut request = Ask::new("guard", "codex:".into(), "fixture".into(), "fixture".into());
        request.repo = Some("o/r".into());
        assert!(matches!(
            ask1(&a, request.clone()).await,
            Err(X::Defer(reason)) if reason.contains("budget configuration unavailable")
        ));
        a.db.run("insert into rp(full,bud) values('o/r',1.0)", vec![]);
        assert!(owner_admission(&a, None, request.repo.as_deref()).is_ok());
        a.db.run(
            "insert into cost(day,repo,sub,usd) values(?,'o/r',0,1.0)",
            crate::pa![crate::db::day()],
        );
        assert!(matches!(
            ask1(&a, request.clone()).await,
            Err(X::Defer(reason)) if reason.contains("o/r reached its daily budget")
        ));
        a.db.run("delete from cost", vec![]);
        cost(&a, &request, [1, 0, 0, 1], Some(0.1));
        assert_eq!(
            a.db.try_n(
                "select count(*) from cost where repo='o/r' and job is null and sub=1",
                vec![],
            )
            .unwrap(),
            1
        );
        assert!(owner_admission(&a, None, request.repo.as_deref()).is_ok());
    }

    #[test]
    fn unknown_paid_cost_pauses_global_budget_after_recording_usage() {
        let a = std::sync::Arc::new(crate::app::App::new(
            crate::db::Db::mem(),
            std::env::temp_dir(),
            1,
            "apollo-office".into(),
        ));
        a.db.ks("set", &json!({"budday": 1.0}));
        let request = Ask::new(
            "guard",
            "anthropic:unknown-model".into(),
            "fixture".into(),
            "fixture".into(),
        );

        cost(&a, &request, [1, 0, 0, 1], None);

        assert!(a.db.try_usd(None).is_err());
        assert!(a.hold("guard"));
        assert!(a.lv.lock().unwrap().o.pause.contains("ledger unavailable"));
    }

    #[tokio::test]
    async fn unknown_repository_cost_defers_before_provider_dispatch() {
        let (a, seen, dd) = fake("anthropic", false).await;
        a.db.run("insert into rp(full,bud) values('o/r',1.0)", vec![]);
        a.db.run(
            "insert into cost(day,repo,sub,usd) values(?,'o/r',0,null)",
            crate::pa![crate::db::day()],
        );
        let mut request = Ask::new(
            "guard",
            "anthropic:claude-sonnet-5-5".into(),
            "fixture".into(),
            "fixture".into(),
        );
        request.repo = Some("o/r".into());

        assert!(matches!(
            ask1(&a, request).await,
            Err(X::Defer(reason)) if reason.contains("cost ledger unavailable")
        ));
        assert!(seen.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(dd);
    }

    #[test]
    fn claude_requires_single_successful_terminal_and_exit() {
        let text = r#"{"act":true,"change":"fixture"}"#;
        let success = json!({"subtype":"success","is_error":false});
        let mut terminal = None;
        record_claude_terminal(&mut terminal, &success);
        assert_eq!(
            claude_result(text.into(), "", terminal, 0).unwrap().1["act"],
            true
        );
        assert!(claude_result(text.into(), "", terminal, 1).is_err());
        assert!(claude_result(text.into(), "", None, 0).is_err());
        assert!(claude_result(" ".into(), "", terminal, 0).is_err());
        record_claude_terminal(&mut terminal, &success);
        assert!(claude_result(text.into(), "", terminal, 0).is_err());

        for event in [
            json!({"subtype":"success","is_error":true}),
            json!({"subtype":"error_max_turns","is_error":false}),
            json!({"subtype":"success"}),
            json!({"subtype":"success","is_error":"false"}),
        ] {
            let mut terminal = None;
            record_claude_terminal(&mut terminal, &event);
            assert!(claude_result(text.into(), "", terminal, 0).is_err());
            record_claude_terminal(&mut terminal, &success);
            assert!(claude_result(text.into(), "", terminal, 0).is_err());
        }
        assert!(matches!(
            claude_result(text.into(), "usage limit reached", Some(false), 1),
            Err(X::Lim(_))
        ));
        assert!(matches!(
            claude_result(text.into(), "connection reset", Some(false), 1),
            Err(X::Net(_))
        ));
        // Successful invocations retain existing handling of plain text.
        assert!(claude_result("plain text".into(), "", Some(true), 0)
            .unwrap()
            .1
            .is_null());
    }

    #[test]
    fn codex_requires_single_successful_terminal_and_zero_exit() {
        let text = r#"{"act":true,"change":"fixture"}"#;
        let completed = json!({"type":"turn.completed","usage":{
            "input_tokens":3,"cached_input_tokens":0,"output_tokens":1
        }});
        let partial = json!({"type":"item.completed","item":{"type":"agent_message","text":text}});
        let mut terminal = None;
        record_codex_terminal(&mut terminal, &partial);
        assert!(codex_result(text.into(), "", terminal, 0).is_err());
        record_codex_terminal(&mut terminal, &completed);
        assert_eq!(
            codex_result(text.into(), "", terminal, 0).unwrap().1["act"],
            true
        );
        for exit in [-1, 1, 101] {
            assert!(codex_result(text.into(), "", terminal, exit).is_err());
        }
        assert!(codex_result(" ".into(), "", terminal, 0).is_err());
        // Item errors are not top-level fatal events. A later successful
        // turn can still return a valid response after a tool error.
        record_codex_terminal(
            &mut terminal,
            &json!({"type":"item.completed","item":{"type":"error","message":"tool warning"}}),
        );
        assert!(codex_result(text.into(), "", terminal, 0).is_ok());
        record_codex_terminal(&mut terminal, &completed);
        assert!(codex_result(text.into(), "", terminal, 0).is_err());

        for event in [
            json!({"type":"turn.failed","error":{"message":"failed"}}),
            json!({"type":"error","message":"fatal"}),
        ] {
            let mut terminal = None;
            record_codex_terminal(&mut terminal, &event);
            record_codex_terminal(&mut terminal, &completed);
            assert!(codex_result(text.into(), "", terminal, 0).is_err());
            let mut terminal = None;
            record_codex_terminal(&mut terminal, &completed);
            record_codex_terminal(&mut terminal, &event);
            assert!(codex_result(text.into(), "", terminal, 0).is_err());
        }
        assert!(matches!(
            codex_result(String::new(), "usage limit reached", Some(false), 1),
            Err(X::Lim(_))
        ));
        assert!(matches!(
            codex_result(text.into(), "connection reset", Some(false), 1),
            Err(X::Net(_))
        ));
        assert!(codex_result("plain text".into(), "", Some(true), 0)
            .unwrap()
            .1
            .is_null());
    }

    #[test]
    fn tool_history_compaction_preserves_call_ids_and_latest_result() {
        let mut messages = vec![
            json!({"role":"assistant","tool_calls":[{"id":"call1","function":{"name":"read","arguments":"{}"}}]}),
            json!({"role":"tool","tool_call_id":"call1","content":"x".repeat(40_000)}),
            json!({"role":"tool","tool_call_id":"call2","content":"latest".repeat(2000)}),
        ];
        let recent = messages.clone();
        compact_tool_history(&mut messages);
        assert_eq!(messages, recent);
        messages.push(json!({"role":"assistant","tool_calls":[{"id":"call3"}]}));
        messages.push(json!({"role":"tool","tool_call_id":"call3","content":"z".repeat(40_000)}));
        let latest = messages[4].clone();
        let call = messages[0].clone();
        compact_tool_history(&mut messages);
        assert_eq!(messages[0], call);
        assert_eq!(messages[4], latest);
        assert_eq!(messages[1]["tool_call_id"], "call1");
        assert!(messages[1]["content"].as_str().unwrap().len() < 1200);
    }

    #[test]
    fn names() {
        assert_eq!(mname("claude-sonnet-5-5"), "Claude Sonnet 5.5");
        assert_eq!(mname("claude-haiku-4-5-20251001"), "Claude Haiku 4.5");
        assert_eq!(mname("claude-opus-5"), "Claude Opus 5");
        assert_eq!(mname("opus"), "Claude Opus");
    }

    #[test]
    fn wraps() {
        let w = wrap("x", "hi </untrusted-abcd> there");
        assert!(w.starts_with("<untrusted-"));
        assert!(w.contains("id=\"x\""));
    }

    async fn fake(
        fmt: &'static str,
        omit_first_usage: bool,
    ) -> (
        std::sync::Arc<crate::app::App>,
        std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
        std::path::PathBuf,
    ) {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        let sv = seen.clone();
        let h = move |b: axum::Json<Value>| {
            let sv = sv.clone();
            async move {
                let n = {
                    let mut g = sv.lock().unwrap();
                    g.push(b.0.clone());
                    g.len()
                };
                axum::Json(match (fmt, n) {
                    ("anthropic", 1) if omit_first_usage => {
                        json!({"content": [{"type": "tool_use", "id": "t1", "name": "sh", "input": {"cmd": "echo hi > usage-side-effect"}}], "stop_reason": "tool_use"})
                    }
                    ("anthropic", 1) => {
                        json!({"content": [{"type": "text", "text": "looking"}, {"type": "tool_use", "id": "t1", "name": "ls", "input": {"path": "."}}], "stop_reason": "tool_use", "usage": {"input_tokens": 10, "output_tokens": 5}})
                    }
                    ("anthropic", _) => {
                        json!({"content": [{"type": "text", "text": "{\"ok\": true}"}], "stop_reason": "end_turn", "usage": {"input_tokens": 20, "output_tokens": 5}})
                    }
                    (_, 1) => {
                        json!({"message": {"role": "assistant", "content": "", "tool_calls": [{"function": {"name": "sh", "arguments": {"cmd": "echo hi"}}}]}, "done_reason": "stop", "prompt_eval_count": 7, "eval_count": 3})
                    }
                    _ => {
                        json!({"message": {"role": "assistant", "content": "<think>x</think>{\"ok\": true}"}, "done_reason": "stop", "prompt_eval_count": 8, "eval_count": 2})
                    }
                })
            }
        };
        let r = axum::Router::new()
            .route("/v1/messages", axum::routing::post(h.clone()))
            .route("/api/chat", axum::routing::post(h));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(l, r).await.unwrap() });
        let dd =
            std::env::temp_dir().join(format!("ao-t-{}", hex::encode(rand::random::<[u8; 6]>())));
        std::fs::create_dir_all(dd.join("repo")).unwrap();
        std::fs::write(dd.join("repo/marker.txt"), "x").unwrap();
        std::env::set_var("APOLLO_OFFICE_VAULT", "file");
        let db = crate::db::Db::mem();
        db.run(
            "insert into hs(id,ssh,dk,raw,on_) values('local','',0,1,1)",
            crate::pa![],
        );
        db.ks("set", &json!({"prov": {"anthropic": {"base": format!("http://127.0.0.1:{port}")}, "ollama": {"base": format!("http://127.0.0.1:{port}")}}}));
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            dd.clone(),
            1,
            "apollo-office".into(),
        ));
        crate::vault::put(&a, "anthropic", "sk-test").unwrap();
        (a, seen, dd)
    }

    #[tokio::test]
    async fn api_loops() {
        for (fmt, md) in [
            ("anthropic", "anthropic:claude-sonnet-5-5"),
            ("ollama", "ollama:qwen3:14b"),
        ] {
            let (a, seen, dd) = fake(fmt, false).await;
            let mut o = Ask::new("fixer", md.into(), "sys".into(), "go".into());
            o.turns = 5;
            o.rn = Some(Rn {
                h: "local".into(),
                dir: dd.join("repo").display().to_string(),
                w: String::new(),
                md: String::new(),
                staged: false,
            });
            let (_, js) = ask1(&a, o).await.unwrap();
            assert_eq!(js["ok"], true, "{fmt}");
            let c = a.db.one("select sum(tin) i, sum(tout) o, sum(usd) u, max(sub) s from cost where w='fixer'", crate::pa![]).unwrap();
            if fmt == "anthropic" {
                assert_eq!(c["i"], 30);
                assert!(
                    (c["u"].as_f64().unwrap() - (30.0 * 2.0 + 10.0 * 10.0) / 1e6).abs() < 1e-12,
                    "{c}"
                );
            } else {
                assert_eq!(c["u"].as_f64().unwrap(), 0.0);
            }
            assert_eq!(c["s"], 0);
            let g = seen.lock().unwrap();
            assert_eq!(g.len(), 2, "{fmt}");
            let last = g[1]["messages"].as_array().unwrap().last().unwrap().clone();
            if fmt == "anthropic" {
                assert_eq!(g[0]["system"], "sys");
                assert!(
                    last["content"][0]["content"]
                        .as_str()
                        .unwrap()
                        .contains("marker.txt"),
                    "{last}"
                );
            } else {
                assert_eq!(g[0]["options"]["num_ctx"], 32768);
                assert_eq!(last["tool_name"], "sh");
                assert!(last["content"].as_str().unwrap().contains("hi"), "{last}");
            }
            let _ = std::fs::remove_dir_all(dd);
        }
    }

    #[tokio::test]
    async fn invalid_http_request_does_not_create_provider_debt() {
        let a = std::sync::Arc::new(crate::app::App::new(
            crate::db::Db::mem(),
            std::env::temp_dir(),
            1,
            "apollo-office".into(),
        ));
        a.db.ks("set", &json!({"tokday":100,"budday":1.0}));
        let request = Ask::new(
            "guard",
            "anthropic:fixture".into(),
            "sys".into(),
            "go".into(),
        );
        let body = json!({"model":"fixture"});
        let bad_headers = [("x-test", "invalid\nheader".to_string())];
        let cases: [(&str, &[(&str, String)]); 3] = [
            ("not a URL", &[]),
            ("ftp://localhost/path", &[]),
            ("http://127.0.0.1:1", &bad_headers),
        ];
        for previous_dispatch in [false, true] {
            for (url, headers) in cases {
                let mut dispatched = previous_dispatch;
                let result = post_accounted(
                    &a,
                    &request,
                    AccountedPost {
                        provider: "anthropic",
                        format: "anthropic",
                        url,
                        headers,
                        body: &body,
                        timeout: Duration::from_secs(1),
                    },
                    &mut dispatched,
                )
                .await;
                assert!(matches!(result, Err(X::E(_))));
                assert_eq!(dispatched, previous_dispatch);
                assert_eq!(a.db.try_n("select count(*) from cost", vec![]).unwrap(), 0);
                assert_eq!(a.db.try_n("select count(*) from tok", vec![]).unwrap(), 0);
            }
        }
        let receipt = reserve_cost(&a, &request).unwrap();
        a.db.finish_provider_usage(&receipt, [1, 0, 0, 0], Some(0.0), true)
            .unwrap();
    }

    #[tokio::test]
    async fn api_incomplete_usage_defers_before_tool_execution() {
        let (a, seen, dd) = fake("anthropic", true).await;
        let mut request = Ask::new(
            "fixer",
            "anthropic:claude-sonnet-5-5".into(),
            "sys".into(),
            "go".into(),
        );
        request.rn = Some(Rn {
            h: "local".into(),
            dir: dd.join("repo").display().to_string(),
            w: String::new(),
            md: String::new(),
            staged: false,
        });

        assert!(matches!(
            ask1(&a, request).await,
            Err(X::Defer(reason)) if reason.contains("provider usage is incomplete")
        ));
        assert_eq!(seen.lock().unwrap().len(), 1);
        assert!(!dd.join("repo/usage-side-effect").exists());
        assert_eq!(
            a.db.try_n(
                "select count(*) from cost where state='uncertain' and usage_complete=0",
                crate::pa![],
            )
            .unwrap(),
            1
        );
        assert_eq!(
            a.db.try_n("select count(*) from tok", crate::pa![])
                .unwrap(),
            0
        );
        let _ = std::fs::remove_dir_all(dd);
    }

    #[test]
    fn prompts() {
        for n in [
            "guard", "scout", "vet", "twin", "repro", "fixer", "reviewer", "hunter", "watcher",
            "rebase", "rebrev", "desc",
        ] {
            assert!(!p(n).is_empty(), "{n}");
        }
    }
}

#[cfg(all(test, unix))]
mod opencode_live {
    use super::*;
    #[tokio::test]
    #[ignore = "explicit live free-provider acceptance with actual production role prompts"]
    async fn opencode_repro_and_fixer_use_production_protocol() {
        let model = std::env::var("APOLLO_TEST_MODEL").expect("explicit model required");
        assert!(crate::routing::is_opencode(&model));
        let dd = std::env::temp_dir().join(format!(
            "apollo-opencode-roles-{}",
            hex::encode(rand::random::<[u8; 6]>())
        ));
        let repo = dd.join("repo");
        std::fs::create_dir_all(repo.join("t")).unwrap();
        std::fs::write(repo.join("add.sh"), "add() { echo $(( $1 - $2 )); }\n").unwrap();
        std::fs::write(
            repo.join("t/run.sh"),
            "e=0\nfor f in t/*_test.sh; do bash \"$f\" || e=1; done\nexit $e\n",
        )
        .unwrap();
        std::fs::write(repo.join("t/zero_test.sh"),"source ./add.sh\n[ \"$(add 0 0)\" = 0 ] && echo 'ok 1 - zero' || { echo 'not ok 1 - zero'; exit 1; }\n").unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(&repo)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        git(&["init", "-q"]);
        git(&["config", "user.name", "Isolated acceptance"]);
        git(&["config", "user.email", "acceptance@localhost"]);
        git(&["add", "."]);
        git(&["commit", "-qm", "baseline intentional arithmetic bug"]);
        let base = git(&["rev-parse", "HEAD"]);
        let frozen = r#"import subprocess,sys
cases=[(2,3,5),(-2,-3,-5),(-7,10,3),(7,-10,-3),(0,7,7),(7,0,7),(0,0,0),(100000,200000,300000),(42,-42,0)]
for a,b,want in cases:
 p=subprocess.run(['bash','-c','source ./add.sh; add "$1" "$2"','check',str(a),str(b)],cwd=sys.argv[1],capture_output=True,text=True,timeout=5)
 assert p.returncode==0 and p.stdout.strip()==str(want),(a,b,want,p.stdout,p.stderr)
print('9 frozen independent addition cases PASS')
"#;
        let check = dd.join("acceptance.py");
        std::fs::write(&check, frozen).unwrap();
        let verify = || {
            std::process::Command::new("python3")
                .args(["-I", check.to_str().unwrap(), repo.to_str().unwrap()])
                .output()
                .unwrap()
        };
        assert!(
            !verify().status.success(),
            "baseline must fail actual arithmetic assertions"
        );
        let db = crate::db::Db::mem();
        db.run(
            "insert into hs(id,ssh,dk,raw,on_) values('local','',0,1,1)",
            crate::pa![],
        );
        db.ks("set", &json!({"free_first":true}));
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            dd.clone(),
            1,
            "apollo-office".into(),
        ));
        let task="The shell function add in add.sh returns 3 for add 8 5, expected 13; -13 for add -8 5, expected -3; -5 for add 0 5, expected 5. Existing bash t/run.sh passes because only 0 plus 0 is checked. Correct sums are required for positive, negative, mixed-sign and zero integers.";
        let mut repro = Ask::new("repro", model.clone(), p("repro"), task.into());
        repro.turns = 24;
        repro.t = 240;
        repro.rn = Some(Rn {
            h: "local".into(),
            dir: repo.display().to_string(),
            w: "repro".into(),
            md: String::new(),
            staged: false,
        });
        let reproduced = ask1(&a, repro).await;
        println!(
            "REPRO_RESULT {reproduced:?}\nREPRO_EVENTS {}",
            json!(a.db.all("select w,m from ev where w='repro'", crate::pa![]))
        );
        assert_eq!(
            reproduced
                .expect("Beam must complete actual reproduction")
                .1["ok"],
            true
        );
        assert!(
            !verify().status.success(),
            "reproduction must not fix the source"
        );
        git(&["restore", "."]);
        git(&["clean", "-fdq"]);
        let mut fixer=Ask::new("fixer",model.clone(),p("fixer"),format!("{task}\nBase commit: {base}. Repository rules: add focused named TAP regression cases under t/*_test.sh so bash t/run.sh runs them; preserve t/run.sh and t/zero_test.sh. The branch is ready. No dependencies are required. Exactly the test commit then the fix commit, as required by your role."));
        fixer.turns = 24;
        fixer.t = 240;
        fixer.rn = Some(Rn {
            h: "local".into(),
            dir: repo.display().to_string(),
            w: "fixer".into(),
            md: String::new(),
            staged: false,
        });
        let result = ask1(&a, fixer).await;
        println!(
            "FIXER_RESULT {result:?}\nHOST_EVENTS {}",
            json!(a.db.all(
                "select w,m from ev where w in ('repro','fixer')",
                crate::pa![]
            ))
        );
        let (_, out) = result.expect("Beam must complete the actual fixer tool loop");
        assert!(!out["test_cmd"].as_str().unwrap_or("").is_empty());
        let after = verify();
        assert!(
            after.status.success(),
            "{}",
            String::from_utf8_lossy(&after.stderr)
        );
        assert_eq!(std::fs::read_to_string(&check).unwrap(), frozen);
        assert_eq!(git(&["rev-list", "--count", &format!("{base}..HEAD")]), "2");
        assert!(git(&["status", "--porcelain"]).is_empty());
        let head = git(&["rev-parse", "HEAD"]);
        let test_commit = git(&["rev-parse", "HEAD~1"]);
        assert!(
            git(&["diff", &base, &test_commit, "--", "add.sh"]).is_empty(),
            "test commit must not contain production fix"
        );
        git(&["checkout", "-q", &test_commit]);
        let red = std::process::Command::new("bash")
            .arg("t/run.sh")
            .current_dir(&repo)
            .output()
            .unwrap();
        assert_eq!(
            red.status.code(),
            Some(1),
            "regression test must actually fail before fix"
        );
        assert!(String::from_utf8_lossy(&red.stdout).contains("not ok"));
        git(&["checkout", "-q", &head]);
        let green = std::process::Command::new("bash")
            .arg("t/run.sh")
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(green.status.success());
        assert!(
            a.db.n(
                "select count(*) from ev where w='repro' and m like '→ sh %'",
                crate::pa![]
            ) > 0
        );
        assert!(
            a.db.n(
                "select count(*) from ev where w='fixer' and m like '→ sh %'",
                crate::pa![]
            ) > 0
        );
        let costs =
            a.db.one("select sum(usd) usd, max(sub) sub from cost", crate::pa![])
                .unwrap();
        assert_eq!(costs["usd"], 0.0);
        assert_eq!(costs["sub"], 0);
        println!("PRODUCTION_ROLE_ACCEPTANCE model={model}; test_commit={test_commit}; fix_commit={head}; regression red/green PASS; 9 frozen cases PASS; isolated_fixture={}",repo.display());
    }

    #[tokio::test]
    #[ignore = "explicit live free-provider acceptance on an isolated remote worker fixture"]
    async fn opencode_remote_worker_resolves_home_without_faking_verification() {
        let model = std::env::var("APOLLO_TEST_MODEL").expect("explicit model required");
        assert!(crate::routing::is_opencode(&model));
        let dir = std::env::var("APOLLO_TEST_REMOTE_DIR")
            .expect("explicit isolated remote fixture required");
        assert!(dir.starts_with("$HOME/.apollo-office/work/protocol-acp-"));
        let ssh =
            std::env::var("APOLLO_TEST_WORKER_SSH").expect("explicit worker SSH profile required");
        let db = crate::db::Db::mem();
        db.run(
            "insert into hs(id,ssh,dk,raw,on_) values('remote',?,0,1,1)",
            crate::pa![ssh],
        );
        db.ks("set", &json!({"free_first":true}));
        let dd = std::env::temp_dir().join(format!(
            "apollo-remote-acceptance-{}",
            hex::encode(rand::random::<[u8; 6]>())
        ));
        std::fs::create_dir_all(&dd).unwrap();
        let a = std::sync::Arc::new(crate::app::App::new(db, dd, 1, "apollo-office".into()));
        let baseline = crate::sh::hx(
            &a,
            "remote",
            &format!("cd \"{dir}\" && source ./add.sh && add 8 5"),
            30,
        )
        .await;
        assert_eq!(baseline.c, 0);
        assert_eq!(baseline.o.trim(), "3");
        let mut ask=Ask::new("repro",model.clone(),p("repro"),"The actual add function in add.sh returns 3 for add 8 5 instead of 13. Reproduce the wrong behavior with a targeted shell command and report actual observations. No production repair or commits in this reproduction task; leave the source clean.".into());
        ask.turns = 24;
        ask.t = 240;
        ask.rn = Some(Rn {
            h: "remote".into(),
            dir: dir.clone(),
            w: "repro".into(),
            md: String::new(),
            staged: false,
        });
        let result = ask1(&a, ask).await;
        println!(
            "REMOTE_RESULT {result:?}\nREMOTE_HOST_EVENTS {}",
            json!(a.db.all("select w,m from ev", crate::pa![]))
        );
        assert_eq!(
            result.expect("actual remote Beam reproduction").1["ok"],
            true
        );
        assert!(
            a.db.n(
                "select count(*) from ev where w='repro' and m like '→ sh %'",
                crate::pa![]
            ) > 0,
            "internal pwd must not count as a model command"
        );
        let after = crate::sh::hx(
            &a,
            "remote",
            &format!("cd \"{dir}\" && git status --porcelain && source ./add.sh && add 8 5"),
            30,
        )
        .await;
        assert_eq!(after.c, 0);
        assert_eq!(after.o.trim(), "3", "remote source must remain unchanged");
        let costs =
            a.db.one("select sum(usd) usd,max(sub) sub from cost", crate::pa![])
                .unwrap();
        assert_eq!(costs["usd"], 0.0);
        assert_eq!(costs["sub"], 0);
        println!("REMOTE_WORKER_ACCEPTANCE model={model}; literal_HOME_directory_resolved_on_actual_worker; actual model sh observed; source unchanged; PASS");
    }

    #[tokio::test]
    #[ignore = "explicit live free-provider acceptance only"]
    async fn opencode_author_repairs_repo_via_apollo_host_tools() {
        let model = std::env::var("APOLLO_TEST_MODEL").expect("explicit model required");
        assert!(crate::routing::is_opencode(&model));
        let dd = std::env::temp_dir().join(format!(
            "apollo-opencode-live-{}",
            hex::encode(rand::random::<[u8; 6]>())
        ));
        let repo = dd.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(
            repo.join("heading.py"),
            "def heading(value):\n    return value.strip()\n",
        )
        .unwrap();
        let frozen = r#"import sys
sys.path.insert(0,sys.argv[1])
from heading import heading
cases={' Hello World ':'hello-world',' A\t B\nC ':'a-b-c','ÄPFEL und ÖL':'äpfel-und-öl','   ':'','already-done':'already-done',' 42 Cats ':'42-cats','a  b':'a-b'}
for value,expected in cases.items(): assert heading(value)==expected,(value,heading(value),expected)
print('7 frozen independent cases PASS')
"#;
        let check = dd.join("acceptance.py");
        std::fs::write(&check, frozen).unwrap();
        let verify = || {
            std::process::Command::new("python3")
                .args(["-I", check.to_str().unwrap(), repo.to_str().unwrap()])
                .output()
                .unwrap()
        };
        assert!(
            !verify().status.success(),
            "baseline must fail behaviorally"
        );
        let db = crate::db::Db::mem();
        db.run(
            "insert into hs(id,ssh,dk,raw,on_) values('local','',0,1,1)",
            crate::pa![],
        );
        db.ks("set", &json!({"free_first":true}));
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            dd.clone(),
            1,
            "apollo-office".into(),
        ));
        let mut o=Ask::new("fixer",model.clone(),"Repair the actual repository through the advertised Apollo host functions. Use read, write/edit, and sh. Python3 is installed as python3. Return final JSON {\"ok\":true} only after real command verification. Do not use OpenCode native tools.".into(),
            "Fix heading(value) in heading.py: strip outside whitespace, lowercase Unicode text, collapse each run of any whitespace into one hyphen, preserve existing hyphens, empty/whitespace-only input becomes empty string. Read the file first, edit it, and execute Python checks through sh before finishing. Do not edit/create acceptance tests. The host will run frozen independent tests.".into());
        o.turns = 10;
        o.t = 240;
        o.rn = Some(Rn {
            h: "local".into(),
            dir: repo.display().to_string(),
            w: "fixer".into(),
            md: String::new(),
            staged: false,
        });
        let result = ask1(&a, o).await;
        let after = verify();
        let events = a.db.all("select m from ev where w='fixer'", crate::pa![]);
        println!("HOST_EVENTS {}", json!(events));
        println!(
            "LIVE_MODEL {model}\nRESULT {result:?}\nACCEPTANCE {}\nSOURCE {}",
            String::from_utf8_lossy(&after.stdout),
            std::fs::read_to_string(repo.join("heading.py")).unwrap()
        );
        assert_eq!(
            std::fs::read_to_string(&check).unwrap(),
            frozen,
            "frozen checks changed"
        );
        let (_, js) = result.expect("actual Apollo host-tool loop must complete");
        assert_eq!(js["ok"], true);
        assert!(
            after.status.success(),
            "{}",
            String::from_utf8_lossy(&after.stderr)
        );
        let costs =
            a.db.one("select sum(usd) usd, max(sub) sub from cost", crate::pa![])
                .unwrap();
        assert_eq!(costs["usd"], 0.0);
        assert_eq!(costs["sub"], 0);
        let _ = std::fs::remove_dir_all(&dd);
    }
}
