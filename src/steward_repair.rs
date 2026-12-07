//! Encaminhamento conservador de revisões pendentes para o Fixer existente.
//! Não publica, fecha nem integra PRs. Desligado por omissão em cada repositório.
use crate::app::Ax;
use crate::db::now;
use crate::pa;
use crate::sh::{apip_unique, ghj};
use serde_json::{json, Value};

const ALLOWED_REVIEWERS: &[&str] = &["OWNER", "MEMBER", "COLLABORATOR"];

// Compare actual instants, not RFC3339 strings (offsets and fractional
// seconds can sort differently). Ambiguous revocations block automation.
fn review_time(review: &Value) -> Option<chrono::DateTime<chrono::FixedOffset>> {
    chrono::DateTime::parse_from_rfc3339(review["submitted_at"].as_str()?).ok()
}

fn actionable_request(
    reviews: &[Value],
    comments: &[Value],
    head: &str,
    author: &str,
) -> Option<(i64, String, i64)> {
    // Incomplete identity on a potentially eligible request must not
    // silently authorize an older request from the same maintainer.
    for review in reviews.iter().filter(|r| {
        r["state"] == "CHANGES_REQUESTED"
            && r["commit_id"] == head
            && ALLOWED_REVIEWERS.contains(&r["author_association"].as_str().unwrap_or(""))
    }) {
        let user = &review["user"];
        if user["type"] == "Bot" {
            continue;
        }
        if user["type"] != "User"
            || !user["id"].as_i64().is_some_and(|id| id > 0)
            || user["login"].as_str().is_none_or(str::is_empty)
        {
            return None;
        }
    }
    let mut requests = reviews
        .iter()
        .filter(|r| r["state"] == "CHANGES_REQUESTED" && r["commit_id"] == head)
        .filter(|r| ALLOWED_REVIEWERS.contains(&r["author_association"].as_str().unwrap_or("")))
        .filter(|r| {
            let user = r["user"]["login"].as_str().unwrap_or("");
            !user.is_empty()
                && !user.eq_ignore_ascii_case(author)
                && r["user"]["type"] == "User"
                && r["user"]["id"].as_i64().is_some_and(|id| id > 0)
                && !user.to_ascii_lowercase().ends_with("[bot]")
        })
        // A malformed eligible request might supersede a valid older one.
        // Reject ambiguous chronology rather than silently dropping it.
        .map(|r| Some((r, review_time(r)?)))
        .collect::<Option<Vec<_>>>()?;
    // Não reutilizar uma objeção se o mesmo revisor a aprovou/revogou depois.
    requests.retain(|(r, at)| {
        let reviewer = r["user"]["login"].as_str().unwrap_or("");
        !reviews.iter().any(|other| {
            (other["user"]["id"] == r["user"]["id"]
                || other["user"]["login"]
                    .as_str()
                    .is_some_and(|login| login.eq_ignore_ascii_case(reviewer)))
                && (other["state"] == "APPROVED" || other["state"] == "DISMISSED")
                && review_time(other).is_none_or(|other_at| other_at >= *at)
        })
    });
    requests.sort_by_key(|(_, at)| *at);
    let (last, at) = requests.pop()?;
    if requests.last().is_some_and(|(_, other_at)| *other_at == at) {
        return None;
    }
    let id = last["id"].as_i64().filter(|id| *id > 0)?;
    let since = at.timestamp_millis();
    let reviewer = last["user"]["login"].as_str()?;
    let mut parts = Vec::new();
    if let Some(body) = last["body"].as_str().filter(|s| !s.trim().is_empty()) {
        parts.push(body.trim().to_string());
    }
    for c in comments
        .iter()
        .filter(|c| c["pull_request_review_id"].as_i64() == Some(id))
    {
        // An inline comment must belong to the same human account.
        if c["user"]["id"] != last["user"]["id"]
            || c["user"]["type"] != "User"
            || !c["user"]["login"]
                .as_str()
                .is_some_and(|login| login.eq_ignore_ascii_case(reviewer))
        {
            return None;
        }
        if let Some(body) = c["body"].as_str().filter(|s| !s.trim().is_empty()) {
            let path = c["path"].as_str().unwrap_or("ficheiro");
            parts.push(format!("{path}: {}", body.trim()));
        }
    }
    if parts.is_empty() {
        return None;
    }
    let request = parts.join("\n\n");
    // The Guard inspects at most 3500 bytes. Never authorize a prefix and
    // forward a longer review, even when it came from a maintainer.
    if request.len() > 3500 {
        return None;
    }
    Some((id, request, since))
}

fn permission_matches_reviewer(permission: &Value, reviewer: &Value) -> bool {
    reviewer["id"].as_i64().is_some_and(|id| id > 0)
        && permission["user"]["id"] == reviewer["id"]
        && permission["user"]["type"] == "User"
        && permission["user"]["login"]
            .as_str()
            .zip(reviewer["login"].as_str())
            .is_some_and(|(actual, expected)| actual.eq_ignore_ascii_case(expected))
        && matches!(
            permission["permission"].as_str(),
            Some("admin" | "write" | "maintain")
        )
}

fn reviewer_login(reviewer: &Value) -> Option<&str> {
    reviewer["login"].as_str().filter(|login| {
        !login.is_empty()
            && login
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    })
}

async fn reviewer_still_authorized(
    repo: &str,
    reviews: &[Value],
    rid: i64,
) -> Result<bool, String> {
    let Some(review) = reviews.iter().find(|r| r["id"].as_i64() == Some(rid)) else {
        return Ok(false);
    };
    let reviewer = &review["user"];
    let Some(login) = reviewer_login(reviewer) else {
        return Ok(false);
    };
    let permission = ghj(
        &[
            "api",
            &format!("repos/{repo}/collaborators/{login}/permission"),
        ],
        45,
    )
    .await?;
    Ok(permission_matches_reviewer(&permission, reviewer))
}

fn eligible(pr: &Value, assessed: &Value) -> bool {
    pr["reviewDecision"] == "CHANGES_REQUESTED"
        && pr["isDraft"] == false
        && assessed["state"] == "revisao_pendente"
        && assessed["overlaps"].as_array().is_some_and(Vec::is_empty)
        && assessed["possible_duplicates"]
            .as_array()
            .is_some_and(Vec::is_empty)
}

// Admission, authorization and durable deduplication share one write transaction.
fn admit_review(
    db: &crate::db::Db,
    scope: (&str, i64, &str),
    review: (i64, i64),
    title: &str,
    url: &str,
    body: &Value,
) -> rusqlite::Result<bool> {
    let (repo, number, head) = scope;
    let (rid, since) = review;
    if !crate::db::valid_git_sha(head)
        || body["source_head"] != head
        || body["steward_head"] != head
    {
        return Err(rusqlite::Error::InvalidQuery);
    }
    let updated = body["source_updated_at"]
        .as_str()
        .filter(|value| chrono::DateTime::parse_from_rfc3339(value).is_ok())
        .ok_or(rusqlite::Error::InvalidQuery)?;
    let base_sha = body["steward_base_sha"]
        .as_str()
        .filter(|value| crate::db::valid_git_sha(value))
        .ok_or(rusqlite::Error::InvalidQuery)?;
    let base_ref = body["steward_base_ref"]
        .as_str()
        .filter(|value| !value.trim().is_empty())
        .ok_or(rusqlite::Error::InvalidQuery)?;
    let key = format!("steward:repair:{repo}#{number}:{head}:{rid}");
    let activation = body["steward_activation"]
        .as_str()
        .filter(|token| token.len() == 32 && token.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or(rusqlite::Error::InvalidQuery)?;
    let mut connection = db.0.lock().unwrap();
    let tx = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let eligible: bool = tx.query_row(
        "select exists(select 1 from rp where full=?1 and on_=1 and steward_repair=1 and steward_activation=?7)
         and exists(select 1 from prs where repo=?1 and num=?2 and st='open'
           and upd=?8 and json_extract(d,'$.watcher_head')=?4
           and json_extract(d,'$.watcher_base_sha')=?9 and json_extract(d,'$.base')=?10)
         and exists(select 1 from kv,json_each(kv.v,'$.prs') p where kv.k=?3
           and json_extract(p.value,'$.number')=?2
           and json_extract(p.value,'$.head_sha')=?4
           and json_extract(p.value,'$.updated_at')=?8
           and json_extract(p.value,'$.base_sha')=?9 and json_extract(p.value,'$.base')=?10
           and json_extract(p.value,'$.state')='revisao_pendente'
           and json_type(p.value,'$.overlaps')='array' and json_array_length(p.value,'$.overlaps')=0
           and json_type(p.value,'$.possible_duplicates')='array' and json_array_length(p.value,'$.possible_duplicates')=0)
         and not exists(select 1 from kv where k=?5)
         and not exists(select 1 from jobs where repo=?1 and pr=?2
           and ((kind in ('review','rebase','mergecheck') and st not in ('done','drop'))
                or (kind='review' and t0>=?6)))",
        rusqlite::params![repo, number, format!("steward:{repo}"), head, key, since, activation, updated, base_sha, base_ref],
        |row| row.get(0),
    )?;
    let blocked = || crate::db::Db::pr_operation_blocks_job(&tx, repo, number);
    if !eligible || blocked()? {
        return Ok(false);
    }
    let at = now();
    let why = format!("Revisão humana #{rid} no HEAD atual");
    let data = body.to_string();
    let receipt = json!({"at":at,"review_id":rid,"head":head}).to_string();
    let inserted = tx.execute(
        "insert into jobs(repo,num,kind,title,url,st,why,d,pr,prio,t0,t1)
         values(?,?,'review',?,?,'ready',?,?,?,-1.0,?,?)",
        rusqlite::params![repo, number, title, url, why, data, number, at, at],
    )?;
    if inserted != 1 {
        return Err(rusqlite::Error::InvalidQuery);
    }
    let job = tx.last_insert_rowid();
    let recorded = tx.execute(
        "insert into kv(k,v) values(?,?)",
        rusqlite::params![key, receipt],
    )?;
    // Read both writes after the last statement: a trigger can ignore a
    // write, mutate the receipt or change the previously inserted job.
    let retained: bool = tx.query_row(
        "select exists(select 1 from jobs where id=?1 and repo=?2 and num=?3 and pr=?3
           and kind='review' and st='ready' and title=?4 and url=?5 and why=?6
           and d=?7 and prio=-1.0 and t0=?8 and t1=?8)
         and exists(select 1 from kv where k=?9 and v=?10)
         and exists(select 1 from rp where full=?2 and on_=1 and steward_repair=1
           and steward_activation=?11)
         and exists(select 1 from prs where repo=?2 and num=?3 and st='open'
           and upd=?12 and json_extract(d,'$.watcher_head')=?13
           and json_extract(d,'$.watcher_base_sha')=?14 and json_extract(d,'$.base')=?15)
         and exists(select 1 from kv,json_each(kv.v,'$.prs') p where kv.k=?16
           and json_extract(p.value,'$.number')=?3
           and json_extract(p.value,'$.head_sha')=?13
           and json_extract(p.value,'$.updated_at')=?12
           and json_extract(p.value,'$.base_sha')=?14 and json_extract(p.value,'$.base')=?15
           and json_extract(p.value,'$.state')='revisao_pendente'
           and json_type(p.value,'$.overlaps')='array' and json_array_length(p.value,'$.overlaps')=0
           and json_type(p.value,'$.possible_duplicates')='array' and json_array_length(p.value,'$.possible_duplicates')=0)",
        rusqlite::params![job, repo, number, title, url, why, data, at, key, receipt, activation, updated, head, base_sha, base_ref, format!("steward:{repo}")],
        |row| row.get(0),
    )?;
    if recorded != 1 || !retained || blocked()? {
        return Err(rusqlite::Error::InvalidQuery);
    }
    tx.commit()?;
    crate::app::chg();
    Ok(true)
}

// Both remote observations must identify the exact inventoried PR and base.
fn repair_snapshot_matches(listed: &Value, detail: &Value, number: i64) -> bool {
    number > 0
        && listed["number"] == number
        && detail["number"] == number
        && listed["headRefOid"]
            .as_str()
            .is_some_and(crate::db::valid_git_sha)
        && listed["baseRefOid"]
            .as_str()
            .is_some_and(crate::db::valid_git_sha)
        && listed["baseRefName"]
            .as_str()
            .is_some_and(|name| !name.trim().is_empty())
        && listed["updatedAt"]
            .as_str()
            .is_some_and(|at| chrono::DateTime::parse_from_rfc3339(at).is_ok())
        && detail["head"]["sha"] == listed["headRefOid"]
        && detail["base"]["sha"] == listed["baseRefOid"]
        && detail["base"]["ref"] == listed["baseRefName"]
        && detail["updated_at"] == listed["updatedAt"]
}

async fn enqueue(
    a: &Ax,
    repo: &str,
    pr: &Value,
    assessed: &Value,
    me: &str,
) -> Result<bool, String> {
    if !eligible(pr, assessed) || a.hold("watcher") {
        return Ok(false);
    }
    let Some(number) = pr["number"].as_i64().filter(|n| *n > 0) else {
        return Ok(false);
    };
    let tracked =
        a.db.try_all(
            "select st,d from prs where repo=? and num=?",
            pa![repo.to_string(), number],
        )
        .map_err(|error| format!("tracked PR unavailable for {repo}#{number}: {error}"))?;
    let Some(tracked) = tracked.into_iter().next() else {
        return Ok(false); // Não alterar PRs que o ApolloOffice não criou/acompanha.
    };
    if tracked["st"] != "open" {
        return Ok(false);
    }
    let policy =
        a.db.try_all(
            "select steward_activation from rp where full=? and on_=1 and steward_repair=1",
            pa![repo.to_string()],
        )
        .map_err(|error| error.to_string())?;
    let Some(activation) = policy
        .first()
        .and_then(|row| row["steward_activation"].as_str())
    else {
        return Ok(false);
    };
    let detail = ghj(&["api", &format!("repos/{repo}/pulls/{number}")], 45).await?;
    let Some(head) = detail["head"]["sha"].as_str() else {
        return Ok(false);
    };
    let branch = detail["head"]["ref"].as_str().unwrap_or("");
    let owner = detail["head"]["repo"]["owner"]["login"]
        .as_str()
        .unwrap_or("");
    if !repair_snapshot_matches(pr, &detail, number)
        || detail["user"]["login"].as_str() != Some(me)
        || detail["base"]["repo"]["full_name"] != repo
        || detail["state"] != "open"
        || detail["draft"] != false
        || detail["head"]["repo"]["full_name"] != repo
        || !owner.eq_ignore_ascii_case(me)
        || branch.is_empty()
        || !branch
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'/' | b'-' | b'_' | b'.'))
    {
        return Ok(false);
    }
    let reviews = apip_unique(&format!("repos/{repo}/pulls/{number}/reviews?per_page=100")).await?;
    let comments = apip_unique(&format!(
        "repos/{repo}/pulls/{number}/comments?per_page=100"
    ))
    .await?;
    let Some((rid, request, since)) = actionable_request(&reviews, &comments, head, me) else {
        return Ok(false);
    };
    if !reviewer_still_authorized(repo, &reviews, rid).await? {
        return Ok(false);
    }
    let key = format!("steward:repair:{repo}#{number}:{head}:{rid}");
    // A failed read is not "not yet repaired": stop before the paid Guard.
    match a.db.try_kg(&key) {
        Ok(None) | Ok(Some(Value::Null)) => {}
        Ok(Some(_)) => return Ok(false),
        Err(error) => {
            return Err(format!(
                "repair receipt unavailable for {repo}#{number}: {error}"
            ))
        }
    }
    let id = format!("review:{repo}#{number}:{rid}");
    let verdict = crate::wk::guard_repo(a, vec![(id.clone(), request.clone())], "watcher", repo)
        .await
        .map_err(|e| crate::wk::errm(&e))?;
    if verdict[&id]["inj"] != false {
        return Ok(false); // Guard sem parecer explícito = bloqueio.
    }
    if a.hold("watcher") {
        return Ok(false);
    }
    // Re-read review evidence: a review can be edited or dismissed without
    // changing the commit SHA. A previous Guard verdict is not transferable.
    let current_reviews =
        apip_unique(&format!("repos/{repo}/pulls/{number}/reviews?per_page=100")).await?;
    let current_comments = apip_unique(&format!(
        "repos/{repo}/pulls/{number}/comments?per_page=100"
    ))
    .await?;
    if actionable_request(&current_reviews, &current_comments, head, me)
        != Some((rid, request.clone(), since))
    {
        return Ok(false);
    }
    if !reviewer_still_authorized(repo, &current_reviews, rid).await? {
        return Ok(false);
    }
    let fresh = ghj(&["api", &format!("repos/{repo}/pulls/{number}")], 45).await?;
    if !repair_snapshot_matches(pr, &fresh, number)
        || fresh["state"] != "open"
        || fresh["draft"] != false
        || fresh["head"]["ref"] != branch
        || fresh["head"]["repo"]["full_name"] != repo
        || fresh["base"]["repo"]["full_name"] != repo
        || fresh["user"]["login"].as_str() != Some(me)
        || a.hold("watcher")
    {
        return Ok(false);
    }
    let title = detail["title"].as_str().unwrap_or("Revisão pendente");
    let url = detail["html_url"].as_str().unwrap_or("");
    let test_cmd = tracked["d"]["test_cmd"].as_str().unwrap_or("");
    let body = json!({
        "change": request,
        "comment": format!("Revisão #{rid} em {repo}#{number}:\n{request}"),
        "branch": branch,
        "head": repo,
        "test_cmd": test_cmd,
        "steward_review_id": rid,
        "steward_activation": activation,
        "steward_head": head,
        "source_head": head,
        "source_updated_at": detail["updated_at"],
        "steward_base_sha": detail["base"]["sha"],
        "steward_base_ref": detail["base"]["ref"]
    });
    let inserted = admit_review(&a.db, (repo, number, head), (rid, since), title, url, &body)
        .map_err(|error| error.to_string())?;
    if inserted {
        a.say(
            "watcher",
            &format!("{repo}#{number}: revisão humana encaminhada para o Fixer"),
            None,
        );
    }
    Ok(inserted)
}

/// Encaminha no máximo uma revisão por repositório e sincronização.
pub async fn run(a: &Ax, repo: &str, listed: &[Value], assessed: &[Value]) {
    if a.hold("watcher") {
        return;
    }
    match a.db.try_n(
        "select coalesce((select steward_repair from rp where full=? and on_=1),0)",
        pa![repo.to_string()],
    ) {
        Ok(1) => {}
        Ok(_) => return,
        Err(error) => {
            crate::steward::record_diagnostic(
                a,
                &format!("steward:repair_error:{repo}"),
                &json!({"at":now(),"error":format!("política steward_repair indisponível: {error}")}),
            );
            return;
        }
    }
    let me = crate::gh::login(a).await;
    if me.is_empty() {
        return;
    }
    for (pr, status) in listed.iter().zip(assessed.iter()) {
        if !eligible(pr, status) {
            continue;
        }
        match enqueue(a, repo, pr, status, &me).await {
            Ok(true) => break,
            Ok(false) => {}
            Err(error) => {
                crate::steward::record_diagnostic(
                    a,
                    &format!("steward:repair_error:{repo}"),
                    &json!({"at":now(),"pr":pr["number"],"error":crate::sh::head(&error,500)}),
                );
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn repair_policy_read_failure_is_diagnosed_before_github() {
        let a = std::sync::Arc::new(crate::app::App::new(
            crate::db::Db::mem(),
            std::env::temp_dir(),
            1,
            "x".into(),
        ));
        a.db.0
            .lock()
            .unwrap()
            .execute_batch("alter table rp rename to unavailable_rp")
            .unwrap();
        run(&a, "o/r", &[], &[]).await;
        let error = a.db.try_kg("steward:repair_error:o/r").unwrap().unwrap();
        assert!(error["error"]
            .as_str()
            .is_some_and(|text| text.contains("steward_repair indisponível")));
    }

    #[test]
    fn denies_draft_overlaps_and_unrequested_changes() {
        let mut pr = json!({"isDraft":false,"reviewDecision":"CHANGES_REQUESTED"});
        let mut assessment =
            json!({"state":"revisao_pendente","overlaps":[],"possible_duplicates":[]});
        assert!(eligible(&pr, &assessment));
        pr["isDraft"] = json!(true);
        assert!(!eligible(&pr, &assessment));
        pr["isDraft"] = json!(false);
        assessment["overlaps"] = json!([7]);
        assert!(!eligible(&pr, &assessment));
        assessment["overlaps"] = json!([]);
        pr["reviewDecision"] = json!("APPROVED");
        assert!(!eligible(&pr, &assessment));
    }

    #[test]
    fn only_maintainer_requests_on_current_head_are_actionable() {
        let head = "0123456789012345678901234567890123456789";
        let review = json!({"id":91,"state":"CHANGES_REQUESTED","commit_id":head,
            "submitted_at":"2026-11-09T12:00:00Z","author_association":"COLLABORATOR",
            "user":{"login":"reviewer","type":"User","id":11},"body":"Rever tratamento de null"});
        let comments = json!([{"pull_request_review_id":91,"user":{"login":"reviewer","type":"User","id":11},
            "path":"src/form.ts","body":"Adicionar teste de regressão"}]);
        let req = actionable_request(
            std::slice::from_ref(&review),
            comments.as_array().unwrap(),
            head,
            "author",
        );
        assert!(req.as_ref().is_some_and(|(id, text, _)| *id == 91
            && text.contains("null")
            && text.contains("src/form.ts")));
        assert!(actionable_request(std::slice::from_ref(&review), &[], head, "reviewer").is_none());
        assert!(
            actionable_request(std::slice::from_ref(&review), &[], "outro-head", "author")
                .is_none()
        );
        let mut outsider = review.clone();
        outsider["author_association"] = json!("NONE");
        assert!(actionable_request(&[outsider], &[], head, "author").is_none());
        let mut newer = review.clone();
        newer["state"] = json!("APPROVED");
        newer["submitted_at"] = json!("2026-11-09T13:00:00Z");
        assert!(
            actionable_request(&[review, newer], &[], head, "author").is_none(),
            "uma aprovação posterior torna a objeção obsoleta"
        );
    }

    #[test]
    fn review_revocations_use_actual_instants_and_fail_closed() {
        let head = "0123456789012345678901234567890123456789";
        let request = json!({"id":91,"state":"CHANGES_REQUESTED","commit_id":head,
            "submitted_at":"2026-11-09T12:00:00Z","author_association":"OWNER",
            "user":{"login":"maintainer","type":"User","id":12},"body":"Fix the regression"});
        let mut approval = request.clone();
        approval["id"] = json!(92);
        approval["state"] = json!("APPROVED");
        approval["user"]["login"] = json!("Maintainer");
        for at in [
            json!("2026-11-09T11:30:00-01:00"),
            json!("2026-11-09T12:00:00Z"),
            json!("invalid"),
            Value::Null,
        ] {
            approval["submitted_at"] = at;
            assert!(
                actionable_request(&[request.clone(), approval.clone()], &[], head, "author")
                    .is_none()
            );
        }
        approval["submitted_at"] = json!("2026-11-09T13:30:00+02:00");
        assert!(actionable_request(&[request.clone(), approval], &[], head, "author").is_some());
        let mut newer = request.clone();
        newer["id"] = json!(93);
        newer["submitted_at"] = json!("2026-11-09T11:30:00-01:00");
        let selected = actionable_request(&[request, newer], &[], head, "author").unwrap();
        assert_eq!(selected.0, 93);
    }

    #[test]
    fn ambiguous_change_requests_cannot_authorize_older_work() {
        let head = "0123456789012345678901234567890123456789";
        let request = json!({"id":91,"state":"CHANGES_REQUESTED","commit_id":head,
            "submitted_at":"2026-11-09T12:00:00Z","author_association":"OWNER",
            "user":{"login":"maintainer","type":"User","id":12},"body":"Fix the regression"});
        let mut other = request.clone();
        other["id"] = json!(92);
        other["body"] = json!("Use a different fix");
        for at in [
            json!("invalid"),
            Value::Null,
            json!("2026-11-09T13:00:00+01:00"),
        ] {
            other["submitted_at"] = at;
            assert!(
                actionable_request(&[request.clone(), other.clone()], &[], head, "author")
                    .is_none()
            );
        }
        other["submitted_at"] = json!("2026-11-09T13:00:01+01:00");
        assert_eq!(
            actionable_request(&[request, other], &[], head, "author")
                .unwrap()
                .0,
            92
        );
    }

    #[test]
    fn incomplete_maintainer_identity_blocks_older_request() {
        let head = "0123456789012345678901234567890123456789";
        let request = json!({"id":91,"state":"CHANGES_REQUESTED","commit_id":head,
            "submitted_at":"2026-11-09T12:00:00Z","author_association":"OWNER",
            "user":{"login":"maintainer","type":"User","id":12},"body":"Fix regression"});
        let mut newer = request.clone();
        newer["id"] = json!(92);
        newer["submitted_at"] = json!("2026-11-09T13:00:00Z");
        newer["user"]["id"] = Value::Null;
        assert!(
            actionable_request(&[request.clone(), newer.clone()], &[], head, "author").is_none()
        );
        newer["user"]["id"] = json!(12);
        assert_eq!(
            actionable_request(&[request, newer], &[], head, "author")
                .unwrap()
                .0,
            92
        );
    }

    #[test]
    fn enterprise_reviewer_login_is_a_safe_path_segment() {
        for login in ["maintainer", "mona-cat_octo"] {
            let reviewer = json!({"login":login,"id":12,"type":"User"});
            assert_eq!(reviewer_login(&reviewer), Some(login));
            let permission = json!({"permission":"write","user":reviewer.clone()});
            assert!(permission_matches_reviewer(&permission, &reviewer));
        }
        for login in ["", "owner/reviewer", "owner%2freviewer", "a?b", "a#b", ".."] {
            let reviewer = json!({"login":login,"id":12,"type":"User"});
            assert!(reviewer_login(&reviewer).is_none());
        }
    }

    #[test]
    fn current_repository_permission_must_match_reviewer() {
        let reviewer = json!({"login":"maintainer","id":12,"type":"User"});
        let mut permission = json!({"permission":"write","user":reviewer.clone()});
        assert!(permission_matches_reviewer(&permission, &reviewer));
        permission["permission"] = json!("read");
        assert!(!permission_matches_reviewer(&permission, &reviewer));
        permission["permission"] = json!("admin");
        permission["user"]["id"] = json!(13);
        assert!(!permission_matches_reviewer(&permission, &reviewer));
    }

    #[test]
    fn review_comments_require_the_same_human_identity() {
        let head = "0123456789012345678901234567890123456789";
        let review = json!({"id":91,"state":"CHANGES_REQUESTED","commit_id":head,
            "submitted_at":"2026-11-09T12:00:00Z","author_association":"OWNER",
            "user":{"login":"maintainer","type":"User","id":12},"body":"Fix regression"});
        let mut comment = json!({"pull_request_review_id":91,
            "user":{"login":"Maintainer","type":"User","id":12},
            "path":"src/main.rs","body":"Add a test"});
        let requests = std::slice::from_ref(&review);
        assert!(actionable_request(requests, &[comment.clone()], head, "author").is_some());
        comment["user"]["id"] = json!(13);
        assert!(actionable_request(requests, &[comment], head, "author").is_none());
        let mut invalid = review.clone();
        invalid["user"]["type"] = Value::Null;
        assert!(actionable_request(&[invalid], &[], head, "author").is_none());

        let mut approval = review.clone();
        approval["state"] = json!("APPROVED");
        approval["submitted_at"] = json!("2026-11-09T13:00:00Z");
        approval["user"]["login"] = json!("renamed-maintainer");
        assert!(actionable_request(&[review, approval], &[], head, "author").is_none());
    }

    #[test]
    fn oversized_review_is_not_truncated_into_an_authorization() {
        let head = "0123456789012345678901234567890123456789";
        let review = json!({"id":91,"state":"CHANGES_REQUESTED","commit_id":head,
            "submitted_at":"2026-11-09T12:00:00Z","author_association":"OWNER",
            "user":{"login":"maintainer","type":"User","id":12},"body":"é".repeat(1751)});
        assert!(actionable_request(&[review], &[], head, "author").is_none());
    }

    #[test]
    fn human_repair_requires_exact_remote_number_and_base() {
        let head = "a".repeat(40);
        let base = "b".repeat(40);
        let at = "2026-11-29T05:00:00Z";
        let listed = json!({"number":1,"headRefOid":head,"baseRefOid":base,
            "baseRefName":"main","updatedAt":at});
        let detail = json!({"number":1,"head":{"sha":head},"base":{"sha":base,"ref":"main"},
            "updated_at":at});
        assert!(repair_snapshot_matches(&listed, &detail, 1));
        let mut wrong = detail.clone();
        wrong["number"] = json!(2);
        assert!(!repair_snapshot_matches(&listed, &wrong, 1));
        wrong = detail.clone();
        wrong["base"]["sha"] = json!("c".repeat(40));
        assert!(!repair_snapshot_matches(&listed, &wrong, 1));
        wrong = detail.clone();
        wrong["base"]["ref"] = json!("other");
        assert!(!repair_snapshot_matches(&listed, &wrong, 1));
        wrong = detail.clone();
        wrong["base"]["sha"] = Value::Null;
        assert!(!repair_snapshot_matches(&listed, &wrong, 1));
    }

    #[test]
    fn admission_rechecks_report_authorization_and_commits_deduplication() {
        let db = crate::db::Db::mem();
        let repo = "o/r";
        let head = "0123456789012345678901234567890123456789";
        db.run(
            "insert into rp(full,on_,steward_repair) values('o/r',1,1)",
            vec![],
        );
        let updated = "2026-11-26T12:00:00Z";
        let base = "b".repeat(40);
        db.run(
            "insert into prs(repo,num,st,upd,d) values('o/r',1,'open',?,?)",
            pa![
                updated.to_string(),
                json!({"watcher_head":head,"watcher_base_sha":base,"base":"main"}).to_string()
            ],
        );
        let policy = db.one("select steward_activation from rp", vec![]).unwrap();
        let mut body = json!({"source_head":head,"steward_head":head,"source_updated_at":updated,"steward_base_sha":base,"steward_base_ref":"main","steward_activation":policy["steward_activation"]});
        let admit = |body: &Value| admit_review(&db, (repo, 1, head), (91, 0), "PR", "url", body);
        assert!(!admit(&body).unwrap());
        db.ks("steward:o/r", &json!({"prs":[{"number":1,"head_sha":head,"base_sha":base,"base":"main","updated_at":updated,"state":"revisao_pendente","overlaps":[2],"possible_duplicates":[]}]}));
        assert!(!admit(&body).unwrap());
        db.ks("steward:o/r", &json!({"prs":[{"number":1,"head_sha":head,"base_sha":base,"base":"main","updated_at":updated,"state":"revisao_pendente","overlaps":[],"possible_duplicates":[]}]}));
        // A newer local Watcher observation invalidates the older report,
        // even if the remote preflight previously matched it.
        let newer = "2026-11-26T12:01:00Z";
        db.run("update prs set upd=?", pa![newer.to_string()]);
        assert!(!admit(&body).unwrap());
        db.run("update prs set upd=?", pa![updated.to_string()]);
        db.run(
            "update prs set d=json_set(d,'$.watcher_head',?)",
            pa!["a".repeat(40)],
        );
        assert!(!admit(&body).unwrap());
        db.run(
            "update prs set d=json_set(d,'$.watcher_head',?)",
            pa![head.to_string()],
        );
        db.ks("steward:o/r", &json!({"prs":[{"number":1,"head_sha":head,"base_sha":base,"base":"main","updated_at":newer,"state":"revisao_pendente","overlaps":[],"possible_duplicates":[]}]}));
        assert!(!admit(&body).unwrap());
        db.ks("steward:o/r", &json!({"prs":[{"number":1,"head_sha":head,"base_sha":base,"base":"main","updated_at":updated,"state":"revisao_pendente","overlaps":[],"possible_duplicates":[]}]}));
        db.run(
            "update prs set d=json_set(d,'$.watcher_base_sha',?)",
            pa!["c".repeat(40)],
        );
        assert!(!admit(&body).unwrap());
        db.run(
            "update prs set d=json_set(d,'$.watcher_base_sha',?)",
            pa![base.clone()],
        );
        db.ks("steward:o/r", &json!({"prs":[{"number":1,"head_sha":head,"base_sha":"c".repeat(40),"base":"main","updated_at":updated,"state":"revisao_pendente","overlaps":[],"possible_duplicates":[]}]}));
        assert!(!admit(&body).unwrap());
        db.ks("steward:o/r", &json!({"prs":[{"number":1,"head_sha":head,"base_sha":base,"base":"main","updated_at":updated,"state":"revisao_pendente","overlaps":[],"possible_duplicates":[]}]}));
        let mut mismatched = body.clone();
        mismatched["steward_base_sha"] = Value::Null;
        assert!(admit(&mismatched).is_err());
        mismatched = body.clone();
        mismatched["source_head"] = json!("b".repeat(40));
        assert!(admit(&mismatched).is_err());
        mismatched = body.clone();
        mismatched["source_updated_at"] = json!("invalid");
        assert!(admit(&mismatched).is_err());
        assert_eq!(db.n("select count(*) from jobs", vec![]), 0);
        assert!(db
            .kg(&format!("steward:repair:{repo}#1:{head}:91"))
            .is_null());
        db.run("update rp set steward_repair=0", vec![]);
        assert!(!admit(&body).unwrap());
        db.run("update rp set steward_repair=1", vec![]);
        assert!(!admit(&body).unwrap());
        body["steward_activation"] = db.one("select steward_activation from rp", vec![]).unwrap()
            ["steward_activation"]
            .clone();
        let pending = json!({
            "head":head,"base":base,"at":100,"status":"uncertain",
            "merge_activation":"a".repeat(32)
        });
        let update_key = "steward:update:o/r#1";
        db.ks(update_key, &pending);
        assert!(!admit(&body).unwrap());
        assert_eq!(db.kg(update_key), pending);
        db.ks(update_key, &json!({}));
        assert!(admit(&body).is_err());
        db.run("delete from kv where k=?", pa![update_key.to_string()]);
        for key in ["steward:merge_attempt:o/r#1", "steward:merged:o/r#1"] {
            db.ks(key, &json!({}));
            assert!(!admit(&body).unwrap());
            db.run("delete from kv where k=?", pa![key.to_string()]);
        }
        let target = (head, base.as_str());
        let ticket = db
            .claim_review_attempt_for_base(repo, 1, updated, target, 100)
            .unwrap()
            .unwrap();
        assert!(!admit(&body).unwrap());
        drop(ticket);
        assert_eq!(db.n("select count(*) from jobs", vec![]), 0);
        assert!(db
            .kg(&format!("steward:repair:{repo}#1:{head}:91"))
            .is_null());
        db.0.lock().unwrap().execute_batch("create trigger fail_repair_ledger before insert on kv begin select raise(abort,'ledger failure'); end;").unwrap();
        assert!(admit(&body).is_err());
        assert_eq!(db.n("select count(*) from jobs", vec![]), 0);
        db.0.lock()
            .unwrap()
            .execute_batch("drop trigger fail_repair_ledger")
            .unwrap();
        for fault in [
            "create trigger repair_fault before insert on jobs begin select raise(ignore); end;",
            "create trigger repair_fault after insert on jobs begin update jobs set d='{}' where id=new.id; end;",
            "create trigger repair_fault before insert on kv begin select raise(ignore); end;",
            "create trigger repair_fault after insert on kv begin update kv set v='{}' where k=new.k; end;",
            "create trigger repair_fault after insert on kv begin delete from jobs; end;",
            "create trigger repair_fault after insert on kv begin update rp set steward_repair=0; end;",
            "create trigger repair_fault after insert on kv begin update prs set d=json_set(d,'$.watcher_base_sha','changed'); end;",
            "create trigger repair_fault after insert on jobs begin update watcher_retry set analysis_ticket='live'; end;",
            "create trigger repair_fault after insert on jobs begin insert into kv(k,v) values('steward:merge_attempt:' || new.repo || '#' || new.pr,'{}'); end;",
        ] {
            db.0.lock().unwrap().execute_batch(fault).unwrap();
            assert!(admit(&body).is_err());
            assert_eq!(db.n("select count(*) from jobs", vec![]), 0);
            assert!(db
                .kg(&format!("steward:repair:{repo}#1:{head}:91"))
                .is_null());
            assert_eq!(db.n("select steward_repair from rp", vec![]), 1);
            assert_eq!(
                db.one("select d from prs", vec![]).unwrap()["d"]["watcher_base_sha"],
                base
            );
            db.0.lock()
                .unwrap()
                .execute_batch("drop trigger repair_fault")
                .unwrap();
        }
        assert!(admit(&body).unwrap());
        db.run("update jobs set st='done'", vec![]);
        assert!(!admit(&body).unwrap());
        assert_eq!(db.n("select count(*) from jobs", vec![]), 1);
        assert!(!db
            .kg(&format!("steward:repair:{repo}#1:{head}:91"))
            .is_null());
    }

    #[test]
    fn empty_review_is_not_a_task() {
        let head = "0123456789012345678901234567890123456789";
        let review = json!({"id":91,"state":"CHANGES_REQUESTED","commit_id":head,
            "submitted_at":"2026-11-09T12:00:00Z","author_association":"OWNER",
            "user":{"login":"maintainer","type":"User","id":12},"body":""});
        assert!(actionable_request(&[review], &[], head, "author").is_none());
    }
}
