//! Opt-in deployment policy: free author, subscription reviewer, bounded repair.
use crate::app::{App, Ax, R, X};
use serde_json::{json, Value};

const AUTHOR_HISTORY_WINDOW_MS: i64 = 90 * 86_400_000;

pub const FREE: [&str; 2] = [
    "nvidia:nvidia/nemotron-3-super-120b-a12b",
    "mistral:ministral-14b-latest",
];
pub const OPENCODE: [&str; 2] = [
    "opencode:opencode/beam-free",
    "opencode:opencode/deepseek-v4.1-flash-free",
];
pub fn is_opencode(md: &str) -> bool {
    OPENCODE.contains(&md)
}
pub const REVIEWERS: [&str; 2] = ["codex:", "cc:sonnet"];
pub fn enabled(a: &App) -> bool {
    std::env::var("APOLLO_OFFICE_FREE_FIRST").as_deref() == Ok("1")
        || a.set()["free_first"].as_bool() == Some(true)
}
pub fn is_free(md: &str) -> bool {
    FREE.contains(&md) || is_opencode(md) || md == "groq:openai/gpt-oss-120b"
}
pub fn plan(a: &Ax) -> Vec<String> {
    let settings = a.set();
    let extra = settings["opencode_authors"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(|v| v.as_str())
                .filter(|md| is_opencode(md))
                .map(String::from)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let mut result = extra;
    if let Ok(models) = std::env::var("APOLLO_OFFICE_OPENCODE_AUTHORS") {
        result.extend(
            models
                .split(',')
                .map(str::trim)
                .filter(|m| is_opencode(m))
                .map(str::to_string),
        );
    }
    let mut seen = std::collections::BTreeSet::new();
    result.retain(|m| seen.insert(m.clone()));
    result.extend(FREE.iter().chain(REVIEWERS.iter()).map(|s| s.to_string()));
    result
}

pub fn plan_for(a: &Ax, role: &str) -> Vec<String> {
    if matches!(role, "fixer" | "repro") {
        plan(a)
    } else {
        FREE.iter()
            .chain(REVIEWERS.iter())
            .map(|s| s.to_string())
            .collect()
    }
}

pub fn validate(a: &Ax, md: &str) -> R<()> {
    if !enabled(a) {
        return Ok(());
    }
    if !is_free(md) && !REVIEWERS.contains(&md) {
        return Err(X::E("route denied by free-first policy".into()));
    }
    if is_free(md) {
        let (id, model) = crate::prov::parse(md);
        if matches!(id, "nvidia" | "mistral" | "groq") {
            if let Ok(path) = std::env::var("APOLLO_OFFICE_FREE_APPROVALS") {
                let data = std::fs::read_to_string(path)
                    .map_err(|_| X::E("free-tier approval missing".into()))?;
                let approvals: Value = serde_json::from_str(&data)
                    .map_err(|_| X::E("free-tier approval malformed".into()))?;
                let approved = approvals["providers"]
                    .as_array()
                    .map(|rows| {
                        rows.iter().any(|r| {
                            r["provider"] == id
                                && r["model"] == model
                                && r["base_url"] == crate::prov::base(a, id)
                                && r["user_approved_free_only"] == true
                                && r["billing_disabled_verified"] == true
                                && r["tool_calling_verified"] == true
                                && r["expires_at"].as_f64().unwrap_or(0.0)
                                    > crate::db::now() as f64 / 1000.0
                        })
                    })
                    .unwrap_or(false);
                if !approved {
                    return Err(X::E(
                        "free-tier approval expired or route not approved; paid inference denied"
                            .into(),
                    ));
                }
            } else if !cfg!(test) {
                return Err(X::E("free-tier approval path missing".into()));
            }
        }
        if crate::prov::pv(id).map(|p| p.base) != Some(crate::prov::base(a, id).as_str()) {
            return Err(X::E("free route endpoint override denied".into()));
        }
    }
    Ok(())
}

// Adaptive routing is deliberately limited to the ordinary Fixer. The staged
// RED/GREEN pilot and the free-first authorization policy retain their plans.
fn independent_model(author: &str, reviewer: &str) -> bool {
    let (ap, am) = crate::prov::parse(author);
    let (rp, rm) = crate::prov::parse(reviewer);
    if ap != rp {
        return true;
    }
    if am.is_empty() || rm.is_empty() || am == rm || am == "default" || rm == "default" {
        return false;
    }
    if ap == "cc" {
        for family in ["sonnet", "opus", "haiku"] {
            if (am == family && rm.contains(family)) || (rm == family && am.contains(family)) {
                return false;
            }
        }
    }
    true
}

fn subscription_available(a: &Ax, model: &str) -> bool {
    if a.provider_limit(model).is_some() {
        return false;
    }
    match crate::prov::parse(model).0 {
        "cc" => true,
        "codex" => {
            let usage = a.codex_usage.lock().unwrap_or_else(|e| e.into_inner());
            !crate::codex_usage::hunt_reserve_reached(&usage, crate::db::now(), 0.0)
        }
        _ => false,
    }
}

fn choose_history<'a>(preferred: &'a str, candidates: &[&'a str], rows: &[Value]) -> &'a str {
    let score = |model: &str| -> Option<f64> {
        let r = rows.iter().find(|r| r["model"] == model)?;
        let n = r["attempts"].as_i64()?;
        let accepted = r["accepted"].as_i64()?;
        if n < 5 || accepted < 0 || accepted > n {
            return None;
        }
        Some(accepted as f64 / n as f64)
    };
    let Some(base) = score(preferred) else {
        return preferred;
    };
    let mut best = preferred;
    let mut best_score = base;
    for &model in candidates {
        if let Some(s) = score(model) {
            if s >= base + 0.15 && s > best_score {
                best = model;
                best_score = s;
            }
        }
    }
    best
}

/// Combine only proven syntactic aliases, preserving configured route labels.
/// The SQL source already excludes duplicate first attempts per job.
fn history_for_candidates(candidates: &[&str], rows: &[Value]) -> Vec<Value> {
    candidates
        .iter()
        .filter_map(|&model| {
            let identity = crate::prov::parse(model);
            let mut attempts = 0_i64;
            let mut accepted = 0_i64;
            let mut latest_finished = 0_i64;
            for row in rows {
                let Some(route) = row["model"].as_str() else {
                    continue;
                };
                if !support_subscription(route) || crate::prov::parse(route) != identity {
                    continue;
                }
                let n = row["attempts"].as_i64()?;
                let passed = row["accepted"].as_i64()?;
                let finished = row["latest_finished"].as_i64()?;
                if n <= 0 || passed < 0 || passed > n || finished <= 0 {
                    return None;
                }
                attempts = attempts.checked_add(n)?;
                accepted = accepted.checked_add(passed)?;
                latest_finished = latest_finished.max(finished);
            }
            (attempts > 0).then(|| {
                json!({"model":model,"attempts":attempts,"accepted":accepted,
                    "latest_finished":latest_finished})
            })
        })
        .collect()
}

/// Comparable first-pass author outcomes, not final merged-PR success.
/// Ambiguous duplicate first attempts are excluded rather than double counted.
fn author_history(a: &Ax, job: &crate::db::Job, at: i64) -> rusqlite::Result<Vec<Value>> {
    a.db.try_all(
        "select f.model,count(*) attempts,sum(f.outcome='accepted') accepted,max(f.finished) latest_finished
         from fix_attempts f join jobs j on j.id=f.job
         where j.repo=?1 and j.kind='fix' and f.attempt=1 and f.job<>?4
         and f.started>0 and f.started>=?2 and f.finished>=f.started and f.finished<=?3
         and f.outcome in ('accepted','rejected','failed')
         and case when json_valid(j.d) then
             json_type(j.d)='object'
             and not exists(select 1 from json_each(j.d)
                 group by key having count(*)>1)
             and coalesce(json_type(j.d,'$.cx'),'missing') in ('missing','text')
             and coalesce(json_extract(j.d,'$.cx'),'')<>'complex'
             and coalesce(json_type(j.d,'$.opt'),'missing') in ('missing','true','false')
             and coalesce(json_type(j.d,'$.feat'),'missing') in ('missing','true','false')
             and coalesce(json_type(j.d,'$.opt')='true',0)=?5
             and coalesce(json_type(j.d,'$.feat')='true',0)=?6
             and not (json_type(j.d,'$.opt') is 'true' and json_type(j.d,'$.feat') is 'true')
             else 0 end
         and not exists(select 1 from fix_attempts other
             where other.job=f.job and other.attempt=1 and other.id<>f.id)
         group by f.model",
        crate::pa![
            job.repo.clone(),
            at.saturating_sub(AUTHOR_HISTORY_WINDOW_MS),
            at,
            job.id,
            i64::from(job.opt()),
            i64::from(job.feat())
        ],
    )
}

/// Select only explicit subscription author routes, never a new paid API or
/// a local model. The existing independent review and verification gates remain.
pub fn adaptive_fixer(
    a: &Ax,
    job: &crate::db::Job,
    preferred: &str,
    complex: bool,
    round: u64,
) -> R<Option<Value>> {
    let settings = a.set();
    if enabled(a) || settings["adaptive_routing"] != true {
        return Ok(None);
    }
    // Validate the persisted job before trusting its normalized snapshot.
    // In particular, do not let an adaptive route write back ambiguous data.
    let unavailable = || X::Defer("Adaptive Fixer job classification unavailable".into());
    let raw_job: String = a
        .db
        .0
        .lock()
        .unwrap()
        .query_row(
            "select d from jobs where id=? and repo=? and kind=? and num=? and pr is ? and t0=?",
            rusqlite::params![job.id, job.repo, job.kind, job.num, job.pr, job.t0],
            |row| row.get(0),
        )
        .map_err(|_| unavailable())?;
    let persisted = crate::codex_usage::unique_json(&raw_job).map_err(|_| unavailable())?;
    if !persisted.is_object()
        || ["opt", "feat", "cx", "author"]
            .iter()
            .any(|key| persisted.get(*key) != job.d.get(*key))
    {
        return Err(unavailable());
    }
    let raw = a.db.kg("set");
    let reviewer = a.md("reviewer");
    let mut candidates: Vec<&str> = Vec::new();
    let mut excluded = Vec::new();
    for role in ["fixer", "big"] {
        if role == "big" && settings["big"] != true {
            continue;
        }
        let Some(model) = raw["md"][role].as_str().filter(|m| !m.trim().is_empty()) else {
            continue;
        };
        let provider = crate::prov::parse(model).0;
        let blocker = if !support_subscription(model) || !matches!(provider, "cc" | "codex") {
            Some("unsupported_subscription")
        } else if !independent_model(model, &reviewer) {
            Some("reviewer_not_independent")
        } else if !subscription_available(a, model) {
            Some("provider_unavailable")
        } else if job.opt() {
            a.codex_background_policy_reason(model)
        } else {
            None
        };
        if let Some(reason) = blocker {
            excluded.push(json!({"role":role,"model":model,"reason":reason}));
        } else if let Some(index) = candidates
            .iter()
            .position(|route| crate::prov::parse(route) == crate::prov::parse(model))
        {
            // Keep the preferred configured spelling without creating a
            // second candidate for the same provider/model identity.
            if model == preferred {
                candidates[index] = model;
            }
        } else {
            candidates.push(model);
        }
    }
    if candidates.is_empty() {
        let reasons = excluded
            .iter()
            .filter_map(|row| row["reason"].as_str())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(X::Lim(format!(
            "Adaptive Fixer: no eligible explicitly configured subscription model ({reasons})"
        )));
    }
    let preferred_blocker = excluded
        .iter()
        .find(|row| row["model"] == preferred)
        .and_then(|row| row["reason"].as_str());
    let baseline = candidates
        .iter()
        .copied()
        .find(|m| *m == preferred)
        .unwrap_or(candidates[0]);
    // History cannot influence these paths; avoid unnecessary SQLite reads.
    let history_scope = if !job.d.is_object()
        || job.d.get("cx").is_some_and(|value| !value.is_string())
        || ["opt", "feat"]
            .iter()
            .any(|key| job.d.get(*key).is_some_and(|v| !v.is_boolean()))
        || (job.opt() && job.feat())
    {
        "unknown"
    } else if job.opt() {
        "optimization"
    } else if job.feat() {
        "feature"
    } else {
        "repair"
    };
    let history_at = crate::db::now();
    let history_evaluated = round == 0
        && !complex
        && baseline == preferred
        && candidates.len() > 1
        && history_scope != "unknown";
    let rows = if history_evaluated {
        author_history(a, job, history_at)
    } else {
        Ok(Vec::new())
    };
    let samples = history_for_candidates(
        &candidates,
        rows.as_ref().ok().map(Vec::as_slice).unwrap_or(&[]),
    );
    let previous = crate::prov::parse(job.d["author"].as_str().unwrap_or(""));
    let (selected, reason) = if round > 0 {
        if let Some(alternative) = candidates
            .iter()
            .copied()
            .find(|m| crate::prov::parse(m) != previous)
        {
            (alternative, "retry_alternative")
        } else {
            (baseline, "only_available_route")
        }
    } else if baseline != preferred {
        (baseline, "preferred_unavailable_or_not_independent")
    } else if complex {
        (baseline, "complex_configured_model")
    } else {
        let best = choose_history(baseline, &candidates, &samples);
        if best != baseline {
            (best, "historical_first_pass")
        } else if rows.is_err() {
            (baseline, "history_unavailable")
        } else {
            (baseline, "configured_baseline")
        }
    };
    Ok(Some(
        json!({"model":selected,"preferred":preferred,"reason":reason,
        "samples":samples.iter().map(|row|{
            let mut sample = row.clone();
            if let Some(finished) = row["latest_finished"].as_i64() {
                sample["age_ms"] = json!(history_at.saturating_sub(finished));
            }
            sample
        }).collect::<Vec<_>>(),
        "reviewer":reviewer,"preferred_blocker":preferred_blocker,"excluded":excluded,
        "history_evaluated":history_evaluated,"history_scope":history_scope,
        "history_metric":"first_author_pass","history_as_of":history_evaluated.then_some(history_at),
        "history_window_ms":history_evaluated.then_some(AUTHOR_HISTORY_WINDOW_MS),
        "cost_policy":"explicit_subscription_routes_only","at":crate::db::now()}),
    ))
}

const SUPPORT_ROLES: &[&str] = &["scout", "guard", "vet", "watcher", "hunter"];

fn support_subscription(model: &str) -> bool {
    model.starts_with("codex:")
        || model.starts_with("cc:")
        || model.starts_with("claude-")
        || matches!(model, "sonnet" | "opus" | "haiku")
}

/// Separately opted-in preflight fallback for support agents. Do not replay
/// an already started call or change a pipeline author/reviewer decision.
pub fn adaptive_support(a: &Ax, role: &str, preferred: &str) -> R<Option<Value>> {
    let settings = a.set();
    if enabled(a)
        || settings["adaptive_support_routing"] != true
        || !SUPPORT_ROLES.contains(&role)
        || !support_subscription(preferred)
    {
        return Ok(None);
    }
    let available = |model: &str| {
        support_subscription(model)
            && subscription_available(a, model)
            && (role != "hunter" || !a.codex_low_priority_blocked(model))
    };
    if available(preferred) {
        return Ok(None);
    }
    let raw = a.db.kg("set");
    let mut roles = SUPPORT_ROLES.to_vec();
    roles.push("fixer");
    if settings["big"] == true {
        roles.push("big");
    }
    let preferred_provider = crate::prov::parse(preferred).0;
    for configured_role in roles {
        let Some(model) = raw["md"][configured_role].as_str() else {
            continue;
        };
        if crate::prov::parse(model).0 != preferred_provider && available(model) {
            return Ok(Some(json!({
                "role":role,"preferred":preferred,"model":model,
                "reason":"configured_provider_unavailable_or_reserved",
                "at":crate::db::now()
            })));
        }
    }
    Err(X::Lim(format!(
        "{role}: no eligible explicitly configured alternative subscription provider"
    )))
}

// Independent records avoid overwriting a pipeline Job snapshot during async work.
pub fn event(a: &Ax, job: Option<i64>, role: &str, attempt: usize, md: &str, feedback: &str) {
    if !enabled(a) {
        return;
    }
    let key = format!(
        "routing:{}:{role}:{attempt}:{}",
        job.unwrap_or(0),
        hex::encode(rand::random::<[u8; 16]>())
    );
    a.db.ks(
        &key,
        &json!({"job":job,"role":role,"attempt":attempt + 1,"model":md,
        "t":crate::db::now(),"feedback":crate::sh::head(feedback,6000),
        "subscription_repair": role != "reviewer" && REVIEWERS.contains(&md)}),
    );
    a.say(
        role,
        &format!(
            "attempt {}: {md}{}",
            attempt + 1,
            if !feedback.is_empty() {
                "; prior diagnostics handed over"
            } else {
                ""
            }
        ),
        job,
    );
}

pub fn lesson(a: &Ax, job: i64, reviewer: &str, finding: &Value, evidence: &str, diff: &str) {
    if (!enabled(a) && a.set()["supervised_lessons"] != true) || finding["ok"] != false {
        return;
    }
    use sha2::{Digest, Sha256};
    let diff_sha = hex::encode(Sha256::digest(diff.as_bytes()));
    // A missing job still stages an unattributed lesson; a failed read must
    // not be recorded as if the job had no repository or proof.
    let source = match a.db.try_jg(job) {
        Ok(source) => source,
        Err(error) => {
            eprintln!("supervised lesson for job {job} skipped: job read failed: {error}");
            return;
        }
    };
    let record = json!({"status":"pending_review","objective_verified":false,"job":job,
        "repo":source.as_ref().map(|j|j.repo.as_str()),
        "source_sha":source.as_ref().and_then(|j|j.d["proof"]["fix_commit"].as_str()),
        "reviewer":reviewer,"finding":finding,"evidence":crate::sh::head(evidence,6000),"diff_sha256":diff_sha,
        "t":crate::db::now(),"origin":"apollo_subscription_review","promotion":"manual_review_required"});
    let id = hex::encode(Sha256::digest(record.to_string().as_bytes()));
    if let Err(error) = a.db.try_ks(&format!("lesson:{job}:{id}"), &record) {
        eprintln!("supervised lesson for job {job} not persisted: {error}");
    }
}

fn valid_hash(value: &Value, length: usize) -> bool {
    value
        .as_str()
        .is_some_and(|v| v.len() == length && v.bytes().all(|c| c.is_ascii_hexdigit()))
}

pub fn lessons(a: &Ax) -> Result<Vec<Value>, String> {
    let rows =
        a.db.try_all(
            "select k,v from kv where k like 'lesson:%'
         order by case when json_valid(v) then json_extract(v,'$.t') end desc,k limit 100",
            vec![],
        )
        .map_err(|e| e.to_string())?;
    let at = crate::db::now();
    Ok(rows
        .into_iter()
        .map(|row| {
            let parsed = row["v"]
                .as_str()
                .and_then(|raw| serde_json::from_str::<Value>(raw).ok());
            let mut lesson = match parsed {
                Some(v) if v.is_object() => v,
                _ => json!({"status":"invalid","evidence":"Registo de aprendizagem inválido; não pode ser utilizado ou aprovado."}),
            };
            lesson["key"] = row["k"].clone();
            if lesson["status"] == "approved"
                && lesson["expires_at"].as_i64().unwrap_or(0) <= at
            {
                lesson["status"] = json!("expired");
            }
            lesson
        })
        .collect())
}

/// The owner must write the approved rule, not blindly promote model output.
/// CAS and transaction prevent two review actions from overwriting one another.
pub fn review_lesson(a: &Ax, key: &str, action: &str, note: &str, days: i64) -> Result<(), String> {
    let parts = key.split(':').collect::<Vec<_>>();
    if parts.len() != 3
        || parts[0] != "lesson"
        || !parts[1].parse::<i64>().is_ok_and(|n| n > 0)
        || !valid_hash(&json!(parts[2]), 64)
    {
        return Err("invalid lesson identifier".into());
    }
    let mut connection = a.db.0.lock().unwrap();
    let tx = connection
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    let raw: String = tx
        .query_row("select v from kv where k=?", [key], |r| r.get(0))
        .map_err(|e| e.to_string())?;
    let mut record: Value = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
    let at = crate::db::now();
    match action {
        "approve" if record["status"] == "pending_review" => {
            let note = note.trim();
            if !record["repo"].as_str().is_some_and(|r| !r.is_empty())
                || !valid_hash(&record["source_sha"], 40)
                || !valid_hash(&record["diff_sha256"], 64)
                || !record["evidence"]
                    .as_str()
                    .is_some_and(|e| !e.trim().is_empty())
                || note.is_empty()
                || note.chars().count() > 2000
                || !(7..=90).contains(&days)
            {
                return Err("approval requires source commit, evidence, owner-written rule and 7–90 day expiry".into());
            }
            record["status"] = json!("approved");
            record["owner_rule"] = json!(note);
            record["expires_at"] = json!(at + days * 86_400_000);
        }
        "reject" if record["status"] == "pending_review" => record["status"] = json!("rejected"),
        "revoke" if record["status"] == "approved" => record["status"] = json!("revoked"),
        _ => return Err("lesson is no longer in a reviewable state".into()),
    }
    record["reviewed_at"] = json!(at);
    record["reviewed_by"] = json!("owner");
    // Approval is human judgement, not proof that the claim is objectively true.
    record["objective_verified"] = json!(false);
    let expected = record.to_string();
    let changed = tx
        .execute(
            "update kv set v=? where k=? and v=?",
            rusqlite::params![expected, key, raw],
        )
        .map_err(|e| e.to_string())?;
    if changed != 1 {
        return Err("lesson changed during review".into());
    }
    let persisted: String = tx
        .query_row("select v from kv where k=?", [key], |r| r.get(0))
        .map_err(|e| e.to_string())?;
    if persisted != expected {
        return Err("lesson review was not persisted exactly".into());
    }
    tx.commit().map_err(|e| e.to_string())?;
    crate::app::chg();
    Ok(())
}

pub fn approved_context(a: &Ax, repo: &str) -> String {
    if a.set()["supervised_lessons"] != true {
        return String::new();
    }
    let at = crate::db::now();
    let read = || -> rusqlite::Result<Vec<String>> {
        let connection = a.db.0.lock().unwrap();
        let mut stmt = connection.prepare(
            "select v from kv where k like 'lesson:%' and case when json_valid(v) then
             json_extract(v,'$.status')='approved' and json_extract(v,'$.repo')=?
             and json_type(v,'$.expires_at')='integer' and json_extract(v,'$.expires_at')>?
             and json_extract(v,'$.reviewed_by')='owner' else 0 end
             order by case when json_valid(v) then json_extract(v,'$.reviewed_at') end desc,k",
        )?;
        let mut rows = stmt.query(rusqlite::params![repo, at])?;
        let mut notes = Vec::new();
        // Limit accepted rules, not unvalidated database rows.
        while let Some(row) = rows.next()? {
            let raw: String = row.get(0)?;
            let Ok(v) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            if v["reviewed_by"] != "owner"
                || v["expires_at"].as_i64().is_none_or(|expiry| expiry <= at)
                || !valid_hash(&v["source_sha"], 40)
                || !valid_hash(&v["diff_sha256"], 64)
            {
                continue;
            }
            let Some(note) = v["owner_rule"].as_str() else {
                continue;
            };
            if note.trim().is_empty() || note.chars().count() > 2000 {
                continue;
            }
            notes.push(note.to_string());
            if notes.len() == 5 {
                break;
            }
        }
        Ok(notes)
    };
    read().unwrap_or_default().join("\n")
}

/// Normalize provenance before a chat model summarizes it. A route's feedback
/// belongs to the preceding attempt, never to the model receiving that feedback.
pub fn evidence_summary(rows: &[Value], detail: &Value, state: &str) -> Value {
    let mut attempts = Vec::new();
    let mut author = Value::Null;
    let accepted = matches!(state, "approve" | "done")
        && detail["last_review"]["verdict"]["ok"] == true
        && detail["proof"]["b_exit"] == 0;
    for role in ["guard", "vet", "repro", "fixer", "reviewer"] {
        let mut group = rows
            .iter()
            .filter(|r| r["role"] == role)
            .collect::<Vec<_>>();
        group.sort_by_key(|r| {
            (
                r["t"].as_i64().unwrap_or(0),
                r["attempt"].as_u64().unwrap_or(0),
            )
        });
        for (i, row) in group.iter().enumerate() {
            let failure = group
                .get(i + 1)
                .and_then(|r| r["feedback"].as_str())
                .filter(|s| {
                    !s.is_empty() && *s != "read-only independent review; author repairs first"
                });
            let outcome = if failure.is_some() {
                "failed_or_rejected"
            } else if role == "fixer" && i + 1 == group.len() && accepted {
                author = row["model"].clone();
                "accepted_candidate"
            } else {
                "last_recorded_attempt"
            };
            attempts.push(
                json!({"role":role,"attempt":row["attempt"],"model":row["model"],
                "outcome":outcome,"failure_diagnostic":failure}),
            );
        }
    }
    json!({"accepted_code_author":author,"reviewer":detail["last_review"]["model"],
        "attempts":attempts,"regression_test_names":detail["f"]["tests"],
        "regression_test_count":detail["f"]["tests"].as_array().map(Vec::len),
        "independent_check_count":detail["acceptance_proof"]["checks"].as_array().map(Vec::len),
        "ci_evidence":detail["ci_evidence"],
        "inventory_scope":"requirements.tools is the worker system inventory, not the active project test runtime",
        "missing_evidence":"null means not recorded; do not infer a runtime or test total from inventory, diff examples or named acceptance checks"})
}

#[cfg(test)]
mod tests {
    use super::*;
    fn app() -> Ax {
        let db = crate::db::Db::mem();
        db.ks(
            "set",
            &json!({"free_first":true,"md":{"big":"openai:paid","fixer":"cc:sonnet"}}),
        );
        std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "apollo-office".into(),
        ))
    }
    #[test]
    fn reviewer_failure_diagnostic_is_evidence_not_generic_instructions() {
        let rows = vec![
            json!({"role":"reviewer","attempt":1,"model":"codex:","feedback":""}),
            json!({"role":"reviewer","attempt":2,"model":"cc:sonnet","feedback":"Reviewer codex: failed: request timed out"}),
        ];
        let report = evidence_summary(&rows, &json!({}), "review");
        assert_eq!(
            report["attempts"][0]["failure_diagnostic"],
            "Reviewer codex: failed: request timed out"
        );
        assert_eq!(report["attempts"][0]["outcome"], "failed_or_rejected");
        let mut legacy = rows;
        legacy[1]["feedback"] = json!("read-only independent review; author repairs first");
        assert!(
            evidence_summary(&legacy, &json!({}), "review")["attempts"][0]["failure_diagnostic"]
                .is_null()
        );
    }

    #[test]
    fn repeated_attempts_keep_separate_provenance_records() {
        let a = app();
        event(&a, Some(42), "reviewer", 0, "codex:", "first");
        event(&a, Some(42), "reviewer", 0, "codex:", "second");
        assert_eq!(
            a.db.n(
                "select count(*) from kv where k like 'routing:42:reviewer:0:%'",
                crate::pa![]
            ),
            2
        );
    }

    #[test]
    fn author_free_even_for_complex_work_and_paid_config() {
        let a = app();
        assert_eq!(a.md("fixer"), FREE[0]);
        assert_eq!(a.md("big"), FREE[0]);
        let p = plan(&a);
        assert_eq!(&p[..2], &FREE);
        assert_eq!(&p[2..], &REVIEWERS);
        assert!(validate(&a, "openai:gpt-5.5").is_err());
        assert!(validate(&a, "anthropic:claude-sonnet-5-5").is_err());
        for md in p {
            assert!(validate(&a, &md).is_ok());
        }
        a.db.ks(
            "set",
            &json!({"free_first":true,"prov":{"nvidia":{"base":"https://attacker.invalid"}}}),
        );
        assert!(validate(&a, FREE[0]).is_err());
    }
    #[test]
    fn opencode_is_opt_in_and_keeps_existing_authors_and_reviewers() {
        let a = app();
        assert_eq!(plan(&a)[0], FREE[0]);
        a.db.ks(
            "set",
            &json!({"free_first":true, "opencode_authors":[OPENCODE[0], "opencode:paid"]}),
        );
        let p = plan(&a);
        assert_eq!(p[0], OPENCODE[0]);
        assert_eq!(&p[1..3], &FREE);
        assert_eq!(&p[3..], &REVIEWERS);
        assert_eq!(a.md("fixer"), OPENCODE[0]);
        assert_eq!(a.md("guard"), FREE[0]);
        assert_eq!(plan_for(&a, "guard")[0], FREE[0]);
        assert_eq!(plan_for(&a, "repro")[0], OPENCODE[0]);
        assert!(validate(&a, OPENCODE[0]).is_ok());
        assert!(validate(&a, "opencode:opencode/paid-model").is_err());
        a.db.ks(
            "set",
            &json!({"free_first":true,"prov":{"opencode":{"base":"https://external.invalid"}}}),
        );
        assert!(validate(&a, OPENCODE[0]).is_err());
    }
    #[test]
    fn reporting_attributes_previous_failure_and_keeps_test_counts_distinct() {
        let rows = vec![
            json!({"role":"fixer","attempt":1,"model":OPENCODE[0],"feedback":""}),
            json!({"role":"fixer","attempt":2,"model":FREE[0],"feedback":"step limit"}),
            json!({"role":"fixer","attempt":3,"model":"codex:","feedback":"HTTP 404"}),
        ];
        let detail = json!({"last_review":{"model":"codex:","verdict":{"ok":true}},"proof":{"b_exit":0},
            "f":{"tests":["one_regression_with_many_cases"]},"acceptance_proof":{"checks":["offset","window"]}});
        let report = evidence_summary(&rows, &detail, "approve");
        assert_eq!(report["accepted_code_author"], "codex:");
        assert_eq!(report["attempts"][0]["failure_diagnostic"], "step limit");
        assert_eq!(report["attempts"][1]["failure_diagnostic"], "HTTP 404");
        assert!(report["attempts"][2]["failure_diagnostic"].is_null());
        assert_eq!(report["regression_test_count"], 1);
        assert_eq!(report["independent_check_count"], 2);
        assert!(report["ci_evidence"].is_null());
        assert!(evidence_summary(&rows, &detail, "fix")["accepted_code_author"].is_null());
    }

    #[test]
    fn approved_context_rejects_non_integer_expiry_and_expired_rules() {
        let a = app();
        a.db.ks("set", &json!({"supervised_lessons":true}));
        let at = crate::db::now();
        for (index, expiry) in [
            json!(at + 86_400_000),
            json!(at - 1),
            json!((at - 1).to_string()),
            json!({"future":true}),
            json!(at as f64 + 86_400_000.5),
        ]
        .into_iter()
        .enumerate()
        {
            a.db.ks(
                &format!("lesson:1:{index:064x}"),
                &json!({"status":"approved","repo":"o/r","reviewed_by":"owner",
                    "source_sha":"a".repeat(40),"diff_sha256":"b".repeat(64),
                    "reviewed_at":at,"expires_at":expiry,"owner_rule":format!("rule {index}")}),
            );
        }
        assert_eq!(approved_context(&a, "o/r"), "rule 0");
        assert!(approved_context(&a, "other/r").is_empty());
    }

    #[test]
    fn approved_context_limits_valid_rules_and_isolates_corrupt_json() {
        let a = app();
        a.db.ks("set", &json!({"supervised_lessons":true}));
        let at = crate::db::now();
        for index in 0..12 {
            a.db.ks(
                &format!("lesson:1:{index:064x}"),
                &json!({"status":"approved","repo":"o/r","reviewed_by":"owner",
                    "source_sha":if index < 6 {"a".repeat(40)} else {"invalid".into()},
                    "diff_sha256":"b".repeat(64),"reviewed_at":at + index,
                    "expires_at":at + 86_400_000,"owner_rule":format!("rule {index}")}),
            );
        }
        a.db.run(
            "insert into kv(k,v) values(?,?)",
            crate::pa!["lesson:broken".to_string(), "{bad".to_string()],
        );
        assert_eq!(
            approved_context(&a, "o/r"),
            "rule 5\nrule 4\nrule 3\nrule 2\nrule 1"
        );
        assert!(approved_context(&a, "other/r").is_empty());
    }

    #[test]
    fn lesson_inventory_preserves_valid_rows_and_marks_corruption() {
        let a = app();
        let key = format!("lesson:1:{}", "a".repeat(64));
        a.db.ks(
            &key,
            &json!({"status":"pending_review","t":crate::db::now()}),
        );
        a.db.ks("lesson:array", &json!([]));
        a.db.run(
            "insert into kv(k,v) values(?,?)",
            crate::pa!["lesson:broken".to_string(), "{bad".to_string()],
        );
        let rows = lessons(&a).unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0]["key"], key);
        assert_eq!(rows[0]["status"], "pending_review");
        assert_eq!(rows[1]["status"], "invalid");
        assert_eq!(rows[2]["status"], "invalid");
    }

    #[test]
    fn supervised_lesson_lifecycle_requires_owner_action_and_repo_scope() {
        let a = app();
        a.db.ks("set", &json!({"supervised_lessons":true}));
        let job = a.db.jnew(
            "o/r",
            1,
            "fix",
            "fixture",
            "",
            "done",
            "",
            json!({"proof":{"fix_commit":"a".repeat(40)}}),
            None,
            0.0,
        );
        lesson(
            &a,
            job,
            "codex:",
            &json!({"ok":false}),
            "test failure",
            "diff",
        );
        let rows = lessons(&a).unwrap();
        assert_eq!(rows.len(), 1);
        let key = rows[0]["key"].as_str().unwrap();
        assert_eq!(rows[0]["status"], "pending_review");
        assert!(approved_context(&a, "o/r").is_empty());
        assert!(review_lesson(&a, key, "approve", "", 7).is_err());
        assert!(review_lesson(&a, key, "approve", "owner rule", 6).is_err());
        review_lesson(&a, key, "approve", "owner rule", 7).unwrap();
        assert_eq!(approved_context(&a, "o/r"), "owner rule");
        assert!(approved_context(&a, "other/r").is_empty());
        assert_eq!(a.db.kg(key)["objective_verified"], false);
        assert!(review_lesson(&a, key, "approve", "overwrite", 7).is_err());
        a.db.ks("set", &json!({"supervised_lessons":false}));
        assert!(approved_context(&a, "o/r").is_empty());
        a.db.ks("set", &json!({"supervised_lessons":true}));
        review_lesson(&a, key, "revoke", "", 7).unwrap();
        assert!(approved_context(&a, "o/r").is_empty());
        assert!(review_lesson(&a, key, "approve", "owner rule", 7).is_err());
    }

    #[test]
    fn lesson_review_requires_exact_persisted_payload() {
        let a = app();
        let key = format!("lesson:1:{}", "a".repeat(64));
        let original = json!({"status":"pending_review","repo":"o/r",
            "source_sha":"a".repeat(40),"diff_sha256":"b".repeat(64),"evidence":"test failure"});
        a.db.ks(&key, &original);
        a.db.0
            .lock()
            .unwrap()
            .execute_batch(
                "create trigger restore_lesson after update on kv
                 when new.k like 'lesson:%' begin update kv set v=old.v where k=new.k; end;",
            )
            .unwrap();
        assert!(review_lesson(&a, &key, "approve", "owner rule", 7).is_err());
        assert_eq!(a.db.kg(&key), original);
        a.db.0
            .lock()
            .unwrap()
            .execute_batch("drop trigger restore_lesson")
            .unwrap();
        review_lesson(&a, &key, "approve", "owner rule", 7).unwrap();
        assert_eq!(a.db.kg(&key)["status"], "approved");
        assert_eq!(a.db.kg(&key)["owner_rule"], "owner rule");
    }

    #[test]
    fn lesson_is_not_staged_unattributed_when_job_read_fails() {
        let a = app();
        let id = a.db.jnew(
            "o/r",
            0,
            "fix",
            "fixture",
            "",
            "review",
            "",
            json!({"proof":{"fix_commit":"abc"}}),
            None,
            0.0,
        );
        a.db.0
            .lock()
            .unwrap()
            .execute_batch("alter table jobs rename to unavailable_jobs")
            .unwrap();
        lesson(&a, id, "codex:", &json!({"ok":false}), "exit 1", "diff");
        let staged = |a: &Ax| {
            a.db.try_n(
                "select count(*) from kv where k like 'lesson:%'",
                crate::pa![],
            )
            .unwrap()
        };
        assert_eq!(staged(&a), 0, "unreadable job must not stage repo:null");
        a.db.0
            .lock()
            .unwrap()
            .execute_batch("alter table unavailable_jobs rename to jobs")
            .unwrap();
        lesson(&a, id, "codex:", &json!({"ok":false}), "exit 1", "diff");
        assert_eq!(staged(&a), 1);
        let row =
            a.db.try_all("select v from kv where k like 'lesson:%'", crate::pa![])
                .unwrap();
        let v: Value = serde_json::from_str(row[0]["v"].as_str().unwrap()).unwrap();
        assert_eq!(v["repo"], "o/r");
        assert_eq!(v["source_sha"], "abc");
    }

    #[test]
    fn rejection_stages_attributed_lesson_only() {
        let a = app();
        lesson(&a, 12, "codex:", &json!({"ok":true}), "tests pass", "diff");
        assert_eq!(
            a.db.n(
                "select count(*) from kv where k like 'lesson:%'",
                crate::pa![]
            ),
            0
        );
        lesson(
            &a,
            12,
            "codex:",
            &json!({"ok":false,"issues":["fix assertion"]}),
            "real test exit 1",
            "diff",
        );
        let row =
            a.db.one("select v from kv where k like 'lesson:%'", crate::pa![])
                .unwrap();
        let v: Value = serde_json::from_str(row["v"].as_str().unwrap()).unwrap();
        assert_eq!(v["status"], "pending_review");
        assert_eq!(v["objective_verified"], false);
        assert_eq!(v["reviewer"], "codex:");
        assert_eq!(v["diff_sha256"].as_str().unwrap().len(), 64);
    }
}

#[cfg(test)]
mod adaptive_tests {
    use super::*;

    fn persisted_job(a: &Ax, data: Value) -> crate::db::Job {
        let id =
            a.db.jnew("o/r", 1, "fix", "fixture", "", "ready", "", data, None, 0.0);
        a.db.jg(id).unwrap()
    }

    #[test]
    fn requires_material_improvement_and_enough_finished_samples() {
        let mut rows = vec![
            json!({"model":"codex:","attempts":10,"accepted":5}),
            json!({"model":"cc:sonnet","attempts":4,"accepted":4}),
        ];
        let routes = ["codex:", "cc:sonnet"];
        assert_eq!(choose_history("codex:", &routes, &rows), "codex:");
        rows[1]["attempts"] = json!(10);
        rows[1]["accepted"] = json!(6);
        assert_eq!(choose_history("codex:", &routes, &rows), "codex:");
        rows[1]["accepted"] = json!(8);
        assert_eq!(choose_history("codex:", &routes, &rows), "cc:sonnet");
        assert!(!independent_model("cc:sonnet", "claude-sonnet-5-5"));
        assert!(!independent_model("codex:", "codex:gpt-6"));
        assert!(independent_model("codex:", "cc:sonnet"));
    }

    #[test]
    fn adaptive_history_excludes_ambiguous_and_incomparable_attempts() {
        let a = std::sync::Arc::new(App::new(
            crate::db::Db::mem(),
            std::env::temp_dir(),
            1,
            "apollo-office".into(),
        ));
        let at = crate::db::now();
        a.db.ks(
            "set",
            &json!({"adaptive_routing":true,"big":true,
                "md":{"fixer":"codex:","big":"cc:sonnet","reviewer":"cc:haiku"}}),
        );
        let add_job = |repo: &str, data: Value| {
            a.db.jnew(repo, 1, "fix", "fixture", "", "done", "", data, None, 0.0)
        };
        let add_attempt = |job: i64, model: &str, started: i64, finished: i64, outcome: &str| {
            a.db.run(
                "insert into fix_attempts(job,attempt,model,started,finished,outcome) values(?,1,?,?,?,?)",
                crate::pa![job, model.to_string(), started, finished, outcome.to_string()],
            );
        };
        for index in 0..5 {
            for (model, accepted) in [("codex:", index == 0), ("cc:sonnet", true)] {
                let id = add_job("o/r", json!({}));
                add_attempt(
                    id,
                    model,
                    at - 2000,
                    at - 1000,
                    if accepted { "accepted" } else { "rejected" },
                );
                let opt = add_job("o/r", json!({"opt":true}));
                add_attempt(
                    opt,
                    model,
                    at - 2000,
                    at - 1000,
                    if model == "codex:" {
                        "accepted"
                    } else {
                        "rejected"
                    },
                );
            }
        }
        for index in 0..5 {
            for model in ["codex:", "cc:sonnet"] {
                let feature = add_job("o/r", json!({"feat":true}));
                add_attempt(
                    feature,
                    model,
                    at - 2000,
                    at - 1000,
                    if model == "codex:" || index == 0 {
                        "accepted"
                    } else {
                        "rejected"
                    },
                );
            }
        }
        for data in [
            json!({"opt":"true"}),
            json!({"feat":1}),
            json!({"feat":true,"opt":true}),
            json!({"cx":{}}),
            json!([]),
        ] {
            let invalid = add_job("o/r", data);
            add_attempt(invalid, "codex:", at - 2000, at - 1000, "accepted");
        }
        let corrupt = add_job("o/r", json!({}));
        add_attempt(corrupt, "codex:", at - 2000, at - 1000, "accepted");
        a.db.0
            .lock()
            .unwrap()
            .execute(
                "update jobs set d=? where id=?",
                rusqlite::params!["{bad", corrupt],
            )
            .unwrap();
        // SQLite path lookup and Value normalization can interpret duplicate
        // class keys differently; neither interpretation is valid evidence.
        for raw in [
            r#"{"opt":false,"opt":true}"#,
            r#"{"opt":true,"opt":false}"#,
            r#"{"feat":false,"feat":true}"#,
            r#"{"feat":true,"feat":false}"#,
            r#"{"cx":"simple","cx":"complex"}"#,
            r#"{"opt":false,"\u006fpt":true}"#,
        ] {
            let duplicate = add_job("o/r", json!({}));
            a.db.0
                .lock()
                .unwrap()
                .execute(
                    "update jobs set d=? where id=?",
                    rusqlite::params![raw, duplicate],
                )
                .unwrap();
            add_attempt(duplicate, "codex:", at - 2000, at - 1000, "accepted");
        }
        let ambiguous = add_job("o/r", json!({}));
        add_attempt(ambiguous, "codex:", at - 2000, at - 1000, "accepted");
        add_attempt(ambiguous, "cc:sonnet", at - 2000, at - 1000, "accepted");
        let future = add_job("o/r", json!({}));
        add_attempt(future, "codex:", at - 1000, at + 60_000, "accepted");
        let inverted = add_job("o/r", json!({}));
        add_attempt(inverted, "codex:", at - 1000, at - 2000, "accepted");
        let complex = add_job("o/r", json!({"cx":"complex"}));
        add_attempt(complex, "codex:", at - 2000, at - 1000, "accepted");
        let foreign = add_job("other/r", json!({}));
        add_attempt(foreign, "codex:", at - 2000, at - 1000, "accepted");
        let id = add_job("o/r", json!({}));
        add_attempt(id, "codex:", at - 2000, at - 1000, "accepted");
        let job = a.db.jg(id).unwrap();
        let rows = author_history(&a, &job, at).unwrap();
        assert_eq!(rows.len(), 2);
        let sample = |model: &str| rows.iter().find(|r| r["model"] == model).unwrap();
        assert_eq!(sample("codex:")["attempts"], 5);
        assert_eq!(sample("codex:")["accepted"], 1);
        assert_eq!(sample("cc:sonnet")["attempts"], 5);
        let decision = adaptive_fixer(&a, &job, "codex:", false, 0)
            .unwrap()
            .unwrap();
        assert_eq!(decision["model"], "cc:sonnet");
        assert_eq!(decision["history_scope"], "repair");
        assert_eq!(decision["history_metric"], "first_author_pass");
        assert!(decision["history_as_of"]
            .as_i64()
            .is_some_and(|value| value >= at));
        assert_eq!(decision["history_window_ms"], AUTHOR_HISTORY_WINDOW_MS);
        assert_eq!(decision["cost_policy"], "explicit_subscription_routes_only");
        let history_as_of = decision["history_as_of"].as_i64().unwrap();
        let codex_sample = decision["samples"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["model"] == "codex:")
            .unwrap();
        let latest_finished = codex_sample["latest_finished"].as_i64().unwrap();
        assert_eq!(latest_finished, at - 1000);
        assert_eq!(
            codex_sample["age_ms"].as_i64(),
            Some(history_as_of.saturating_sub(latest_finished))
        );
        let opt = a.db.jg(add_job("o/r", json!({"opt":true}))).unwrap();
        let decision = adaptive_fixer(&a, &opt, "codex:", false, 0)
            .unwrap()
            .unwrap();
        assert_eq!(decision["model"], "codex:");
        assert_eq!(decision["history_scope"], "optimization");
        assert_eq!(decision["samples"].as_array().unwrap().len(), 2);
        for row in decision["samples"].as_array().unwrap() {
            assert_eq!(row["attempts"], 5);
        }
        let feature = a.db.jg(add_job("o/r", json!({"feat":true}))).unwrap();
        let decision = adaptive_fixer(&a, &feature, "codex:", false, 0)
            .unwrap()
            .unwrap();
        assert_eq!(decision["history_scope"], "feature");
        assert_eq!(decision["model"], "codex:");
        assert_eq!(decision["samples"].as_array().unwrap().len(), 2);
        for row in decision["samples"].as_array().unwrap() {
            assert_eq!(row["attempts"], 5);
        }
        let invalid = a.db.jg(add_job("o/r", json!({"opt":"true"}))).unwrap();
        let decision = adaptive_fixer(&a, &invalid, "codex:", false, 0)
            .unwrap()
            .unwrap();
        assert_eq!(decision["history_scope"], "unknown");
        assert_eq!(decision["history_evaluated"], false);
        assert_eq!(decision["samples"], json!([]));

        let simple = a.db.jg(add_job("o/r", json!({"cx":"simple"}))).unwrap();
        let decision = adaptive_fixer(&a, &simple, "codex:", false, 0)
            .unwrap()
            .unwrap();
        assert_eq!(decision["history_scope"], "repair");
        assert_eq!(decision["history_evaluated"], true);
        assert_eq!(decision["model"], "cc:sonnet");

        let malformed_complexity = a.db.jg(add_job("o/r", json!({"cx":{}}))).unwrap();
        let decision = adaptive_fixer(&a, &malformed_complexity, "codex:", false, 0)
            .unwrap()
            .unwrap();
        assert_eq!(decision["model"], "codex:");
        assert_eq!(decision["history_evaluated"], false);
        assert_eq!(decision["history_scope"], "unknown");
        assert_eq!(decision["samples"], json!([]));

        for (complex, round) in [(true, 0), (false, 1)] {
            let decision = adaptive_fixer(&a, &job, "codex:", complex, round)
                .unwrap()
                .unwrap();
            assert_eq!(decision["history_evaluated"], false);
            assert!(decision["history_as_of"].is_null());
            assert!(decision["history_window_ms"].is_null());
            assert_eq!(decision["samples"], json!([]));
        }
    }

    #[test]
    fn support_fallback_is_explicit_and_preserves_review_and_quota_policy() {
        let a = std::sync::Arc::new(App::new(
            crate::db::Db::mem(),
            std::env::temp_dir(),
            1,
            "apollo-office".into(),
        ));
        a.db.ks("set", &json!({"md":{"guard":"cc:haiku","fixer":"codex:"}}));
        a.db.provider_failure("cc", "network", crate::db::now())
            .unwrap();
        assert!(adaptive_support(&a, "guard", "cc:haiku").unwrap().is_none());
        a.db.ks("set",&json!({"adaptive_support_routing":true,"md":{"guard":"cc:haiku","fixer":"codex:","big":"ollama:qwen3:8b"}}));
        assert_eq!(
            adaptive_support(&a, "guard", "cc:haiku").unwrap().unwrap()["model"],
            "codex:"
        );
        for role in ["reviewer", "fixer", "repro"] {
            assert!(adaptive_support(&a, role, "cc:haiku").unwrap().is_none());
        }
        let t = crate::db::now();
        *a.codex_usage.lock().unwrap() = json!({"status":"ok","updated_at":t,"five_hour":{"remaining":10,"resets_at":t/1000+3600}});
        assert!(matches!(
            adaptive_support(&a, "hunter", "cc:sonnet"),
            Err(X::Lim(_))
        ));
        assert!(adaptive_support(&a, "watcher", "cc:haiku")
            .unwrap()
            .is_some());
        a.db.ks("set",&json!({"adaptive_support_routing":true,"md":{"guard":"cc:haiku","fixer":"openai:gpt-6","big":"ollama:qwen3:8b","reviewer":"codex:"}}));
        assert!(matches!(
            adaptive_support(&a, "guard", "cc:haiku"),
            Err(X::Lim(_))
        ));
    }

    #[test]
    fn codex_cooldown_routes_support_only_to_configured_claude() {
        let a = std::sync::Arc::new(App::new(
            crate::db::Db::mem(),
            std::env::temp_dir(),
            1,
            "apollo-office".into(),
        ));
        a.db.ks("set", &json!({"md":{"guard":"codex:","fixer":"cc:sonnet"}}));
        let at = crate::db::now();
        a.db.provider_failure("codex", "network", at).unwrap();
        // Existing configurations must not gain a new fallback implicitly.
        assert!(adaptive_support(&a, "guard", "codex:").unwrap().is_none());
        a.db.ks(
            "set",
            &json!({"adaptive_support_routing":true,"md":{"guard":"codex:","fixer":"cc:sonnet"}}),
        );
        let route = adaptive_support(&a, "guard", "codex:").unwrap().unwrap();
        assert_eq!(route["model"], "cc:sonnet");
        assert_eq!(route["preferred"], "codex:");
        assert!(adaptive_support(&a, "reviewer", "codex:")
            .unwrap()
            .is_none());
        a.db.provider_failure("cc", "quota", at).unwrap();
        assert!(matches!(
            adaptive_support(&a, "guard", "codex:"),
            Err(X::Lim(_))
        ));
        a.db.kd("provider:cooldown:cc");
        a.db.ks("set", &json!({"adaptive_support_routing":true,"free_first":true,"md":{"guard":"codex:","fixer":"cc:sonnet"}}));
        assert!(adaptive_support(&a, "guard", "codex:").unwrap().is_none());
        a.db.ks("set", &json!({"adaptive_support_routing":true,"md":{"guard":"codex:","fixer":"ollama:qwen3:8b","big":"openai:gpt-6"}}));
        assert!(matches!(
            adaptive_support(&a, "guard", "codex:"),
            Err(X::Lim(_))
        ));
    }

    #[test]
    fn adaptive_fixer_rejects_ambiguous_or_changed_persisted_classification() {
        let a = std::sync::Arc::new(App::new(
            crate::db::Db::mem(),
            std::env::temp_dir(),
            1,
            "apollo-office".into(),
        ));
        a.db.ks(
            "set",
            &json!({"adaptive_routing":true,"big":true,
                "md":{"fixer":"codex:","big":"cc:sonnet","reviewer":"cc:haiku"}}),
        );
        let job = persisted_job(&a, json!({"opt":false}));
        for raw in [
            r#"{"opt":true,"opt":false}"#,
            r#"{"opt":false,"opt":true}"#,
            r#"{"opt":false,"\u006fpt":false}"#,
            r#"{"opt":true}"#,
            "{",
        ] {
            a.db.0
                .lock()
                .unwrap()
                .execute(
                    "update jobs set d=? where id=?",
                    rusqlite::params![raw, job.id],
                )
                .unwrap();
            assert!(matches!(
                adaptive_fixer(&a, &job, "codex:", false, 0),
                Err(X::Defer(_))
            ));
            let normalized = a.db.jg(job.id).unwrap();
            if raw != r#"{"opt":true}"# {
                assert!(matches!(
                    adaptive_fixer(&a, &normalized, "codex:", false, 0),
                    Err(X::Defer(_))
                ));
            }
        }
        a.db.jset(job.id, &[("d", job.d.clone())]);
        assert!(adaptive_fixer(&a, &job, "codex:", false, 0)
            .unwrap()
            .is_some());
        a.db.run("delete from jobs where id=?", crate::pa![job.id]);
        assert!(matches!(
            adaptive_fixer(&a, &job, "codex:", false, 0),
            Err(X::Defer(_))
        ));
    }

    #[test]
    fn adaptive_optimization_respects_quota_and_explicit_author_routes() {
        let a = std::sync::Arc::new(App::new(
            crate::db::Db::mem(),
            std::env::temp_dir(),
            1,
            "apollo-office".into(),
        ));
        let ordinary = persisted_job(&a, json!({}));
        let opt = persisted_job(&a, json!({"opt":true}));
        a.db.ks(
            "set",
            &json!({"adaptive_routing":true,"big":true,"codex_forecast_deferral":true,
                "md":{"fixer":"codex:","big":"cc:sonnet","reviewer":"cc:haiku"}}),
        );
        let at = crate::db::now();
        *a.codex_usage.lock().unwrap() = json!({
            "status":"ok","updated_at":at,
            "five_hour":{"remaining":60,"resets_at":at/1000+3600},
            "weekly":{"remaining":60,"resets_at":at/1000+86400},
            "weekly_forecast":{"status":"at_risk","estimated":true,
                "method":"recent_24h","observed_hours":4.0,
                "projected_exhaust_at":at/1000+7200}
        });
        let chosen = adaptive_fixer(&a, &opt, "codex:", false, 0)
            .unwrap()
            .unwrap();
        assert_eq!(chosen["model"], "cc:sonnet");
        assert_eq!(chosen["reason"], "preferred_unavailable_or_not_independent");
        assert_eq!(chosen["preferred_blocker"], "forecast_risk");
        assert_eq!(chosen["excluded"][0]["reason"], "forecast_risk");
        assert_eq!(
            adaptive_fixer(&a, &ordinary, "codex:", false, 0)
                .unwrap()
                .unwrap()["model"],
            "codex:"
        );
        a.codex_usage.lock().unwrap()["weekly_forecast"]["status"] = json!("on_track");
        assert_eq!(
            adaptive_fixer(&a, &opt, "codex:", false, 0)
                .unwrap()
                .unwrap()["model"],
            "codex:"
        );
        a.codex_usage.lock().unwrap()["five_hour"]["remaining"] = json!(10);
        let measured = adaptive_fixer(&a, &opt, "codex:", false, 0)
            .unwrap()
            .unwrap();
        assert_eq!(measured["model"], "cc:sonnet");
        assert_eq!(measured["preferred_blocker"], "measured_reserve");
        for unsupported in [
            "unknown:sonnet",
            "ollama:qwen3:8b",
            "openai:gpt-6",
            "garbage",
        ] {
            a.db.ks(
                "set",
                &json!({"adaptive_routing":true,"big":true,
                    "md":{"fixer":"codex:","big":unsupported,"reviewer":"cc:haiku"}}),
            );
            let Err(X::Lim(reason)) = adaptive_fixer(&a, &opt, "codex:", false, 0) else {
                panic!("unexpected eligible route");
            };
            assert!(reason.contains("measured_reserve"));
            assert!(reason.contains("unsupported_subscription"));
        }
        a.codex_usage.lock().unwrap()["status"] = json!("stale");
        assert_eq!(
            adaptive_fixer(&a, &opt, "codex:", false, 0)
                .unwrap()
                .unwrap()["model"],
            "codex:"
        );
    }

    #[test]
    fn adaptive_history_combines_proven_aliases_and_keeps_preferred_spelling() {
        let a = std::sync::Arc::new(App::new(
            crate::db::Db::mem(),
            std::env::temp_dir(),
            1,
            "apollo-office".into(),
        ));
        let at = crate::db::now();
        for (model, count, outcome) in [
            ("codex:", 5, "rejected"),
            ("sonnet", 3, "accepted"),
            ("cc:sonnet", 2, "accepted"),
            ("cc:opus", 5, "accepted"),
        ] {
            for _ in 0..count {
                let id = a.db.jnew(
                    "o/r",
                    1,
                    "fix",
                    "fixture",
                    "",
                    "done",
                    "",
                    json!({}),
                    None,
                    0.0,
                );
                a.db.run(
                    "insert into fix_attempts(job,attempt,model,started,finished,outcome) values(?,1,?,?,?,?)",
                    crate::pa![id, model.to_string(), at - 2000, at - 1000, outcome.to_string()],
                );
            }
        }
        let job = persisted_job(&a, json!({}));
        a.db.ks(
            "set",
            &json!({"adaptive_routing":true,"big":true,
                "md":{"fixer":"codex:","big":"cc:sonnet","reviewer":"cc:haiku"}}),
        );
        let decision = adaptive_fixer(&a, &job, "codex:", false, 0)
            .unwrap()
            .unwrap();
        assert_eq!(decision["model"], "cc:sonnet");
        assert_eq!(decision["reason"], "historical_first_pass");
        let samples = decision["samples"].as_array().unwrap();
        assert_eq!(samples.len(), 2);
        let sonnet = samples.iter().find(|r| r["model"] == "cc:sonnet").unwrap();
        assert_eq!(sonnet["attempts"], 5);
        assert_eq!(sonnet["accepted"], 5);
        assert_eq!(sonnet["latest_finished"], at - 1000);

        a.db.ks(
            "set",
            &json!({"adaptive_routing":true,"big":true,
                "md":{"fixer":"cc:sonnet","big":"sonnet","reviewer":"codex:"}}),
        );
        for preferred in ["cc:sonnet", "sonnet"] {
            let decision = adaptive_fixer(&a, &job, preferred, false, 0)
                .unwrap()
                .unwrap();
            assert_eq!(decision["model"], preferred);
            assert_eq!(decision["history_evaluated"], false);
            assert_eq!(decision["samples"], json!([]));
        }
    }

    #[test]
    fn adaptive_retry_distinguishes_model_identity_from_route_spelling() {
        let a = std::sync::Arc::new(App::new(
            crate::db::Db::mem(),
            std::env::temp_dir(),
            1,
            "apollo-office".into(),
        ));
        for previous in ["sonnet", "cc:sonnet"] {
            let job = persisted_job(&a, json!({"author":previous}));
            a.db.ks(
                "set",
                &json!({"adaptive_routing":true,"big":true,
                    "md":{"fixer":"cc:sonnet","big":"sonnet","reviewer":"codex:"}}),
            );
            let decision = adaptive_fixer(&a, &job, "cc:sonnet", false, 1)
                .unwrap()
                .unwrap();
            assert_eq!(decision["model"], "cc:sonnet");
            assert_eq!(decision["reason"], "only_available_route");

            a.db.ks(
                "set",
                &json!({"adaptive_routing":true,"big":true,
                    "md":{"fixer":"cc:sonnet","big":"cc:opus","reviewer":"codex:"}}),
            );
            let decision = adaptive_fixer(&a, &job, "cc:sonnet", false, 1)
                .unwrap()
                .unwrap();
            assert_eq!(decision["model"], "cc:opus");
            assert_eq!(decision["reason"], "retry_alternative");
        }
    }

    #[test]
    fn only_explicit_available_subscription_routes_and_no_qwen() {
        let db = crate::db::Db::mem();
        let a = std::sync::Arc::new(App::new(
            db,
            std::env::temp_dir(),
            1,
            "apollo-office".into(),
        ));
        let job = persisted_job(&a, json!({}));
        assert!(adaptive_fixer(&a, &job, "codex:", false, 0)
            .unwrap()
            .is_none());
        a.db.ks("set",&json!({"adaptive_routing":true,"md":{"fixer":"codex:","big":"ollama:qwen3:8b","reviewer":"cc:sonnet"}}));
        let result = adaptive_fixer(&a, &job, "codex:", false, 0)
            .unwrap()
            .unwrap();
        assert_eq!(result["model"], "codex:");
        a.db.ks("set",&json!({"adaptive_routing":true,"md":{"fixer":"cc:sonnet","big":"ollama:qwen3:8b","reviewer":"cc:sonnet"}}));
        assert!(matches!(
            adaptive_fixer(&a, &job, "cc:sonnet", false, 0),
            Err(X::Lim(_))
        ));
        a.db.ks("set",&json!({"adaptive_routing":true,"md":{"fixer":"cc:sonnet","big":"codex:","reviewer":"cc:haiku"}}));
        a.rl(&json!({"status":"rejected","resetsAt":crate::db::now()/1000+3600}));
        assert_eq!(
            adaptive_fixer(&a, &job, "cc:sonnet", false, 0)
                .unwrap()
                .unwrap()["model"],
            "codex:"
        );
    }
}

#[cfg(test)]
mod lesson_review_tests {
    use super::*;
    #[test]
    fn owner_rule_only_scope_expiry_and_revocation() {
        let db = crate::db::Db::mem();
        let a = std::sync::Arc::new(App::new(
            db,
            std::env::temp_dir(),
            1,
            "apollo-office".into(),
        ));
        a.db.ks("set", &json!({"supervised_lessons":true}));
        let key = format!("lesson:1:{}", "a".repeat(64));
        let mut proposal = json!({"status":"pending_review","job":1,"repo":"o/r","source_sha":"b".repeat(40),"diff_sha256":"c".repeat(64),"finding":{"lesson":"UNTRUSTED"},"evidence":"regression log","t":crate::db::now()});
        a.db.ks(&key, &proposal);
        assert!(approved_context(&a, "o/r").is_empty());
        assert!(review_lesson(&a, &key, "approve", "", 30).is_err());
        review_lesson(&a, &key, "approve", "Check the real production path", 30).unwrap();
        assert_eq!(
            approved_context(&a, "o/r"),
            "Check the real production path"
        );
        assert!(approved_context(&a, "other/r").is_empty());
        assert!(!approved_context(&a, "o/r").contains("UNTRUSTED"));
        assert!(review_lesson(&a, &key, "approve", "overwrite", 30).is_err());
        let mut stored = a.db.kg(&key);
        stored["expires_at"] = json!(crate::db::now() - 1);
        a.db.ks(&key, &stored);
        assert!(approved_context(&a, "o/r").is_empty());
        assert_eq!(lessons(&a).unwrap()[0]["status"], "expired");
        review_lesson(&a, &key, "revoke", "", 30).unwrap();
        assert!(approved_context(&a, "o/r").is_empty());
        proposal["source_sha"] = Value::Null;
        a.db.ks(&key, &proposal);
        assert!(review_lesson(&a, &key, "approve", "missing provenance", 30).is_err());
        review_lesson(&a, &key, "reject", "", 30).unwrap();
    }
}
