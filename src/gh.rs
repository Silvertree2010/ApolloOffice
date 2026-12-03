use crate::app::App;
use crate::db::{now, CiMarkerRow};
use crate::pa;
use crate::sh::{apip, ghj};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

pub fn cg(a: &App, k: &str, ttl: i64) -> Option<Value> {
    let c = a.cache.lock().unwrap();
    c.get(k)
        .filter(|(t, _)| now() - t < ttl)
        .map(|(_, v)| v.clone())
}

pub fn cs(a: &App, k: &str, v: &Value) {
    a.cache.lock().unwrap().insert(k.into(), (now(), v.clone()));
}

pub(crate) struct HeadObservation {
    generation: u64,
    started: Instant,
    ci_proof: Option<(Vec<CiMarkerRow>, Value)>,
}

/// Order requests per repository without holding a mutex across remote I/O.
pub(crate) fn begin_head_observation(a: &App, repo: &str) -> u64 {
    let mut observations = a.head_observations.lock().unwrap();
    let observation = observations
        .entry(repo.to_owned())
        .or_insert_with(|| HeadObservation {
            generation: 0,
            started: Instant::now(),
            ci_proof: None,
        });
    observation.generation = observation
        .generation
        .checked_add(1)
        .expect("HEAD observation generation exhausted");
    observation.started = Instant::now();
    observation.ci_proof = None;
    observation.generation
}

/// Reject malformed responses and results superseded by a later request.
pub(crate) fn publish_head_observation(a: &App, repo: &str, generation: u64, head: &Value) -> bool {
    publish_head(a, repo, generation, head, None)
}

pub(crate) fn publish_ci_head_observation(
    a: &App,
    repo: &str,
    generation: u64,
    head: &Value,
    markers: &[CiMarkerRow],
) -> bool {
    publish_head(a, repo, generation, head, Some(markers))
}

fn publish_head(
    a: &App,
    repo: &str,
    generation: u64,
    head: &Value,
    markers: Option<&[CiMarkerRow]>,
) -> bool {
    if !head["s"].as_str().is_some_and(crate::db::valid_git_sha) {
        return false;
    }
    let mut observations = a.head_observations.lock().unwrap();
    let Some(observation) = observations.get_mut(repo) else {
        return false;
    };
    if observation.generation != generation {
        return false;
    }
    observation.ci_proof = markers.map(|rows| (rows.to_vec(), head.clone()));
    cs(a, &format!("head:{repo}"), head);
    true
}

/// Only reuse a scheduler observation made for these exact CI marker rows.
/// Manual recovery observations are not proof of a particular marker snapshot.
pub(crate) fn cached_ci_head(a: &App, repo: &str, markers: &[CiMarkerRow]) -> Option<(u64, Value)> {
    with_cached_ci_head(a, repo, markers, |generation, head| {
        (generation, head.clone())
    })
}

// Keep the observation stable while a synchronous admission commits its
// decision. Callers must never await or acquire the database from this closure.
pub(crate) fn with_cached_ci_head<T>(
    a: &App,
    repo: &str,
    markers: &[CiMarkerRow],
    use_proof: impl FnOnce(u64, &Value) -> T,
) -> Option<T> {
    let observations = a.head_observations.lock().unwrap();
    let observation = observations.get(repo)?;
    let (observed, head) = observation.ci_proof.as_ref()?;
    if observation.started.elapsed() >= Duration::from_secs(600) || observed.as_slice() != markers {
        return None;
    }
    let result = use_proof(observation.generation, head);
    drop(observations);
    Some(result)
}

// Call only with the database already locked if the closure commits a
// transaction. Never acquire the database or await while holding this lock.
pub(crate) fn with_current_head_observation<T>(
    a: &App,
    repo: &str,
    generation: u64,
    action: impl FnOnce() -> T,
) -> Option<T> {
    let observations = a.head_observations.lock().unwrap();
    let observation = observations.get(repo)?;
    if observation.generation != generation
        || observation.started.elapsed() >= Duration::from_secs(600)
    {
        return None;
    }
    let result = action();
    drop(observations);
    Some(result)
}

pub(crate) fn head_observation_is_current(a: &App, repo: &str, generation: u64) -> bool {
    with_current_head_observation(a, repo, generation, || ()).is_some()
}

pub async fn me(a: &App) -> Result<Value, String> {
    if let Some(v) = cg(a, "me", 3_600_000) {
        return Ok(v);
    }
    let v = ghj(&["api", "user"], 60).await?;
    let l = v["login"].as_str().unwrap_or("").to_string();
    if l.is_empty() {
        return Err("gh is not logged in".into());
    }
    let id = v["id"].as_i64().unwrap_or(0);
    let nm = v["name"]
        .as_str()
        .filter(|x| !x.trim().is_empty())
        .unwrap_or(&l)
        .to_string();
    let o = json!({"login": l, "name": nm, "mail": format!("{id}+{l}@users.noreply.github.com")});
    cs(a, "me", &o);
    Ok(o)
}

pub async fn login(a: &App) -> String {
    me(a)
        .await
        .ok()
        .and_then(|v| v["login"].as_str().map(String::from))
        .unwrap_or_default()
}

pub async fn meta(a: &App, r: &str) -> Result<Value, String> {
    let k = format!("meta:{r}");
    if let Some(v) = cg(a, &k, 600_000) {
        return Ok(v);
    }
    let v = ghj(&["api", &format!("repos/{r}")], 60).await?;
    let o = json!({"push": v["permissions"]["push"].as_bool().unwrap_or(false), "main": v["default_branch"].as_str().unwrap_or("main"), "private": v["private"].as_bool().unwrap_or(false), "fork": v["fork"].as_bool().unwrap_or(false), "arch": v["archived"].as_bool().unwrap_or(false), "full": v["full_name"].as_str().unwrap_or(r)});
    cs(a, &k, &o);
    Ok(o)
}

// Validate the first inventory before spending another paginated request.
// A successful observation still requires two complete, equal inventories.
async fn stable_inventory_with<T, F, Fut>(
    endpoint: String,
    mut fetch: F,
    normalize: impl Fn(Vec<Value>) -> Result<T, String>,
    drift: &str,
) -> Result<T, String>
where
    T: PartialEq,
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<Value>, String>>,
{
    let before = normalize(fetch(endpoint.clone()).await?)?;
    let after = normalize(fetch(endpoint).await?)?;
    compare_inventory(before, after, drift)
}

fn compare_inventory<T: PartialEq>(before: T, after: T, drift: &str) -> Result<T, String> {
    if before != after {
        return Err(drift.into());
    }
    Ok(after)
}

/// Return every issue changed since a validated cursor. Stable creation-order
/// pagination avoids page shifts as issues are updated; two equal observations
/// are still required before the caller may advance its local cursor.
pub async fn issue_deltas_since(repo: &str, since: &str) -> Result<Vec<Value>, String> {
    issue_deltas_since_with(repo, since, |endpoint| async move { apip(&endpoint).await }).await
}

async fn issue_deltas_since_with<F, Fut>(
    repo: &str,
    since: &str,
    fetch: F,
) -> Result<Vec<Value>, String>
where
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<Value>, String>>,
{
    if chrono::DateTime::parse_from_rfc3339(since).is_err() {
        return Err("Invalid issue delta cursor".into());
    }
    let endpoint = format!(
        "repos/{repo}/issues?state=all&sort=created&direction=asc&per_page=100&since={since}"
    );
    stable_inventory_with(
        endpoint,
        fetch,
        normalize_issue_deltas,
        "Issue delta changed during pagination; retry with full reconciliation",
    )
    .await
}

fn normalize_issue_deltas(rows: Vec<Value>) -> Result<Vec<Value>, String> {
    let mut seen = std::collections::HashSet::new();
    let mut deltas = Vec::new();
    for row in rows {
        let number = row["number"]
            .as_i64()
            .filter(|number| *number > 0)
            .ok_or("GitHub issue delta contains an invalid number")?;
        if !seen.insert(number) {
            return Err(format!(
                "GitHub issue delta duplicated #{number}; require full reconciliation"
            ));
        }
        if let Some(marker) = row.get("pull_request") {
            if !marker.is_object() {
                return Err(format!(
                    "GitHub issue delta #{number} has invalid PR metadata"
                ));
            }
            continue;
        }
        // Match the established full-snapshot contract: GitHub may omit the
        // user for deleted accounts, which is stored as an empty author.
        let author = row.get("user").cloned().unwrap_or(Value::Null);
        if !author.is_null()
            && !author["login"]
                .as_str()
                .is_some_and(|login| !login.is_empty())
        {
            return Err(format!(
                "GitHub issue delta #{number} has invalid author metadata"
            ));
        }
        if !matches!(row["state"].as_str(), Some("open" | "closed"))
            || !row["title"].is_string()
            || !row
                .get("body")
                .is_some_and(|body| body.is_null() || body.is_string())
            || !row["html_url"].as_str().is_some_and(|url| !url.is_empty())
            || !row["updated_at"]
                .as_str()
                .is_some_and(|value| chrono::DateTime::parse_from_rfc3339(value).is_ok())
            || !row["labels"]
                .as_array()
                .is_some_and(|items| items.iter().all(|item| item["name"].is_string()))
            || !row["assignees"]
                .as_array()
                .is_some_and(|items| items.iter().all(|item| item["login"].is_string()))
        {
            return Err(format!(
                "GitHub issue delta #{number} has incomplete or invalid metadata"
            ));
        }
        deltas.push(json!({
            "number": number,
            "state": row["state"],
            "title": row["title"],
            "body": row["body"],
            "author": author,
            "updatedAt": row["updated_at"],
            "labels": row["labels"],
            "assignees": row["assignees"],
            "url": row["html_url"]
        }));
    }
    deltas.sort_by_key(|row| row["number"].as_i64().unwrap_or(0));
    Ok(deltas)
}

/// Fetch the complete open issue listing, excluding pull requests returned by REST.
/// A second inventory detects changes that could otherwise remove a live issue.
pub async fn open_issues(repo: &str) -> Result<Vec<Value>, String> {
    let endpoint =
        format!("repos/{repo}/issues?state=open&sort=created&direction=asc&per_page=100");
    stable_inventory_with(
        endpoint,
        |endpoint| async move { apip(&endpoint).await },
        normalize_open_issues,
        "Open issue inventory changed during scan; retry before reconciliation",
    )
    .await
}

#[cfg(test)]
fn reconcile_open_issues(before: Vec<Value>, after: Vec<Value>) -> Result<Vec<Value>, String> {
    compare_inventory(
        normalize_open_issues(before)?,
        normalize_open_issues(after)?,
        "Open issue inventory changed during scan; retry before reconciliation",
    )
}

/// Complete timestamp inventory for the Watcher's polling optimization.
pub async fn open_pr_updates(repo: &str) -> Result<std::collections::HashMap<i64, String>, String> {
    let endpoint = format!("repos/{repo}/pulls?state=open&sort=created&direction=asc&per_page=100");
    stable_inventory_with(
        endpoint,
        |endpoint| async move { apip(&endpoint).await },
        normalize_open_pr_updates,
        "Open PR timestamp inventory changed during scan",
    )
    .await
}

fn normalize_open_pr_updates(
    rows: Vec<Value>,
) -> Result<std::collections::HashMap<i64, String>, String> {
    let mut updates = std::collections::HashMap::new();
    for row in rows {
        let number = row["number"]
            .as_i64()
            .filter(|n| *n > 0)
            .ok_or("PR inventory contains an invalid number")?;
        let updated = row["updated_at"]
            .as_str()
            .filter(|value| chrono::DateTime::parse_from_rfc3339(value).is_ok())
            .ok_or("PR inventory contains an invalid timestamp")?;
        if row["state"] != "open" || updates.insert(number, updated.to_string()).is_some() {
            return Err(format!(
                "PR #{number} changed state or was duplicated during pagination"
            ));
        }
    }
    Ok(updates)
}

#[cfg(test)]
fn reconcile_open_pr_updates(
    before: Vec<Value>,
    after: Vec<Value>,
) -> Result<std::collections::HashMap<i64, String>, String> {
    compare_inventory(
        normalize_open_pr_updates(before)?,
        normalize_open_pr_updates(after)?,
        "Open PR timestamp inventory changed during scan",
    )
}

/// Complete lightweight inventory for Hunter. Do not use capped CLI lists.
pub async fn open_pr_summaries(repo: &str) -> Result<Vec<Value>, String> {
    open_pr_summaries_with(repo, |endpoint| async move { apip(&endpoint).await }).await
}

pub(crate) async fn open_pr_summaries_with<F, Fut>(
    repo: &str,
    fetch: F,
) -> Result<Vec<Value>, String>
where
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<Value>, String>>,
{
    let endpoint = format!("repos/{repo}/pulls?state=open&sort=created&direction=asc&per_page=100");
    stable_inventory_with(
        endpoint,
        fetch,
        normalize_open_pr_summaries,
        "PR summary inventory changed during scan",
    )
    .await
}

#[cfg(test)]
fn reconcile_open_pr_summaries(
    before: Vec<Value>,
    after: Vec<Value>,
) -> Result<Vec<Value>, String> {
    compare_inventory(
        normalize_open_pr_summaries(before)?,
        normalize_open_pr_summaries(after)?,
        "PR summary inventory changed during scan",
    )
}

fn normalize_open_pr_summaries(rows: Vec<Value>) -> Result<Vec<Value>, String> {
    let mut seen = std::collections::HashSet::new();
    let mut summaries = Vec::new();
    for row in rows {
        let number = row["number"]
            .as_i64()
            .filter(|n| *n > 0)
            .ok_or("PR inventory contains an invalid number")?;
        if !seen.insert(number)
            || row["state"] != "open"
            || !row["title"].is_string()
            || !row
                .get("body")
                .is_some_and(|body| body.is_null() || body.is_string())
        {
            return Err(format!(
                "PR #{number} has duplicate or incomplete inventory metadata"
            ));
        }
        summaries.push(json!({"number":number,"title":row["title"],"body":row["body"]}));
    }
    summaries.sort_by_key(|row| row["number"].as_i64().unwrap_or(0));
    Ok(summaries)
}

fn normalize_open_issues(rows: Vec<Value>) -> Result<Vec<Value>, String> {
    let mut seen = std::collections::HashSet::new();
    let mut issues = Vec::new();
    for row in rows {
        let number = row["number"]
            .as_i64()
            .filter(|n| *n > 0)
            .ok_or("GitHub issue listing contains an invalid number")?;
        if !seen.insert(number) {
            return Err("GitHub issue listing changed during pagination (duplicate number)".into());
        }
        if let Some(marker) = row.get("pull_request") {
            if !marker.is_object() {
                return Err(format!("GitHub issue #{number} has invalid PR metadata"));
            }
            continue;
        }
        if row["state"] != "open"
            || !row["title"].is_string()
            || !row
                .get("body")
                .is_some_and(|body| body.is_null() || body.is_string())
            || !row["html_url"].as_str().is_some_and(|v| !v.is_empty())
            || !row["updated_at"]
                .as_str()
                .is_some_and(|v| chrono::DateTime::parse_from_rfc3339(v).is_ok())
            || !row["created_at"]
                .as_str()
                .is_some_and(|v| chrono::DateTime::parse_from_rfc3339(v).is_ok())
            || !row["labels"]
                .as_array()
                .is_some_and(|v| v.iter().all(|x| x["name"].is_string()))
            || !row["assignees"]
                .as_array()
                .is_some_and(|v| v.iter().all(|x| x["login"].is_string()))
        {
            return Err(format!(
                "GitHub issue #{number} has incomplete or invalid metadata"
            ));
        }
        issues.push(json!({
            "number":number,"title":row["title"],"body":row["body"],
            "author":row["user"],"createdAt":row["created_at"],"updatedAt":row["updated_at"],
            "labels":row["labels"],"assignees":row["assignees"],"url":row["html_url"]
        }));
    }
    issues.sort_by_key(|row| row["number"].as_i64().unwrap_or(0));
    Ok(issues)
}

#[cfg(test)]
mod issue_listing_tests {
    use super::*;

    fn issue(number: i64) -> Value {
        json!({"number":number,"state":"open","title":"Bug","body":null,"html_url":format!("https://github.com/o/r/issues/{number}"),
            "created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-02T00:00:00Z",
            "labels":[],"assignees":[],"user":{"login":"reporter"}})
    }

    #[tokio::test]
    async fn issue_delta_requires_two_equal_complete_paginated_observations() {
        let mut closed = issue(2);
        closed["state"] = json!("closed");
        let pull_request = json!({"number":3,"state":"closed","pull_request":{"url":"fixture"}});
        let rows = vec![issue(1), closed.clone(), pull_request];
        let mut calls = Vec::new();
        let result = issue_deltas_since_with("o/r", "2026-01-02T00:00:00Z", |endpoint| {
            calls.push(endpoint);
            let rows = if calls.len() == 1 {
                rows.clone()
            } else {
                vec![closed.clone(), issue(1), rows[2].clone()]
            };
            std::future::ready(Ok(rows))
        })
        .await
        .unwrap();

        assert_eq!(calls.len(), 2);
        assert!(calls.iter().all(|endpoint| endpoint
            == "repos/o/r/issues?state=all&sort=created&direction=asc&per_page=100&since=2026-01-02T00:00:00Z"));
        assert_eq!(result.len(), 2);
        assert_eq!(result[0]["number"], 1);
        assert_eq!(result[1]["state"], "closed");
    }

    #[tokio::test]
    async fn issue_delta_rejects_drift_duplicates_bad_metadata_and_invalid_cursor() {
        let mut calls = 0;
        let result = issue_deltas_since_with("o/r", "2026-01-02T00:00:00Z", |_| {
            calls += 1;
            let mut row = issue(1);
            if calls == 2 {
                row["title"] = json!("Changed during delta scan");
            }
            std::future::ready(Ok(vec![row]))
        })
        .await;
        assert!(result.unwrap_err().contains("changed during pagination"));
        assert_eq!(calls, 2);

        calls = 0;
        let result = issue_deltas_since_with("o/r", "2026-01-02T00:00:00Z", |_| {
            calls += 1;
            std::future::ready(Ok(vec![issue(1), issue(1)]))
        })
        .await;
        assert!(result.unwrap_err().contains("duplicated"));
        assert_eq!(calls, 1);

        let mut malformed = issue(1);
        malformed["labels"] = json!([{"name": 2}]);
        assert!(normalize_issue_deltas(vec![malformed]).is_err());
        let mut missing_body = issue(1);
        missing_body.as_object_mut().unwrap().remove("body");
        assert!(normalize_issue_deltas(vec![missing_body]).is_err());
        let mut missing_author = issue(1);
        missing_author.as_object_mut().unwrap().remove("user");
        assert_eq!(
            normalize_issue_deltas(vec![missing_author]).unwrap()[0]["author"],
            Value::Null
        );
        let mut malformed_author = issue(1);
        malformed_author["user"] = json!({});
        assert!(normalize_issue_deltas(vec![malformed_author]).is_err());

        calls = 0;
        assert!(issue_deltas_since_with("o/r", "not-a-date", |_| {
            calls += 1;
            std::future::ready(Ok(vec![]))
        })
        .await
        .is_err());
        assert_eq!(calls, 0);
    }

    #[tokio::test]
    async fn malformed_first_inventory_does_not_fetch_second() {
        async fn check<T: PartialEq + std::fmt::Debug>(
            normalize: impl Fn(Vec<Value>) -> Result<T, String>,
            valid: Value,
        ) {
            let mut calls = 0;
            let result = stable_inventory_with(
                "fixture".into(),
                |_| {
                    calls += 1;
                    std::future::ready(Ok(vec![valid.clone(), valid.clone()]))
                },
                &normalize,
                "drift",
            )
            .await;
            assert!(result.is_err());
            assert_eq!(calls, 1);

            let mut calls = 0;
            let result = stable_inventory_with(
                "fixture".into(),
                |_| {
                    calls += 1;
                    std::future::ready(Ok(vec![valid.clone()]))
                },
                &normalize,
                "drift",
            )
            .await;
            assert!(result.is_ok());
            assert_eq!(calls, 2);

            let mut calls = 0;
            let result = stable_inventory_with(
                "fixture".into(),
                |_| {
                    calls += 1;
                    let rows = if calls == 1 {
                        vec![valid.clone()]
                    } else {
                        vec![]
                    };
                    std::future::ready(Ok(rows))
                },
                &normalize,
                "drift",
            )
            .await;
            assert_eq!(result.unwrap_err(), "drift");
            assert_eq!(calls, 2);
        }

        check(normalize_open_issues, issue(1)).await;
        check(normalize_open_pr_updates, issue(1)).await;
        check(normalize_open_pr_summaries, issue(1)).await;
    }

    #[test]
    fn issue_reconciliation_detects_missing_and_changed_rows() {
        let first = issue(1);
        let second = issue(2);
        let before = vec![first.clone(), second.clone()];
        assert!(reconcile_open_issues(before.clone(), vec![second.clone(), first.clone()]).is_ok());
        assert!(reconcile_open_issues(before.clone(), vec![first.clone()]).is_err());
        let mut edited = second;
        edited["title"] = json!("Changed during scan");
        assert!(reconcile_open_issues(before, vec![first, edited]).is_err());
    }

    #[test]
    fn accepts_large_listing_and_excludes_pull_requests() {
        let mut rows: Vec<Value> = (1..=501).map(issue).collect();
        rows.push(json!({"number":502,"pull_request":{}}));
        let result = normalize_open_issues(rows).unwrap();
        assert_eq!(result.len(), 501);
        assert_eq!(result[500]["number"], 501);
        assert_eq!(result[0]["author"]["login"], "reporter");
    }

    #[test]
    fn watcher_pr_updates_require_complete_stable_inventory() {
        let row = |n| json!({"number":n,"state":"open","updated_at":"2026-01-02T00:00:00Z"});
        let rows: Vec<Value> = (1..=1001).map(row).collect();
        let mut reversed = rows.clone();
        reversed.reverse();
        let updates = reconcile_open_pr_updates(rows.clone(), reversed).unwrap();
        assert_eq!(updates.len(), 1001);
        assert_eq!(updates[&1001], "2026-01-02T00:00:00Z");
        let mut missing = rows.clone();
        missing.pop();
        assert!(reconcile_open_pr_updates(rows.clone(), missing).is_err());
        let mut changed = rows.clone();
        changed[1000]["updated_at"] = json!("2026-01-03T00:00:00Z");
        assert!(reconcile_open_pr_updates(rows.clone(), changed).is_err());
        assert!(normalize_open_pr_updates(vec![row(1), row(1)]).is_err());
        assert!(normalize_open_pr_updates(vec![json!({"number":1,"state":"open"})]).is_err());
        let mut closed = row(1);
        closed["state"] = json!("closed");
        assert!(normalize_open_pr_updates(vec![closed]).is_err());
        assert!(reconcile_open_pr_updates(vec![], vec![])
            .unwrap()
            .is_empty());
    }

    #[test]
    fn pr_summaries_do_not_cap_or_accept_duplicate_and_incomplete_rows() {
        let row = |n| json!({"number":n,"state":"open","title":"Fix","body":null});
        let rows = (1..=1001).map(row).collect();
        assert_eq!(normalize_open_pr_summaries(rows).unwrap().len(), 1001);
        assert!(normalize_open_pr_summaries(vec![row(1), row(1)]).is_err());
        assert!(normalize_open_pr_summaries(vec![json!({"number":1})]).is_err());
        assert!(normalize_open_pr_summaries(vec![]).unwrap().is_empty());
    }

    #[test]
    fn hunter_requires_stable_complete_pr_summary_inventory() {
        let row = |n| json!({"number":n,"state":"open","title":"Fix","body":null});
        let before: Vec<Value> = (1..=1001).map(row).collect();
        let mut after = before.clone();
        after.reverse();
        assert_eq!(
            reconcile_open_pr_summaries(before.clone(), after)
                .unwrap()
                .len(),
            1001
        );
        let mut missing = before.clone();
        missing.pop();
        assert!(reconcile_open_pr_summaries(before.clone(), missing).is_err());
        for (field, value) in [
            ("body", json!("new description")),
            ("title", json!("changed title")),
            ("state", json!("closed")),
            ("number", json!(1)),
        ] {
            let mut changed = before.clone();
            changed[1000][field] = value;
            assert!(reconcile_open_pr_summaries(before.clone(), changed).is_err());
        }
        let mut incomplete = row(1001);
        incomplete.as_object_mut().unwrap().remove("body");
        assert!(normalize_open_pr_summaries(vec![incomplete]).is_err());
        assert!(reconcile_open_pr_summaries(vec![], vec![])
            .unwrap()
            .is_empty());
    }

    #[test]
    fn issue_inventory_requires_explicit_body_even_when_both_scans_agree() {
        let row = issue(1);
        assert!(reconcile_open_issues(vec![row.clone()], vec![row]).is_ok());
        let mut missing = issue(1);
        missing.as_object_mut().unwrap().remove("body");
        assert!(reconcile_open_issues(vec![missing.clone()], vec![missing]).is_err());
        let mut empty = issue(1);
        empty["body"] = json!("");
        assert!(reconcile_open_issues(vec![empty.clone()], vec![empty]).is_ok());
    }

    #[test]
    fn rejects_malformed_issue_body_and_pull_request_marker() {
        let mut row = issue(1);
        row["body"] = json!({"unexpected":true});
        assert!(normalize_open_issues(vec![row]).is_err());
        let mut row = issue(2);
        row["pull_request"] = json!(false);
        assert!(normalize_open_issues(vec![row]).is_err());
        let mut row = issue(3);
        row["body"] = json!("valid description");
        assert_eq!(normalize_open_issues(vec![row]).unwrap().len(), 1);
    }

    #[test]
    fn overlap_snapshot_detects_head_changes_and_duplicate_prs() {
        let row = json!({"number":1,"state":"open","title":"Fix","body":null,
            "head":{"sha":"a".repeat(40)},"base":{"sha":"b".repeat(40)},
            "updated_at":"2026-01-01T00:00:00Z"});
        let before = overlap_snapshot(vec![row.clone()]).unwrap();
        let mut changed = row.clone();
        changed["head"]["sha"] = json!("c".repeat(40));
        assert_ne!(before, overlap_snapshot(vec![changed]).unwrap());
        let mut missing = row.clone();
        missing.as_object_mut().unwrap().remove("body");
        assert!(overlap_snapshot(vec![missing]).is_err());
        assert!(overlap_snapshot(vec![row.clone(), row]).is_err());
    }

    #[test]
    fn overlap_cache_requires_exact_identity_and_original_freshness() {
        let identity = json!({"number":1,"head":"a","base":"b"});
        let entry = json!({"schema":2,"identity":identity,"verified_at":100,
            "paths":[{"path":"src/a.rs"}]});
        assert!(cached_overlap_paths(&entry, &identity, 100).is_some());
        let mut legacy = entry.clone();
        legacy.as_object_mut().unwrap().remove("schema");
        assert!(cached_overlap_paths(&legacy, &identity, 100).is_none());
        assert!(cached_overlap_paths(&entry, &identity, 99).is_none());
        assert!(cached_overlap_paths(&entry, &identity, 100 + OVERLAP_CACHE_MS).is_none());
        let changed = json!({"number":1,"head":"a","base":"c"});
        assert!(cached_overlap_paths(&entry, &changed, 100).is_none());
        let mut invalid = entry.clone();
        invalid["paths"] = json!([{"path":"src/a.rs"},{"path":"src/a.rs"}]);
        assert!(cached_overlap_paths(&invalid, &identity, 100).is_none());
    }

    #[test]
    fn overlap_inventory_checks_counts_duplicates_and_renames() {
        let renamed =
            json!({"filename":"src/new.rs","previous_filename":"src/old.rs","status":"renamed"});
        let paths = overlap_paths(vec![renamed.clone()], 1).unwrap();
        assert_eq!(paths.len(), 2);
        assert_eq!(paths[1]["path"], "src/old.rs");
        assert!(overlap_paths(vec![renamed.clone()], 2).is_err());
        assert!(overlap_paths(vec![renamed.clone(), renamed], 2).is_err());
        for status in [Value::Null, json!("unknown"), json!(1)] {
            assert!(
                overlap_paths(vec![json!({"filename":"src/new.rs","status":status})], 1).is_err()
            );
        }
        assert!(overlap_paths(vec![json!({"filename":"src/new.rs"})], 1).is_err());
        let copied =
            json!({"filename":"src/new.rs","status":"copied","previous_filename":"src/old.rs"});
        assert_eq!(overlap_paths(vec![copied], 1).unwrap().len(), 2);
        let previous =
            json!({"filename":"src/new.rs","status":"modified","previous_filename":"src/old.rs"});
        assert_eq!(overlap_paths(vec![previous], 1).unwrap().len(), 2);
        assert!(overlap_paths(
            vec![json!({"filename":"src/new.rs","status":"modified","previous_filename":123})],
            1
        )
        .is_err());
        assert!(
            overlap_paths(vec![json!({"filename":"src/new.rs","status":"renamed"})], 1).is_err()
        );
    }

    #[test]
    fn rejects_duplicate_and_incomplete_listing() {
        assert!(normalize_open_issues(vec![issue(1), issue(1)]).is_err());
        assert!(normalize_open_issues(vec![issue(1), json!({"number":2})]).is_err());
        assert!(normalize_open_issues(vec![]).unwrap().is_empty());
    }
}

pub struct Rf {
    pub n: i64,
    pub rp: String,
    pub st: String,
    pub by: String,
}

pub async fn refs(r: &str, n: i64) -> Result<Vec<Rf>, String> {
    let mut o = vec![];
    for e in apip(&format!("repos/{r}/issues/{n}/timeline?per_page=100")).await? {
        let i = &e["source"]["issue"];
        if e["event"] == "cross-referenced" && i["pull_request"].is_object() {
            o.push(Rf {
                n: i["number"].as_i64().unwrap_or(0),
                rp: i["repository"]["full_name"].as_str().unwrap_or("").into(),
                st: if i["pull_request"]["merged_at"].is_string() {
                    "merged".into()
                } else {
                    i["state"].as_str().unwrap_or("").into()
                },
                by: i["user"]["login"].as_str().unwrap_or("").into(),
            });
        }
    }
    // GitHub search has a bounded result set. A missing related PR must
    // not authorize duplicate work merely because the search was truncated.
    let endpoint = format!("repos/{r}/pulls?state=all&sort=created&direction=asc&per_page=100");
    let before = related_pr_inventory(apip(&endpoint).await?)?;
    let after = related_pr_inventory(apip(&endpoint).await?)?;
    if before != after {
        return Err("Related PR inventory changed during scan".into());
    }
    o.extend(related_pr_matches(r, n, &after));

    Ok(o)
}

// Compare only the fields consumed by reference detection, not volatile
// metadata unrelated to the decision. Reject duplicate numbers and malformed
// rows even when they do not match the requested issue.
type RelatedPrInventory = std::collections::BTreeMap<i64, (String, String, String, String)>;

fn related_pr_inventory(rows: Vec<Value>) -> Result<RelatedPrInventory, String> {
    let mut inventory = RelatedPrInventory::new();
    for row in rows {
        let number = row["number"]
            .as_i64()
            .filter(|n| *n > 0)
            .ok_or("Related PR inventory has invalid number")?;
        if row.get("merged_at").is_none() || row.get("body").is_none() {
            return Err(format!("PR #{number} has missing merge or body metadata"));
        }
        let state = match (row["state"].as_str(), row["merged_at"].as_str()) {
            (Some("open"), None) if row["merged_at"].is_null() => "open",
            (Some("closed"), None) if row["merged_at"].is_null() => "closed",
            (Some("closed"), Some(at)) if chrono::DateTime::parse_from_rfc3339(at).is_ok() => {
                "merged"
            }
            _ => return Err(format!("PR #{number} has invalid state or merge timestamp")),
        };
        let title = row["title"].as_str().ok_or("Invalid PR title")?;
        let body = match row["body"].as_str() {
            Some(body) => body,
            None if row["body"].is_null() => "",
            _ => return Err("Invalid PR body".into()),
        };
        let author = row["user"]["login"]
            .as_str()
            .filter(|login| !login.is_empty())
            .ok_or("Invalid PR author")?;
        if inventory
            .insert(
                number,
                (state.into(), title.into(), body.into(), author.into()),
            )
            .is_some()
        {
            return Err(format!("Duplicate related PR inventory number #{number}"));
        }
    }
    Ok(inventory)
}

fn related_pr_matches(repo: &str, issue: i64, inventory: &RelatedPrInventory) -> Vec<Rf> {
    let re = regex::Regex::new(&format!(r"#{issue}(\D|$)|issues/{issue}(\D|$)")).unwrap();
    inventory
        .iter()
        .filter(|(_, (_, title, body, _))| re.is_match(&format!("{title} {body}")))
        .map(|(&number, (state, _, _, author))| Rf {
            n: number,
            rp: repo.into(),
            st: state.clone(),
            by: author.clone(),
        })
        .collect()
}

#[cfg(test)]
#[test]
fn related_pr_inventory_finds_matches_beyond_search_cap() {
    let row = |n, body: &str| json!({"number":n,"state":"open","merged_at":null,"title":"Fixture","body":body,"user":{"login":"owner"}});
    let mut rows: Vec<Value> = (1..=1001).map(|n| row(n, "")).collect();
    rows[1000]["body"] = json!("Fixes #7");
    rows[999]["body"] = json!("Fixes #70");
    rows[998]["body"] = json!("See issues/7");
    rows[998]["state"] = json!("closed");
    rows[998]["merged_at"] = json!("2026-01-02T00:00:00Z");
    let before = related_pr_inventory(rows.clone()).unwrap();
    rows.reverse();
    assert_eq!(before, related_pr_inventory(rows.clone()).unwrap());
    let matches = live(related_pr_matches("o/r", 7, &before));
    assert_eq!(
        matches.iter().map(|r| r.n).collect::<Vec<_>>(),
        vec![999, 1001]
    );
    assert_eq!(matches[0].st, "merged");
    rows.pop();
    assert_ne!(before, related_pr_inventory(rows).unwrap());
    assert!(related_pr_inventory(vec![row(1, ""), row(1, "")]).is_err());
    assert!(related_pr_inventory(vec![json!({"number":1})]).is_err());
    for field in ["merged_at", "body"] {
        let mut incomplete = row(1, "Fixes #7");
        incomplete.as_object_mut().unwrap().remove(field);
        assert!(related_pr_inventory(vec![incomplete]).is_err());
    }
    let mut explicit_null = row(1, "");
    explicit_null["body"] = Value::Null;
    assert!(related_pr_inventory(vec![explicit_null]).is_ok());
}

pub fn live(x: Vec<Rf>) -> Vec<Rf> {
    let mut seen = std::collections::HashSet::new();
    x.into_iter()
        .filter(|p| (p.st == "open" || p.st == "merged") && seen.insert((p.rp.clone(), p.n)))
        .collect()
}

fn overlap_snapshot(rows: Vec<Value>) -> Result<std::collections::BTreeMap<i64, Value>, String> {
    let mut result = std::collections::BTreeMap::new();
    for row in rows {
        let number = row["number"]
            .as_i64()
            .filter(|n| *n > 0)
            .ok_or("Invalid PR number")?;
        let sha = |v: &Value| {
            v.as_str()
                .is_some_and(|s| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        };
        if row["state"] != "open"
            || !row["title"].is_string()
            || row.get("body").is_none()
            || !(row["body"].is_null() || row["body"].is_string())
            || !sha(&row["head"]["sha"])
            || !sha(&row["base"]["sha"])
            || !row["updated_at"]
                .as_str()
                .is_some_and(|s| chrono::DateTime::parse_from_rfc3339(s).is_ok())
        {
            return Err("Incomplete overlap inventory metadata".into());
        }
        let entry = json!({"number":number,"title":row["title"],"body":row["body"],
            "head":row["head"]["sha"],"base":row["base"]["sha"],"updated_at":row["updated_at"]});
        if result.insert(number, entry).is_some() {
            return Err("Duplicate PR in overlap inventory".into());
        }
    }
    Ok(result)
}

fn overlap_paths(rows: Vec<Value>, expected: u64) -> Result<Vec<Value>, String> {
    if rows.len() as u64 != expected {
        return Err("Incomplete PR file inventory".into());
    }
    let mut seen = std::collections::BTreeSet::new();
    let mut paths = std::collections::BTreeSet::new();
    for row in rows {
        let path = row["filename"]
            .as_str()
            .filter(|p| !p.is_empty())
            .ok_or("Missing PR filename")?;
        if !seen.insert(path.to_string()) {
            return Err("Duplicate PR filename".into());
        }
        paths.insert(path.to_string());
        let status = row["status"].as_str().ok_or("Missing PR file status")?;
        if !matches!(
            status,
            "added" | "removed" | "modified" | "renamed" | "copied" | "changed" | "unchanged"
        ) {
            return Err("Invalid PR file status".into());
        }
        if matches!(status, "renamed" | "copied") || !row["previous_filename"].is_null() {
            let previous = row["previous_filename"]
                .as_str()
                .filter(|p| !p.is_empty())
                .ok_or("Missing previous PR filename")?;
            paths.insert(previous.to_string());
        }
    }
    Ok(paths.into_iter().map(|path| json!({"path":path})).collect())
}

const OVERLAP_CACHE_MS: i64 = 900_000;

fn cached_overlap_paths(entry: &Value, identity: &Value, at: i64) -> Option<Vec<Value>> {
    let verified = entry["verified_at"].as_i64()?;
    let age = at.checked_sub(verified)?;
    if entry["schema"] != 2
        || !(0..OVERLAP_CACHE_MS).contains(&age)
        || entry["identity"] != *identity
    {
        return None;
    }
    let paths = entry["paths"].as_array()?;
    let mut seen = std::collections::BTreeSet::new();
    if !paths.iter().all(|row| {
        row["path"]
            .as_str()
            .is_some_and(|p| !p.is_empty() && seen.insert(p))
    }) {
        return None;
    }
    Some(paths.clone())
}

async fn fetch_overlap_paths(r: &str, p: &Value) -> Result<Vec<Value>, String> {
    let number = p["number"].as_i64().ok_or("Invalid PR number")?;
    let endpoint = format!("repos/{r}/pulls/{number}");
    let detail = ghj(&["api", &endpoint], 60).await?;
    let count = detail["changed_files"]
        .as_u64()
        .ok_or("Missing PR file count")?;
    let head = detail["head"]["sha"]
        .as_str()
        .filter(|s| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or("Missing PR HEAD")?;
    if detail["number"] != number
        || detail["state"] != "open"
        || detail["title"] != p["title"]
        || detail.get("body").is_none()
        || detail["body"] != p["body"]
        || detail["head"]["sha"] != p["head"]
        || detail["base"]["sha"] != p["base"]
        || detail["updated_at"] != p["updated_at"]
    {
        return Err("PR changed before overlap scan".into());
    }
    let rows = apip(&format!("{endpoint}/files?per_page=100")).await?;
    let paths = overlap_paths(rows, count)?;
    let after = ghj(&["api", &endpoint], 60).await?;
    if after["number"] != number
        || after["state"] != "open"
        || after["head"]["sha"] != head
        || after["base"]["sha"] != detail["base"]["sha"]
        || after["updated_at"] != detail["updated_at"]
        || after["changed_files"] != count
        || after["title"] != p["title"]
        || after.get("body").is_none()
        || after["body"] != p["body"]
    {
        return Err("PR changed during overlap scan".into());
    }
    Ok(paths)
}

pub async fn twins(a: &App, r: &str, w: &str) -> Result<(Vec<Value>, Vec<Value>), String> {
    let re = regex::Regex::new(r"[\w./-]+\.\w+").unwrap();
    let fs: Vec<String> = re.find_iter(w).map(|m| m.as_str().to_string()).collect();
    let endpoint = format!("repos/{r}/pulls?state=open&sort=created&direction=asc&per_page=100");
    let before = overlap_snapshot(apip(&endpoint).await?)?;
    let key = format!("overlap_inventory:{r}");
    let prior = cg(a, &key, OVERLAP_CACHE_MS).unwrap_or(Value::Null);
    let mut next = serde_json::Map::new();
    let mut h = Vec::new();
    let mut o = Vec::new();
    for (number, identity) in &before {
        let id = number.to_string();
        let (paths, verified_at) = match cached_overlap_paths(&prior[&id], identity, now()) {
            Some(paths) => (paths, prior[&id]["verified_at"].as_i64().unwrap_or(0)),
            None => (fetch_overlap_paths(r, identity).await?, now()),
        };
        next.insert(
            id,
            json!({"schema":2,"identity":identity,"paths":paths,"verified_at":verified_at}),
        );
        let hit = paths.iter().any(|x| {
            let path = x["path"].as_str().unwrap_or("");
            fs.iter().any(|y| {
                y == path
                    || y.strip_suffix(path)
                        .is_some_and(|prefix| prefix.ends_with('/'))
            })
        });
        let mut p = identity.clone();
        p["files"] = json!(paths);
        if hit {
            h.push(p);
        } else {
            o.push(p);
        }
    }
    if overlap_snapshot(apip(&endpoint).await?)? != before {
        return Err("Open PR inventory changed during overlap scan".into());
    }
    // Publish only a complete, revalidated inventory. Cache hits do not renew
    // the original file verification time; removed PRs disappear from the cache.
    cs(a, &key, &Value::Object(next));
    Ok((h, o))
}

pub async fn files(r: &str, p: &str) -> Vec<Value> {
    ghj(&["api", &format!("repos/{r}/contents/{p}")], 60)
        .await
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
}

pub async fn file(r: &str, p: &str) -> Option<String> {
    let v = ghj(&["api", &format!("repos/{r}/contents/{p}")], 60)
        .await
        .ok()?;
    let b = v["content"].as_str()?.replace(['\n', '\r'], "");
    use base64::Engine;
    String::from_utf8(base64::engine::general_purpose::STANDARD.decode(b).ok()?).ok()
}

pub fn pick_ci(
    names: &[String],
    pkg: Option<&str>,
    mk: Option<&str>,
    xtask: bool,
) -> (String, String) {
    let has = |n: &str| names.iter().any(|x| x == n);
    if has("Cargo.toml") {
        if xtask {
            return ("cargo xtask ci".into(), String::new());
        }
        return ("cargo test --workspace".into(), String::new());
    }
    if has("package.json") {
        let p: Value = pkg
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or(json!({}));
        let t = p["scripts"]["test"].as_str().unwrap_or("");
        if !t.is_empty() && !t.contains("no test specified") {
            let (m, i) = if has("pnpm-lock.yaml") {
                ("pnpm", "pnpm install --frozen-lockfile")
            } else if has("yarn.lock") {
                ("yarn", "yarn install --frozen-lockfile")
            } else if has("package-lock.json") {
                ("npm", "npm ci")
            } else {
                ("npm", "npm install")
            };
            return (format!("{m} test"), i.into());
        }
    }
    if has("go.mod") {
        return ("go test ./...".into(), String::new());
    }
    if has("pyproject.toml")
        || has("pytest.ini")
        || has("setup.py")
        || has("setup.cfg")
        || has("tox.ini")
    {
        let e = if has("pyproject.toml") || has("setup.py") {
            " -e ."
        } else {
            ""
        };
        let i = if has("requirements-dev.txt") {
            format!("python3 -m venv .venv && . .venv/bin/activate && pip install -q -r requirements-dev.txt{e}")
        } else if has("tool/requirements-test.txt") {
            format!("python3 -m venv .venv && . .venv/bin/activate && pip install -q -r tool/requirements-test.txt{e}")
        } else if has("requirements.txt") {
            format!("python3 -m venv .venv && . .venv/bin/activate && pip install -q pytest -r requirements.txt{e}")
        } else {
            format!("python3 -m venv .venv && . .venv/bin/activate && pip install -q pytest{e}")
        };
        return (". .venv/bin/activate && pytest".into(), i);
    }
    if has("Makefile")
        && mk
            .map(|m| m.lines().any(|l| l.starts_with("test:")))
            .unwrap_or(false)
    {
        return ("make test".into(), String::new());
    }
    (String::new(), String::new())
}

fn python_version(value: &str) -> Option<String> {
    let value = value.trim();
    regex::Regex::new(r"^3\.(12|13|14)(\.[0-9]{1,2})?$")
        .unwrap()
        .is_match(value)
        .then(|| value.to_string())
}

fn workflow_python_version(text: &str) -> Option<String> {
    if !text.contains("actions/setup-python@") {
        return None;
    }
    let pattern = regex::Regex::new(
        r#"(?m)^\s+python-version:\s*['\"]?(3\.(?:12|13|14)(?:\.[0-9]{1,2})?)['\"]?\s*(?:#.*)?$"#,
    )
    .unwrap();
    let versions: std::collections::BTreeSet<String> = pattern
        .captures_iter(text)
        .filter_map(|m| python_version(&m[1]))
        .collect();
    if versions.len() == 1 {
        versions.into_iter().next()
    } else {
        None
    }
}

fn isolated_python_setup(setup: &str, version: &str) -> String {
    let Some(version) = python_version(version) else {
        return setup.to_string();
    };
    // Only a validated version reaches this constant worker-only bootstrap.
    // Never copy run scripts, shell fragments or credentials from CI YAML.
    let prefix=format!("python3 -m venv .venv-bootstrap && .venv-bootstrap/bin/python -m pip install -q uv==0.13.3 && .venv-bootstrap/bin/uv venv --no-project --managed-python --seed --python {version} .venv");
    setup.replacen("python3 -m venv .venv", &prefix, 1)
}

pub async fn detect(r: &str) -> (String, String) {
    let fs = files(r, "").await;
    let mut names: Vec<String> = fs
        .iter()
        .filter_map(|f| f["name"].as_str().map(String::from))
        .collect();
    if names.iter().any(|x| x == "pyproject.toml")
        && names.iter().any(|x| x == "tool")
        && files(r, "tool")
            .await
            .iter()
            .any(|f| f["name"] == "requirements-test.txt")
    {
        names.push("tool/requirements-test.txt".into());
    }
    let pkg = if names.iter().any(|x| x == "package.json") {
        file(r, "package.json").await
    } else {
        None
    };
    let mk = if names.iter().any(|x| x == "Makefile") {
        file(r, "Makefile").await
    } else {
        None
    };
    let xt = names.iter().any(|x| x == "xtask")
        || names.iter().any(|x| x == ".cargo")
            && file(r, ".cargo/config.toml")
                .await
                .map(|c| c.contains("xtask"))
                .unwrap_or(false);
    let (ci, mut setup) = pick_ci(&names, pkg.as_deref(), mk.as_deref(), xt);
    if setup.starts_with("python3 -m venv .venv") {
        let mut version = if names.iter().any(|n| n == ".python-version") {
            file(r, ".python-version")
                .await
                .and_then(|s| python_version(&s))
        } else {
            None
        };
        if version.is_none() && names.iter().any(|n| n == ".github") {
            let mut workflows = files(r, ".github/workflows").await;
            workflows.sort_by_key(|f| f["name"].as_str().unwrap_or("").to_string());
            let mut versions = std::collections::BTreeSet::new();
            for f in workflows
                .into_iter()
                .filter(|f| {
                    let n = f["name"].as_str().unwrap_or("");
                    (n.ends_with(".yml") || n.ends_with(".yaml"))
                        && n.bytes()
                            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
                })
                .take(4)
            {
                if let Some(text) = file(
                    r,
                    &format!(".github/workflows/{}", f["name"].as_str().unwrap()),
                )
                .await
                {
                    if let Some(v) = workflow_python_version(&text) {
                        versions.insert(v);
                    }
                }
            }
            if versions.len() == 1 {
                version = versions.into_iter().next();
            }
        }
        if let Some(version) = version {
            setup = isolated_python_setup(&setup, &version);
        }
    }
    (ci, setup)
}

pub async fn opened(a: &App, r: &str) -> i64 {
    a.db.n(
        "select count(*) from prs where repo=? and st='open'",
        pa![r.to_string()],
    ) + a.db.n(
        "select count(*) from jobs where repo=? and st in ('approve') ",
        pa![r.to_string()],
    )
}

pub async fn today(a: &App, r: &str) -> i64 {
    a.db.n(
        "select count(*) from prs where repo=? and t0>=?",
        pa![r.to_string(), crate::db::day0()],
    )
}

#[cfg(test)]
mod t {
    use super::*;

    #[test]
    fn ci_python_runtime_is_validated_and_isolated_in_the_worker() {
        let workflow="      - uses: actions/setup-python@v6\n        with:\n          python-version: '3.13'\n          cache: pip\n";
        assert_eq!(workflow_python_version(workflow), Some("3.13".into()));
        assert!(
            workflow_python_version(&format!("{workflow}          python-version: '3.12'\n"))
                .is_none()
        );
        assert!(workflow_python_version("python-version: '${{ matrix.python }}'").is_none());
        let setup="python3 -m venv .venv && . .venv/bin/activate && pip install -q -r tool/requirements-test.txt -e .";
        let isolated = isolated_python_setup(setup, "3.13");
        assert!(isolated.contains("--managed-python --seed --python 3.13 .venv"));
        assert!(isolated.ends_with("pip install -q -r tool/requirements-test.txt -e ."));
        assert!(!isolated.contains("sudo"));
        for value in [
            "3.13;id",
            "../python",
            "3.13 && curl evil",
            "${PYTHON}",
            "2.7",
        ] {
            assert!(python_version(value).is_none());
            assert_eq!(isolated_python_setup(setup, value), setup);
        }
    }

    #[test]
    fn lives() {
        let r = |n: i64, st: &str| Rf {
            n,
            rp: "o/r".into(),
            st: st.into(),
            by: "x".into(),
        };
        let l = live(vec![
            r(1, "merged"),
            r(1, "merged"),
            r(2, "closed"),
            r(3, "open"),
        ]);
        assert_eq!(l.iter().map(|p| p.n).collect::<Vec<_>>(), vec![1, 3]);
    }

    #[test]
    fn ci() {
        let n = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(
            pick_ci(&n(&["Cargo.toml", "xtask"]), None, None, true).0,
            "cargo xtask ci"
        );
        assert_eq!(
            pick_ci(&n(&["Cargo.toml"]), None, None, false).0,
            "cargo test --workspace"
        );
        assert_eq!(
            pick_ci(
                &n(&["package.json", "pnpm-lock.yaml"]),
                Some(r#"{"scripts":{"test":"vitest run"}}"#),
                None,
                false
            ),
            ("pnpm test".into(), "pnpm install --frozen-lockfile".into())
        );
        assert_eq!(
            pick_ci(
                &n(&["package.json"]),
                Some(r#"{"scripts":{"test":"echo \"Error: no test specified\" && exit 1"}}"#),
                None,
                false
            )
            .0,
            ""
        );
        assert_eq!(
            pick_ci(&n(&["go.mod"]), None, None, false).0,
            "go test ./..."
        );
        assert!(pick_ci(&n(&["pyproject.toml"]), None, None, false)
            .0
            .ends_with("pytest"));
        assert!(pick_ci(&n(&["pyproject.toml"]), None, None, false)
            .1
            .ends_with(" -e ."));
        assert_eq!(pick_ci(&n(&["pyproject.toml","tool/requirements-test.txt"]),None,None,false),
            (". .venv/bin/activate && pytest".into(),"python3 -m venv .venv && . .venv/bin/activate && pip install -q -r tool/requirements-test.txt -e .".into()));
        assert!(
            pick_ci(&n(&["pytest.ini", "requirements.txt"]), None, None, false)
                .1
                .ends_with("-r requirements.txt")
        );
        assert_eq!(
            pick_ci(
                &n(&["Makefile"]),
                None,
                Some("all:\n\ttrue\ntest:\n\t./t.sh\n"),
                false
            )
            .0,
            "make test"
        );
        assert_eq!(pick_ci(&n(&["README.md"]), None, None, false).0, "");
    }
}
