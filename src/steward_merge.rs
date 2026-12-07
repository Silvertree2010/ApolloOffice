//! Merge conservador e opt-in. Por omissão nunca integra nada.
//! Cada operação é revalidada contra o GitHub no HEAD exato e sem bypass.
use crate::app::Ax;
use crate::pa;
use crate::sh::{apip_counted, apip_unique, ghj};
use serde_json::{json, Value};
use std::collections::BTreeSet;

fn allowed_file(path: &str) -> bool {
    if path.is_empty() {
        return false;
    }
    let p = path.to_ascii_lowercase();
    if p.starts_with(".github/")
        || p.starts_with("server/")
        || p.starts_with("database/")
        || p.starts_with("supabase/")
        || p.starts_with("migrations/")
        || p.starts_with("drizzle/")
        || p.starts_with("scripts/")
        || p.starts_with("infra/")
        || p.starts_with("deploy/")
    {
        return false;
    }
    ![
        "money",
        "monetary",
        "finance",
        "fiscal",
        "saft",
        "tax",
        "iva",
        "billing",
        "invoice",
        "treasury",
        "payment",
        "accounting",
        "permission",
        "rbac",
        "security",
        "auth",
        "credential",
        "idempotency",
        "migration",
        "secret",
        "policy-access",
    ]
    .iter()
    .any(|word| p.contains(word))
}

fn safe_changed_file(file: &Value) -> bool {
    let status = file["status"].as_str().unwrap_or_default();
    if !matches!(
        status,
        "added" | "removed" | "modified" | "renamed" | "copied" | "changed" | "unchanged"
    ) {
        return false;
    }
    file["filename"].as_str().is_some_and(allowed_file)
        && if file["status"] == "renamed"
            || file["status"] == "copied"
            || !file["previous_filename"].is_null()
        {
            file["previous_filename"].as_str().is_some_and(allowed_file)
        } else {
            true
        }
}

fn safe_file_inventory(files: &Value, count: u64) -> bool {
    let Some(paths) = files.as_array() else {
        return false;
    };
    let mut names = std::collections::BTreeSet::new();
    paths.len() as u64 == count
        && paths.iter().all(|file| {
            safe_changed_file(file)
                && file["filename"]
                    .as_str()
                    .is_some_and(|name| names.insert(name))
        })
}

async fn all_checks(repo: &str, head: &str) -> Result<(Value, Value), String> {
    let checks = apip_counted(
        &format!("repos/{repo}/commits/{head}/check-runs?per_page=100"),
        "check_runs",
        None,
    )
    .await?;
    let statuses = apip_counted(
        &format!("repos/{repo}/commits/{head}/status?per_page=100"),
        "statuses",
        Some(head),
    )
    .await?;
    Ok((checks, statuses))
}

fn candidate(listed: &Value, assessed: &Value) -> Result<(i64, String), &'static str> {
    if assessed["state"] != "revisao_final_necessaria" {
        return Err("PR não passou a triagem ou pode colidir com outra PR");
    }
    if listed["isDraft"] != false {
        return Err("PR Draft");
    }
    if listed["mergeStateStatus"] != "CLEAN" {
        return Err("conflitos ou requisitos de merge não verificados");
    }
    if listed["reviewDecision"] != "APPROVED" {
        return Err("revisão independente não aprovada pelo GitHub");
    }
    let number = listed["number"]
        .as_i64()
        .filter(|n| *n > 0)
        .ok_or("número inválido")?;
    let head = listed["headRefOid"].as_str().ok_or("SHA ausente")?;
    if head.len() != 40 || !head.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err("SHA inválido");
    }
    Ok((number, head.to_string()))
}

/// O modo local exige os mesmos bloqueios de conflito, Draft, duplicação e sensibilidade,
/// mas substitui os checks GitHub por provas locais do ApolloOffice do mesmo conteúdo.
fn local_candidate(listed: &Value, assessed: &Value) -> Result<(i64, String), &'static str> {
    if assessed["overlaps"]
        .as_array()
        .is_none_or(|x| !x.is_empty())
        || assessed["possible_duplicates"]
            .as_array()
            .is_none_or(|x| !x.is_empty())
        || assessed["checks"] == "falhou"
        || listed["reviewDecision"] == "CHANGES_REQUESTED"
    {
        return Err("conflitos, checks falhados, duplicação ou revisão com alterações pedidas");
    }
    if listed["isDraft"] != false || listed["mergeStateStatus"] != "CLEAN" {
        return Err("PR Draft ou sem merge limpo");
    }
    let n = listed["number"]
        .as_i64()
        .filter(|n| *n > 0)
        .ok_or("número inválido")?;
    let sha = listed["headRefOid"].as_str().ok_or("SHA ausente")?;
    if sha.len() != 40 || !sha.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err("SHA inválido");
    }
    Ok((n, sha.to_string()))
}

/// Permit a stale-base refresh even when the ordinary merge candidate is
/// temporarily blocked by GitHub's BEHIND state or checks rerunning.
fn stale_base_candidate(listed: &Value, assessed: &Value) -> Result<(i64, String), &'static str> {
    if listed["mergeStateStatus"] != "BEHIND"
        || listed["isDraft"] != false
        || assessed["checks"] == "falhou"
        || listed["reviewDecision"] == "CHANGES_REQUESTED"
        || assessed["overlaps"]
            .as_array()
            .is_none_or(|x| !x.is_empty())
        || assessed["possible_duplicates"]
            .as_array()
            .is_none_or(|x| !x.is_empty())
    {
        return Err("PR não pode ser atualizada automaticamente");
    }
    let number = listed["number"]
        .as_i64()
        .filter(|n| *n > 0)
        .ok_or("número inválido")?;
    let head = listed["headRefOid"].as_str().ok_or("SHA ausente")?;
    if !valid_sha(head) {
        return Err("SHA inválido");
    }
    Ok((number, head.to_string()))
}

/// Provas são recolhidas na CI e review do próprio ApolloOffice antes da publicação.
/// A árvore Git é estável durante squash, ao contrário do SHA do commit.
fn valid_merge_activation(value: &str) -> bool {
    value.len() == 32 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn mergecheck_proof_current(job: &Value, activation: &str) -> bool {
    job["kind"] != "mergecheck"
        || (valid_merge_activation(activation) && job["d"]["merge_activation"] == activation)
}

fn local_proof(job: &Value, head: &str, base: &str, tree: &str, ci: &str) -> bool {
    let d = &job["d"];
    let reviewed_by = d["last_review"]["model"].as_str().unwrap_or("");
    let author = d["author"].as_str().unwrap_or("");
    job["st"] == "done"
        && (job["kind"] == "fix" || job["kind"] == "review" || job["kind"] == "mergecheck")
        && d["published_sha"] == head
        && d["base"] == base
        && d["ci_tree"] == tree
        && d["publish_tree"] == tree
        && d["ci_evidence"]["exit"] == 0
        && d["ci_evidence"]["command"] == ci
        && d["ci_evidence"]["candidate"] == head
        && d["ci_verified_at"].as_i64().is_some_and(|v| v > 0)
        && d["last_review"]["t"]
            .as_i64()
            .is_some_and(|v| v >= d["ci_verified_at"].as_i64().unwrap_or(i64::MAX))
        && d["last_review"]["verdict"]["ok"] == true
        && !author.is_empty()
        && !reviewed_by.is_empty()
        && author != reviewed_by
}

// Read policy and proof from a single SQLite snapshot. The caller repeats
// this check after remote preflight, immediately before requesting merge.
fn current_local_proof(
    db: &crate::db::Db,
    repo: &str,
    number: i64,
    activation: &str,
    head: &str,
    base: &str,
    tree: &str,
) -> rusqlite::Result<bool> {
    use rusqlite::OptionalExtension;
    let mut c = db.0.lock().unwrap();
    let tx = c.transaction()?;
    let command: Option<String> = tx
        .query_row(
            "select trim(ci) from rp where full=? and on_=1 and auto_merge=1 and local_merge=1 and merge_activation=?",
            rusqlite::params![repo, activation],
            |row| row.get(0),
        )
        .optional()?;
    let Some(command) = command.filter(|s| !s.is_empty()) else {
        return Ok(false);
    };
    if !valid_merge_activation(activation) || !valid_sha(tree) {
        return Ok(false);
    }
    let found = {
        let mut stmt = tx.prepare(
            "select kind,st,d from jobs where repo=? and pr=? and kind in ('fix','review','mergecheck') and st='done'",
        )?;
        let mut rows = stmt.query(rusqlite::params![repo, number])?;
        let mut found = false;
        while let Some(row) = rows.next()? {
            let kind: String = row.get(0)?;
            let state: String = row.get(1)?;
            let raw: String = row.get(2)?;
            let data: Value =
                serde_json::from_str(&raw).map_err(|_| rusqlite::Error::InvalidQuery)?;
            let job = json!({"kind":kind,"st":state,"d":data});
            if mergecheck_proof_current(&job, activation)
                && local_proof(&job, head, base, tree, &command)
            {
                found = true;
            }
        }
        found
    };
    tx.commit()?;
    Ok(found)
}

fn remote_checks_clean(checks: &Value, status: &Value) -> bool {
    let Some(runs) = checks["check_runs"].as_array() else {
        return false;
    };
    let count = checks["total_count"].as_u64().unwrap_or(u64::MAX);
    if count != runs.len() as u64 {
        return false;
    }
    if !runs
        .iter()
        .all(|r| r["status"] == "completed" && r["conclusion"] == "success")
    {
        return false;
    }
    let Some(contexts) = status["statuses"].as_array() else {
        return false;
    };
    contexts.is_empty()
        || (status["state"] == "success" && contexts.iter().all(|r| r["state"] == "success"))
}

fn review_login(value: &Value) -> Option<&str> {
    value
        .as_str()
        .filter(|login| !login.is_empty() && !login.chars().any(char::is_whitespace))
}

fn review_inventory(reviews: &Value) -> Option<&[Value]> {
    let rows = reviews.as_array()?;
    rows.iter()
        .all(|row| {
            matches!(
                row["state"].as_str(),
                Some("APPROVED" | "CHANGES_REQUESTED" | "COMMENTED" | "DISMISSED" | "PENDING")
            )
        })
        .then_some(rows.as_slice())
}

fn review_time(row: &Value) -> Option<chrono::DateTime<chrono::FixedOffset>> {
    chrono::DateTime::parse_from_rfc3339(row["submitted_at"].as_str()?).ok()
}

fn no_outstanding_reviews(reviews: &Value, head: &str) -> bool {
    let Some(rows) = review_inventory(reviews) else {
        return false;
    };
    rows.iter()
        .filter(|r| r["state"] == "CHANGES_REQUESTED")
        .all(|request| {
            let Some(author) = review_login(&request["user"]["login"]) else {
                return false;
            };
            let Some(at) = review_time(request) else {
                return false;
            };
            // Dismissing a different review does not withdraw this request.
            // An actually dismissed request has state DISMISSED in the inventory.
            rows.iter().any(|r| {
                review_login(&r["user"]["login"]).is_some_and(|login| login == author)
                    && r["state"] == "APPROVED"
                    && r["commit_id"] == head
                    && review_time(r).is_some_and(|t| t > at)
            })
        })
}

fn reviewed(reviews: &Value, author: &str, head: &str) -> bool {
    let Some(rows) = review_inventory(reviews) else {
        return false;
    };
    if author.is_empty() || author.chars().any(char::is_whitespace) {
        return false;
    }
    let mut approved = false;
    for r in rows {
        if r["state"] == "CHANGES_REQUESTED" {
            return false;
        }
        if r["state"] != "APPROVED" || r["commit_id"] != head {
            continue;
        }
        let Some(login) = review_login(&r["user"]["login"]) else {
            continue;
        };
        if !login.eq_ignore_ascii_case(author)
            && r["user"]["type"] == "User"
            && !login.to_ascii_lowercase().ends_with("[bot]")
        {
            approved = true;
        }
    }
    approved
}

fn ci_verified(checks: &Value, status: &Value) -> bool {
    let Some(runs) = checks["check_runs"].as_array() else {
        return false;
    };
    let count = checks["total_count"].as_u64().unwrap_or(u64::MAX);
    if count == 0 || count != runs.len() as u64 {
        return false;
    }
    // Um check de revisão automatizada isolado não comprova testes.
    if !runs.iter().any(crate::steward::is_test_check) {
        return false;
    }
    if !runs
        .iter()
        .all(|r| r["status"] == "completed" && r["conclusion"] == "success")
    {
        return false;
    }
    let Some(contexts) = status["statuses"].as_array() else {
        return false;
    };
    contexts.is_empty()
        || (status["state"] == "success" && contexts.iter().all(|r| r["state"] == "success"))
}

// Missing, repeated or unresolved threads never authorize a merge.
#[derive(Default)]
struct ThreadScan {
    ids: std::collections::BTreeSet<String>,
    cursors: std::collections::BTreeSet<String>,
    total: Option<u64>,
}

impl ThreadScan {
    fn accept(&mut self, threads: &Value) -> Result<Option<String>, &'static str> {
        let total = threads["totalCount"]
            .as_u64()
            .ok_or("missing thread count")?;
        if self.total.is_some_and(|previous| previous != total) {
            return Err("thread count changed during pagination");
        }
        self.total = Some(total);
        let nodes = threads["nodes"]
            .as_array()
            .ok_or("missing review threads")?;
        for node in nodes {
            let id = node["id"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or("missing thread id")?;
            if node["isResolved"] != true || !self.ids.insert(id.to_string()) {
                return Err("unresolved, invalid or repeated review thread");
            }
        }
        match threads["pageInfo"]["hasNextPage"].as_bool() {
            Some(false) if self.ids.len() as u64 == total => Ok(None),
            Some(true) if !nodes.is_empty() && (self.ids.len() as u64) < total => {
                let cursor = threads["pageInfo"]["endCursor"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or("missing thread cursor")?;
                if !self.cursors.insert(cursor.to_string()) {
                    return Err("repeated thread cursor");
                }
                Ok(Some(cursor.to_string()))
            }
            _ => Err("incomplete thread inventory"),
        }
    }
}

async fn review_threads_resolved(repo: &str, number: i64) -> Result<bool, String> {
    let Some((owner, name)) = repo.split_once('/') else {
        return Ok(false);
    };
    let query = r#"query($owner:String!,$name:String!,$number:Int!,$cursor:String){repository(owner:$owner,name:$name){pullRequest(number:$number){reviewThreads(first:100,after:$cursor){totalCount nodes{id isResolved} pageInfo{hasNextPage endCursor}}}}}"#;
    let query_arg = format!("query={query}");
    let owner_arg = format!("owner={owner}");
    let name_arg = format!("name={name}");
    let number_arg = format!("number={number}");
    let mut scan = ThreadScan::default();
    let mut cursor: Option<String> = None;
    loop {
        let mut args = vec![
            "api",
            "graphql",
            "-f",
            &query_arg,
            "-F",
            &owner_arg,
            "-F",
            &name_arg,
            "-F",
            &number_arg,
        ];
        let cursor_arg = cursor.as_ref().map(|value| format!("cursor={value}"));
        if let Some(value) = cursor_arg.as_deref() {
            args.extend(["-f", value]);
        }
        let data = ghj(&args, 45).await?;
        if !data["errors"].is_null() {
            return Ok(false);
        }
        match scan.accept(&data["data"]["repository"]["pullRequest"]["reviewThreads"]) {
            Ok(Some(next)) => cursor = Some(next),
            Ok(None) => return Ok(true),
            Err(_) => return Ok(false),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MergeMode {
    Blocked,
    Protected,
    Local,
}

fn valid_sha(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|c| c.is_ascii_hexdigit())
}

// A tree is evidence only when the returned object is the requested commit.
fn commit_tree_for_head<'a>(commit: &'a Value, head: &str) -> Option<&'a str> {
    if !valid_sha(head) || commit["sha"] != head {
        return None;
    }
    commit["tree"]["sha"].as_str().filter(|sha| valid_sha(sha))
}

/// An advanced base makes the previous CI proof stale. Updating is allowed
/// only for the owner's same-repository PR branch; GitHub reruns its gates on
/// the new head before the ordinary merge path can proceed.
fn owned_update_target(detail: &Value, repo: &str, base: &str, login: &str) -> bool {
    let pr_base = detail["base"]["sha"].as_str().unwrap_or("");
    let head = detail["head"]["sha"].as_str().unwrap_or("");
    !login.is_empty()
        && detail["state"] == "open"
        && detail["draft"] == false
        && detail["user"]["login"] == login
        && detail["head"]["repo"]["full_name"] == repo
        && detail["base"]["repo"]["full_name"] == repo
        && detail["base"]["ref"] == base
        && detail["head"]["ref"]
            .as_str()
            .is_some_and(|branch| !branch.is_empty() && branch != base)
        && valid_sha(pr_base)
        && valid_sha(head)
}

fn can_update_branch(
    detail: &Value,
    repo: &str,
    base: &str,
    current_base: &str,
    login: &str,
) -> bool {
    owned_update_target(detail, repo, base, login)
        && valid_sha(current_base)
        && detail["base"]["sha"] != current_base
}

// Read both opt-ins from one snapshot. Missing/disabled policy is a
// normal denial; a failed SQLite read must remain a diagnostic error.
fn merge_policy_enabled(db: &crate::db::Db, repo: &str, mode: MergeMode) -> Result<bool, String> {
    if mode == MergeMode::Blocked {
        return Ok(false);
    }
    db.try_n(
        "select count(*) from rp where full=? and on_=1 and auto_merge=1
         and (?=0 or local_merge=1)",
        pa![repo.to_string(), (mode == MergeMode::Local) as i64],
    )
    .map(|count| count == 1)
    .map_err(|error| format!("Merge policy read failed: {error}"))
}

fn update_policy_allows(
    a: &Ax,
    repo: &str,
    number: i64,
    local: bool,
    activation: &str,
) -> Result<bool, String> {
    if a.hold("watcher") || a.drain.load(std::sync::atomic::Ordering::SeqCst) {
        return Ok(false);
    }
    a.db.try_n(
        "select count(*) from rp where full=? and on_=1 and auto_merge=1 and merge_activation=?
         and (?=0 or local_merge=1)
         and not exists(select 1 from jobs where repo=rp.full and pr=?
           and kind in ('review','rebase','mergecheck') and st not in ('done','drop'))",
        pa![
            repo.to_string(),
            activation.to_string(),
            local as i64,
            number
        ],
    )
    .map(|count| count == 1)
    .map_err(|error| format!("branch update policy unavailable: {error}"))
}

enum RemoteReservation<'a> {
    Merge(&'a str),
    Branch(&'a Value),
}

// Re-read ownership and authorization from one SQLite snapshot immediately
// before dispatch. Neither an earlier reservation nor policy alone suffices.
fn reservation_current(
    db: &crate::db::Db,
    repo: &str,
    number: i64,
    local: bool,
    activation: &str,
    reservation: RemoteReservation<'_>,
) -> rusqlite::Result<bool> {
    if number <= 0 || !valid_merge_activation(activation) {
        return Ok(false);
    }
    let merge_key = format!("steward:merge_attempt:{repo}#{number}");
    let branch_key = format!("steward:update:{repo}#{number}");
    let receipt_key = format!("steward:merged:{repo}#{number}");
    let (key, record, merging) = match reservation {
        RemoteReservation::Merge(raw) => (&merge_key, raw.to_string(), true),
        RemoteReservation::Branch(value) => {
            if value["merge_activation"] != activation || value["status"] != "attempted" {
                return Ok(false);
            }
            (&branch_key, value.to_string(), false)
        }
    };
    let mut c = db.0.lock().unwrap();
    let tx = c.transaction()?;
    let authorized: bool = tx.query_row(
        "select exists(select 1 from rp where full=?1 and on_=1
         and auto_merge=1 and merge_activation=?2 and (?3=0 or local_merge=1)
         and not exists(select 1 from jobs where repo=rp.full and pr=?4
           and kind in ('review','rebase','mergecheck') and st not in ('done','drop'))
         and not exists(select 1 from watcher_retry where repo=rp.full and num=?4
           and analysis_ticket is not null)
         and exists(select 1 from kv where k=?5 and v=?6)
         and not exists(select 1 from kv where k=?7))",
        rusqlite::params![repo, activation, local, number, key, record, receipt_key],
        |row| row.get(0),
    )?;
    let conflict = if merging {
        if !authorized {
            return Ok(false);
        }
        let pending = pending_merge_attempts_on(&tx, repo)?;
        let expected =
            crate::codex_usage::unique_json(&record).map_err(|_| rusqlite::Error::InvalidQuery)?;
        pending.len() != 1 || pending[0] != expected || pending_branch_update(&tx, repo, number)?
    } else {
        tx.query_row(
            "select exists(select 1 from kv where k=?)",
            [&merge_key],
            |row| row.get::<_, bool>(0),
        )?
    };
    tx.commit()?;
    Ok(authorized && !conflict)
}

fn reserved_operation_allows(
    a: &Ax,
    repo: &str,
    number: i64,
    local: bool,
    activation: &str,
    reservation: RemoteReservation<'_>,
) -> Result<bool, String> {
    if a.hold("watcher") || a.drain.load(std::sync::atomic::Ordering::SeqCst) {
        return Ok(false);
    }
    reservation_current(&a.db, repo, number, local, activation, reservation)
        .map_err(|error| format!("Final remote reservation unavailable: {error}"))
}

// Both update paths reserve the exact attempt before remote I/O. A storage
// error, duplicate reservation or revoked policy never authorizes a PUT.
fn reserve_branch_update(
    db: &crate::db::Db,
    repo: &str,
    number: i64,
    activation: &str,
    local: bool,
    target: (&str, &str),
    at: i64,
) -> rusqlite::Result<bool> {
    use rusqlite::OptionalExtension;
    let (head, base) = target;
    if !valid_merge_activation(activation) || !valid_sha(head) || !valid_sha(base) {
        return Err(rusqlite::Error::InvalidQuery);
    }
    let mut c = db.0.lock().unwrap();
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let policy = "select exists(select 1 from rp where full=?1 and on_=1 and auto_merge=1 and merge_activation=?2
        and (?3=0 or local_merge=1)
        and not exists(select 1 from jobs where repo=rp.full and pr=?4
          and kind in ('review','rebase','mergecheck') and st not in ('done','drop'))
        and not exists(select 1 from watcher_retry where repo=rp.full and num=?4
          and analysis_ticket is not null)
        and not exists(select 1 from kv where k in (
          'steward:merge_attempt:' || rp.full || '#' || ?4,
          'steward:merged:' || rp.full || '#' || ?4)))";
    let authorized: bool = tx.query_row(
        policy,
        rusqlite::params![repo, activation, local as i64, number],
        |row| row.get(0),
    )?;
    if !authorized {
        return Ok(false);
    }
    let key = format!("steward:update:{repo}#{number}");
    let previous: Option<String> = tx
        .query_row("select v from kv where k=?", [&key], |row| row.get(0))
        .optional()?;
    if let Some(previous) = previous {
        let previous = decode_branch_update(&previous)?;
        if update_retry_deferred(&previous, head, base, at) {
            return Ok(false);
        }
    }
    let data = branch_update_reservation(activation, target, at).to_string();
    let changed = tx.execute(
        "insert into kv(k,v) values(?,?) on conflict(k) do update set v=excluded.v",
        rusqlite::params![key, data],
    )?;
    let persisted: bool = tx.query_row(
        "select exists(select 1 from kv where k=? and v=?)",
        rusqlite::params![key, data],
        |row| row.get(0),
    )?;
    let authorized: bool = tx.query_row(
        policy,
        rusqlite::params![repo, activation, local as i64, number],
        |row| row.get(0),
    )?;
    if changed != 1 || !persisted || !authorized {
        return Err(rusqlite::Error::InvalidQuery);
    }
    tx.commit()?;
    Ok(true)
}

fn branch_update_reservation(activation: &str, target: (&str, &str), at: i64) -> Value {
    json!({"head":target.0,"base":target.1,"at":at,"status":"attempted","merge_activation":activation})
}

// The update endpoint accepts a request asynchronously. A successful HTTP
// response is not proof of a new HEAD; an error can be an ambiguous outcome.
fn record_branch_update_outcome(
    db: &crate::db::Db,
    repo: &str,
    number: i64,
    reservation: &Value,
    error: Option<&str>,
) -> rusqlite::Result<bool> {
    let mut outcome = reservation.clone();
    outcome["status"] = json!(if error.is_some() {
        "uncertain"
    } else {
        "accepted"
    });
    if let Some(error) = error {
        outcome["error"] = json!(crate::sh::head(error, 500));
    }
    replace_branch_update_record(db, repo, number, reservation, &outcome)
}

fn replace_branch_update_record(
    db: &crate::db::Db,
    repo: &str,
    number: i64,
    reservation: &Value,
    outcome: &Value,
) -> rusqlite::Result<bool> {
    replace_branch_update_record_with_error(db, repo, number, reservation, outcome, None)
}

// Snapshot only the diagnostic produced by this PR's reconciliation. Do not
// clear legacy, unrelated or newly replaced errors.
fn reconciliation_error_snapshot(
    db: &crate::db::Db,
    repo: &str,
    number: i64,
) -> rusqlite::Result<Option<String>> {
    use rusqlite::OptionalExtension;
    let c = db.0.lock().unwrap();
    let raw: Option<String> = c
        .query_row(
            "select v from kv where k=?",
            [format!("steward:merge_error:{repo}")],
            |row| row.get(0),
        )
        .optional()?;
    Ok(raw.filter(|value| {
        serde_json::from_str::<Value>(value)
            .is_ok_and(|error| error["pr"] == number && error["phase"] == "reconciliation")
    }))
}

fn replace_branch_update_record_with_error(
    db: &crate::db::Db,
    repo: &str,
    number: i64,
    reservation: &Value,
    outcome: &Value,
    diagnostic: Option<&str>,
) -> rusqlite::Result<bool> {
    let mut c = db.0.lock().unwrap();
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let key = format!("steward:update:{repo}#{number}");
    let previous = reservation.to_string();
    let eligible: bool = tx.query_row(
        "select exists(select 1 from kv where k=? and v=?)",
        rusqlite::params![key, previous],
        |row| row.get(0),
    )?;
    if !eligible {
        return Ok(false);
    }
    let data = outcome.to_string();
    let changed = tx.execute(
        "update kv set v=? where k=? and v=?",
        rusqlite::params![data, key, previous],
    )?;
    let persisted: bool = tx.query_row(
        "select exists(select 1 from kv where k=? and v=?)",
        rusqlite::params![key, data],
        |row| row.get(0),
    )?;
    if changed != 1 || !persisted {
        return Err(rusqlite::Error::InvalidQuery);
    }
    if let Some(expected) = diagnostic {
        let error_key = format!("steward:merge_error:{repo}");
        tx.execute(
            "delete from kv where k=? and v=?",
            rusqlite::params![error_key, expected],
        )?;
        let remains: bool = tx.query_row(
            "select exists(select 1 from kv where k=? and v=?)",
            rusqlite::params![error_key, expected],
            |row| row.get(0),
        )?;
        if remains {
            return Err(rusqlite::Error::InvalidQuery);
        }
    }
    tx.commit()?;
    Ok(true)
}

async fn submit_reserved_branch_update(
    a: &Ax,
    repo: &str,
    number: i64,
    local: bool,
    reservation: &Value,
) -> Result<(), String> {
    let activation = reservation["merge_activation"]
        .as_str()
        .ok_or("missing reserved activation")?;
    if !reserved_operation_allows(
        a,
        repo,
        number,
        local,
        activation,
        RemoteReservation::Branch(reservation),
    )? {
        return Err("Branch update reservation or authorization changed before dispatch".into());
    }
    let head = reservation["head"]
        .as_str()
        .ok_or("missing reserved HEAD")?;
    let response = ghj(
        &[
            "api",
            "-X",
            "PUT",
            &format!("repos/{repo}/pulls/{number}/update-branch"),
            "-f",
            &format!("expected_head_sha={head}"),
        ],
        90,
    )
    .await;
    let error = response.as_ref().err().map(String::as_str);
    if !record_branch_update_outcome(&a.db, repo, number, reservation, error)
        .map_err(|error| format!("branch update outcome unavailable: {error}"))?
    {
        return Err("branch update reservation replaced before outcome recording".into());
    }
    a.say(
        "watcher",
        &format!(
            "{repo}#{number}: {}",
            if error.is_some() {
                "resultado da atualização incerto; aguarda nova observação do GitHub"
            } else {
                "pedido de atualização aceite; aguarda novo HEAD e validação"
            }
        ),
        None,
    );
    a.steward_wake.notify_one();
    Ok(())
}

// Require the comparison to identify the requested base and prove ancestry.
fn comparison_proves_ancestry(comparison: &Value, base: &str, head: &str) -> bool {
    valid_sha(base)
        && valid_sha(head)
        && comparison["base_commit"]["sha"] == base
        && comparison["merge_base_commit"]["sha"] == base
        && comparison["behind_by"].as_u64() == Some(0)
        && if base == head {
            comparison["status"] == "identical" && comparison["ahead_by"].as_u64() == Some(0)
        } else {
            comparison["status"] == "ahead"
                && comparison["ahead_by"].as_u64().is_some_and(|n| n > 0)
        }
}

// Only an observed descendant containing BOTH reserved commits is evidence
// of integration. This does not attribute the change to our HTTP request.
fn observed_branch_update(
    previous: &Value,
    new_head: &str,
    old_comparison: &Value,
    base_comparison: &Value,
    at: i64,
) -> Option<Value> {
    let old_head = previous["head"].as_str()?;
    let base = previous["base"].as_str()?;
    if !matches!(
        previous["status"].as_str(),
        Some("attempted" | "accepted" | "uncertain")
    ) || !valid_sha(old_head)
        || !valid_sha(base)
        || !valid_sha(new_head)
        || old_head == new_head
        || !comparison_proves_ancestry(old_comparison, old_head, new_head)
        || !comparison_proves_ancestry(base_comparison, base, new_head)
    {
        return None;
    }
    let mut observed = previous.clone();
    observed["status"] = json!("observed");
    observed["observed_head"] = json!(new_head);
    observed["observed_at"] = json!(at);
    Some(observed)
}

// Legacy records predate the policy epoch and used updated/error/blocked.
// Do not treat structurally corrupt records as absence or an expired attempt.
fn decode_branch_update(raw: &str) -> rusqlite::Result<Value> {
    let record = crate::codex_usage::unique_json(raw).map_err(|_| rusqlite::Error::InvalidQuery)?;
    let status = record["status"]
        .as_str()
        .ok_or(rusqlite::Error::InvalidQuery)?;
    if !matches!(
        status,
        "attempted" | "accepted" | "uncertain" | "observed" | "updated" | "error" | "blocked"
    ) || !record["head"].as_str().is_some_and(valid_sha)
        || !record["base"].as_str().is_some_and(valid_sha)
        || !record["at"].as_i64().is_some_and(|at| at >= 0)
    {
        return Err(rusqlite::Error::InvalidQuery);
    }
    if let Some(activation) = record.get("merge_activation") {
        if !activation.as_str().is_some_and(valid_merge_activation) {
            return Err(rusqlite::Error::InvalidQuery);
        }
    } else if matches!(status, "accepted" | "uncertain") {
        return Err(rusqlite::Error::InvalidQuery);
    }
    if status == "observed"
        && (!record["observed_head"].as_str().is_some_and(valid_sha)
            || record["observed_head"] == record["head"]
            || !record["observed_at"].as_i64().is_some_and(|at| at >= 0))
    {
        return Err(rusqlite::Error::InvalidQuery);
    }
    Ok(record)
}

fn load_branch_update(
    db: &crate::db::Db,
    repo: &str,
    number: i64,
) -> rusqlite::Result<Option<Value>> {
    use rusqlite::OptionalExtension;
    let c = db.0.lock().unwrap();
    let raw: Option<String> = c
        .query_row(
            "select v from kv where k=?",
            [format!("steward:update:{repo}#{number}")],
            |row| row.get(0),
        )
        .optional()?;
    raw.map(|value| decode_branch_update(&value)).transpose()
}

// A pending branch update and a final merge cannot both own the same PR.
pub(crate) fn pending_branch_update(
    tx: &rusqlite::Transaction<'_>,
    repo: &str,
    number: i64,
) -> rusqlite::Result<bool> {
    use rusqlite::OptionalExtension;
    let key = format!("steward:update:{repo}#{number}");
    let raw: Option<String> = tx
        .query_row("select v from kv where k=?", [&key], |row| row.get(0))
        .optional()?;
    let Some(raw) = raw else {
        return Ok(false);
    };
    let record = decode_branch_update(&raw)?;
    Ok(matches!(
        record["status"].as_str(),
        Some("attempted" | "accepted" | "uncertain")
    ))
}

// Capture the complete PR target, not only the HEAD returned before I/O.
fn reconciliation_target<'a>(
    detail: &'a Value,
    repo: &str,
    number: i64,
) -> Option<(&'a str, &'a str, &'a str, &'a str)> {
    if number <= 0
        || detail["number"] != number
        || detail["state"] != "open"
        || detail["draft"] != false
        || detail["head"]["repo"]["full_name"] != repo
        || detail["base"]["repo"]["full_name"] != repo
    {
        return None;
    }
    let head = detail["head"]["sha"]
        .as_str()
        .filter(|sha| valid_sha(sha))?;
    let base = detail["base"]["sha"]
        .as_str()
        .filter(|sha| valid_sha(sha))?;
    let head_ref = detail["head"]["ref"].as_str().filter(|r| !r.is_empty())?;
    let base_ref = detail["base"]["ref"].as_str().filter(|r| !r.is_empty())?;
    if head_ref == base_ref {
        return None;
    }
    Some((head, base, head_ref, base_ref))
}

async fn reconcile_branch_update_with<F, Fut>(
    db: &crate::db::Db,
    repo: &str,
    number: i64,
    mut read: F,
) -> Result<bool, String>
where
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = Result<Value, String>>,
{
    let Some(previous) = load_branch_update(db, repo, number)
        .map_err(|error| format!("branch update reconciliation unavailable: {error}"))?
    else {
        return Ok(false);
    };
    let previous = &previous;
    if !matches!(
        previous["status"].as_str(),
        Some("attempted" | "accepted" | "uncertain")
    ) {
        return Ok(false);
    }
    let old = previous["head"]
        .as_str()
        .filter(|sha| valid_sha(sha))
        .ok_or("invalid reserved HEAD")?;
    let base = previous["base"]
        .as_str()
        .filter(|sha| valid_sha(sha))
        .ok_or("invalid reserved base")?;
    let diagnostic = reconciliation_error_snapshot(db, repo, number)
        .map_err(|error| format!("branch update diagnostic unavailable: {error}"))?;
    let detail = read(format!("repos/{repo}/pulls/{number}")).await?;
    let Some(target) = reconciliation_target(&detail, repo, number) else {
        return Ok(false);
    };
    let new_head = target.0;
    if new_head == old {
        return Ok(false);
    }
    let old_comparison = read(format!("repos/{repo}/compare/{old}...{new_head}")).await?;
    let base_comparison = read(format!("repos/{repo}/compare/{base}...{new_head}")).await?;
    // Comparing immutable commits proves ancestry, not that the PR still
    // points to them. Re-read the target before persisting an observation.
    let latest = read(format!("repos/{repo}/pulls/{number}")).await?;
    if reconciliation_target(&latest, repo, number) != Some(target) {
        return Ok(false);
    }
    let Some(observed) = observed_branch_update(
        previous,
        new_head,
        &old_comparison,
        &base_comparison,
        crate::db::now(),
    ) else {
        return Ok(false);
    };
    replace_branch_update_record_with_error(
        db,
        repo,
        number,
        previous,
        &observed,
        diagnostic.as_deref(),
    )
    .map_err(|error| format!("branch update observation unavailable: {error}"))
}

async fn reconcile_branch_update(a: &Ax, repo: &str, number: i64) -> Result<(), String> {
    if reconcile_branch_update_with(&a.db, repo, number, |path| async move {
        ghj(&["api", &path], 40).await
    })
    .await?
    {
        a.say("watcher", &format!("{repo}#{number}: novo HEAD observado inclui os dois commits reservados; validação obrigatória"), None);
    }
    Ok(())
}

// Both update paths require a fresh owned PR and the exact observed target.
// The GitHub PUT still carries expected_head_sha; it cannot fence a base race.
fn same_update_target(before: &Value, after: &Value, repo: &str, base: &str, login: &str) -> bool {
    before["number"].as_i64().is_some_and(|n| n > 0)
        && before["number"] == after["number"]
        && owned_update_target(before, repo, base, login)
        && owned_update_target(after, repo, base, login)
        && before["head"]["sha"] == after["head"]["sha"]
        && before["head"]["ref"] == after["head"]["ref"]
        && before["base"]["sha"] == after["base"]["sha"]
}

fn update_retry_deferred(previous: &Value, head: &str, base: &str, now: i64) -> bool {
    // An unresolved remote effect is not an expiring cooldown. Preserve its
    // receipt even if the requested target or authorization epoch changes.
    if matches!(
        previous["status"].as_str(),
        Some("attempted" | "accepted" | "uncertain")
    ) {
        return true;
    }
    previous["head"] == head
        && previous["base"] == base
        && previous["at"]
            .as_i64()
            .is_some_and(|at| now.saturating_sub(at) < 5 * 60_000)
}

/// A API GitHub disponibiliza checks obrigatórios em `contexts` e/ou `checks`.
/// Ambos têm de indicar uma exigência concreta; listas vazias não autorizam merge.
// Read both legacy contexts and modern app-bound checks. A modern entry
// overrides the source requirement for the same legacy context. An incomplete
// or contradictory inventory is not evidence of permission.
fn required_status_checks(
    protection: &Value,
) -> Option<std::collections::BTreeMap<&str, Option<i64>>> {
    let required = protection["required_status_checks"].as_object()?;
    let mut result = std::collections::BTreeMap::new();
    if let Some(contexts) = required.get("contexts") {
        for context in contexts.as_array()? {
            let name = context.as_str().filter(|name| !name.trim().is_empty())?;
            if result.insert(name, None).is_some() {
                return None;
            }
        }
    }
    if let Some(checks) = required.get("checks") {
        let mut names = std::collections::BTreeSet::new();
        for check in checks.as_array()? {
            let name = check["context"]
                .as_str()
                .filter(|name| !name.trim().is_empty())?;
            if !names.insert(name) {
                return None;
            }
            // GitHub returns null for an unbound check. -1 explicitly allows
            // any app. A missing or malformed source is not an unbound check.
            let app = match check.get("app_id")? {
                Value::Null => None,
                value => match value.as_i64()? {
                    -1 => None,
                    id if id > 0 => Some(id),
                    _ => return None,
                },
            };
            result.insert(name, app);
        }
    }
    (!result.is_empty()).then_some(result)
}

fn has_required_status_checks(protection: &Value) -> bool {
    required_status_checks(protection).is_some()
}

fn required_checks_satisfied(protection: &Value, checks: &Value, statuses: &Value) -> bool {
    let Some(required) = required_status_checks(protection) else {
        return false;
    };
    let (Some(runs), Some(contexts)) = (
        checks["check_runs"].as_array(),
        statuses["statuses"].as_array(),
    ) else {
        return false;
    };
    required.into_iter().all(|(name, app)| {
        runs.iter().any(|run| {
            run["name"] == name
                && run["status"] == "completed"
                && run["conclusion"] == "success"
                && app.is_none_or(|id| run["app"]["id"].as_i64() == Some(id))
        }) || (app.is_none()
            && contexts
                .iter()
                .any(|status| status["context"] == name && status["state"] == "success"))
        // The combined status API does not prove a GitHub App's identity;
        // a legacy status alone cannot satisfy an app-bound requirement.
    })
}

async fn merge_mode(
    repo: &str,
    base: &str,
    branch: &Value,
    local_enabled: bool,
) -> Result<(MergeMode, Option<Value>), String> {
    if branch["protected"] == true {
        let rules = ghj(
            &["api", &format!("repos/{repo}/branches/{base}/protection")],
            40,
        )
        .await?;
        let mode = if has_required_status_checks(&rules) {
            MergeMode::Protected
        } else {
            MergeMode::Blocked
        };
        return Ok((mode, Some(rules)));
    }
    // Só aceitar a ausência EXPLÍCITA de proteção, e nunca um 403/valor omitido.
    let mode = if branch["protected"] == false && local_enabled {
        MergeMode::Local
    } else {
        MergeMode::Blocked
    };
    Ok((mode, None))
}

/// Agenda apenas uma revalidação pendente por repositório.
/// Sem provas não há merge: o worker executará testes reais e Reviewer no HEAD.
fn queue_recheck(a: &Ax, repo: &str, number: i64, head: &str, base: &str, detail: &Value) -> bool {
    if a.hold("watcher") || !crate::db::valid_git_sha(head) || !crate::db::valid_git_sha(base) {
        return false;
    }
    let inserted = match admit_recheck(&a.db, repo, number, head, base, detail) {
        Ok(inserted) => inserted,
        Err(error) => {
            a.say(
                "watcher",
                &format!("{repo}#{number}: recheck admission failed: {error}"),
                None,
            );
            false
        }
    };
    if inserted {
        a.say(
            "watcher",
            &format!("{repo}#{number}: agendada revalidação gratuita com CI e Reviewer"),
            None,
        );
        a.sw.notify_one();
    }
    inserted
}

// Keep the original fix evidence and admission predicates in the same write
// transaction. A trigger must not silently remove or rewrite the new job.
fn admit_recheck(
    db: &crate::db::Db,
    repo: &str,
    number: i64,
    head: &str,
    base: &str,
    detail: &Value,
) -> rusqlite::Result<bool> {
    use rusqlite::OptionalExtension;
    let mut c = db.0.lock().unwrap();
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let author: Option<String> = tx
        .query_row(
            "select json_extract(d,'$.author') from jobs where repo=? and pr=? and kind='fix' and st='done' order by id desc limit 1",
            rusqlite::params![repo, number],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten();
    let branch = detail["head"]["ref"].as_str().unwrap_or("");
    let Some(author) = author.filter(|s| !s.trim().is_empty()) else {
        return Ok(false);
    };
    if branch.trim().is_empty()
        || !crate::db::valid_git_sha(head)
        || !crate::db::valid_git_sha(base)
    {
        return Ok(false);
    }
    let activation: Option<String> = tx
        .query_row(
            "select merge_activation from rp where full=? and on_=1 and auto_merge=1 and local_merge=1",
            [repo],
            |row| row.get(0),
        )
        .optional()?;
    let Some(activation) = activation.filter(|s| valid_merge_activation(s)) else {
        return Ok(false);
    };
    let data = json!({
        "head":repo,
        "branch":branch,
        "expected_head":head,
        "expected_base":base,
        "merge_activation":activation,
        "author":author,
        "body":detail["body"]
    })
    .to_string();
    let title = detail["title"].as_str().unwrap_or("Revalidar PR");
    let url = detail["html_url"].as_str().unwrap_or("");
    let t = crate::db::now();
    let eligible: bool = tx.query_row(
        "select exists (
             select 1 from rp where full=?1 and on_=1 and auto_merge=1 and local_merge=1
         )
         and not exists (
             select 1 from jobs where repo=?1 and pr=?2 and kind in ('review','rebase','mergecheck')
               and st not in ('done','drop')
         )
         and not exists (
             select 1 from jobs where repo=?1 and kind='mergecheck' and st not in ('done','drop')
         )
         and not exists (
             select 1 from jobs where repo=?1 and pr=?2 and kind='mergecheck'
               and json_extract(d,'$.expected_head')=?3
               and json_extract(d,'$.expected_base')=?4
               and json_extract(d,'$.merge_activation')=?5
         )",
        rusqlite::params![repo, number, head, base, activation],
        |row| row.get(0),
    )?;
    let blocked = || crate::db::Db::pr_operation_blocks_job(&tx, repo, number);
    if !eligible || blocked()? {
        return Ok(false);
    }
    let changed = tx.execute(
        "insert into jobs(repo,num,kind,title,url,st,why,d,pr,prio,t0,t1)
         select ?,?,'mergecheck',?,?,'ready','Revalidar CI e Reviewer antes de merge',?,?,-5.0,?,?
         where exists (
             select 1 from rp where full=? and on_=1 and auto_merge=1 and local_merge=1
         )
         and not exists (
             select 1 from jobs where repo=? and pr=? and kind in ('review','rebase','mergecheck')
               and st not in ('done','drop')
         )
         and not exists (
             select 1 from jobs where repo=? and kind='mergecheck' and st not in ('done','drop')
         )
         and not exists (
             select 1 from jobs where repo=? and pr=? and kind='mergecheck'
               and json_extract(d,'$.expected_head')=?
               and json_extract(d,'$.expected_base')=?
               and json_extract(d,'$.merge_activation')=?
         )",
        rusqlite::params![
            repo, number, title, url, data, number, t, t, repo, repo, number, repo, repo, number,
            head, base, activation
        ],
    )?;
    let job = tx.last_insert_rowid();
    let persisted: bool = tx.query_row(
        "select exists(select 1 from jobs where id=?1 and repo=?2 and num=?3 and pr=?3 and kind='mergecheck' and st='ready' and title=?4 and url=?5 and d=?6 and why='Revalidar CI e Reviewer antes de merge' and prio=-5.0 and t0=?7 and t1=?7)
         and exists(select 1 from rp where full=?2 and on_=1 and auto_merge=1 and local_merge=1 and merge_activation=?8)",
        rusqlite::params![job, repo, number, title, url, data, t, activation],
        |row| row.get(0),
    )?;
    if changed != 1 || !persisted || blocked()? {
        return Err(rusqlite::Error::InvalidQuery);
    }
    tx.commit()?;
    crate::app::chg();
    crate::app::schedule_wake();
    Ok(true)
}

// A reconciliação normal é sequencial. O guard protege também chamadas
// concorrentes ao Steward dentro do mesmo processo (e é libertado no cancelamento).
struct MergePermit {
    app: Ax,
    repo: String,
}

impl MergePermit {
    /// Acquires a merge permit only if a binary update has not begun draining.
    fn acquire(app: &Ax, repo: &str) -> Option<Self> {
        let _transition = app.update_transition.lock().ok()?;
        if app.drain.load(std::sync::atomic::Ordering::SeqCst) || app.hold("watcher") {
            return None;
        }
        let mut active = app.merge_in_progress.lock().ok()?;
        if !active.insert(repo.to_string()) {
            return None;
        }
        Some(Self {
            app: app.clone(),
            repo: repo.to_string(),
        })
    }
}

impl Drop for MergePermit {
    fn drop(&mut self) {
        if let Ok(mut active) = self.app.merge_in_progress.lock() {
            active.remove(&self.repo);
        }
    }
}

struct ExpectedMerge<'a> {
    number: i64,
    repo: &'a str,
    base: &'a str,
    base_sha: &'a str,
    head: &'a str,
    author: &'a str,
    mode: MergeMode,
    protection: Option<Value>,
}

fn pr_current(pr: &Value, expected: &ExpectedMerge<'_>) -> bool {
    expected.number > 0
        && pr["number"] == expected.number
        && pr["state"] == "open"
        && pr["draft"] == false
        && pr["head"]["sha"] == expected.head
        && pr["base"]["sha"] == expected.base_sha
        && pr["base"]["ref"] == expected.base
        && pr["base"]["repo"]["full_name"] == expected.repo
        && pr["user"]["login"] == expected.author
        && pr["mergeable"] == true
        && pr["mergeable_state"] == "clean"
        && (expected.mode != MergeMode::Local || pr["head"]["repo"]["full_name"] == expected.repo)
}

fn merge_confirmed(pr: &Value, expected: &ExpectedMerge<'_>, merge_sha: &str) -> bool {
    expected.number > 0
        && valid_sha(merge_sha)
        && pr["number"] == expected.number
        && pr["state"] == "closed"
        && pr["merged"] == true
        && pr["merge_commit_sha"] == merge_sha
        && pr["merged_at"]
            .as_str()
            .is_some_and(|at| chrono::DateTime::parse_from_rfc3339(at).is_ok())
        && pr["head"]["sha"] == expected.head
        && pr["base"]["ref"] == expected.base
        && pr["base"]["repo"]["full_name"] == expected.repo
        && pr["user"]["login"] == expected.author
}

// Store the independently confirmed remote receipt even for untracked PRs.
// Never announce a locally completed merge if the transaction failed.
fn persist_merge_receipt(
    db: &crate::db::Db,
    expected: &ExpectedMerge<'_>,
    merge_sha: &str,
    confirm: &Value,
) -> rusqlite::Result<()> {
    if !merge_confirmed(confirm, expected, merge_sha) {
        return Err(rusqlite::Error::InvalidQuery);
    }
    let merged_at = confirm["merged_at"].as_str().unwrap_or_default();
    let key = format!("steward:merged:{}#{}", expected.repo, expected.number);
    let receipt = json!({
        "head":expected.head,"base":expected.base,"base_sha":expected.base_sha,
        "merge_sha":merge_sha,"merged_at":merged_at,"author":expected.author
    })
    .to_string();
    let mut conn = db.0.lock().unwrap();
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    tx.execute(
        "insert into kv(k,v) values(?1,?2) on conflict(k) do nothing",
        rusqlite::params![key, receipt],
    )?;
    tx.execute(
        "update prs set st='merged',merged=?1 where repo=?2 and num=?3 and st='open'",
        rusqlite::params![merged_at, expected.repo, expected.number],
    )?;
    let exact: bool = tx.query_row(
        "select exists(select 1 from kv where k=?1 and v=?2)
         and not exists(select 1 from prs where repo=?3 and num=?4
           and (st is not 'merged' or merged is not ?5))",
        rusqlite::params![key, receipt, expected.repo, expected.number, merged_at],
        |row| row.get(0),
    )?;
    if !exact {
        return Err(rusqlite::Error::InvalidQuery);
    }
    // A confirmed merge resolves a previous merge-gate diagnostic for
    // this PR only. Keep other PRs' and reconciliation diagnostics.
    use rusqlite::OptionalExtension;
    let error_key = format!("steward:merge_error:{}", expected.repo);
    let diagnostic: Option<String> = tx
        .query_row("select v from kv where k=?", [&error_key], |row| row.get(0))
        .optional()?;
    if let Some(raw) = diagnostic.filter(|value| {
        serde_json::from_str::<Value>(value)
            .is_ok_and(|error| error["pr"] == expected.number && error["phase"] == "merge")
    }) {
        let deleted = tx.execute(
            "delete from kv where k=? and v=?",
            rusqlite::params![error_key, raw],
        )?;
        let remains: bool = tx.query_row(
            "select exists(select 1 from kv where k=? and v=?)",
            rusqlite::params![error_key, raw],
            |row| row.get(0),
        )?;
        if deleted != 1 || remains {
            return Err(rusqlite::Error::InvalidQuery);
        }
    }
    let exact: bool = tx.query_row(
        "select exists(select 1 from kv where k=?1 and v=?2)
         and not exists(select 1 from prs where repo=?3 and num=?4
           and (st is not 'merged' or merged is not ?5))",
        rusqlite::params![key, receipt, expected.repo, expected.number, merged_at],
        |row| row.get(0),
    )?;
    if !exact
        || pending_merge_attempts_on(&tx, expected.repo)?
            .iter()
            .any(|attempt| attempt["number"] == expected.number)
    {
        return Err(rusqlite::Error::InvalidQuery);
    }
    tx.commit()?;
    crate::app::chg();
    Ok(())
}

// A merge PUT has no safe automatic replay after an ambiguous response.
fn reserve_merge_attempt(
    db: &crate::db::Db,
    expected: &ExpectedMerge<'_>,
    activation: &str,
) -> rusqlite::Result<Option<String>> {
    if expected.number <= 0
        || !valid_sha(expected.head)
        || !valid_sha(expected.base_sha)
        || !valid_merge_activation(activation)
        || expected.author.is_empty()
        || expected.base.is_empty()
        || expected.mode == MergeMode::Blocked
    {
        return Err(rusqlite::Error::InvalidQuery);
    }
    let prefix = format!("steward:merge_attempt:{}#", expected.repo);
    let key = format!("{prefix}{}", expected.number);
    let receipt_prefix = format!("steward:merged:{}#", expected.repo);
    let receipt_key = format!("{receipt_prefix}{}", expected.number);
    let record = json!({
        "number":expected.number,"head":expected.head,"base":expected.base,
        "base_sha":expected.base_sha,"author":expected.author,
        "activation":activation,"at":crate::db::now(),
        "nonce":format!("{:032x}",rand::random::<u128>())
    })
    .to_string();
    let mut conn = db.0.lock().unwrap();
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let policy = "select exists(select 1 from rp where full=?1 and on_=1
        and auto_merge=1 and merge_activation=?2 and (?3=0 or local_merge=1)
        and not exists(select 1 from jobs where repo=rp.full and pr=?4
          and kind in ('review','rebase','mergecheck') and st not in ('done','drop'))
        and not exists(select 1 from watcher_retry where repo=rp.full and num=?4
          and analysis_ticket is not null))";
    let authorized = || {
        tx.query_row(
            policy,
            rusqlite::params![
                expected.repo,
                activation,
                expected.mode == MergeMode::Local,
                expected.number
            ],
            |row| row.get::<_, bool>(0),
        )
    };
    if !authorized()? {
        return Ok(None);
    }
    let occupied: bool = tx.query_row(
        "select exists(select 1 from kv where k in (?1,?2))",
        rusqlite::params![key, receipt_key],
        |row| row.get(0),
    )?;
    if occupied
        || !pending_merge_attempts_on(&tx, expected.repo)?.is_empty()
        || pending_branch_update(&tx, expected.repo, expected.number)?
    {
        return Ok(None);
    }
    if tx.execute(
        "insert into kv(k,v) values(?1,?2)",
        rusqlite::params![key, record],
    )? != 1
    {
        return Err(rusqlite::Error::InvalidQuery);
    }
    let exact: bool = tx.query_row(
        "select exists(select 1 from kv where k=?1 and v=?2)",
        rusqlite::params![key, record],
        |row| row.get(0),
    )?;
    let branch_pending = pending_branch_update(&tx, expected.repo, expected.number)?;
    let pending = pending_merge_attempts_on(&tx, expected.repo)?;
    let expected_record =
        crate::codex_usage::unique_json(&record).map_err(|_| rusqlite::Error::InvalidQuery)?;
    if !exact
        || !authorized()?
        || branch_pending
        || pending.len() != 1
        || pending[0] != expected_record
    {
        return Err(rusqlite::Error::InvalidQuery);
    }
    tx.commit()?;
    Ok(Some(record))
}

// Only the caller which has not invoked the PUT may release its own ticket.
// An ambiguous remote outcome must instead remain pending for reconciliation.
fn release_unsent_merge_attempt(
    db: &crate::db::Db,
    expected: &ExpectedMerge<'_>,
    record: &str,
) -> rusqlite::Result<()> {
    let key = format!(
        "steward:merge_attempt:{}#{}",
        expected.repo, expected.number
    );
    let receipt_key = format!("steward:merged:{}#{}", expected.repo, expected.number);
    let mut conn = db.0.lock().unwrap();
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if tx.execute(
        "delete from kv where k=?1 and v=?2
         and not exists(select 1 from kv where k=?3)",
        rusqlite::params![key, record, receipt_key],
    )? != 1
    {
        return Err(rusqlite::Error::InvalidQuery);
    }
    let cleared: bool = tx.query_row(
        "select not exists(select 1 from kv where k in (?1,?2))",
        rusqlite::params![key, receipt_key],
        |row| row.get(0),
    )?;
    if !cleared {
        return Err(rusqlite::Error::InvalidQuery);
    }
    tx.commit()?;
    Ok(())
}

fn pending_merge_attempts(db: &crate::db::Db, repo: &str) -> rusqlite::Result<Vec<Value>> {
    let c = db.0.lock().unwrap();
    pending_merge_attempts_on(&c, repo)
}

// A same-name receipt is not evidence that the remote attempt was settled.
// Check the identity and proof together in the caller's SQLite snapshot.
fn pending_merge_attempts_on(c: &rusqlite::Connection, repo: &str) -> rusqlite::Result<Vec<Value>> {
    let prefix = format!("steward:merge_attempt:{repo}#");
    let receipt_prefix = format!("steward:merged:{repo}#");
    let mut statement = c.prepare(
        "select attempt.k,attempt.v,receipt.k is not null,receipt.v from kv as attempt
         left join kv as receipt on receipt.k=?2 || substr(attempt.k,length(?1)+1)
         where substr(attempt.k,1,length(?1))=?1 order by attempt.k",
    )?;
    let rows = statement.query_map(rusqlite::params![prefix, receipt_prefix], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, bool>(2)?,
            row.get::<_, Option<String>>(3)?,
        ))
    })?;
    let mut pending = Vec::new();
    for row in rows {
        let (key, raw, has_receipt, receipt_raw) = row?;
        let invalid = || rusqlite::Error::InvalidQuery;
        let number = key
            .strip_prefix(&prefix)
            .and_then(|suffix| suffix.parse::<i64>().ok())
            .filter(|n| *n > 0 && key == format!("{prefix}{n}"))
            .ok_or_else(invalid)?;
        let record = crate::codex_usage::unique_json(&raw).map_err(|_| invalid())?;
        if record["number"] != number
            || !record["head"].as_str().is_some_and(valid_sha)
            || !record["base_sha"].as_str().is_some_and(valid_sha)
            || !record["base"].as_str().is_some_and(|s| !s.is_empty())
            || !record["author"].as_str().is_some_and(|s| !s.is_empty())
            || !record["activation"]
                .as_str()
                .is_some_and(valid_merge_activation)
            || !record["at"].as_i64().is_some_and(|at| at > 0)
        {
            return Err(invalid());
        }
        if has_receipt {
            let receipt =
                crate::codex_usage::unique_json(receipt_raw.as_deref().ok_or_else(invalid)?)
                    .map_err(|_| invalid())?;
            if !receipt["merge_sha"].as_str().is_some_and(valid_sha)
                || !receipt["merged_at"]
                    .as_str()
                    .is_some_and(|at| chrono::DateTime::parse_from_rfc3339(at).is_ok())
                || ["head", "base", "base_sha", "author"]
                    .iter()
                    .any(|field| receipt[*field] != record[*field])
            {
                return Err(invalid());
            }
        } else {
            pending.push(record);
        }
    }
    Ok(pending)
}

// Reconciliation is read-only remotely, including for a PR no longer listed
// as open. A remote merge observed here is not proof of who performed it.
async fn reconcile_merge_attempts(a: &Ax, repo: &str) -> Result<bool, String> {
    let pending = pending_merge_attempts(&a.db, repo)
        .map_err(|error| format!("Merge attempt inventory unavailable: {error}"))?;
    if pending.is_empty() {
        return Ok(false);
    }
    for record in pending {
        let expected = ExpectedMerge {
            number: record["number"].as_i64().unwrap_or_default(),
            repo,
            base: record["base"].as_str().unwrap_or_default(),
            base_sha: record["base_sha"].as_str().unwrap_or_default(),
            head: record["head"].as_str().unwrap_or_default(),
            author: record["author"].as_str().unwrap_or_default(),
            mode: MergeMode::Blocked,
            protection: None,
        };
        let path = format!("repos/{repo}/pulls/{}", expected.number);
        let confirm = ghj(&["api", &path], 40).await?;
        let merge_sha = confirm["merge_commit_sha"].as_str().unwrap_or_default();
        if !merge_confirmed(&confirm, &expected, merge_sha) {
            return Err(format!(
                "Merge attempt {repo}#{} remains uncertain; no automatic replay",
                expected.number
            ));
        }
        persist_merge_receipt(&a.db, &expected, merge_sha, &confirm)
            .map_err(|error| format!("Observed remote merge receipt failed: {error}"))?;
        a.say(
            "watcher",
            &format!(
                "Remote merge observed during reconciliation: {repo}#{}",
                expected.number
            ),
            None,
        );
    }
    Ok(true)
}

fn review_gate(reviews: &Value, expected: &ExpectedMerge<'_>) -> bool {
    match expected.mode {
        MergeMode::Blocked => false,
        MergeMode::Protected => reviewed(reviews, expected.author, expected.head),
        MergeMode::Local => no_outstanding_reviews(reviews, expected.head),
    }
}

fn check_gate(
    checks: &Value,
    statuses: &Value,
    mode: MergeMode,
    protection: Option<&Value>,
) -> bool {
    match mode {
        MergeMode::Blocked => false,
        MergeMode::Protected => {
            ci_verified(checks, statuses)
                && protection
                    .is_some_and(|rules| required_checks_satisfied(rules, checks, statuses))
        }
        MergeMode::Local => remote_checks_clean(checks, statuses),
    }
}

struct FinalReads {
    pr: Value,
    branch: Value,
    mode: MergeMode,
    protection: Option<Value>,
    reviews: Value,
    threads_resolved: bool,
    checks: Value,
    statuses: Value,
}

// Avaliação do mesmo conjunto de leituras realmente usado antes do PUT.
// Erros da API não produzem permissão de merge.
fn final_gate(
    reads: Result<FinalReads, String>,
    expected: &ExpectedMerge<'_>,
) -> Result<bool, String> {
    let r = reads?;
    Ok(pr_current(&r.pr, expected)
        && r.branch["commit"]["sha"] == expected.base_sha
        && r.mode == expected.mode
        && r.protection == expected.protection
        && match expected.mode {
            MergeMode::Local => r.branch["protected"] == false && r.protection.is_none(),
            MergeMode::Protected => {
                r.branch["protected"] == true
                    && r.protection
                        .as_ref()
                        .is_some_and(has_required_status_checks)
            }
            MergeMode::Blocked => false,
        }
        && r.threads_resolved
        && review_gate(&r.reviews, expected)
        && check_gate(
            &r.checks,
            &r.statuses,
            expected.mode,
            expected.protection.as_ref(),
        ))
}

async fn try_one(a: &Ax, repo: &str, listed: &Value, assessed: &Value) -> Result<bool, String> {
    let policy =
        a.db.try_all(
            "select local_merge,merge_activation from rp where full=? and on_=1 and auto_merge=1",
            pa![repo.to_string()],
        )
        .map_err(|error| format!("merge policy unavailable: {error}"))?;
    let Some(policy) = policy.first() else {
        return Ok(false);
    };
    let Some(activation) = policy["merge_activation"]
        .as_str()
        .filter(|s| valid_merge_activation(s))
    else {
        return Ok(false);
    };
    let local_enabled = policy["local_merge"] == 1;
    // A triagem local NÃO considera um check CodeRabbit prova de testes.
    let selected = match if local_enabled {
        local_candidate(listed, assessed)
    } else {
        candidate(listed, assessed)
    } {
        Ok(c) => (c, true),
        Err(_) => match stale_base_candidate(listed, assessed) {
            Ok(c) => (c, false),
            Err(_) => return Ok(false),
        },
    };
    let ((number, head), candidate_ready) = selected;
    if a.hold("watcher") {
        return Ok(false);
    }
    let detail = ghj(&["api", &format!("repos/{repo}/pulls/{number}")], 45).await?;
    let Some(base) = detail["base"]["ref"].as_str() else {
        return Ok(false);
    };
    let Some(base_sha) = detail["base"]["sha"].as_str() else {
        return Ok(false);
    };
    if detail["number"] != number
        || detail["head"]["sha"] != head
        || detail["state"] != "open"
        || detail["draft"] != false
        || detail["base"]["repo"]["full_name"] != repo
    {
        return Ok(false);
    }
    let metadata = ghj(&["api", &format!("repos/{repo}")], 40).await?;
    if metadata["default_branch"] != base || metadata["archived"] == true {
        return Ok(false);
    }
    let branch = ghj(&["api", &format!("repos/{repo}/branches/{base}")], 40).await?;
    let current_base = branch["commit"]["sha"].as_str().unwrap_or("");
    if current_base.is_empty() {
        return Ok(false);
    }
    if current_base != base_sha {
        let previous = load_branch_update(&a.db, repo, number)
            .map_err(|error| format!("branch update observation unavailable: {error}"))?;
        if previous.as_ref().is_some_and(|record| {
            update_retry_deferred(record, &head, current_base, crate::db::now())
        }) {
            return Ok(false);
        }
        let login = crate::gh::login(a).await;
        if can_update_branch(&detail, repo, base, current_base, &login) {
            let latest = ghj(&["api", &format!("repos/{repo}/pulls/{number}")], 40).await?;
            let fresh_base = ghj(&["api", &format!("repos/{repo}/branches/{base}")], 40).await?;
            if !same_update_target(&detail, &latest, repo, base, &login)
                || !can_update_branch(&latest, repo, base, current_base, &login)
                || fresh_base["commit"]["sha"] != current_base
                || !update_policy_allows(a, repo, number, false, activation)?
            {
                return Ok(false);
            }
            let at = crate::db::now();
            if !reserve_branch_update(
                &a.db,
                repo,
                number,
                activation,
                false,
                (&head, current_base),
                at,
            )
            .map_err(|error| format!("branch update reservation unavailable: {error}"))?
                || !update_policy_allows(a, repo, number, false, activation)?
            {
                return Ok(false);
            }
            let reservation = branch_update_reservation(activation, (&head, current_base), at);
            submit_reserved_branch_update(a, repo, number, false, &reservation).await?;
        } else {
            let reason = "a PR não é uma branch própria do repositório ou faltam permissões";
            // A diagnostic must not erase a durable, possibly in-flight attempt.
            crate::steward::record_diagnostic(
                a,
                &format!("steward:update_blocked:{repo}#{number}"),
                &json!({
                    "status":"blocked",
                    "head":head,
                    "base":current_base,
                    "at":crate::db::now(),
                    "error":reason
                }),
            );
            a.say(
                "watcher",
                &format!("{repo}#{number}: base avançou; {reason}"),
                None,
            );
        }
        return Ok(false);
    }
    if !candidate_ready {
        return Ok(false);
    }
    if detail["mergeable"] != true || detail["mergeable_state"] != "clean" {
        return Ok(false);
    }
    let (mode, protection) = merge_mode(repo, base, &branch, local_enabled).await?;
    if mode == MergeMode::Blocked
        || (mode == MergeMode::Protected && candidate(listed, assessed).is_err())
    {
        return Ok(false);
    }
    if mode == MergeMode::Local {
        // Nunca usar o modo livre para integrar PRs de terceiros nem branches externas.
        let me = crate::gh::login(a).await;
        if me.is_empty()
            || detail["user"]["login"] != me
            || detail["head"]["repo"]["full_name"] != repo
        {
            return Ok(false);
        }
    }
    let changed = detail["changed_files"].as_u64().unwrap_or(u64::MAX);
    // Preserve the existing conservative change-size limit; it is independent of pagination.
    if changed == 0 || changed >= 100 {
        return Ok(false);
    }
    let files = ghj(
        &[
            "api",
            &format!("repos/{repo}/pulls/{number}/files?per_page=100"),
        ],
        45,
    )
    .await?;
    if !safe_file_inventory(&files, changed) {
        return Ok(false);
    }
    let (checks, statuses) = all_checks(repo, &head).await?;
    if !check_gate(&checks, &statuses, mode, protection.as_ref()) {
        return Ok(false);
    }
    let reviews =
        json!(apip_unique(&format!("repos/{repo}/pulls/{number}/reviews?per_page=100")).await?);
    let expected = ExpectedMerge {
        number,
        repo,
        base,
        base_sha,
        head: &head,
        author: detail["user"]["login"].as_str().unwrap_or(""),
        mode,
        protection,
    };
    if !review_threads_resolved(repo, number).await? || !review_gate(&reviews, &expected) {
        return Ok(false);
    }
    // Bind both merge modes to the actual commit object, not just an
    // echoed HEAD in PR/check metadata. Local proof must use this tree too.
    let commit = ghj(&["api", &format!("repos/{repo}/git/commits/{head}")], 45).await?;
    let Some(tree) = commit_tree_for_head(&commit, &head) else {
        return Ok(false);
    };
    if mode == MergeMode::Local {
        // A árvore testada tem de já conter a main atual como ancestral.
        // Caso contrário, o update-branch cria um commit normal (sem force-push),
        // e a PR será novamente testada e revista no próximo ciclo.
        let ancestry = ghj(
            &["api", &format!("repos/{repo}/compare/{base_sha}...{head}")],
            45,
        )
        .await?;
        if !comparison_proves_ancestry(&ancestry, base_sha, &head) {
            if ancestry["status"] == "diverged" {
                let previous = load_branch_update(&a.db, repo, number)
                    .map_err(|error| format!("branch update observation unavailable: {error}"))?;
                if previous.as_ref().is_some_and(|record| {
                    update_retry_deferred(record, &head, base_sha, crate::db::now())
                }) {
                    return Ok(false);
                }
                let login = crate::gh::login(a).await;
                let latest = ghj(&["api", &format!("repos/{repo}/pulls/{number}")], 40).await?;
                let fresh_base =
                    ghj(&["api", &format!("repos/{repo}/branches/{base}")], 40).await?;
                if !same_update_target(&detail, &latest, repo, base, &login)
                    || fresh_base["commit"]["sha"] != base_sha
                    || !update_policy_allows(a, repo, number, true, activation)?
                {
                    return Ok(false);
                }
                // Reserve the backoff before an external attempt, including an
                // ambiguous response, rather than retrying on every scan.
                let at = crate::db::now();
                if !reserve_branch_update(
                    &a.db,
                    repo,
                    number,
                    activation,
                    true,
                    (&head, base_sha),
                    at,
                )
                .map_err(|error| format!("branch update reservation unavailable: {error}"))?
                    || !update_policy_allows(a, repo, number, true, activation)?
                {
                    return Ok(false);
                }
                let reservation = branch_update_reservation(activation, (&head, base_sha), at);
                submit_reserved_branch_update(a, repo, number, true, &reservation).await?;
            }
            return Ok(false);
        }

        if !current_local_proof(&a.db, repo, number, activation, &head, base_sha, tree)
            .map_err(|error| format!("local merge proof database unavailable: {error}"))?
        {
            queue_recheck(a, repo, number, &head, base_sha, &detail);
            return Ok(false);
        }
    }

    // Reconfirmar a configuração e os SHAs imediatamente antes de um ato mutável.
    if a.hold("watcher") || !merge_policy_enabled(&a.db, repo, mode)? {
        return Ok(false);
    }
    // Reject changed or incomplete file evidence before the final remote gates.
    let current_files = ghj(
        &[
            "api",
            &format!("repos/{repo}/pulls/{number}/files?per_page=100"),
        ],
        45,
    )
    .await?;
    if !safe_file_inventory(&current_files, changed) || current_files != files {
        return Ok(false);
    }
    // Ler novamente revisões, threads, checks, base e PR antes do PUT.
    // Uma resposta incompleta ou erro da API aborta o merge.
    let read: Result<FinalReads, String> = async {
        let reviews =
            json!(apip_unique(&format!("repos/{repo}/pulls/{number}/reviews?per_page=100")).await?);
        let threads_resolved = review_threads_resolved(repo, number).await?;
        let (checks, statuses) = all_checks(repo, &head).await?;
        let branch = ghj(&["api", &format!("repos/{repo}/branches/{base}")], 40).await?;
        let (mode, protection) = merge_mode(repo, base, &branch, local_enabled).await?;
        let current_commit = ghj(&["api", &format!("repos/{repo}/git/commits/{head}")], 45).await?;
        if commit_tree_for_head(&current_commit, &head) != Some(tree) {
            return Err("PR commit tree unavailable or inconsistent before merge".into());
        }
        let pr = ghj(&["api", &format!("repos/{repo}/pulls/{number}")], 40).await?;
        if pr["changed_files"].as_u64() != Some(changed) {
            return Err("PR file count changed before merge".into());
        }
        Ok(FinalReads {
            pr,
            branch,
            mode,
            protection,
            reviews,
            threads_resolved,
            checks,
            statuses,
        })
    }
    .await;
    if !final_gate(read, &expected)? {
        return Ok(false);
    }
    // O modo local NÃO garante atomicidade face a outros processos:
    // a API de merge só tem compare-and-swap para o HEAD da PR.
    // A base é reconfirmada imediatamente antes da escrita.
    if a.hold("watcher") || !merge_policy_enabled(&a.db, repo, mode)? {
        return Ok(false);
    }
    if mode == MergeMode::Local
        && !current_local_proof(&a.db, repo, number, activation, &head, base_sha, tree)
            .map_err(|error| format!("final local merge proof unavailable: {error}"))?
    {
        return Ok(false);
    }
    if !update_policy_allows(a, repo, number, mode == MergeMode::Local, activation)? {
        return Ok(false);
    }
    let Some(reservation) = reserve_merge_attempt(&a.db, &expected, activation)
        .map_err(|error| format!("Merge attempt reservation failed: {error}"))?
    else {
        return Ok(false);
    };
    let authorization = reserved_operation_allows(
        a,
        repo,
        number,
        mode == MergeMode::Local,
        activation,
        RemoteReservation::Merge(&reservation),
    );
    if !matches!(&authorization, Ok(true)) {
        release_unsent_merge_attempt(&a.db, &expected, &reservation)
            .map_err(|error| format!("Unsent merge reservation release failed: {error}"))?;
        return authorization.map(|_| false);
    }
    // sha=HEAD impede integrar um commit da PR que tenha sido alterado.
    let merged = ghj(
        &[
            "api",
            "-X",
            "PUT",
            &format!("repos/{repo}/pulls/{number}/merge"),
            "-f",
            "merge_method=squash",
            "-f",
            &format!("sha={head}"),
        ],
        90,
    )
    .await?;
    if merged["merged"] != true {
        return Err(format!("GitHub não confirmou o merge de {repo}#{number}"));
    }
    let merge_sha = merged["sha"]
        .as_str()
        .filter(|sha| valid_sha(sha))
        .ok_or("GitHub merge response missing valid commit SHA")?;
    let confirm = ghj(&["api", &format!("repos/{repo}/pulls/{number}")], 40).await?;
    if !merge_confirmed(&confirm, &expected, merge_sha) {
        return Err(format!(
            "Merge de {repo}#{number} não confirmado por leitura"
        ));
    }
    persist_merge_receipt(&a.db, &expected, merge_sha, &confirm)
        .map_err(|error| format!("GitHub merge confirmed but local receipt failed: {error}"))?;
    a.say(
        "submit",
        &format!("PR integrada e verificada: {repo}#{number}"),
        None,
    );
    a.note(
        "PR integrada",
        &format!("GitHub confirmou merge ordinário de {repo}#{number}; HEAD da PR {head}"),
        3,
    );
    Ok(true)
}

/// No máximo um merge por repositório e leitura, para reavaliar a nova main.
pub async fn run(
    a: &Ax,
    repo: &str,
    listed: &[Value],
    assessed: &[Value],
    allow_new: bool,
    plan_blocked_prs: &BTreeSet<i64>,
) {
    let Some(_permit) = MergePermit::acquire(a, repo) else {
        return;
    };
    // Reconciling an existing reservation is read-only on GitHub. Revoking
    // permission for new mutations must not discard or hide its outcome.
    if a.hold("watcher") || a.drain.load(std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    if !matches!(
        a.db.try_n(
            "select count(*) from rp where full=? and on_=1",
            pa![repo.to_string()],
        ),
        Ok(1)
    ) {
        return;
    }
    match reconcile_merge_attempts(a, repo).await {
        Ok(true) => return, // Re-read the base on the next scan.
        Ok(false) => {}
        Err(error) => {
            crate::steward::record_diagnostic(
                a,
                &format!("steward:merge_error:{repo}"),
                &json!({"phase":"merge_reconciliation","at":crate::db::now(),"reason":crate::sh::head(&error, 500)}),
            );
            return;
        }
    }
    for (pr, status) in listed.iter().zip(assessed.iter()) {
        if a.hold("watcher") || a.drain.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        // Observing a previous branch update does not authorize a new effect.
        if let Some(number) = pr["number"].as_i64().filter(|n| *n > 0) {
            if let Err(error) = reconcile_branch_update(a, repo, number).await {
                crate::steward::record_diagnostic(
                    a,
                    &format!("steward:merge_error:{repo}"),
                    &json!({"pr":number,"phase":"reconciliation","at":crate::db::now(),"reason":crate::sh::head(&error, 500)}),
                );
                continue;
            }
            if plan_blocked_prs.contains(&number) {
                continue;
            }
        }
        // The scan snapshot and fresh policy must both authorize new effects.
        if !allow_new
            || a.hold("watcher")
            || a.drain.load(std::sync::atomic::Ordering::SeqCst)
            || !matches!(
                a.db.try_n(
                    "select auto_merge from rp where full=? and on_=1",
                    pa![repo.to_string()],
                ),
                Ok(1)
            )
        {
            continue;
        }
        match try_one(a, repo, pr, status).await {
            Ok(true) => return,
            Ok(false) => {}
            Err(error) => {
                crate::steward::record_diagnostic(
                    a,
                    &format!("steward:merge_error:{repo}"),
                    &json!({"pr":pr["number"],"phase":"merge","at":crate::db::now(),"reason":crate::sh::head(&error, 500)}),
                );
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_policy_read_distinguishes_denial_from_database_failure() {
        let db = crate::db::Db::mem();
        assert!(!merge_policy_enabled(&db, "o/r", MergeMode::Protected).unwrap());
        db.run(
            "insert into rp(full,on_,auto_merge) values('o/r',1,1)",
            pa![],
        );
        assert!(merge_policy_enabled(&db, "o/r", MergeMode::Protected).unwrap());
        assert!(!merge_policy_enabled(&db, "o/r", MergeMode::Local).unwrap());
        db.run("update rp set local_merge=1 where full='o/r'", pa![]);
        assert!(merge_policy_enabled(&db, "o/r", MergeMode::Local).unwrap());
        assert!(!merge_policy_enabled(&db, "o/r", MergeMode::Blocked).unwrap());
        db.run("update rp set on_=0 where full='o/r'", pa![]);
        assert!(!merge_policy_enabled(&db, "o/r", MergeMode::Protected).unwrap());
        db.run("update rp set on_=1,auto_merge=0 where full='o/r'", pa![]);
        assert!(!merge_policy_enabled(&db, "o/r", MergeMode::Local).unwrap());
        db.0.lock()
            .unwrap()
            .execute_batch("alter table rp rename to rp_fixture")
            .unwrap();
        let error = merge_policy_enabled(&db, "o/r", MergeMode::Protected).unwrap_err();
        assert!(error.contains("Merge policy read failed"));
        db.0.lock()
            .unwrap()
            .execute_batch("alter table rp_fixture rename to rp")
            .unwrap();
        assert!(!merge_policy_enabled(&db, "o/r", MergeMode::Protected).unwrap());
    }

    fn sample_expected() -> ExpectedMerge<'static> {
        ExpectedMerge {
            number: 42,
            repo: "croquete1/repo-e2e",
            base: "main",
            base_sha: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            head: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            author: "croquete1",
            mode: MergeMode::Local,
            protection: None,
        }
    }

    fn sample_final_reads() -> FinalReads {
        let e = sample_expected();
        FinalReads {
            pr: json!({
                "number":e.number,"state":"open","draft":false,"mergeable":true,
                "mergeable_state":"clean","user":{"login":e.author},
                "head":{"sha":e.head,"repo":{"full_name":e.repo}},
                "base":{"ref":e.base,"sha":e.base_sha,"repo":{"full_name":e.repo}}
            }),
            branch: json!({"commit":{"sha":e.base_sha},"protected":false}),
            mode: MergeMode::Local,
            protection: None,
            reviews: json!([]),
            threads_resolved: true,
            checks: json!({"total_count":0,"check_runs":[]}),
            statuses: json!({"statuses":[]}),
        }
    }

    #[test]
    fn head_or_base_changed_during_review_never_authorizes_merge() {
        let e = sample_expected();
        assert!(final_gate(Ok(sample_final_reads()), &e).unwrap());

        let mut snapshot = sample_final_reads();
        snapshot.pr["head"]["sha"] = json!("cccccccccccccccccccccccccccccccccccccccc");
        assert!(!final_gate(Ok(snapshot), &e).unwrap());

        let mut snapshot = sample_final_reads();
        snapshot.pr["base"]["sha"] = json!("cccccccccccccccccccccccccccccccccccccccc");
        assert!(!final_gate(Ok(snapshot), &e).unwrap());

        let mut snapshot = sample_final_reads();
        snapshot.branch["commit"]["sha"] = json!("cccccccccccccccccccccccccccccccccccccccc");
        assert!(!final_gate(Ok(snapshot), &e).unwrap());

        let mut snapshot = sample_final_reads();
        snapshot.pr["mergeable_state"] = json!("dirty");
        assert!(!final_gate(Ok(snapshot), &e).unwrap());
    }

    #[test]
    fn final_gate_rejects_changed_or_missing_branch_protection() {
        let mut expected = sample_expected();
        for protection in [Value::Null, json!(true), json!("false")] {
            let mut snapshot = sample_final_reads();
            snapshot.branch["protected"] = protection;
            assert!(!final_gate(Ok(snapshot), &expected).unwrap());
        }
        let mut snapshot = sample_final_reads();
        snapshot.mode = MergeMode::Blocked;
        assert!(!final_gate(Ok(snapshot), &expected).unwrap());

        expected.mode = MergeMode::Protected;
        expected.protection = Some(json!({"required_status_checks":{"contexts":["test-suite"]}}));
        let protected = || {
            let mut snapshot = sample_final_reads();
            snapshot.branch["protected"] = json!(true);
            snapshot.mode = expected.mode;
            snapshot.protection = expected.protection.clone();
            snapshot.checks = json!({"total_count":1,"check_runs":[{
                "name":"test-suite","status":"completed","conclusion":"success"
            }]});
            snapshot.reviews = json!([{
                "state":"APPROVED","commit_id":expected.head,
                "user":{"login":"maintainer","type":"User"}
            }]);
            snapshot
        };
        assert!(final_gate(Ok(protected()), &expected).unwrap());
        let mut snapshot = protected();
        snapshot.branch["protected"] = json!(false);
        snapshot.mode = MergeMode::Local;
        snapshot.protection = None;
        assert!(!final_gate(Ok(snapshot), &expected).unwrap());
        let mut snapshot = protected();
        snapshot.protection = Some(json!({"required_status_checks":{"contexts":["other-test"]}}));
        assert!(!final_gate(Ok(snapshot), &expected).unwrap());
        let mut snapshot = protected();
        snapshot.protection = None;
        assert!(!final_gate(Ok(snapshot), &expected).unwrap());
    }

    #[test]
    fn ancestry_requires_matching_base_and_consistent_counts() {
        let base = "a".repeat(40);
        let head = "b".repeat(40);
        let proof = json!({
            "status":"ahead","base_commit":{"sha":base},
            "merge_base_commit":{"sha":base},"ahead_by":1,"behind_by":0
        });
        assert!(comparison_proves_ancestry(&proof, &base, &head));
        for (path, value) in [
            ("/base_commit/sha", json!("c".repeat(40))),
            ("/merge_base_commit/sha", json!("c".repeat(40))),
            ("/ahead_by", json!(0)),
            ("/behind_by", json!(1)),
            ("/behind_by", Value::Null),
            ("/status", json!("identical")),
            ("/status", json!("diverged")),
        ] {
            let mut changed = proof.clone();
            *changed.pointer_mut(path).unwrap() = value;
            assert!(!comparison_proves_ancestry(&changed, &base, &head));
        }
        let identical = json!({
            "status":"identical","base_commit":{"sha":base},
            "merge_base_commit":{"sha":base},"ahead_by":0,"behind_by":0
        });
        assert!(comparison_proves_ancestry(&identical, &base, &base));
        assert!(!comparison_proves_ancestry(&identical, &base, &head));
        assert!(!comparison_proves_ancestry(&proof, &base, &base));
    }

    #[test]
    fn remote_tree_requires_exact_commit_identity() {
        let head = "a".repeat(40);
        let tree = "b".repeat(40);
        let commit = json!({"sha":head,"tree":{"sha":tree}});
        assert_eq!(commit_tree_for_head(&commit, &head), Some(tree.as_str()));
        for (path, value) in [
            ("/sha", json!("c".repeat(40))),
            ("/sha", Value::Null),
            ("/tree/sha", json!("invalid")),
            ("/tree/sha", Value::Null),
        ] {
            let mut changed = commit.clone();
            *changed.pointer_mut(path).unwrap() = value;
            assert!(commit_tree_for_head(&changed, &head).is_none());
        }
        assert!(commit_tree_for_head(&commit, "invalid").is_none());
    }

    #[test]
    fn pr_identity_must_match_before_and_after_merge() {
        let e = sample_expected();
        let mut snapshot = sample_final_reads();
        snapshot.pr["number"] = json!(43);
        assert!(!final_gate(Ok(snapshot), &e).unwrap());
        let mut snapshot = sample_final_reads();
        snapshot.pr["number"] = Value::Null;
        assert!(!final_gate(Ok(snapshot), &e).unwrap());

        let mut pr = sample_final_reads().pr;
        let merge_sha = "e".repeat(40);
        pr["merged"] = json!(true);
        pr["state"] = json!("closed");
        pr["merge_commit_sha"] = json!(merge_sha);
        pr["merged_at"] = json!("2026-01-01T00:00:00Z");
        assert!(merge_confirmed(&pr, &e, &merge_sha));
        assert!(!merge_confirmed(&pr, &e, "invalid"));
        for (path, value) in [
            ("/number", json!(43)),
            ("/number", Value::Null),
            ("/merged", json!(false)),
            ("/state", json!("open")),
            ("/merge_commit_sha", json!("f".repeat(40))),
            ("/merged_at", Value::Null),
            ("/merged_at", json!("invalid")),
            ("/base/ref", json!("release")),
            ("/user/login", json!("other")),
            ("/head/sha", json!("c".repeat(40))),
            ("/base/repo/full_name", json!("other/repo")),
        ] {
            let mut changed = pr.clone();
            *changed.pointer_mut(path).unwrap() = value;
            assert!(!merge_confirmed(&changed, &e, &merge_sha));
        }
    }

    #[test]
    fn merge_attempt_reservation_fences_policy_and_replay() {
        let db = crate::db::Db::mem();
        let e = sample_expected();
        db.run(
            "insert into rp(full,on_,auto_merge,local_merge) values(?,1,1,1)",
            pa![e.repo.to_string()],
        );
        let row = db.one("select merge_activation from rp", pa![]).unwrap();
        let activation = row["merge_activation"].as_str().unwrap();
        assert!(reserve_merge_attempt(&db, &e, &"f".repeat(32))
            .unwrap()
            .is_none());
        db.run(
            "create trigger ignore_merge_attempt before insert on kv
             when new.k like 'steward:merge_attempt:%' begin select raise(ignore); end",
            pa![],
        );
        assert!(reserve_merge_attempt(&db, &e, activation).is_err());
        assert!(pending_merge_attempts(&db, e.repo).unwrap().is_empty());
        db.run("drop trigger ignore_merge_attempt", pa![]);
        assert!(reserve_merge_attempt(&db, &e, activation)
            .unwrap()
            .is_some());
        assert!(reserve_merge_attempt(&db, &e, activation)
            .unwrap()
            .is_none());
        let pending = pending_merge_attempts(&db, e.repo).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0]["head"], e.head);
        let mut other = sample_expected();
        other.number += 1;
        assert!(reserve_merge_attempt(&db, &other, activation)
            .unwrap()
            .is_none());
        let sha = "e".repeat(40);
        let mut pr = sample_final_reads().pr;
        pr["merged"] = json!(true);
        pr["state"] = json!("closed");
        pr["merge_commit_sha"] = json!(sha);
        pr["merged_at"] = json!("2026-01-01T00:00:00Z");
        persist_merge_receipt(&db, &e, &sha, &pr).unwrap();
        assert!(pending_merge_attempts(&db, e.repo).unwrap().is_empty());
        assert!(reserve_merge_attempt(&db, &e, activation)
            .unwrap()
            .is_none());
        assert!(reserve_merge_attempt(&db, &other, activation)
            .unwrap()
            .is_some());
    }

    #[test]
    fn invalid_merge_receipts_cannot_hide_pending_attempts() {
        let db = crate::db::Db::mem();
        let e = sample_expected();
        db.run(
            "insert into rp(full,on_,auto_merge,local_merge) values(?,1,1,1)",
            pa![e.repo.to_string()],
        );
        let row = db.one("select merge_activation from rp", pa![]).unwrap();
        let activation = row["merge_activation"].as_str().unwrap();
        let mut other = sample_expected();
        other.number += 1;
        let ticket = reserve_merge_attempt(&db, &e, activation).unwrap().unwrap();
        let receipt_key = format!("steward:merged:{}#{}", e.repo, e.number);
        let attempt_key = format!("steward:merge_attempt:{}#{}", e.repo, e.number);
        for invalid in [
            json!({}),
            json!({"head":e.head,"base":e.base,"base_sha":e.base_sha,"author":e.author,"merge_sha":"bad","merged_at":"2026-01-01T00:00:00Z"}),
        ] {
            db.ks(&receipt_key, &invalid);
            assert!(pending_merge_attempts(&db, e.repo).is_err());
            assert!(reserve_merge_attempt(&db, &other, activation).is_err());
            assert_eq!(db.kg(&receipt_key), invalid);
            db.kd(&receipt_key);
        }
        assert_eq!(pending_merge_attempts(&db, e.repo).unwrap().len(), 1);
        assert!(reservation_current(
            &db,
            e.repo,
            e.number,
            true,
            activation,
            RemoteReservation::Merge(&ticket),
        )
        .unwrap());
        let other_key = format!("steward:merge_attempt:{}#{}", other.repo, other.number);
        let mut competing: Value = serde_json::from_str(&ticket).unwrap();
        competing["number"] = json!(other.number);
        db.ks(&other_key, &competing);
        assert!(!reservation_current(
            &db,
            e.repo,
            e.number,
            true,
            activation,
            RemoteReservation::Merge(&ticket),
        )
        .unwrap());
        db.kd(&other_key);
        let sha = "e".repeat(40);
        let mut pr = sample_final_reads().pr;
        pr["merged"] = json!(true);
        pr["state"] = json!("closed");
        pr["merge_commit_sha"] = json!(sha);
        pr["merged_at"] = json!("2026-01-01T00:00:00Z");
        persist_merge_receipt(&db, &e, &sha, &pr).unwrap();
        assert!(pending_merge_attempts(&db, e.repo).unwrap().is_empty());
        assert!(reserve_merge_attempt(&db, &other, activation)
            .unwrap()
            .is_some());
        assert_eq!(
            db.kg(&attempt_key),
            serde_json::from_str::<Value>(&ticket).unwrap()
        );
    }

    #[test]
    fn branch_update_and_merge_reservations_exclude_each_other() {
        let db = crate::db::Db::mem();
        let e = sample_expected();
        db.run(
            "insert into rp(full,on_,auto_merge,local_merge) values(?,1,1,1)",
            pa![e.repo.to_string()],
        );
        let row = db.one("select merge_activation from rp", pa![]).unwrap();
        let activation = row["merge_activation"].as_str().unwrap();
        let target = (e.head, e.base_sha);
        let repo = e.repo;
        let number = e.number;
        let reserve = |at| reserve_branch_update(&db, repo, number, activation, true, target, at);
        let merge = || reserve_merge_attempt(&db, &e, activation);
        let key = format!("steward:update:{}#{}", e.repo, e.number);
        assert!(reserve(100).unwrap());
        let previous = db.kg(&key);
        assert!(merge().unwrap().is_none());
        assert_eq!(db.kg(&key), previous);
        db.ks(&key, &json!({"status":"corrupt"}));
        assert!(merge().is_err());
        db.ks(&key, &previous);
        let mut observed = previous.clone();
        observed["status"] = json!("observed");
        observed["observed_head"] = json!("c".repeat(40));
        observed["observed_at"] = json!(101);
        let changed = replace_branch_update_record(&db, e.repo, e.number, &previous, &observed);
        assert!(changed.unwrap());
        let ticket = merge().unwrap().unwrap();
        assert!(!reserve(400_000).unwrap());
        assert_eq!(db.kg(&key), observed);
        release_unsent_merge_attempt(&db, &e, &ticket).unwrap();
        assert!(reserve(400_000).unwrap());
        assert!(merge().unwrap().is_none());
    }

    #[test]
    fn final_dispatch_requires_exact_reservation_and_live_policy() {
        let db = crate::db::Db::mem();
        let e = sample_expected();
        let repo = e.repo;
        let number = e.number;
        db.run(
            "insert into rp(full,on_,auto_merge,local_merge) values(?,1,1,1)",
            pa![repo.to_string()],
        );
        let row = db.one("select merge_activation from rp", pa![]).unwrap();
        let activation = row["merge_activation"].as_str().unwrap();
        let target = (e.head, e.base_sha);
        let merge_key = format!("steward:merge_attempt:{repo}#{number}");
        let branch_key = format!("steward:update:{repo}#{number}");
        let receipt_key = format!("steward:merged:{repo}#{number}");
        let branch = branch_update_reservation(activation, target, 100);
        assert!(reserve_branch_update(&db, repo, number, activation, true, target, 100).unwrap());
        let branch_current = || {
            reservation_current(
                &db,
                repo,
                number,
                true,
                activation,
                RemoteReservation::Branch(&branch),
            )
        };
        assert!(branch_current().unwrap());
        db.ks(&branch_key, &json!({"status":"corrupt"}));
        assert!(!branch_current().unwrap());
        db.kd(&branch_key);
        assert!(!branch_current().unwrap());
        db.ks(&branch_key, &branch);
        db.ks(&merge_key, &json!({}));
        assert!(!branch_current().unwrap());
        db.kd(&merge_key);
        db.ks(&receipt_key, &json!({}));
        assert!(!branch_current().unwrap());
        db.kd(&receipt_key);
        assert!(branch_current().unwrap());
        db.kd(&branch_key);

        let ticket = reserve_merge_attempt(&db, &e, activation).unwrap().unwrap();
        let merge_current = || {
            reservation_current(
                &db,
                repo,
                number,
                true,
                activation,
                RemoteReservation::Merge(&ticket),
            )
        };
        assert!(merge_current().unwrap());
        let record: Value = serde_json::from_str(&ticket).unwrap();
        db.ks(&merge_key, &json!({"nonce":"other"}));
        assert!(!merge_current().unwrap());
        db.kd(&merge_key);
        assert!(!merge_current().unwrap());
        db.ks(&merge_key, &record);
        db.ks(&branch_key, &branch);
        assert!(!merge_current().unwrap());
        assert!(!branch_current().unwrap());
        db.kd(&branch_key);
        db.run(
            "insert into jobs(repo,pr,kind,st) values(?,?,'review','ready')",
            pa![repo.to_string(), number],
        );
        assert!(!merge_current().unwrap());
        db.run("update jobs set st='done'", pa![]);
        assert!(merge_current().unwrap());
        db.run("update rp set auto_merge=0", pa![]);
        assert!(!merge_current().unwrap());
        db.run("update rp set auto_merge=1", pa![]);
        assert!(!merge_current().unwrap());
        db.kd(&merge_key);
        db.ks(&branch_key, &branch);
        assert!(!branch_current().unwrap());
    }

    #[test]
    fn live_review_analysis_and_remote_reservations_are_mutually_exclusive() {
        let db = crate::db::Db::mem();
        let e = sample_expected();
        let repo = e.repo;
        let number = e.number;
        db.run(
            "insert into rp(full,on_,auto_merge,local_merge) values(?,1,1,1)",
            pa![repo.to_string()],
        );
        let data = json!({"watcher_head":e.head,"watcher_base_sha":e.base_sha});
        db.run(
            "insert into prs(repo,num,st,upd,d) values(?,?,'open','t',?)",
            pa![repo.to_string(), number, data.to_string()],
        );
        let row = db.one("select merge_activation from rp", pa![]).unwrap();
        let activation = row["merge_activation"].as_str().unwrap();
        let target = (e.head, e.base_sha);
        let claim = |at| db.claim_review_attempt_for_base(repo, number, "t", target, at);
        let reserve = |at| reserve_branch_update(&db, repo, number, activation, true, target, at);
        let merge = || reserve_merge_attempt(&db, &e, activation);
        let ticket = claim(100).unwrap().unwrap();
        assert!(!reserve(100).unwrap());
        assert!(merge().unwrap().is_none());
        drop(ticket);
        let merge_ticket = merge().unwrap().unwrap();
        assert!(claim(700_000).unwrap().is_none());
        release_unsent_merge_attempt(&db, &e, &merge_ticket).unwrap();
        assert!(reserve(700_000).unwrap());
        assert!(claim(700_000).unwrap().is_none());
        let retries = db.one("select attempts,next_attempt_at from watcher_retry", pa![]);
        assert_eq!(retries.unwrap()["attempts"], 1);
    }

    #[test]
    fn only_exact_unsent_reservation_can_be_released() {
        let db = crate::db::Db::mem();
        let e = sample_expected();
        db.run(
            "insert into rp(full,on_,auto_merge,local_merge) values(?,1,1,1)",
            pa![e.repo.to_string()],
        );
        let row = db.one("select merge_activation from rp", pa![]).unwrap();
        let activation = row["merge_activation"].as_str().unwrap();
        let first = reserve_merge_attempt(&db, &e, activation).unwrap().unwrap();
        db.run(
            "create trigger ignore_release before delete on kv
             when old.k like 'steward:merge_attempt:%' begin select raise(ignore); end",
            pa![],
        );
        assert!(release_unsent_merge_attempt(&db, &e, &first).is_err());
        assert_eq!(pending_merge_attempts(&db, e.repo).unwrap().len(), 1);
        db.run("drop trigger ignore_release", pa![]);
        db.run("update rp set auto_merge=0", pa![]);
        release_unsent_merge_attempt(&db, &e, &first).unwrap();
        assert!(pending_merge_attempts(&db, e.repo).unwrap().is_empty());
        db.run("update rp set auto_merge=1", pa![]);
        let row = db.one("select merge_activation from rp", pa![]).unwrap();
        let activation = row["merge_activation"].as_str().unwrap();
        let second = reserve_merge_attempt(&db, &e, activation).unwrap().unwrap();
        assert_ne!(first, second);
        assert!(release_unsent_merge_attempt(&db, &e, &first).is_err());
        assert_eq!(pending_merge_attempts(&db, e.repo).unwrap().len(), 1);
        release_unsent_merge_attempt(&db, &e, &second).unwrap();
        assert!(pending_merge_attempts(&db, e.repo).unwrap().is_empty());
    }

    #[test]
    fn merge_receipt_is_atomic_idempotent_and_rejects_conflicts() {
        let db = crate::db::Db::mem();
        let e = sample_expected();
        let sha = "e".repeat(40);
        let mut pr = sample_final_reads().pr;
        pr["merged"] = json!(true);
        pr["state"] = json!("closed");
        pr["merge_commit_sha"] = json!(sha);
        pr["merged_at"] = json!("2026-01-01T00:00:00Z");
        let key = format!("steward:merged:{}#{}", e.repo, e.number);
        db.run(
            "insert into prs(repo,num,st,d) values(?,?,'open','{}')",
            pa![e.repo.to_string(), e.number],
        );
        let error_key = format!("steward:merge_error:{}", e.repo);
        let diagnostic = json!({"pr":e.number,"phase":"merge","reason":"tree mismatch"});
        db.ks(&error_key, &diagnostic);
        for sql in [
            "create trigger merge_bad before update of st on prs
             when new.st='merged' begin select raise(ignore); end",
            "create trigger merge_bad after insert on kv
             when new.k like 'steward:merged:%' begin
               update kv set v='{}' where k=new.k;
             end",
            "create trigger merge_bad before delete on kv
             when old.k like 'steward:merge_error:%' begin select raise(ignore); end",
            "create trigger merge_bad after delete on kv
             when old.k like 'steward:merge_error:%' begin
               update kv set v='{}' where k like 'steward:merged:%';
             end",
        ] {
            db.0.lock().unwrap().execute_batch(sql).unwrap();
            assert!(persist_merge_receipt(&db, &e, &sha, &pr).is_err());
            assert_eq!(db.kg(&error_key), diagnostic);
            assert!(db.kg(&key).is_null());
            assert_eq!(db.n("select count(*) from prs where st='open'", pa![]), 1);
            db.run("drop trigger merge_bad", pa![]);
        }
        persist_merge_receipt(&db, &e, &sha, &pr).unwrap();
        let receipt = db.kg(&key);
        assert_eq!(receipt["merge_sha"], sha);
        assert_eq!(receipt["merged_at"], "2026-01-01T00:00:00Z");
        assert!(db.kg(&error_key).is_null());
        for unrelated in [
            json!({"pr":e.number+1,"phase":"merge","reason":"other PR"}),
            json!({"pr":e.number,"phase":"reconciliation","reason":"branch update"}),
        ] {
            db.ks(&error_key, &unrelated);
            persist_merge_receipt(&db, &e, &sha, &pr).unwrap();
            assert_eq!(db.kg(&error_key), unrelated);
        }
        let other_sha = "f".repeat(40);
        pr["merge_commit_sha"] = json!(other_sha);
        assert!(persist_merge_receipt(&db, &e, &other_sha, &pr).is_err());
        assert_eq!(db.kg(&key), receipt);
        assert_eq!(db.n("select count(*) from prs where st='merged'", pa![]), 1);
    }

    #[test]
    fn late_negative_review_and_unresolved_thread_block_merge() {
        let e = sample_expected();
        let mut snapshot = sample_final_reads();
        snapshot.reviews = json!([{
            "state":"CHANGES_REQUESTED",
            "user":{"login":"maintainer"},
            "submitted_at":"2026-11-09T23:00:00Z",
            "commit_id":e.head
        }]);
        assert!(!final_gate(Ok(snapshot), &e).unwrap());

        let mut snapshot = sample_final_reads();
        snapshot.threads_resolved = false;
        assert!(!final_gate(Ok(snapshot), &e).unwrap());

        let mut snapshot = sample_final_reads();
        snapshot.pr["draft"] = json!(true);
        assert!(!final_gate(Ok(snapshot), &e).unwrap());
    }

    #[test]
    fn protected_mode_requires_current_human_approval_and_green_ci() {
        let mut e = sample_expected();
        e.mode = MergeMode::Protected;
        e.protection = Some(json!({"required_status_checks":{"contexts":["test-suite"]}}));
        let mut snapshot = sample_final_reads();
        snapshot.branch["protected"] = json!(true);
        snapshot.mode = e.mode;
        snapshot.protection = e.protection.clone();
        snapshot.checks = json!({
            "total_count":1,
            "check_runs":[{
                "name":"test-suite",
                "status":"completed",
                "conclusion":"success",
                "app":{"slug":"ci-service"}
            }]
        });
        let valid_checks = snapshot.checks.clone();
        snapshot.reviews = json!([{
            "state":"APPROVED",
            "commit_id":e.head,
            "user":{"login":"maintainer","type":"User"}
        }]);
        assert!(final_gate(Ok(snapshot), &e).unwrap());

        let mut snapshot = sample_final_reads();
        snapshot.branch["protected"] = json!(true);
        snapshot.mode = e.mode;
        snapshot.protection = e.protection.clone();
        snapshot.checks = valid_checks.clone();
        snapshot.reviews = json!([{
            "state":"APPROVED",
            "commit_id":"cccccccccccccccccccccccccccccccccccccccc",
            "user":{"login":"maintainer","type":"User"}
        }]);
        assert!(!final_gate(Ok(snapshot), &e).unwrap());

        let mut snapshot = sample_final_reads();
        snapshot.branch["protected"] = json!(true);
        snapshot.mode = e.mode;
        snapshot.protection = e.protection.clone();
        snapshot.checks = valid_checks;
        snapshot.reviews = json!([{
            "state":"CHANGES_REQUESTED",
            "commit_id":e.head,
            "user":{"login":"maintainer","type":"User"}
        }]);
        assert!(!final_gate(Ok(snapshot), &e).unwrap());
    }

    #[test]
    fn protected_merge_requires_every_named_check_and_bound_app() {
        let mut expected = sample_expected();
        expected.mode = MergeMode::Protected;
        expected.protection = Some(json!({"required_status_checks":{
            "contexts":["test-suite","legacy"],
            "checks":[{"context":"test-suite","app_id":123}]
        }}));
        let snapshot = || {
            let mut reads = sample_final_reads();
            reads.mode = expected.mode;
            reads.branch["protected"] = json!(true);
            reads.protection = expected.protection.clone();
            reads.checks = json!({"total_count":1,"check_runs":[{
                "name":"test-suite","status":"completed","conclusion":"success","app":{"id":123}
            }]});
            reads.statuses = json!({"state":"success","statuses":[
                {"context":"legacy","state":"success"}
            ]});
            reads.reviews = json!([{
                "state":"APPROVED","commit_id":expected.head,
                "user":{"login":"maintainer","type":"User"}
            }]);
            reads
        };
        assert!(final_gate(Ok(snapshot()), &expected).unwrap());
        let mut reads = snapshot();
        reads.checks["check_runs"][0]["name"] = json!("other-test");
        assert!(!final_gate(Ok(reads), &expected).unwrap());
        let mut reads = snapshot();
        reads.checks["check_runs"][0]["app"]["id"] = json!(456);
        assert!(!final_gate(Ok(reads), &expected).unwrap());
        let mut reads = snapshot();
        reads.checks["check_runs"][0]["app"] = Value::Null;
        reads.statuses["statuses"]
            .as_array_mut()
            .unwrap()
            .push(json!({"context":"test-suite","state":"success"}));
        assert!(!final_gate(Ok(reads), &expected).unwrap());
        let mut reads = snapshot();
        reads.statuses["statuses"] = json!([]);
        assert!(!final_gate(Ok(reads), &expected).unwrap());

        for rules in [
            json!({"contexts":["test-suite",null]}),
            json!({"contexts":["test-suite"],"checks":[{"context":"test-suite"}]}),
            json!({"checks":[{"context":"test-suite","app_id":"123"}]}),
            json!({"checks":[{"context":"test-suite","app_id":0}]}),
            json!({"checks":[{"context":"test-suite","app_id":123},{"context":"test-suite","app_id":456}]}),
        ] {
            assert!(!has_required_status_checks(
                &json!({"required_status_checks":rules})
            ));
        }
        for app in [Value::Null, json!(-1)] {
            let protection = json!({"required_status_checks":{
                "checks":[{"context":"test-suite","app_id":app}]
            }});
            let reads = snapshot();
            assert!(required_checks_satisfied(
                &protection,
                &reads.checks,
                &reads.statuses
            ));
        }
    }

    #[test]
    fn branch_protection_supports_modern_required_checks_without_bypass() {
        assert!(has_required_status_checks(&json!({
            "required_status_checks":{"contexts":["unit-tests"]}
        })));
        assert!(has_required_status_checks(&json!({
            "required_status_checks":{"checks":[{"context":"CI / Tests","app_id":123}]}
        })));
        assert!(!has_required_status_checks(&json!({
            "required_status_checks":{"checks":[{"app_id":123}]}
        })));
        assert!(!has_required_status_checks(&json!({
            "required_status_checks":{"contexts":[],"checks":[]}
        })));
        assert!(!has_required_status_checks(&json!({})));
    }

    #[test]
    fn branch_update_requires_an_owned_open_same_repository_pr() {
        let old_base = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let current_base = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let head = "cccccccccccccccccccccccccccccccccccccccc";
        let pr = json!({
            "state":"open","draft":false,"user":{"login":"croquete1"},
            "head":{"sha":head,"ref":"fix/task","repo":{"full_name":"croquete1/repo"}},
            "base":{"sha":old_base,"ref":"main","repo":{"full_name":"croquete1/repo"}}
        });
        assert!(can_update_branch(
            &pr,
            "croquete1/repo",
            "main",
            current_base,
            "croquete1"
        ));

        let mut fork = pr.clone();
        fork["head"]["repo"]["full_name"] = json!("contributor/repo");
        assert!(!can_update_branch(
            &fork,
            "croquete1/repo",
            "main",
            current_base,
            "croquete1"
        ));

        let mut other_author = pr.clone();
        other_author["user"]["login"] = json!("contributor");
        assert!(!can_update_branch(
            &other_author,
            "croquete1/repo",
            "main",
            current_base,
            "croquete1"
        ));

        assert!(!can_update_branch(
            &pr,
            "croquete1/repo",
            "main",
            current_base,
            ""
        ));
        assert!(!can_update_branch(
            &pr,
            "croquete1/repo",
            "develop",
            current_base,
            "croquete1"
        ));
        let mut same_branch = pr.clone();
        same_branch["head"]["ref"] = json!("main");
        assert!(!can_update_branch(
            &same_branch,
            "croquete1/repo",
            "main",
            current_base,
            "croquete1"
        ));
        assert!(!can_update_branch(
            &pr,
            "croquete1/repo",
            "main",
            old_base,
            "croquete1"
        ));

        let mut draft = pr.clone();
        draft["draft"] = json!(true);
        assert!(!can_update_branch(
            &draft,
            "croquete1/repo",
            "main",
            current_base,
            "croquete1"
        ));
    }

    #[test]
    fn branch_update_rejects_changed_target_and_revoked_policy() {
        let repo = "o/r";
        let head = "a".repeat(40);
        let base = "b".repeat(40);
        let pr = json!({
            "number":1,"state":"open","draft":false,"user":{"login":"owner"},
            "head":{"sha":head,"ref":"fix/task","repo":{"full_name":repo}},
            "base":{"sha":base,"ref":"main","repo":{"full_name":repo}}
        });
        assert!(same_update_target(&pr, &pr, repo, "main", "owner"));
        for (path, value) in [
            ("/number", json!(2)),
            ("/number", Value::Null),
            ("/head/sha", json!("c".repeat(40))),
            ("/base/sha", json!("c".repeat(40))),
            ("/head/ref", json!("fix/other")),
            ("/head/ref", Value::Null),
            ("/head/repo/full_name", json!("other/r")),
            ("/draft", json!(true)),
            ("/state", json!("closed")),
        ] {
            let mut changed = pr.clone();
            *changed.pointer_mut(path).unwrap() = value;
            assert!(!same_update_target(&pr, &changed, repo, "main", "owner"));
        }
        let a = std::sync::Arc::new(crate::app::App::new(
            crate::db::Db::mem(),
            std::env::temp_dir(),
            47301,
            "apollo-office".into(),
        ));
        assert!(!update_policy_allows(&a, repo, 1, false, "").unwrap());
        a.db.run(
            "insert into rp(full,on_,auto_merge,local_merge) values('o/r',1,1,0)",
            pa![],
        );
        let policy = a.db.one("select merge_activation from rp", pa![]).unwrap();
        let activation = policy["merge_activation"].as_str().unwrap();
        assert!(update_policy_allows(&a, repo, 1, false, activation).unwrap());
        assert!(!update_policy_allows(&a, repo, 1, true, activation).unwrap());
        a.db.run("update rp set local_merge=1", pa![]);
        assert!(!update_policy_allows(&a, repo, 1, false, activation).unwrap());
        let policy = a.db.one("select merge_activation from rp", pa![]).unwrap();
        let activation = policy["merge_activation"].as_str().unwrap();
        assert!(update_policy_allows(&a, repo, 1, true, activation).unwrap());
        a.db.run(
            "insert into jobs(repo,pr,kind,st) values('o/r',1,'review','ready')",
            pa![],
        );
        assert!(!update_policy_allows(&a, repo, 1, true, activation).unwrap());
        assert!(update_policy_allows(&a, repo, 2, true, activation).unwrap());
        a.db.run("update jobs set st='done'", pa![]);
        a.db.run("update rp set auto_merge=0", pa![]);
        assert!(!update_policy_allows(&a, repo, 1, true, activation).unwrap());
    }

    #[test]
    fn branch_update_reservation_is_atomic_and_epoch_bound() {
        let db = crate::db::Db::mem();
        db.run(
            "insert into rp(full,on_,auto_merge,local_merge) values('o/r',1,1,1)",
            pa![],
        );
        let policy = db.one("select merge_activation from rp", pa![]).unwrap();
        let activation = policy["merge_activation"].as_str().unwrap();
        let head = "a".repeat(40);
        let base = "b".repeat(40);
        let reserve =
            |at| reserve_branch_update(&db, "o/r", 1, activation, true, (&head, &base), at);
        for fault in [
            "create trigger fail_reserve before insert on kv when new.k glob 'steward:update:*' begin select raise(ignore); end;",
            "create trigger fail_reserve after insert on kv when new.k glob 'steward:update:*' begin update kv set v='{}' where k=new.k; end;",
            "create trigger fail_reserve after insert on kv when new.k glob 'steward:update:*' begin update rp set auto_merge=0; end;",
        ] {
            db.0.lock().unwrap().execute_batch(fault).unwrap();
            assert!(reserve(100).is_err());
            assert_eq!(db.n("select count(*) from kv where k glob 'steward:update:*'", pa![]), 0);
            assert_eq!(db.n("select auto_merge from rp", pa![]), 1);
            db.run("drop trigger fail_reserve", pa![]);
        }
        assert!(reserve(100).unwrap());
        assert!(!reserve(101).unwrap());
        assert!(!reserve(300_100).unwrap());
        db.run("update rp set auto_merge=0", pa![]);
        db.run("update rp set auto_merge=1", pa![]);
        assert!(!reserve(600_100).unwrap());
    }

    #[test]
    fn branch_update_outcome_preserves_reservation_and_rejects_stale_writes() {
        let db = crate::db::Db::mem();
        db.run(
            "insert into rp(full,on_,auto_merge,local_merge) values('o/r',1,1,1)",
            pa![],
        );
        let policy = db.one("select merge_activation from rp", pa![]).unwrap();
        let activation = policy["merge_activation"].as_str().unwrap();
        let head = "a".repeat(40);
        let base = "b".repeat(40);
        let target = (head.as_str(), base.as_str());
        let key = "steward:update:o/r#1";
        assert!(reserve_branch_update(&db, "o/r", 1, activation, true, target, 100).unwrap());
        let first = branch_update_reservation(activation, target, 100);
        db.run("create trigger ignore_outcome before update on kv when new.k glob 'steward:update:*' begin select raise(ignore); end;", pa![]);
        assert!(record_branch_update_outcome(&db, "o/r", 1, &first, None).is_err());
        assert_eq!(db.kg(key), first);
        db.run("drop trigger ignore_outcome", pa![]);
        assert!(record_branch_update_outcome(&db, "o/r", 1, &first, Some("timeout")).unwrap());
        let uncertain = db.kg(key);
        assert_eq!(uncertain["status"], "uncertain");
        assert_eq!(uncertain["at"], 100);
        assert!(!reserve_branch_update(&db, "o/r", 1, activation, true, target, 101).unwrap());
        assert!(!reserve_branch_update(&db, "o/r", 1, activation, true, target, 300_100).unwrap());
        assert_eq!(db.kg(key), uncertain);
        let next_head = "c".repeat(40);
        let next_base = "d".repeat(40);
        let next = (next_head.as_str(), next_base.as_str());
        assert!(!reserve_branch_update(&db, "o/r", 1, activation, true, next, 300_100).unwrap());
        assert_eq!(db.kg(key), uncertain);
        let mut observed = uncertain.clone();
        observed["status"] = json!("observed");
        observed["observed_head"] = json!(next_head);
        observed["observed_at"] = json!(300_100);
        assert!(replace_branch_update_record(&db, "o/r", 1, &uncertain, &observed).unwrap());
        assert!(reserve_branch_update(&db, "o/r", 1, activation, true, next, 300_100).unwrap());
        let second = branch_update_reservation(activation, next, 300_100);
        assert!(!record_branch_update_outcome(&db, "o/r", 1, &first, None).unwrap());
        assert_eq!(db.kg(key), second);
        assert!(record_branch_update_outcome(&db, "o/r", 1, &second, None).unwrap());
        let accepted = db.kg(key);
        assert_eq!(accepted["status"], "accepted");
        assert_eq!(accepted["at"], 300_100);
        assert_eq!(accepted["merge_activation"], activation);
    }

    #[tokio::test]
    async fn reconciliation_checks_remote_sequence_and_preserves_attempt_on_failure() {
        let repo = "o/r";
        let old = "a".repeat(40);
        let base = "b".repeat(40);
        let head = "c".repeat(40);
        let pr = json!({
            "number":1,"state":"open","draft":false,
            "head":{"sha":head,"ref":"fix/task","repo":{"full_name":repo}},
            "base":{"sha":base,"ref":"main","repo":{"full_name":repo}}
        });
        let proof = |sha: &str| {
            json!({
                "status":"ahead","base_commit":{"sha":sha},
                "merge_base_commit":{"sha":sha},"ahead_by":1,"behind_by":0
            })
        };
        let paths = [
            format!("repos/{repo}/pulls/1"),
            format!("repos/{repo}/compare/{old}...{head}"),
            format!("repos/{repo}/compare/{base}...{head}"),
            format!("repos/{repo}/pulls/1"),
        ];
        for scenario in [
            "ok",
            "changed",
            "network",
            "replaced",
            "other_pr",
            "other_phase",
            "new_error",
            "delete_abort",
            "delete_ignore",
        ] {
            let db = crate::db::Db::mem();
            let key = "steward:update:o/r#1";
            let previous = branch_update_reservation(&"d".repeat(32), (&old, &base), 100);
            let replacement = branch_update_reservation(&"e".repeat(32), (&old, &base), 200);
            db.ks(key, &previous);
            let error_key = "steward:merge_error:o/r";
            let error = json!({
                "pr":if scenario == "other_pr" { 2 } else { 1 },
                "phase":if scenario == "other_phase" { "merge" } else { "reconciliation" },
                "at":100,"reason":"initial failure"
            });
            let newer = json!({"pr":1,"phase":"reconciliation","at":200,"reason":"new failure"});
            db.ks(error_key, &error);
            let trigger = match scenario {
                "delete_abort" => Some("raise(abort, 'fixture delete failure')"),
                "delete_ignore" => Some("raise(ignore)"),
                _ => None,
            };
            if let Some(action) = trigger {
                db.0.lock()
                    .unwrap()
                    .execute_batch(&format!(
                        "create trigger deny_error_delete before delete on kv
                         when old.k='steward:merge_error:o/r' begin select {action}; end"
                    ))
                    .unwrap();
            }
            let mut last = pr.clone();
            if scenario == "changed" {
                last["head"]["sha"] = json!("f".repeat(40));
            }
            let mut replies = std::collections::VecDeque::from([
                Ok(pr.clone()),
                Ok(proof(&old)),
                Ok(proof(&base)),
                if scenario == "network" {
                    Err("GitHub unavailable".to_string())
                } else {
                    Ok(last)
                },
            ]);
            let mut calls = Vec::new();
            let result = reconcile_branch_update_with(&db, repo, 1, |path| {
                calls.push(path);
                if scenario == "replaced" && calls.len() == 4 {
                    db.ks(key, &replacement);
                }
                if scenario == "new_error" && calls.len() == 4 {
                    db.ks(error_key, &newer);
                }
                std::future::ready(replies.pop_front().unwrap())
            })
            .await;
            assert_eq!(calls.as_slice(), paths.as_slice());
            assert!(replies.is_empty());
            match scenario {
                "ok" | "other_pr" | "other_phase" | "new_error" => {
                    assert!(result.unwrap());
                    let observed = load_branch_update(&db, repo, 1).unwrap().unwrap();
                    assert_eq!(observed["status"], "observed");
                    assert_eq!(observed["observed_head"], head);
                    match scenario {
                        "ok" => assert_eq!(db.kg(error_key), Value::Null),
                        "new_error" => assert_eq!(db.kg(error_key), newer),
                        _ => assert_eq!(db.kg(error_key), error),
                    }
                }
                "network" | "delete_abort" | "delete_ignore" => {
                    assert!(result.is_err());
                    assert_eq!(db.kg(key), previous);
                    assert_eq!(db.kg(error_key), error);
                    if trigger.is_some() {
                        db.0.lock()
                            .unwrap()
                            .execute_batch("drop trigger deny_error_delete")
                            .unwrap();
                        let mut retry = std::collections::VecDeque::from([
                            Ok(pr.clone()),
                            Ok(proof(&old)),
                            Ok(proof(&base)),
                            Ok(pr.clone()),
                        ]);
                        let recovered = reconcile_branch_update_with(&db, repo, 1, |_| {
                            std::future::ready(retry.pop_front().unwrap())
                        })
                        .await;
                        assert!(recovered.unwrap());
                        assert!(retry.is_empty());
                        assert_eq!(db.kg(key)["status"], "observed");
                        assert_eq!(db.kg(error_key), Value::Null);
                    }
                }
                "replaced" => {
                    assert!(!result.unwrap());
                    assert_eq!(db.kg(key), replacement);
                    assert_eq!(db.kg(error_key), error);
                }
                _ => {
                    assert!(!result.unwrap());
                    assert_eq!(db.kg(key), previous);
                    assert_eq!(db.kg(error_key), error);
                }
            }
        }
    }

    #[test]
    fn reconciliation_target_detects_remote_changes() {
        let repo = "o/r";
        let head = "a".repeat(40);
        let base = "b".repeat(40);
        let pr = json!({
            "number":1,"state":"open","draft":false,
            "head":{"sha":head,"ref":"fix/task","repo":{"full_name":repo}},
            "base":{"sha":base,"ref":"main","repo":{"full_name":repo}}
        });
        let target = reconciliation_target(&pr, repo, 1).unwrap();
        assert_eq!(target.0, head.as_str());
        assert_eq!(reconciliation_target(&pr, repo, 1), Some(target));
        let mut changed = pr.clone();
        changed["head"]["sha"] = json!("c".repeat(40));
        assert_ne!(reconciliation_target(&changed, repo, 1), Some(target));
        changed = pr.clone();
        changed["base"]["sha"] = json!("d".repeat(40));
        assert_ne!(reconciliation_target(&changed, repo, 1), Some(target));
        changed = pr.clone();
        changed["base"]["ref"] = json!("release");
        assert_ne!(reconciliation_target(&changed, repo, 1), Some(target));
        changed = pr.clone();
        changed["head"]["ref"] = json!("fix/replaced");
        assert_ne!(reconciliation_target(&changed, repo, 1), Some(target));
        changed = pr.clone();
        changed["state"] = json!("closed");
        assert!(reconciliation_target(&changed, repo, 1).is_none());
        changed = pr.clone();
        changed["draft"] = json!(true);
        assert!(reconciliation_target(&changed, repo, 1).is_none());
        changed = pr.clone();
        changed["head"]["repo"]["full_name"] = json!("other/r");
        assert!(reconciliation_target(&changed, repo, 1).is_none());
        changed = pr.clone();
        changed["base"]["ref"] = Value::Null;
        assert!(reconciliation_target(&changed, repo, 1).is_none());
        assert!(reconciliation_target(&pr, repo, 2).is_none());
    }

    #[test]
    fn observed_update_requires_both_ancestors_and_exact_reservation() {
        let db = crate::db::Db::mem();
        let old = "a".repeat(40);
        let base = "b".repeat(40);
        let head = "c".repeat(40);
        let previous = branch_update_reservation(&"d".repeat(32), (&old, &base), 100);
        let key = "steward:update:o/r#1";
        let old_compare = json!({"status":"ahead","base_commit":{"sha":old},"merge_base_commit":{"sha":old},"ahead_by":1,"behind_by":0});
        let base_compare = json!({"status":"ahead","base_commit":{"sha":base},"merge_base_commit":{"sha":base},"ahead_by":1,"behind_by":0});
        assert!(
            observed_branch_update(&previous, &old, &old_compare, &base_compare, 200).is_none()
        );
        assert!(observed_branch_update(
            &previous,
            &head,
            &json!({"status":"ahead"}),
            &base_compare,
            200
        )
        .is_none());
        assert!(observed_branch_update(
            &previous,
            &head,
            &old_compare,
            &json!({"status":"diverged","merge_base_commit":{"sha":base}}),
            200
        )
        .is_none());
        let observed =
            observed_branch_update(&previous, &head, &old_compare, &base_compare, 200).unwrap();
        assert_eq!(observed["status"], "observed");
        assert_eq!(observed["observed_head"], head);
        assert_eq!(observed["at"], 100);
        assert!(load_branch_update(&db, "o/r", 1).unwrap().is_none());
        db.ks(key, &previous);
        assert_eq!(
            load_branch_update(&db, "o/r", 1).unwrap(),
            Some(previous.clone())
        );
        db.run("create trigger ignore_observation before update on kv when new.k glob 'steward:update:*' begin select raise(ignore); end;", pa![]);
        assert!(replace_branch_update_record(&db, "o/r", 1, &previous, &observed).is_err());
        assert_eq!(db.kg(key), previous);
        db.run("drop trigger ignore_observation", pa![]);
        assert!(replace_branch_update_record(&db, "o/r", 1, &previous, &observed).unwrap());
        assert_eq!(db.kg(key), observed);
        assert!(!replace_branch_update_record(&db, "o/r", 1, &previous, &observed).unwrap());
        assert!(
            observed_branch_update(&observed, &head, &old_compare, &base_compare, 300).is_none()
        );
    }

    // Run the actual reservation/outcome writers in a separate process, then
    // terminate without dropping the database connection. The parent opens
    // the same WAL-backed file and uses the production observation/CAS path.
    #[test]
    #[ignore = "subprocess fixture invoked by branch_update_survives_process_exit"]
    fn branch_update_crash_child() {
        let path = std::env::var_os("APOLLO_TEST_BRANCH_UPDATE_DB").unwrap();
        let phase = std::env::var("APOLLO_TEST_BRANCH_UPDATE_PHASE").unwrap();
        let db = crate::db::Db::open(std::path::Path::new(&path)).unwrap();
        db.run(
            "insert into rp(full,on_,auto_merge,local_merge) values('o/r',1,1,1)",
            pa![],
        );
        let policy = db.one("select merge_activation from rp", pa![]).unwrap();
        let activation = policy["merge_activation"].as_str().unwrap();
        let head = "a".repeat(40);
        let base = "b".repeat(40);
        let target = (head.as_str(), base.as_str());
        assert!(reserve_branch_update(&db, "o/r", 1, activation, true, target, 100).unwrap());
        let reservation = branch_update_reservation(activation, target, 100);
        match phase.as_str() {
            "attempted" => {}
            "accepted" => {
                assert!(record_branch_update_outcome(&db, "o/r", 1, &reservation, None).unwrap());
            }
            "uncertain" => {
                assert!(
                    record_branch_update_outcome(&db, "o/r", 1, &reservation, Some("timeout"))
                        .unwrap()
                );
            }
            _ => panic!("unexpected fixture phase"),
        }
        // No Rust destructors run; SQLite must recover the committed record.
        std::process::exit(73);
    }

    #[tokio::test]
    async fn branch_update_survives_process_exit() {
        let root = std::env::temp_dir().join(format!(
            "apollo-branch-update-crash-{}",
            rand::random::<u64>()
        ));
        std::fs::create_dir(&root).unwrap();
        let exe = std::env::current_exe().unwrap();
        let old = "a".repeat(40);
        let base = "b".repeat(40);
        let head = "c".repeat(40);
        let target = (old.as_str(), base.as_str());
        let old_comparison = json!({"status":"ahead","base_commit":{"sha":old},"merge_base_commit":{"sha":old},"ahead_by":1,"behind_by":0});
        let base_comparison = json!({"status":"ahead","base_commit":{"sha":base},"merge_base_commit":{"sha":base},"ahead_by":1,"behind_by":0});
        let pr = json!({
            "number":1,"state":"open","draft":false,
            "head":{"sha":head,"ref":"fix/task","repo":{"full_name":"o/r"}},
            "base":{"sha":base,"ref":"main","repo":{"full_name":"o/r"}}
        });
        let paths = [
            "repos/o/r/pulls/1".to_string(),
            format!("repos/o/r/compare/{old}...{head}"),
            format!("repos/o/r/compare/{base}...{head}"),
            "repos/o/r/pulls/1".to_string(),
        ];
        for phase in ["attempted", "accepted", "uncertain"] {
            let path = root.join(format!("{phase}.db"));
            let status = std::process::Command::new(&exe)
                .args([
                    "--exact",
                    "steward_merge::tests::branch_update_crash_child",
                    "--ignored",
                ])
                .env("APOLLO_TEST_BRANCH_UPDATE_DB", &path)
                .env("APOLLO_TEST_BRANCH_UPDATE_PHASE", phase)
                .status()
                .unwrap();
            assert_eq!(status.code(), Some(73));
            let db = crate::db::Db::open(&path).unwrap();
            let previous = load_branch_update(&db, "o/r", 1).unwrap().unwrap();
            assert_eq!(previous["status"], phase);
            assert_eq!(previous["at"], 100);
            let activation = previous["merge_activation"].as_str().unwrap();
            assert!(!reserve_branch_update(&db, "o/r", 1, activation, true, target, 101).unwrap());
            // A failed read after restart must not consume the durable attempt.
            let mut failed = std::collections::VecDeque::from([
                Ok(pr.clone()),
                Err("GitHub unavailable after restart".to_string()),
            ]);
            let mut calls = Vec::new();
            let result = reconcile_branch_update_with(&db, "o/r", 1, |path| {
                calls.push(path);
                std::future::ready(failed.pop_front().unwrap())
            })
            .await;
            assert!(result.is_err());
            assert_eq!(calls.as_slice(), &paths[..2]);
            assert!(failed.is_empty());
            drop(db);

            let db = crate::db::Db::open(&path).unwrap();
            assert_eq!(
                load_branch_update(&db, "o/r", 1).unwrap(),
                Some(previous.clone())
            );
            let mut replies = std::collections::VecDeque::from([
                Ok(pr.clone()),
                Ok(old_comparison.clone()),
                Ok(base_comparison.clone()),
                Ok(pr.clone()),
            ]);
            calls.clear();
            let result = reconcile_branch_update_with(&db, "o/r", 1, |path| {
                calls.push(path);
                std::future::ready(replies.pop_front().unwrap())
            })
            .await;
            assert!(result.unwrap());
            assert_eq!(calls.as_slice(), paths.as_slice());
            assert!(replies.is_empty());
            let observed = load_branch_update(&db, "o/r", 1).unwrap().unwrap();
            assert_eq!(observed["status"], "observed");
            assert_eq!(observed["observed_head"], head);
            assert_eq!(observed["merge_activation"], previous["merge_activation"]);
            assert_eq!(observed["at"], previous["at"]);
            drop(db);

            let db = crate::db::Db::open(&path).unwrap();
            assert_eq!(
                load_branch_update(&db, "o/r", 1).unwrap(),
                Some(observed.clone())
            );
            calls.clear();
            let result = reconcile_branch_update_with(&db, "o/r", 1, |path| {
                calls.push(path);
                std::future::ready(Err("unexpected remote read".to_string()))
            })
            .await;
            assert!(!result.unwrap());
            assert!(calls.is_empty());
            assert!(!replace_branch_update_record(&db, "o/r", 1, &previous, &observed).unwrap());
            assert_eq!(load_branch_update(&db, "o/r", 1).unwrap(), Some(observed));
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn malformed_branch_update_records_cannot_be_replaced() {
        let db = crate::db::Db::mem();
        db.run(
            "insert into rp(full,on_,auto_merge,local_merge) values('o/r',1,1,1)",
            pa![],
        );
        let policy = db.one("select merge_activation from rp", pa![]).unwrap();
        let activation = policy["merge_activation"].as_str().unwrap();
        let head = "a".repeat(40);
        let base = "b".repeat(40);
        let target = (head.as_str(), base.as_str());
        let key = "steward:update:o/r#1";
        let valid = branch_update_reservation(activation, target, 100);
        let mut wrong_time = valid.clone();
        wrong_time["at"] = json!("100");
        let mut wrong_epoch = valid.clone();
        wrong_epoch["merge_activation"] = Value::Null;
        let mut unknown = valid.clone();
        unknown["status"] = json!("unknown");
        let mut invalid_observed = valid.clone();
        invalid_observed["status"] = json!("observed");
        for invalid in [
            Value::Null,
            json!([]),
            json!({}),
            wrong_time,
            wrong_epoch,
            unknown,
            invalid_observed,
        ] {
            db.ks(key, &invalid);
            assert!(load_branch_update(&db, "o/r", 1).is_err());
            assert!(
                reserve_branch_update(&db, "o/r", 1, activation, true, target, 400_000).is_err()
            );
            let raw =
                db.0.lock()
                    .unwrap()
                    .query_row("select v from kv where k=?", [key], |row| {
                        row.get::<_, String>(0)
                    })
                    .unwrap();
            assert_eq!(raw, invalid.to_string());
        }
        for status in ["attempted", "updated", "error", "blocked"] {
            let legacy = json!({"head":head,"base":base,"at":100,"status":status});
            db.ks(key, &legacy);
            assert_eq!(load_branch_update(&db, "o/r", 1).unwrap(), Some(legacy));
            assert!(!reserve_branch_update(&db, "o/r", 1, activation, true, target, 101).unwrap());
            assert_eq!(
                reserve_branch_update(&db, "o/r", 1, activation, true, target, 400_000).unwrap(),
                status != "attempted"
            );
        }
    }

    #[test]
    fn branch_update_backoff_is_scoped_to_head_and_base() {
        let previous = json!({"head":"h1","base":"b1","at":10_000});
        assert!(update_retry_deferred(&previous, "h1", "b1", 10_001));
        assert!(!update_retry_deferred(&previous, "h2", "b1", 10_001));
        assert!(!update_retry_deferred(&previous, "h1", "b2", 10_001));
        assert!(!update_retry_deferred(&previous, "h1", "b1", 310_000));
        for status in ["attempted", "accepted", "uncertain"] {
            let pending = json!({"head":"h1","base":"b1","at":10_000,"status":status});
            assert!(update_retry_deferred(&pending, "h1", "b1", 310_000));
            assert!(update_retry_deferred(&pending, "h2", "b2", 310_000));
        }
    }

    #[test]
    fn protected_branch_does_not_accept_lint_only_as_test_evidence() {
        let mut e = sample_expected();
        e.mode = MergeMode::Protected;
        e.protection = Some(json!({"required_status_checks":{"contexts":["test-suite"]}}));
        let mut snapshot = sample_final_reads();
        snapshot.branch["protected"] = json!(true);
        snapshot.mode = e.mode;
        snapshot.protection = e.protection.clone();
        snapshot.checks = json!({
            "total_count":1,
            "check_runs":[{
                "name":"lint",
                "status":"completed",
                "conclusion":"success"
            }]
        });
        snapshot.reviews = json!([{
            "state":"APPROVED",
            "commit_id":e.head,
            "user":{"login":"maintainer","type":"User"}
        }]);
        assert!(!final_gate(Ok(snapshot), &e).unwrap());
    }

    #[test]
    fn missing_or_failed_github_api_data_fails_closed() {
        let e = sample_expected();
        assert!(final_gate(Err("GitHub HTTP 503".to_string()), &e).is_err());
        assert!(final_gate(Err("GitHub timeout".to_string()), &e).is_err());

        let mut snapshot = sample_final_reads();
        snapshot.pr = json!({});
        assert!(!final_gate(Ok(snapshot), &e).unwrap());

        let mut snapshot = sample_final_reads();
        snapshot.reviews = json!(null);
        assert!(!final_gate(Ok(snapshot), &e).unwrap());

        let mut snapshot = sample_final_reads();
        snapshot.checks = json!(null);
        assert!(!final_gate(Ok(snapshot), &e).unwrap());

        let mut snapshot = sample_final_reads();
        snapshot.branch = json!({});
        assert!(!final_gate(Ok(snapshot), &e).unwrap());
    }

    #[test]
    fn remote_ci_turning_red_before_merge_blocks_it() {
        let e = sample_expected();
        let mut snapshot = sample_final_reads();
        snapshot.checks = json!({
            "total_count":1,
            "check_runs":[{"status":"completed","conclusion":"failure"}]
        });
        assert!(!final_gate(Ok(snapshot), &e).unwrap());

        let mut snapshot = sample_final_reads();
        snapshot.statuses = json!({
            "state":"failure","statuses":[{"state":"failure"}]
        });
        assert!(!final_gate(Ok(snapshot), &e).unwrap());
    }

    #[test]
    fn concurrent_scans_share_a_per_repo_merge_permit() {
        let a = std::sync::Arc::new(crate::app::App::new(
            crate::db::Db::mem(),
            std::env::temp_dir(),
            47301,
            "apollo-office".into(),
        ));
        a.lv.lock().unwrap().o.man = true;
        assert!(MergePermit::acquire(&a, "croquete1/repo-e2e").is_none());
        a.lv.lock().unwrap().o.man = false;
        let permit = MergePermit::acquire(&a, "croquete1/repo-e2e").unwrap();
        let other = a.clone();
        let denied = std::thread::spawn(move || {
            MergePermit::acquire(&other, "croquete1/repo-e2e").is_none()
        })
        .join()
        .unwrap();
        assert!(denied);
        assert!(MergePermit::acquire(&a, "croquete1/outro-repo").is_some());
        drop(permit);
        assert!(MergePermit::acquire(&a, "croquete1/repo-e2e").is_some());
    }

    #[test]
    fn revalidation_jobs_are_singleton_per_pr_and_head() {
        let db = crate::db::Db::mem();
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            47300,
            "apollo-office".into(),
        ));
        let repo = "croquete1/FixFlow-novo";
        let head = "0123456789012345678901234567890123456789";
        let base = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        a.db.jnew(
            repo,
            1,
            "fix",
            "Correção existente",
            "",
            "done",
            "",
            json!({"author":"codex:gpt-5.6-luna"}),
            Some(42),
            0.0,
        );
        let detail = json!({
            "title":"Corrigir problema",
            "html_url":"https://github.com/croquete1/FixFlow-novo/pull/42",
            "head":{"ref":"fix/repro"},
            "body":"Teste de regressão"
        });
        assert!(!queue_recheck(&a, repo, 42, head, base, &detail));
        a.db.run(
            "insert into rp(full,on_,auto_merge,local_merge) values(?,1,1,0)",
            pa![repo.to_string()],
        );
        assert!(!queue_recheck(&a, repo, 42, head, base, &detail));
        a.db.run("update rp set local_merge=1", pa![]);
        assert!(!queue_recheck(&a, repo, 42, "invalid", base, &detail));
        assert!(!queue_recheck(&a, repo, 42, head, "invalid", &detail));
        for kind in ["review", "rebase"] {
            a.db.run(
                "insert into jobs(repo,pr,kind,st) values(?,42,?,'ready')",
                pa![repo.to_string(), kind.to_string()],
            );
            assert!(!queue_recheck(&a, repo, 42, head, base, &detail));
            a.db.run(
                "update jobs set st='done' where repo=? and pr=42 and kind=?",
                pa![repo.to_string(), kind.to_string()],
            );
        }
        a.db.run("update rp set auto_merge=0", pa![]);
        assert!(!queue_recheck(&a, repo, 42, head, base, &detail));
        a.db.run("update rp set auto_merge=1,on_=0", pa![]);
        assert!(!queue_recheck(&a, repo, 42, head, base, &detail));
        a.db.run("update rp set on_=1", pa![]);
        let update_key = format!("steward:update:{repo}#42");
        let merge_key = format!("steward:merge_attempt:{repo}#42");
        let receipt_key = format!("steward:merged:{repo}#42");
        let pending = json!({
            "head":head,"base":base,"at":100,"status":"uncertain",
            "merge_activation":"a".repeat(32)
        });
        a.db.ks(&update_key, &pending);
        assert!(!admit_recheck(&a.db, repo, 42, head, base, &detail).unwrap());
        assert_eq!(a.db.kg(&update_key), pending);
        a.db.ks(&update_key, &json!({}));
        assert!(admit_recheck(&a.db, repo, 42, head, base, &detail).is_err());
        a.db.run("delete from kv where k=?", pa![update_key]);
        for key in [merge_key, receipt_key] {
            a.db.ks(&key, &json!({}));
            assert!(!admit_recheck(&a.db, repo, 42, head, base, &detail).unwrap());
            a.db.run("delete from kv where k=?", pa![key]);
        }
        a.db.run(
            "insert into watcher_retry(repo,num,head,snapshot,attempts,next_attempt_at,analysis_ticket) values(?,42,?,'t',1,100,'live')",
            pa![repo.to_string(), head.to_string()],
        );
        assert!(!admit_recheck(&a.db, repo, 42, head, base, &detail).unwrap());
        a.db.run("update watcher_retry set analysis_ticket=null", pa![]);
        assert_eq!(
            a.db.n("select count(*) from jobs where kind='mergecheck'", pa![]),
            0
        );
        for fault in [
            "create trigger fail_recheck before insert on jobs when new.kind='mergecheck' begin select raise(ignore); end;",
            "create trigger fail_recheck after insert on jobs when new.kind='mergecheck' begin update jobs set d='{}' where id=new.id; end;",
            "create trigger fail_recheck after insert on jobs when new.kind='mergecheck' begin delete from jobs where id=new.id; end;",
            "create trigger fail_recheck after insert on jobs when new.kind='mergecheck' begin update rp set local_merge=0; end;",
            "create trigger fail_recheck after insert on jobs when new.kind='mergecheck' begin update watcher_retry set analysis_ticket='live'; end;",
            "create trigger fail_recheck after insert on jobs when new.kind='mergecheck' begin insert into kv(k,v) values('steward:merge_attempt:' || new.repo || '#' || new.pr,'{}'); end;",
        ] {
            a.db.0.lock().unwrap().execute_batch(fault).unwrap();
            assert!(admit_recheck(&a.db, repo, 42, head, base, &detail).is_err());
            assert_eq!(
                a.db.n("select count(*) from jobs where kind='mergecheck'", pa![]),
                0
            );
            assert_eq!(a.db.n("select local_merge from rp", pa![]), 1);
            a.db.run("drop trigger fail_recheck", pa![]);
        }
        assert!(queue_recheck(&a, repo, 42, head, base, &detail));
        assert!(!queue_recheck(&a, repo, 42, head, base, &detail));
        assert_eq!(
            a.db.n(
                "select count(*) from jobs where repo=? and kind='mergecheck'",
                pa![repo.to_string()]
            ),
            1
        );
        let job =
            a.db.one("select * from jobs where kind='mergecheck'", pa![])
                .unwrap();
        assert_eq!(job["d"]["expected_head"], head);
        assert_eq!(job["d"]["expected_base"], base);
        let first = job["d"]["merge_activation"].as_str().unwrap();
        assert!(mergecheck_proof_current(&job, first));
        a.db.run("update jobs set st='done' where kind='mergecheck'", pa![]);
        a.db.run("update rp set local_merge=0", pa![]);
        a.db.run("update rp set local_merge=1", pa![]);
        let policy = a.db.one("select merge_activation from rp", pa![]).unwrap();
        let current = policy["merge_activation"].as_str().unwrap();
        assert_ne!(current, first);
        assert!(!mergecheck_proof_current(&job, current));
        assert!(queue_recheck(&a, repo, 42, head, base, &detail));
        assert!(!queue_recheck(&a, repo, 42, head, base, &detail));
    }

    #[test]
    fn local_candidate_rejects_overlaps_failures_and_drafts() {
        let mut pr = json!({
            "number":9,"headRefOid":"0123456789012345678901234567890123456789",
            "isDraft":false,"mergeStateStatus":"CLEAN","reviewDecision":"APPROVED"
        });
        let mut assessment = json!({
            "state":"ci_pendente","overlaps":[],"possible_duplicates":[],"checks":"nao_verificado"
        });
        assert!(local_candidate(&pr, &assessment).is_ok());
        assessment["overlaps"] = json!([12]);
        assert!(local_candidate(&pr, &assessment).is_err());
        assessment["overlaps"] = json!([]);
        assessment["possible_duplicates"] = json!([16]);
        assert!(local_candidate(&pr, &assessment).is_err());
        assessment["possible_duplicates"] = json!([]);
        assessment["checks"] = json!("falhou");
        assert!(local_candidate(&pr, &assessment).is_err());
        assessment["checks"] = json!("nao_verificado");
        pr["reviewDecision"] = json!("CHANGES_REQUESTED");
        assert!(local_candidate(&pr, &assessment).is_err());
        pr["reviewDecision"] = json!("APPROVED");
        pr["isDraft"] = json!(true);
        assert!(local_candidate(&pr, &assessment).is_err());
    }

    #[test]
    fn behind_pr_can_refresh_only_when_content_has_no_known_blocker() {
        let mut pr = json!({
            "number":9,
            "headRefOid":"0123456789012345678901234567890123456789",
            "isDraft":false,
            "mergeStateStatus":"BEHIND",
            "reviewDecision":"APPROVED"
        });
        let mut assessment = json!({
            "overlaps":[],
            "possible_duplicates":[],
            "checks":"aprovado"
        });
        assert_eq!(
            stale_base_candidate(&pr, &assessment).unwrap(),
            (9, "0123456789012345678901234567890123456789".to_string())
        );

        pr["mergeStateStatus"] = json!("DIRTY");
        assert!(stale_base_candidate(&pr, &assessment).is_err());
        pr["mergeStateStatus"] = json!("BEHIND");
        assessment["overlaps"] = json!([10]);
        assert!(stale_base_candidate(&pr, &assessment).is_err());
        assessment["overlaps"] = json!([]);
        assessment["checks"] = json!("falhou");
        assert!(stale_base_candidate(&pr, &assessment).is_err());
        assessment["checks"] = json!("aprovado");
        pr["reviewDecision"] = json!("CHANGES_REQUESTED");
        assert!(stale_base_candidate(&pr, &assessment).is_err());
        pr["reviewDecision"] = json!("APPROVED");
        assessment["possible_duplicates"] = json!([11]);
        assert!(stale_base_candidate(&pr, &assessment).is_err());
    }

    #[test]
    fn final_local_proof_rejects_removed_or_revoked_evidence() {
        let db = crate::db::Db::mem();
        db.run(
            "insert into rp(full,on_,auto_merge,local_merge,ci) values('o/r',1,1,1,'cargo test')",
            pa![],
        );
        let policy = db.one("select merge_activation from rp", pa![]).unwrap();
        let activation = policy["merge_activation"].as_str().unwrap();
        let head = "a".repeat(40);
        let base = "b".repeat(40);
        let tree = "c".repeat(40);
        let data = json!({
            "merge_activation":activation,"base":base,"published_sha":head,
            "ci_tree":tree,"publish_tree":tree,"author":"author",
            "ci_evidence":{"exit":0,"command":"cargo test","candidate":head},
            "ci_verified_at":100,"last_review":{"model":"reviewer","t":101,"verdict":{"ok":true}}
        });
        let id = db.jnew(
            "o/r",
            1,
            "mergecheck",
            "PR",
            "url",
            "done",
            "",
            data.clone(),
            Some(1),
            -5.0,
        );
        let check = || current_local_proof(&db, "o/r", 1, activation, &head, &base, &tree);
        assert!(check().unwrap());
        db.run("update jobs set st='drop' where id=?", pa![id]);
        assert!(!check().unwrap());
        db.run("update jobs set st='done',d='{}' where id=?", pa![id]);
        assert!(!check().unwrap());
        db.run("update jobs set d=? where id=?", pa![data.to_string(), id]);
        assert!(check().unwrap());
        db.run("update rp set local_merge=0", pa![]);
        db.run("update rp set local_merge=1", pa![]);
        assert!(!check().unwrap());
        let policy = db.one("select merge_activation from rp", pa![]).unwrap();
        let current = policy["merge_activation"].as_str().unwrap();
        assert!(!current_local_proof(&db, "o/r", 1, current, &head, &base, &tree).unwrap());
        db.run("delete from jobs where id=?", pa![id]);
        assert!(!current_local_proof(&db, "o/r", 1, current, &head, &base, &tree).unwrap());
    }

    #[test]
    fn local_proof_requires_same_published_sha_base_tree_and_independent_review() {
        let sha = "0123456789012345678901234567890123456789";
        let base = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let tree = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let ci = "npm test && npm run build";
        let mut job = json!({
            "st":"done","kind":"fix",
            "d":{
                "base":base,"published_sha":sha,"ci_tree":tree,"publish_tree":tree,
                "author":"codex:luna",
                "ci_evidence":{"exit":0,"command":ci,"candidate":sha},
                "ci_verified_at":200,
                "last_review":{"model":"codex:sol","t":201,"verdict":{"ok":true}}
            }
        });
        assert!(local_proof(&job, sha, base, tree, ci));
        let wrong_head = "ffffffffffffffffffffffffffffffffffffffff";
        job["d"]["ci_evidence"]["candidate"] = json!(wrong_head);
        assert!(!local_proof(&job, sha, base, tree, ci));
        job["d"]["ci_evidence"]["candidate"] = json!(sha);
        job["d"]["ci_evidence"]
            .as_object_mut()
            .unwrap()
            .remove("candidate");
        assert!(!local_proof(&job, sha, base, tree, ci));
        job["d"]["ci_evidence"]["candidate"] = json!(sha);
        job["d"]["published_sha"] = json!("ffffffffffffffffffffffffffffffffffffffff");
        assert!(!local_proof(&job, sha, base, tree, ci));
        job["d"]["published_sha"] = json!(sha);
        job["d"]["publish_tree"] = json!("ffffffffffffffffffffffffffffffffffffffff");
        assert!(!local_proof(&job, sha, base, tree, ci));
        job["d"]["publish_tree"] = json!(tree);
        job["d"]["last_review"]["model"] = json!("codex:luna");
        assert!(!local_proof(&job, sha, base, tree, ci));
        job["d"]["last_review"]["model"] = json!("codex:sol");
        job["d"]["ci_evidence"]["exit"] = json!(1);
        assert!(!local_proof(&job, sha, base, tree, ci));
        job["d"]["ci_evidence"]["exit"] = json!(0);
        job["d"]["last_review"]["verdict"]["ok"] = json!(false);
        assert!(!local_proof(&job, sha, base, tree, ci));
        job["d"]["last_review"]["verdict"]["ok"] = json!(true);
        assert!(!local_proof(&job, sha, "different-base", tree, ci));
        assert!(!local_proof(&job, sha, base, tree, "different-ci"));
    }

    #[test]
    fn local_mode_requires_remote_checks_clear_and_no_change_requests() {
        let empty = json!({"total_count":0,"check_runs":[]});
        let statuses = json!({"statuses":[]});
        assert!(remote_checks_clean(&empty, &statuses));
        assert!(!remote_checks_clean(
            &json!({
                "total_count":1,"check_runs":[{
                    "name":"CodeRabbit","status":"completed","conclusion":"failure"
                }]
            }),
            &statuses
        ));
        assert!(!remote_checks_clean(
            &json!({
                "total_count":1,"check_runs":[{
                    "name":"CodeRabbit","status":"in_progress","conclusion":null
                }]
            }),
            &statuses
        ));
        let sha = "0123456789012345678901234567890123456789";
        assert!(no_outstanding_reviews(&json!([]), sha));
        assert!(!no_outstanding_reviews(
            &json!([{"state":"CHANGES_REQUESTED"}]),
            sha
        ));
        let requested = json!({"state":"CHANGES_REQUESTED","commit_id":sha,
            "user":{"login":"bot"},"submitted_at":"2026-11-09T13:00:00Z"});
        let approved = json!({"state":"APPROVED","commit_id":sha,
            "user":{"login":"bot"},"submitted_at":"2026-11-09T14:00:00Z"});
        assert!(no_outstanding_reviews(&json!([requested, approved]), sha));
    }

    #[test]
    fn never_merge_draft_conflict_or_missing_review() {
        let mut p = json!({
            "number": 9,"headRefOid":"0123456789012345678901234567890123456789",
            "isDraft":false,"mergeStateStatus":"CLEAN","reviewDecision":"APPROVED"
        });
        let assessed = json!({"state":"revisao_final_necessaria"});
        assert!(candidate(&p, &assessed).is_ok());
        p["isDraft"] = json!(true);
        assert!(candidate(&p, &assessed).is_err());
        p["isDraft"] = json!(false);
        p["mergeStateStatus"] = json!("DIRTY");
        assert!(candidate(&p, &assessed).is_err());
        p["mergeStateStatus"] = json!("CLEAN");
        p["reviewDecision"] = json!("REVIEW_REQUIRED");
        assert!(candidate(&p, &assessed).is_err());
    }

    #[test]
    fn sensitive_changes_are_not_eligible() {
        for path in [
            ".github/workflows/ci.yml",
            "shared/money.ts",
            "server/routes/billing.ts",
            "src/views/treasury/TreasuryForm.tsx",
            "supabase/schema.sql",
            "src/services/permissions.ts",
        ] {
            assert!(!allowed_file(path), "{path}");
        }
        assert!(allowed_file("src/components/Modal.tsx"));
    }

    #[test]
    fn requires_external_review_at_final_sha() {
        let head = "0123456789012345678901234567890123456789";
        let good = json!([{
            "state":"APPROVED","commit_id":head,
            "user":{"login":"reviewer","type":"User"}
        }]);
        assert!(reviewed(&good, "author", head));
        assert!(!reviewed(&good, "reviewer", head));
        assert!(!reviewed(
            &good,
            "author",
            "ffffffffffffffffffffffffffffffffffffffff"
        ));
        let changed = json!([{
            "state":"APPROVED","commit_id":head,
            "user":{"login":"reviewer","type":"User"}
        },{
            "state":"CHANGES_REQUESTED","commit_id":head,
            "user":{"login":"other","type":"User"}
        }]);
        assert!(!reviewed(&changed, "author", head));
    }

    #[test]
    fn bot_approval_is_not_independent_human_review() {
        let head = "0123456789012345678901234567890123456789";
        let bot = json!([{
            "state":"APPROVED","commit_id":head,
            "user":{"login":"coderabbitai[bot]","type":"Bot"}
        }]);
        assert!(!reviewed(&bot, "author", head));
    }

    #[test]
    fn review_gate_rejects_unknown_identity_and_ambiguous_withdrawal() {
        let head = "a".repeat(40);
        let approval = json!({
            "state":"APPROVED","commit_id":head,
            "user":{"login":"maintainer","type":"User"}
        });
        assert!(reviewed(&json!([approval]), "author", &head));
        for user in [
            json!({"login":"maintainer"}),
            json!({"login":"maintainer","type":"Organization"}),
            json!({"login":"","type":"User"}),
            json!({"login":" ","type":"User"}),
            json!({"login":"maintainer[BOT]","type":"User"}),
        ] {
            let mut row = approval.clone();
            row["user"] = user;
            assert!(!reviewed(&json!([row]), "author", &head));
        }
        assert!(!reviewed(&json!([approval]), "", &head));
        for state in [Value::Null, json!("UNKNOWN")] {
            let rows = json!([approval, {"state":state}]);
            assert!(!reviewed(&rows, "author", &head));
            assert!(!no_outstanding_reviews(&rows, &head));
        }

        let request = json!({"state":"CHANGES_REQUESTED","commit_id":head,
            "user":{"login":"maintainer"},"submitted_at":"2026-11-09T13:00:00Z"});
        let later = json!({"state":"APPROVED","commit_id":head,
            "user":{"login":"maintainer"},"submitted_at":"2026-11-09T14:00:00Z"});
        assert!(no_outstanding_reviews(&json!([request, later]), &head));
        for (field, value) in [
            ("state", json!("DISMISSED")),
            ("submitted_at", json!("invalid")),
            ("submitted_at", json!("2026-11-09T14:00:00+02:00")),
            ("submitted_at", json!("2026-11-09T13:00:00Z")),
            ("commit_id", json!("b".repeat(40))),
            ("user", json!({"login":"someone-else"})),
        ] {
            let mut row = later.clone();
            row[field] = value;
            assert!(!no_outstanding_reviews(&json!([request, row]), &head));
        }
        let mut dismissed = request.clone();
        dismissed["state"] = json!("DISMISSED");
        assert!(no_outstanding_reviews(&json!([dismissed]), &head));
    }

    #[test]
    fn missing_or_failed_checks_never_pass() {
        let status = json!({"statuses":[]});
        assert!(!ci_verified(
            &json!({"total_count":0,"check_runs":[]}),
            &status
        ));
        assert!(!ci_verified(
            &json!({"total_count":1,"check_runs":[{"status":"completed","conclusion":"failure"}]}),
            &status
        ));
        assert!(!ci_verified(
            &json!({"total_count":1,"check_runs":[{
                "name":"CodeRabbit","status":"completed","conclusion":"success",
                "app":{"slug":"coderabbitai"}
            }]}),
            &status
        ));
        assert!(ci_verified(
            &json!({"total_count":1,"check_runs":[{
                "name":"test-suite","status":"completed","conclusion":"success",
                "app":{"slug":"ci-service"}
            }]}),
            &status
        ));
    }
}

#[cfg(test)]
mod thread_pagination_tests {
    use super::*;

    fn page(start: u64, end: u64, total: u64, next: bool, cursor: &str) -> Value {
        json!({"totalCount":total,"nodes":(start..end).map(|n| json!({"id":n.to_string(),"isResolved":true})).collect::<Vec<_>>(),
            "pageInfo":{"hasNextPage":next,"endCursor":cursor}})
    }

    #[test]
    fn resolved_threads_can_span_multiple_pages() {
        let mut scan = ThreadScan::default();
        assert_eq!(
            scan.accept(&page(0, 100, 101, true, "next")),
            Ok(Some("next".into()))
        );
        assert_eq!(scan.accept(&page(100, 101, 101, false, "end")), Ok(None));
    }

    #[test]
    fn unresolved_duplicate_or_incomplete_threads_block_merge() {
        let mut scan = ThreadScan::default();
        scan.accept(&page(0, 100, 101, true, "next")).unwrap();
        let mut unresolved = page(100, 101, 101, false, "end");
        unresolved["nodes"][0]["isResolved"] = json!(false);
        assert!(scan.accept(&unresolved).is_err());
        assert!(scan.accept(&page(99, 100, 101, false, "end")).is_err());
        assert!(ThreadScan::default()
            .accept(&page(0, 1, 2, false, "end"))
            .is_err());
        assert!(ThreadScan::default().accept(&json!({})).is_err());
    }
}

#[cfg(test)]
mod complete_inventory_tests {
    use super::*;
    #[test]
    fn checks_and_reviews_beyond_first_page_still_enforce_every_gate() {
        let head = "a".repeat(40);
        let mut checks = json!({"total_count":101,"check_runs":(1..=101).map(|id|json!({"id":id,"name":"test-suite","app":{"slug":"ci-service"},"status":"completed","conclusion":"success"})).collect::<Vec<_>>()});
        let status = json!({"statuses":[]});
        assert!(ci_verified(&checks, &status));
        checks["check_runs"][100]["conclusion"] = json!("failure");
        assert!(!ci_verified(&checks, &status));
        let mut reviews=json!((1..=101).map(|id|json!({"id":id,"state":"APPROVED","commit_id":head,"user":{"login":"maintainer","type":"User"}})).collect::<Vec<_>>());
        assert!(reviewed(&reviews, "author", &head));
        reviews[100]["state"] = json!("CHANGES_REQUESTED");
        assert!(!reviewed(&reviews, "author", &head));
    }
    #[test]
    fn merge_file_inventory_rejects_incomplete_or_duplicate_rows() {
        let file = json!({"filename":"src/ui.ts","status":"modified"});
        let missing = json!({"filename":"src/ui.ts"});
        let unknown = json!({"filename":"src/ui.ts","status":"unknown"});
        let empty = json!({"filename":"","status":"modified"});
        assert!(safe_file_inventory(&json!([file.clone()]), 1));
        assert!(!safe_file_inventory(&json!([file.clone(), file]), 2));
        assert!(!safe_file_inventory(&json!([missing]), 1));
        assert!(!safe_file_inventory(&json!([unknown]), 1));
        assert!(!safe_file_inventory(&json!([empty]), 1));
    }

    #[test]
    fn renamed_sensitive_file_still_blocks_merge() {
        assert!(!safe_changed_file(
            &json!({"filename":"src/ui.ts","previous_filename":"src/auth.ts","status":"renamed"})
        ));
        assert!(!safe_changed_file(
            &json!({"filename":"src/ui.ts","status":"renamed"})
        ));
        assert!(safe_changed_file(
            &json!({"filename":"src/ui.ts","previous_filename":"src/view.ts","status":"renamed"})
        ));
    }
}
