//! Reconciliação periódica e diagnóstico consultivo das PRs.
//! O merge é opt-in por repositório, sujeito aos gates conservadores definidos
//! em steward_merge; a triagem nunca fecha PRs nem altera branches.
use crate::app::{sl, Ax};
use crate::db::now;
use crate::pa;
use crate::sh::ghj;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

// Use the paginated REST inventory as the completeness authority. The CLI
// batch is only an enrichment optimization, never proof that all PRs were read.
const DETAIL_FIELDS: &str = "number,title,body,url,isDraft,headRefOid,baseRefName,baseRefOid,createdAt,updatedAt,mergeStateStatus,reviewDecision,statusCheckRollup,files,author";
const DETAIL_BATCH: usize = 1000;
#[derive(Clone, Debug, Eq, PartialEq)]
struct PrIdentity {
    head_sha: String,
    base_sha: String,
    base_ref: String,
    updated_at: String,
}

type Inventory = BTreeMap<i64, PrIdentity>;

fn inventory_row(row: &Value) -> Result<(i64, PrIdentity), String> {
    let number = row["number"]
        .as_i64()
        .filter(|n| *n > 0)
        .ok_or("PR without a valid number")?;
    if row["state"] != "open" {
        return Err(format!("PR #{number} changed state during inventory"));
    }
    let sha = |v: &Value| -> Result<String, String> {
        v.as_str()
            .filter(|s| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            .map(String::from)
            .ok_or_else(|| format!("PR #{number} missing valid SHA"))
    };
    let updated = row["updated_at"]
        .as_str()
        .filter(|s| chrono::DateTime::parse_from_rfc3339(s).is_ok())
        .ok_or("PR without valid updated_at")?;
    let base_ref = row["base"]["ref"]
        .as_str()
        .filter(|name| !name.trim().is_empty())
        .ok_or("PR without a valid base ref")?;
    Ok((
        number,
        PrIdentity {
            head_sha: sha(&row["head"]["sha"])?,
            base_sha: sha(&row["base"]["sha"])?,
            base_ref: base_ref.to_string(),
            updated_at: updated.to_string(),
        },
    ))
}

fn append_inventory(inventory: &mut Inventory, rows: &[Value]) -> Result<(), String> {
    for row in rows {
        let (number, identity) = inventory_row(row)?;
        if inventory.insert(number, identity).is_some() {
            return Err(format!("Duplicate PR #{number} in paginated inventory"));
        }
    }
    Ok(())
}

async fn inventory(repo: &str) -> Result<Inventory, String> {
    let mut all = Inventory::new();
    let mut page = 1_u64;
    loop {
        let endpoint = format!(
            "repos/{repo}/pulls?state=open&sort=created&direction=asc&per_page=100&page={page}"
        );
        let data = ghj(&["api", &endpoint], 90).await?;
        let rows = data.as_array().ok_or("Invalid paginated PR inventory")?;
        if rows.len() > 100 {
            return Err("Invalid PR page size".into());
        }
        append_inventory(&mut all, rows)?;
        if rows.len() < 100 {
            return Ok(all);
        }
        page = page.checked_add(1).ok_or("PR page counter overflow")?;
    }
}

fn detail_matches(row: &Value, number: i64, identity: &PrIdentity) -> bool {
    row["number"] == number
        && row["headRefOid"] == identity.head_sha
        && row["baseRefOid"] == identity.base_sha
        && row["baseRefName"] == identity.base_ref
        && row["updatedAt"] == identity.updated_at
        && row["title"].is_string()
        && row["body"].is_string()
        && row["url"].is_string()
        && row["isDraft"].is_boolean()
        && row["baseRefName"].is_string()
        && row["statusCheckRollup"].is_array()
        && row["files"].is_array()
}

async fn complete_open_prs(repo: &str) -> Result<Vec<Value>, String> {
    let before = inventory(repo).await?;
    let mut details = BTreeMap::new();
    if !before.is_empty() {
        let limit = before.len().min(DETAIL_BATCH).to_string();
        let batch = ghj(
            &[
                "pr",
                "list",
                "-R",
                repo,
                "--state",
                "open",
                "--limit",
                &limit,
                "--json",
                DETAIL_FIELDS,
            ],
            120,
        )
        .await?;
        let rows = batch.as_array().ok_or("Invalid PR details batch")?;
        for row in rows {
            let number = row["number"].as_i64().ok_or("PR details missing number")?;
            let identity = before
                .get(&number)
                .ok_or("PR inventory changed during enrichment")?;
            if !detail_matches(row, number, identity)
                || details.insert(number, row.clone()).is_some()
            {
                return Err(format!(
                    "PR #{number} has inconsistent or duplicate details"
                ));
            }
        }
        // Beyond the batch limit, obtain the remaining details individually.
        // Any failure aborts the entire scan; no automatic actions use a partial set.
        for (number, identity) in &before {
            if details.contains_key(number) {
                continue;
            }
            let row = ghj(
                &[
                    "pr",
                    "view",
                    &number.to_string(),
                    "-R",
                    repo,
                    "--json",
                    DETAIL_FIELDS,
                ],
                60,
            )
            .await?;
            if !detail_matches(&row, *number, identity) {
                return Err(format!("PR #{number} changed or has incomplete details"));
            }
            details.insert(*number, row);
        }
    }
    if inventory(repo).await? != before {
        return Err("PR inventory changed while scanning; retry before taking actions".into());
    }
    Ok(details.into_values().collect())
}

pub(crate) const STATES: [&str; 8] = [
    "draft",
    "conflito",
    "duplicado_possivel",
    "sobreposicao",
    "ci_falhou",
    "ci_pendente",
    "revisao_pendente",
    "revisao_final_necessaria",
];

/// Counts the complete scan by the same state used to prioritize individual PRs.
pub(crate) fn state_counts(report: &[Value]) -> Value {
    let mut counts = json!({
        "draft": 0,
        "conflito": 0,
        "duplicado_possivel": 0,
        "sobreposicao": 0,
        "ci_falhou": 0,
        "ci_pendente": 0,
        "revisao_pendente": 0,
        "revisao_final_necessaria": 0
    });
    for pr in report {
        if let Some(state) = pr["state"].as_str().filter(|state| STATES.contains(state)) {
            counts[state] = json!(counts[state].as_i64().unwrap_or(0) + 1);
        }
    }
    counts
}

/// Reviews automáticas não constituem provas de testes.
fn is_review_bot(check: &Value) -> bool {
    let name = check["name"]
        .as_str()
        .or_else(|| check["context"].as_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let app = check["app"]["slug"]
        .as_str()
        .unwrap_or("")
        .to_ascii_lowercase();
    name.contains("coderabbit") || app.contains("coderabbit")
}

/// Exigir um nome que identifique testes de forma explícita.
/// Um check isolado de lint, build ou análise estática não certifica execução de testes.
pub(crate) fn is_test_check(check: &Value) -> bool {
    if is_review_bot(check) {
        return false;
    }
    let name = check["name"]
        .as_str()
        .or_else(|| check["context"].as_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    name.split(|c: char| !c.is_ascii_alphanumeric())
        .any(|part| {
            matches!(
                part,
                "test"
                    | "tests"
                    | "testing"
                    | "unit"
                    | "integration"
                    | "e2e"
                    | "smoke"
                    | "pytest"
                    | "jest"
                    | "vitest"
                    | "mocha"
                    | "playwright"
            )
        })
}

fn work_files(pr: &Value) -> BTreeSet<String> {
    pr["files"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|f| f["path"].as_str())
        .filter(|p| {
            !p.ends_with(".test.ts")
                && !p.ends_with(".test.tsx")
                && !p.ends_with(".spec.ts")
                && !p.ends_with(".spec.tsx")
                && !p.starts_with("docs/")
                && !p.starts_with(".github/")
                && !p.ends_with(".md")
        })
        .map(str::to_string)
        .collect()
}

pub(crate) fn issue_refs(pr: &Value) -> BTreeSet<String> {
    let source = format!(
        "{}\n{}",
        pr["title"].as_str().unwrap_or(""),
        pr["body"].as_str().unwrap_or("")
    );
    let re = regex::Regex::new(r"(?i)\b(?:fix(?:e[sd])?|close[sd]?|resolve[sd]?)\s*:?\s+#(\d+)\b")
        .unwrap();
    re.captures_iter(&source)
        .filter_map(|c| c.get(1).map(|m| m.as_str().to_string()))
        .collect()
}

fn check_state(pr: &Value) -> &'static str {
    let Some(checks) = pr["statusCheckRollup"].as_array() else {
        return "nao_verificado";
    };
    let checks: Vec<_> = checks.iter().filter(|c| !is_review_bot(c)).collect();
    if checks.is_empty() {
        return "nao_verificado";
    }
    if checks.iter().any(|c| {
        c["conclusion"] == "FAILURE"
            || c["conclusion"] == "CANCELLED"
            || c["conclusion"] == "TIMED_OUT"
            || c["state"] == "FAILURE"
            || c["state"] == "ERROR"
    }) {
        return "falhou";
    }
    if !checks.iter().any(|c| is_test_check(c)) {
        return "nao_verificado";
    }
    let success = |c: &&Value| c["conclusion"] == "SUCCESS" || c["state"] == "SUCCESS";
    let neutral = |c: &&Value| c["conclusion"] == "SKIPPED" || c["conclusion"] == "NEUTRAL";
    // Os checks opcionais ignorados não bloqueiam, mas é obrigatório
    // pelo menos um teste realmente executado com sucesso.
    if checks.iter().any(|c| is_test_check(c) && success(c))
        && checks.iter().all(|c| success(c) || neutral(c))
    {
        return "aprovado";
    }
    "pendente"
}

pub fn assess(prs: &[Value]) -> Vec<Value> {
    let paths: Vec<_> = prs.iter().map(work_files).collect();
    let issues: Vec<_> = prs.iter().map(issue_refs).collect();
    prs.iter()
        .enumerate()
        .map(|(i, p)| {
            let number = p["number"].as_i64().unwrap_or(0);
            let mut overlaps = BTreeSet::new();
            let mut duplicates = BTreeSet::new();
            for (j, other) in prs.iter().enumerate() {
                if i == j {
                    continue;
                }
                let n = other["number"].as_i64().unwrap_or(0);
                if n <= 0 {
                    continue;
                }
                let same_issue = !issues[i].is_empty() && !issues[i].is_disjoint(&issues[j]);
                if same_issue {
                    duplicates.insert(n);
                }
                if !paths[i].is_empty() && !paths[i].is_disjoint(&paths[j]) {
                    overlaps.insert(n);
                }
            }
            let checks = check_state(p);
            let draft = p["isDraft"].as_bool() != Some(false);
            let merge_state = p["mergeStateStatus"].as_str().unwrap_or("");
            let review = p["reviewDecision"].as_str().unwrap_or("");
            // A classificação é informativa: nunca equivale a autorização de merge.
            let state = if draft {
                "draft"
            } else if merge_state == "DIRTY" {
                "conflito"
            } else if !duplicates.is_empty() {
                "duplicado_possivel"
            } else if !overlaps.is_empty() {
                "sobreposicao"
            } else if checks == "falhou" {
                "ci_falhou"
            } else if checks != "aprovado" {
                "ci_pendente"
            } else if review != "APPROVED" {
                "revisao_pendente"
            } else {
                "revisao_final_necessaria"
            };
            let (priority, action) = match state {
                "revisao_pendente" if review == "CHANGES_REQUESTED" => (
                    0,
                    "Analisar alterações solicitadas; encaminhar apenas PRs próprias",
                ),
                "ci_falhou" => (1, "Investigar a primeira falha de CI"),
                "conflito" => (2, "Resolver conflitos e repetir validação"),
                "duplicado_possivel" => (3, "Comparar as PRs da mesma issue"),
                "sobreposicao" => (4, "Rever a sobreposição de ficheiros"),
                "revisao_final_necessaria" => (5, "Revalidar gates antes de integrar"),
                "ci_pendente" => (6, "Aguardar ou investigar testes pendentes"),
                "revisao_pendente" => (7, "Solicitar revisão independente"),
                "draft" => (8, "Concluir alterações e testes da Draft"),
                _ => (9, "Investigar estado da PR"),
            };
            json!({
                "priority": priority,
                "next_action": action,
                "number": number,
                "title": p["title"],
                "url": p["url"],
                "head": p["headRefOid"],
                "head_sha": p["headRefOid"],
                "base": p["baseRefName"],
                "base_sha": p["baseRefOid"],
                "created_at": p["createdAt"],
                "updated_at": p["updatedAt"],
                "draft": draft,
                "checks": checks,
                "review": review,
                "merge_state": merge_state,
                "state": state,
                "overlaps": overlaps.into_iter().collect::<Vec<_>>(),
                "possible_duplicates": duplicates.into_iter().collect::<Vec<_>>(),
                "files": paths[i].iter().cloned().collect::<Vec<_>>()
            })
        })
        .collect()
}

fn valid_git_sha(value: &Value) -> Option<&str> {
    value
        .as_str()
        .filter(|sha| sha.len() == 40 && sha.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

fn common_base(prs: &[Value], members: &[usize]) -> Option<Value> {
    let first = prs.get(*members.first()?)?;
    let branch = first["baseRefName"]
        .as_str()
        .filter(|name| !name.is_empty())?;
    let sha = valid_git_sha(&first["baseRefOid"])?;
    members
        .iter()
        .map(|index| &prs[*index])
        .all(|pr| pr["baseRefName"] == branch && valid_git_sha(&pr["baseRefOid"]) == Some(sha))
        .then(|| json!({"branch":branch,"sha":sha}))
}

const CAUSE_SECTION_HEADINGS: [&str; 3] = ["Cause", "Root Cause", "Underlying Cause"];

fn is_cause_section_heading(heading: &str) -> bool {
    CAUSE_SECTION_HEADINGS
        .iter()
        .any(|candidate| heading.eq_ignore_ascii_case(candidate))
}

fn cause_statement_fingerprint(pr: &Value) -> Option<String> {
    if pr["isDraft"] != false || pr["reviewDecision"] != "APPROVED" || check_state(pr) != "aprovado"
    {
        return None;
    }
    let body = pr["body"].as_str().filter(|body| body.len() <= 32 * 1024)?;
    let mut cause_count = 0;
    let mut in_fence: Option<(char, usize)> = None;
    let mut cause_lines = Vec::new();
    let mut collecting = false;
    let mut ended_by_fix = false;

    for line in body.lines() {
        let trimmed = line.trim();
        if let Some((marker, opening_len)) = in_fence {
            let closing_len = trimmed
                .chars()
                .take_while(|character| *character == marker)
                .count();
            if closing_len >= opening_len && trimmed[closing_len..].trim().is_empty() {
                in_fence = None;
            }
            continue;
        }
        if let Some(marker @ ('`' | '~')) = trimmed.chars().next() {
            let opening_len = trimmed
                .chars()
                .take_while(|character| *character == marker)
                .count();
            if opening_len >= 3 {
                in_fence = Some((marker, opening_len));
                continue;
            }
        }
        if let Some(heading) = trimmed
            .strip_prefix("## ")
            .filter(|_| !trimmed.starts_with("###"))
        {
            if is_cause_section_heading(heading.trim()) {
                cause_count += 1;
                if cause_count != 1 {
                    return None;
                }
                collecting = true;
                continue;
            }
            if collecting {
                if heading.trim().eq_ignore_ascii_case("Fix") {
                    ended_by_fix = true;
                    collecting = false;
                    continue;
                }
                return None;
            }
        }
        if collecting {
            cause_lines.push(line.trim());
        }
    }

    if cause_count != 1 || !ended_by_fix {
        return None;
    }
    let normalized = cause_lines
        .join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    if normalized.len() < 16
        || normalized.len() > 2048
        || matches!(
            normalized.as_str(),
            "unknown" | "unknown cause" | "not applicable" | "n/a" | "todo" | "tbd"
        )
    {
        return None;
    }
    Some(hex::encode(Sha256::digest(normalized.as_bytes())))
}

/// Builds advisory-only work plans from exact PR snapshot evidence. It does
/// not authorize execution or mutate issue state.
fn change_plan(prs: &[Value]) -> Value {
    let empty = || json!({"suggested_groups":[],"parallel_candidates":[]});
    let mut numbers = BTreeSet::new();
    for pr in prs {
        let Some(number) = pr["number"].as_i64().filter(|number| *number > 0) else {
            return empty();
        };
        if !numbers.insert(number)
            || !pr["title"].is_string()
            || !pr["body"].is_string()
            || !pr["files"].is_array()
        {
            return empty();
        }
    }

    let issues: Vec<_> = prs.iter().map(issue_refs).collect();
    let paths: Vec<_> = prs.iter().map(work_files).collect();
    let causes: Vec<_> = prs.iter().map(cause_statement_fingerprint).collect();
    let mut adjacency = vec![BTreeSet::new(); prs.len()];
    let mut relationships = Vec::new();

    for i in 0..prs.len() {
        for j in i + 1..prs.len() {
            let shared_issues: Vec<_> = issues[i].intersection(&issues[j]).cloned().collect();
            let shared_paths: Vec<_> = paths[i].intersection(&paths[j]).cloned().collect();
            let shared_cause = causes[i]
                .as_ref()
                .filter(|fingerprint| causes[j].as_ref() == Some(*fingerprint))
                .cloned();
            if shared_issues.is_empty() && shared_paths.is_empty() && shared_cause.is_none() {
                continue;
            }
            adjacency[i].insert(j);
            adjacency[j].insert(i);
            relationships.push((i, j, shared_issues, shared_paths, shared_cause));
        }
    }

    let mut visited = vec![false; prs.len()];
    let mut suggested_groups = Vec::new();
    for start in 0..prs.len() {
        if visited[start] || adjacency[start].is_empty() {
            continue;
        }
        let mut stack = vec![start];
        let mut members = Vec::new();
        visited[start] = true;
        while let Some(index) = stack.pop() {
            members.push(index);
            for adjacent in &adjacency[index] {
                if !visited[*adjacent] {
                    visited[*adjacent] = true;
                    stack.push(*adjacent);
                }
            }
        }
        members.sort_by_key(|index| prs[*index]["number"].as_i64().unwrap_or_default());
        let member_set: BTreeSet<_> = members.iter().copied().collect();
        let evidence: Vec<_> = relationships
            .iter()
            .filter(|(left, right, _, _, _)| member_set.contains(left) && member_set.contains(right))
            .map(|(left, right, shared_issues, shared_paths, shared_cause)| {
                json!({
                    "pull_requests":[prs[*left]["number"],prs[*right]["number"]],
                    "shared_closing_issue_refs":shared_issues,
                    "overlapping_work_files":shared_paths,
                    "matching_cause_statement_sha256":shared_cause.as_ref().map(|fingerprint| format!("sha256:{fingerprint}"))
                })
            })
            .collect();
        let common_cause_evidence: Vec<_> = relationships
            .iter()
            .filter(|(left, right, _, _, cause)| {
                member_set.contains(left) && member_set.contains(right) && cause.is_some()
            })
            .map(|(left, right, _, _, cause)| {
                json!({
                    "pull_requests":[prs[*left]["number"],prs[*right]["number"]],
                    "method":"normalized_markdown_cause_section_match",
                    "fingerprint":format!("sha256:{}",cause.as_deref().unwrap_or_default())
                })
            })
            .collect();
        let pull_requests: Vec<_> = members
            .iter()
            .map(|index| prs[*index]["number"].clone())
            .collect();
        suggested_groups.push(json!({
            "pull_requests":pull_requests,
            "observed_identities":members.iter().map(|index| json!({
                "number":prs[*index]["number"],
                "head_sha":prs[*index]["headRefOid"],
                "base_sha":prs[*index]["baseRefOid"],
                "base":prs[*index]["baseRefName"],
                "updated_at":prs[*index]["updatedAt"]
            })).collect::<Vec<_>>(),
            "evidence":evidence,
            "suggestion":"review_together",
            "semantic_common_cause":if common_cause_evidence.is_empty() { "unclassified" } else { "cause_statement_match_candidate" },
            "common_cause_evidence":common_cause_evidence,
            "issues_auto_closed":false,
            "common_base_snapshot":common_base(prs,&members),
            "execution_revalidation":{"status":"pending","checked_identities":[]},
            "base_revalidation_required_before_execution":true,
            "execution_authorized":false
        }));
    }
    suggested_groups.sort_by_key(|group| group["pull_requests"][0].as_i64().unwrap_or_default());

    let mut parallel_candidates = Vec::new();
    for i in 0..prs.len() {
        for j in i + 1..prs.len() {
            let (Some(left_number), Some(right_number)) =
                (prs[i]["number"].as_i64(), prs[j]["number"].as_i64())
            else {
                continue;
            };
            if issues[i].is_empty()
                || issues[j].is_empty()
                || !issues[i].is_disjoint(&issues[j])
                || paths[i].is_empty()
                || paths[j].is_empty()
                || !paths[i].is_disjoint(&paths[j])
                || !adjacency[i].is_empty()
                || !adjacency[j].is_empty()
                || prs[i]["isDraft"] != false
                || prs[j]["isDraft"] != false
                || valid_git_sha(&prs[i]["headRefOid"]).is_none()
                || valid_git_sha(&prs[j]["headRefOid"]).is_none()
            {
                continue;
            }
            let Some(base) = common_base(prs, &[i, j]) else {
                continue;
            };
            parallel_candidates.push(json!({
                "pull_requests":[
                    {"number":left_number,"head_sha":prs[i]["headRefOid"],"base_sha":prs[i]["baseRefOid"],"base":prs[i]["baseRefName"],"updated_at":prs[i]["updatedAt"],"closing_issue_refs":issues[i]},
                    {"number":right_number,"head_sha":prs[j]["headRefOid"],"base_sha":prs[j]["baseRefOid"],"base":prs[j]["baseRefName"],"updated_at":prs[j]["updatedAt"],"closing_issue_refs":issues[j]}
                ],
                "disjoint_work_files":[paths[i].iter().collect::<Vec<_>>(),paths[j].iter().collect::<Vec<_>>()],
                "common_base_snapshot":base,
                "base_revalidation_required_before_execution":true,
                "base_revalidation":{"status":"pending"},
                "execution_authorized":false,
                "issues_auto_closed":false
            }));
        }
    }
    parallel_candidates.sort_by_key(|candidate| {
        candidate["pull_requests"][0]["number"]
            .as_i64()
            .unwrap_or_default()
    });

    json!({
        "suggested_groups":suggested_groups,
        "parallel_candidates":parallel_candidates
    })
}

fn encode_path_segment(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            use std::fmt::Write;
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

fn candidate_members_match_inventory(candidate: &Value, observed: &Inventory) -> bool {
    let Some(members) = candidate["pull_requests"].as_array() else {
        return false;
    };
    if members.len() != 2 {
        return false;
    }
    let base_sha = valid_git_sha(&candidate["common_base_snapshot"]["sha"]);
    let Some(base_sha) = base_sha else {
        return false;
    };
    let Some(base_ref) = candidate["common_base_snapshot"]["branch"].as_str() else {
        return false;
    };
    let mut numbers = BTreeSet::new();
    members.iter().all(|member| {
        let Some(number) = member["number"].as_i64().filter(|number| *number > 0) else {
            return false;
        };
        let Some(head_sha) = valid_git_sha(&member["head_sha"]) else {
            return false;
        };
        let Some(member_base_sha) = valid_git_sha(&member["base_sha"]) else {
            return false;
        };
        if member["base"].as_str() != Some(base_ref) {
            return false;
        }
        let Some(updated_at) = member["updated_at"].as_str() else {
            return false;
        };
        numbers.insert(number)
            && member_base_sha == base_sha
            && observed.get(&number).is_some_and(|identity| {
                identity.head_sha == head_sha
                    && identity.base_sha == base_sha
                    && identity.base_ref == base_ref
                    && identity.updated_at == updated_at
            })
    }) && numbers.len() == members.len()
}

fn suggested_group_identity_match(group: &Value, observed: &Inventory) -> Option<bool> {
    let numbers = group["pull_requests"].as_array()?;
    let identities = group["observed_identities"].as_array()?;
    let base_sha = valid_git_sha(&group["common_base_snapshot"]["sha"])?;
    let base_ref = group["common_base_snapshot"]["branch"]
        .as_str()
        .filter(|branch| !branch.trim().is_empty())?;
    if numbers.len() < 2 || numbers.len() != identities.len() {
        return None;
    }

    let mut seen = BTreeSet::new();
    for (number_value, identity) in numbers.iter().zip(identities) {
        let number = identity["number"].as_i64().filter(|number| *number > 0)?;
        let head_sha = valid_git_sha(&identity["head_sha"])?;
        let member_base_sha = valid_git_sha(&identity["base_sha"])?;
        let member_base = identity["base"]
            .as_str()
            .filter(|branch| !branch.trim().is_empty())?;
        let updated_at = identity["updated_at"]
            .as_str()
            .filter(|value| chrono::DateTime::parse_from_rfc3339(value).is_ok())?;
        if number_value.as_i64() != Some(number)
            || !seen.insert(number)
            || member_base_sha != base_sha
            || member_base != base_ref
        {
            return None;
        }
        let Some(current) = observed.get(&number) else {
            return Some(false);
        };
        if current.head_sha != head_sha
            || current.base_sha != member_base_sha
            || current.base_ref != member_base
            || current.updated_at != updated_at
        {
            return Some(false);
        }
    }
    Some(true)
}

fn identity_snapshot(number: i64, identity: &PrIdentity) -> Value {
    json!({
        "number":number,
        "head_sha":identity.head_sha,
        "base_sha":identity.base_sha,
        "base":identity.base_ref,
        "updated_at":identity.updated_at
    })
}

fn suggested_group_checked_identities(group: &Value, observed: &Inventory) -> Vec<Value> {
    group["pull_requests"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_i64)
        .filter_map(|number| {
            observed
                .get(&number)
                .map(|identity| identity_snapshot(number, identity))
        })
        .collect()
}

fn detailed_inventory(prs: &[Value]) -> Option<Inventory> {
    let mut snapshot = Inventory::new();
    for pr in prs {
        let number = pr["number"].as_i64().filter(|number| *number > 0)?;
        let head_sha = valid_git_sha(&pr["headRefOid"])?;
        let base_sha = valid_git_sha(&pr["baseRefOid"])?;
        let base_ref = pr["baseRefName"]
            .as_str()
            .filter(|branch| !branch.trim().is_empty())?;
        let updated_at = pr["updatedAt"]
            .as_str()
            .filter(|value| chrono::DateTime::parse_from_rfc3339(value).is_ok())?;
        if snapshot
            .insert(
                number,
                PrIdentity {
                    head_sha: head_sha.to_string(),
                    base_sha: base_sha.to_string(),
                    base_ref: base_ref.to_string(),
                    updated_at: updated_at.to_string(),
                },
            )
            .is_some()
        {
            return None;
        }
    }
    Some(snapshot)
}

async fn base_branch_observation(
    repo: &str,
    branch: &str,
    observations: &mut BTreeMap<String, Result<Option<String>, ()>>,
) -> Result<Option<String>, ()> {
    if let Some(observation) = observations.get(branch) {
        return observation.clone();
    }
    let endpoint = format!("repos/{repo}/branches/{}", encode_path_segment(branch));
    let observation = match ghj(&["api", &endpoint], 40).await {
        Ok(value) if value["name"] == branch => {
            Ok(valid_git_sha(&value["commit"]["sha"]).map(str::to_string))
        }
        Ok(_) => Ok(None),
        Err(_) => Err(()),
    };
    observations.insert(branch.to_string(), observation.clone());
    observation
}

async fn stable_inventory(repo: &str) -> Result<Option<Inventory>, ()> {
    let first = inventory(repo).await.map_err(|_| ())?;
    let second = inventory(repo).await.map_err(|_| ())?;
    Ok((first == second).then_some(second))
}

async fn revalidate_change_plan(repo: &str, plan: &mut Value, prs: &[Value]) -> BTreeSet<i64> {
    let has_groups = plan["suggested_groups"]
        .as_array()
        .is_some_and(|groups| !groups.is_empty());
    let has_candidates = plan["parallel_candidates"]
        .as_array()
        .is_some_and(|candidates| !candidates.is_empty());
    if !has_groups && !has_candidates {
        return BTreeSet::new();
    }
    let expected_inventory = detailed_inventory(prs);
    let current_inventory = inventory(repo).await;
    let mut branch_observations = BTreeMap::<String, Result<Option<String>, ()>>::new();

    if let Some(groups) = plan["suggested_groups"].as_array_mut() {
        for group in groups {
            let status = match (&expected_inventory, &current_inventory) {
                (None, _) => "invalid_snapshot",
                (Some(_), Err(_)) => "unavailable",
                (Some(expected), Ok(observed)) if expected != observed => "stale",
                (Some(_), Ok(observed)) => match suggested_group_identity_match(group, observed) {
                    None => "invalid_snapshot",
                    Some(false) => "stale",
                    Some(true) => {
                        let Some(branch) = group["common_base_snapshot"]["branch"]
                            .as_str()
                            .filter(|branch| !branch.trim().is_empty())
                        else {
                            group["execution_revalidation"] = json!({
                                "status":"invalid_snapshot",
                                "checked_identities":[]
                            });
                            continue;
                        };
                        let Some(expected_sha) =
                            valid_git_sha(&group["common_base_snapshot"]["sha"])
                        else {
                            group["execution_revalidation"] = json!({
                                "status":"invalid_snapshot",
                                "checked_identities":[]
                            });
                            continue;
                        };
                        match base_branch_observation(repo, branch, &mut branch_observations).await
                        {
                            Ok(Some(actual)) if actual == expected_sha => "verified",
                            Ok(Some(_)) => "stale",
                            Ok(None) | Err(()) => "unavailable",
                        }
                    }
                },
            };
            let observed_base_sha = group["common_base_snapshot"]["branch"]
                .as_str()
                .and_then(|branch| branch_observations.get(branch))
                .and_then(|result| result.as_ref().ok())
                .and_then(Option::as_ref);
            group["execution_revalidation"] = json!({
                "status":status,
                "observed_base_sha":observed_base_sha,
                "checked_identities":[]
            });
        }
    }

    if let Some(candidates) = plan["parallel_candidates"].as_array_mut() {
        for candidate in candidates {
            let candidate_status = match (&expected_inventory, &current_inventory) {
                (None, _) => "invalid_snapshot",
                (Some(_), Err(_)) => "unavailable",
                (Some(expected), Ok(observed)) if expected != observed => "stale",
                (Some(_), Ok(observed))
                    if !candidate_members_match_inventory(candidate, observed) =>
                {
                    "stale"
                }
                (Some(_), Ok(_)) => {
                    let Some(branch) = candidate["common_base_snapshot"]["branch"]
                        .as_str()
                        .filter(|branch| !branch.trim().is_empty())
                    else {
                        candidate["base_revalidation"] = json!({"status":"invalid_snapshot"});
                        continue;
                    };
                    let Some(expected_sha) =
                        valid_git_sha(&candidate["common_base_snapshot"]["sha"])
                    else {
                        candidate["base_revalidation"] = json!({"status":"invalid_snapshot"});
                        continue;
                    };
                    match base_branch_observation(repo, branch, &mut branch_observations).await {
                        Ok(Some(actual)) if actual == expected_sha => "verified",
                        Ok(Some(_)) => "stale",
                        Ok(None) | Err(()) => "unavailable",
                    }
                }
            };

            let observed_branch_sha = candidate["common_base_snapshot"]["branch"]
                .as_str()
                .and_then(|branch| branch_observations.get(branch))
                .and_then(|result| result.as_ref().ok())
                .and_then(Option::as_ref);
            candidate["base_revalidation"] = json!({
                "status":candidate_status,
                "observed_branch_sha":observed_branch_sha
            });
        }
    }

    // Branch lookups are remote I/O. Require two matching complete PR
    // inventories afterward, then recheck branch tips before verifying plans.
    let final_inventory = stable_inventory(repo).await;
    let mut final_branch_observations = BTreeMap::<String, Result<Option<String>, ()>>::new();
    let mut blocked = BTreeSet::new();
    if let Some(groups) = plan["suggested_groups"].as_array_mut() {
        for group in groups {
            let prior_status = group["execution_revalidation"]["status"]
                .as_str()
                .unwrap_or("invalid_snapshot")
                .to_string();
            let (status, checked_identities, final_base_sha) = if prior_status != "verified" {
                (prior_status.as_str(), Vec::new(), None)
            } else {
                match (&expected_inventory, &final_inventory) {
                    (None, _) => ("invalid_snapshot", Vec::new(), None),
                    (Some(_), Err(_)) => ("unavailable", Vec::new(), None),
                    (Some(_), Ok(None)) => ("stale", Vec::new(), None),
                    (Some(expected), Ok(Some(observed))) if expected != observed => (
                        "stale",
                        suggested_group_checked_identities(group, observed),
                        None,
                    ),
                    (Some(_), Ok(Some(observed))) => {
                        match suggested_group_identity_match(group, observed) {
                            Some(true) => {
                                let checked = suggested_group_checked_identities(group, observed);
                                let branch = group["common_base_snapshot"]["branch"]
                                    .as_str()
                                    .filter(|branch| !branch.trim().is_empty())
                                    .map(str::to_owned);
                                let expected_sha =
                                    valid_git_sha(&group["common_base_snapshot"]["sha"])
                                        .map(str::to_owned);
                                match (branch, expected_sha) {
                                    (Some(branch), Some(expected_sha)) => {
                                        match base_branch_observation(
                                            repo,
                                            &branch,
                                            &mut final_branch_observations,
                                        )
                                        .await
                                        {
                                            Ok(Some(actual)) => (
                                                if actual == expected_sha {
                                                    "verified"
                                                } else {
                                                    "stale"
                                                },
                                                checked,
                                                Some(actual),
                                            ),
                                            Ok(None) | Err(()) => ("unavailable", checked, None),
                                        }
                                    }
                                    _ => ("invalid_snapshot", Vec::new(), None),
                                }
                            }
                            Some(false) => (
                                "stale",
                                suggested_group_checked_identities(group, observed),
                                None,
                            ),
                            None => ("invalid_snapshot", Vec::new(), None),
                        }
                    }
                }
            };
            group["execution_revalidation"]["status"] = json!(status);
            group["execution_revalidation"]["checked_identities"] = json!(checked_identities);
            if prior_status == "verified" {
                group["execution_revalidation"]["observed_base_sha"] =
                    final_base_sha.map(Value::String).unwrap_or(Value::Null);
            }
            if status != "verified" {
                if let Some(numbers) = group["pull_requests"].as_array() {
                    blocked.extend(numbers.iter().filter_map(Value::as_i64));
                }
            }
        }
    }
    if let Some(candidates) = plan["parallel_candidates"].as_array_mut() {
        for candidate in candidates {
            let prior_status = candidate["base_revalidation"]["status"]
                .as_str()
                .unwrap_or("invalid_snapshot")
                .to_string();
            let (status, final_branch_sha) = if prior_status != "verified" {
                (prior_status.as_str(), None)
            } else {
                match (&expected_inventory, &final_inventory) {
                    (None, _) => ("invalid_snapshot", None),
                    (Some(_), Err(_)) => ("unavailable", None),
                    (Some(_), Ok(None)) => ("stale", None),
                    (Some(expected), Ok(Some(observed)))
                        if expected != observed
                            || !candidate_members_match_inventory(candidate, observed) =>
                    {
                        ("stale", None)
                    }
                    (Some(_), Ok(Some(_))) => {
                        let branch = candidate["common_base_snapshot"]["branch"]
                            .as_str()
                            .filter(|branch| !branch.trim().is_empty())
                            .map(str::to_owned);
                        let expected_sha = valid_git_sha(&candidate["common_base_snapshot"]["sha"])
                            .map(str::to_owned);
                        match (branch, expected_sha) {
                            (Some(branch), Some(expected_sha)) => {
                                match base_branch_observation(
                                    repo,
                                    &branch,
                                    &mut final_branch_observations,
                                )
                                .await
                                {
                                    Ok(Some(actual)) => (
                                        if actual == expected_sha {
                                            "verified"
                                        } else {
                                            "stale"
                                        },
                                        Some(actual),
                                    ),
                                    Ok(None) | Err(()) => ("unavailable", None),
                                }
                            }
                            _ => ("invalid_snapshot", None),
                        }
                    }
                }
            };
            candidate["base_revalidation"]["status"] = json!(status);
            if prior_status == "verified" {
                candidate["base_revalidation"]["observed_branch_sha"] =
                    final_branch_sha.map(Value::String).unwrap_or(Value::Null);
            }
            if status != "verified" {
                if let Some(members) = candidate["pull_requests"].as_array() {
                    blocked.extend(
                        members
                            .iter()
                            .filter_map(|member| member["number"].as_i64()),
                    );
                }
            }
        }
    }
    blocked
}

// Keep the legacy authorization policy in one place. A reviewer's push
// permission applies only to its own CHANGES_REQUESTED review identity.
fn maintainer_comment(comment: &Value, authorized_review_ids: &[String]) -> bool {
    matches!(
        comment["as"].as_str(),
        Some("OWNER" | "MEMBER" | "COLLABORATOR")
    ) || (comment["k"] == "review"
        && comment["t"]
            .as_str()
            .is_some_and(|text| text.starts_with("[review: CHANGES_REQUESTED]"))
        && comment["rid"]
            .as_str()
            .is_some_and(|id| authorized_review_ids.iter().any(|allowed| allowed == id)))
}

// The Steward interprets the review verdict. Keep the existing Watcher
// provider role and maintainer authorization; neither a provider verdict
// nor an unprivileged comment can independently authorize a repair.
struct CommentReviewDecision {
    pub(crate) action_requested: bool,
    pub(crate) change: Option<String>,
    pub(crate) reply: Value,
    pub(crate) draft: Value,
}

fn comment_review_decision(
    verdict: &Value,
    maintainer: bool,
    author: &str,
) -> crate::app::R<CommentReviewDecision> {
    use crate::app::X;
    let action_requested = verdict["act"]
        .as_bool()
        .ok_or_else(|| X::E("Watcher gave no readable action verdict".into()))?;
    let change = if action_requested && maintainer {
        Some(
            verdict["change"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| X::E("missing requested change".into()))?
                .to_string(),
        )
    } else {
        None
    };
    let reply = verdict["reply"].as_str().unwrap_or("").trim();
    let reply = if maintainer && !reply.is_empty() {
        json!({"author":author,"body":crate::sh::head(reply,1500)})
    } else {
        Value::Null
    };
    Ok(CommentReviewDecision {
        action_requested,
        change,
        reply,
        draft: verdict["draft"].clone(),
    })
}

async fn decide_comment_review(
    a: &Ax,
    repo: &str,
    prompt: String,
    maintainer: bool,
    author: &str,
) -> crate::app::R<CommentReviewDecision> {
    use crate::ai::{ask, p, Ask};
    let mut request = Ask::new("watcher", a.md("watcher"), p("watcher"), prompt);
    request.repo = Some(repo.to_string());
    request.ef = Some("low");
    let (_, verdict) = ask(a, request).await?;
    comment_review_decision(&verdict, maintainer, author)
}

// Keep the remote evidence refresh and the transactional admission together.
// Watcher supplies observations; Steward owns the final review admission.
struct CommentReviewEvidence<'a> {
    pub(crate) repo: &'a str,
    pub(crate) number: i64,
    pub(crate) updated: &'a str,
    pub(crate) login: &'a str,
    pub(crate) original: &'a Value,
    pub(crate) comments: &'a [Value],
    pub(crate) authorized_review_ids: &'a [String],
}

impl CommentReviewEvidence<'_> {
    async fn recheck(&self) -> crate::app::R<()> {
        crate::wk::recheck_review_evidence(
            self.repo,
            self.number,
            self.login,
            self.original,
            self.comments,
            self.authorized_review_ids,
        )
        .await
    }
}

// Keep receipt reconciliation, durable ingestion and retry admission in
// Steward. The Watcher receives the outcome, not the database policy.
enum ReviewPreparation {
    Empty,
    Deferred,
    Reserved(crate::db::ReviewAttempt),
}

async fn prepare_comment_review(
    a: &Ax,
    evidence: &CommentReviewEvidence<'_>,
    target: (&str, &str),
    has_pending: bool,
    received_ids: &[String],
) -> crate::app::R<ReviewPreparation> {
    use crate::app::X;
    let repo = evidence.repo;
    let number = evidence.number;
    let updated = evidence.updated;
    if has_pending {
        evidence.recheck().await?;
        let retired =
            a.db.reconcile_review_receipts_for_base(repo, number, updated, target, received_ids)
                .map_err(|e| X::E(e.to_string()))?;
        if retired > 0 {
            a.say(
                "watcher",
                &format!("{repo}#{number}: {retired} receipt(s) no longer in observed pending inventory; no acknowledgement or action"),
                None,
            );
        }
    }
    a.db.receive_review_batch_for_base(repo, number, updated, target, received_ids)
        .map_err(|e| X::E(e.to_string()))?;
    let pending = !received_ids.is_empty()
        || a.db
            .has_pending_review(repo, number)
            .map_err(|e| X::E(e.to_string()))?;
    if !pending {
        return Ok(ReviewPreparation::Empty);
    }
    let attempt =
        a.db.claim_review_attempt_for_base(repo, number, updated, target, now())
            .map_err(|e| X::E(e.to_string()))?;
    Ok(match attempt {
        Some(attempt) => ReviewPreparation::Reserved(attempt),
        None => ReviewPreparation::Deferred,
    })
}

async fn acknowledge_comment_review(
    a: &Ax,
    evidence: CommentReviewEvidence<'_>,
    target: (&str, &str),
    batch: (&[String], Option<&crate::db::ReviewAttempt>),
    reply: &Value,
) -> crate::app::R<()> {
    evidence.recheck().await?;
    a.db.ack_review_for_base(
        evidence.repo,
        evidence.number,
        evidence.updated,
        target,
        batch,
        reply,
    )
    .map_err(|error| crate::app::X::E(error.to_string()))
}

async fn admit_comment_review(
    a: &Ax,
    evidence: CommentReviewEvidence<'_>,
    ids: &[String],
    request: &Value,
    attempt: &crate::db::ReviewAttempt,
) -> crate::app::R<bool> {
    evidence.recheck().await?;
    a.db.queue_review_with_attempt(
        evidence.repo,
        evidence.number,
        evidence.updated,
        ids,
        request,
        attempt,
    )
    .map_err(|error| crate::app::X::E(error.to_string()))
}

// Own the entire automatic open-PR review workflow in Steward. Watcher
// persists the observation, detects changes and delegates here; it does not
// select comments for repair, run review analysis or admit review work.
async fn process_open_review(
    a: &Ax,
    p: Value,
    v: Value,
    me: &str,
    has_pending: bool,
    up: String,
    source_head: String,
) -> crate::app::R<()> {
    use crate::ai::wrap;
    use crate::app::X;
    use crate::wk::{
        comments, defer_oversized_comments, errm, guard_repo, pending_checked, pushers,
    };

    let r = p["repo"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| X::E("tracked PR without repository".into()))?
        .to_string();
    let n = p["num"]
        .as_i64()
        .filter(|n| *n > 0)
        .ok_or_else(|| X::E("tracked PR without number".into()))?;
    let tag = format!("{r}#{n}");
    let hd = format!(
        "{}/{}",
        v["headRepositoryOwner"]["login"].as_str().unwrap_or(""),
        v["headRepository"]["name"].as_str().unwrap_or("")
    );
    let hrn = v["headRefName"].as_str().unwrap_or("").to_string();
    let first = !p["d"]["seen"].as_bool().unwrap_or(false);
    let cs = match comments(&r, n, me).await {
        Ok(x) => x,
        Err(e) => {
            a.say(
                "watcher",
                &format!("{tag}: {}", crate::sh::head(&errm(&e), 200)),
                None,
            );
            return Ok(());
        }
    };
    let cr: Vec<String> = if v["reviewDecision"] == "CHANGES_REQUESTED" {
        match pushers(&r, n).await {
            Ok(ids) => ids,
            Err(error) => {
                a.say(
                    "watcher",
                    &format!(
                        "{tag}: reviewer permissions unavailable: {}",
                        crate::sh::head(&error, 160)
                    ),
                    None,
                );
                return Ok(());
            }
        }
    } else {
        vec![]
    };
    let observed_comments = cs.clone();
    let mut nw = Vec::new();
    for c in cs {
        let id = c["id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or_else(|| X::E("PR comment has no identifier".into()))?;
        if !a
            .db
            .comment_acknowledged(&r, id)
            .map_err(|e| X::E(e.to_string()))?
        {
            nw.push(c);
        }
    }
    let received_ids: Vec<String> = nw
        .iter()
        .filter_map(|c| c["id"].as_str().map(String::from))
        .collect();
    let source_base = v["baseRefOid"]
        .as_str()
        .ok_or_else(|| X::E("open PR base SHA unavailable".into()))?;
    let target = (source_head.as_str(), source_base);
    let evidence = CommentReviewEvidence {
        repo: &r,
        number: n,
        updated: &up,
        login: me,
        original: &v,
        comments: &observed_comments,
        authorized_review_ids: &cr,
    };
    let attempt =
        match prepare_comment_review(a, &evidence, target, has_pending, &received_ids).await? {
            ReviewPreparation::Reserved(attempt) => Some(attempt),
            ReviewPreparation::Empty => None,
            ReviewPreparation::Deferred => {
                a.say(
                    "watcher",
                    &format!("{tag}: review analysis deferred by admission gate"),
                    None,
                );
                return Ok(());
            }
        };
    let mut batch_acked = false;
    let mut outbound = Value::Null;
    if first && !nw.is_empty() {
        let lc = ghj(
            &[
                "pr",
                "view",
                &n.to_string(),
                "-R",
                &r,
                "--json",
                "commits",
                "--jq",
                ".commits[-1].committedDate",
            ],
            60,
        )
        .await
        .map_err(X::E)?;
        nw = pending_checked(nw, lc.as_str().unwrap_or(""))?;
    }
    // Oversized comments remain in the durable inbox without acknowledgement.
    // Other comments can be handled independently; the existing retry
    // window stays active while any receipt remains pending.
    let deferred = defer_oversized_comments(&mut nw);
    let ack_ids: Vec<String> = received_ids
        .iter()
        .filter(|id| !deferred.contains(id.as_str()))
        .cloned()
        .collect();
    if !deferred.is_empty() {
        a.say(
            "watcher",
            &format!(
                "{tag}: {} comment(s) exceed complete Guard input limit; manual review required",
                deferred.len()
            ),
            None,
        );
        if nw.is_empty() && ack_ids.is_empty() {
            if let Some(attempt) = attempt {
                attempt.release().map_err(|e| X::E(e.to_string()))?;
            }
            return Ok(());
        }
    }
    if !nw.is_empty() {
        a.say(
            "watcher",
            &format!("{tag}: {} new comment(s)", nw.len()),
            None,
        );
        let g = guard_repo(
            a,
            nw.iter()
                .map(|c| {
                    (
                        c["id"].as_str().unwrap_or("").to_string(),
                        c["t"].as_str().unwrap_or("").to_string(),
                    )
                })
                .collect(),
            "watcher",
            &r,
        )
        .await?;
        for c in nw.iter().filter(|c| {
            g[c["id"].as_str().unwrap_or("")]["inj"]
                .as_bool()
                .unwrap_or(false)
        }) {
            a.note(
                "Guard: suspicious comment",
                &format!(
                    "{tag} by {}: {}\n{}",
                    c["by"].as_str().unwrap_or(""),
                    g[c["id"].as_str().unwrap_or("")]["why"]
                        .as_str()
                        .unwrap_or(""),
                    v["url"].as_str().unwrap_or("")
                ),
                4,
            );
        }
        let okc: Vec<&Value> = nw
            .iter()
            .filter(|c| {
                !g[c["id"].as_str().unwrap_or("")]["inj"]
                    .as_bool()
                    .unwrap_or(false)
            })
            .collect();
        if !okc.is_empty() {
            let mc: Vec<&Value> = okc
                .iter()
                .filter(|c| maintainer_comment(c, &cr))
                .cloned()
                .collect();
            let ma = !mc.is_empty();
            let src: &Vec<&Value> = if ma { &mc } else { &okc };
            let pv = ghj(
                &[
                    "pr",
                    "view",
                    &n.to_string(),
                    "-R",
                    &r,
                    "--json",
                    "number,body,files,headRefOid,baseRefOid,updatedAt,changedFiles",
                ],
                60,
            )
            .await
            .map_err(X::E)?;
            if pv["number"] != n
                || pv["headRefOid"] != source_head
                || pv["baseRefOid"] != v["baseRefOid"]
                || pv["updatedAt"] != up
                || !pv["files"].as_array().is_some_and(|files| {
                    pv["changedFiles"].as_u64() == Some(files.len() as u64)
                        && files
                            .iter()
                            .all(|f| f["path"].as_str().is_some_and(|p| !p.is_empty()))
                })
            {
                return Err(X::E("PR file list is unavailable".into()));
            }
            let fl = pv["files"]
                .as_array()
                .map(|x| {
                    x.iter()
                        .filter_map(|f| f["path"].as_str())
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default();
            let pr = format!(
                "PR {tag}: {}\n\n{}\n\n{}\n\n{}",
                v["title"].as_str().unwrap_or(""),
                wrap(
                    "description",
                    &crate::sh::head(pv["body"].as_str().unwrap_or(""), 4000)
                ),
                wrap("files", &crate::sh::head(&fl, 2000)),
                src.iter()
                    .map(|c| wrap(
                        c["id"].as_str().unwrap_or(""),
                        &format!(
                            "{} by {} ({})\n\n{}",
                            c["k"].as_str().unwrap_or(""),
                            c["by"].as_str().unwrap_or(""),
                            c["as"].as_str().unwrap_or(""),
                            crate::sh::head(c["t"].as_str().unwrap_or(""), 4000)
                        )
                    ))
                    .collect::<Vec<_>>()
                    .join("\n\n")
            );
            let decision = decide_comment_review(a, &r, pr, ma, me).await?;
            let by = okc
                .iter()
                .filter_map(|c| c["by"].as_str())
                .collect::<Vec<_>>()
                .join(", ");
            let act = decision.action_requested;
            outbound = decision.reply;
            if let Some(ch) = decision.change {
                let data = json!({"change": ch, "comment": crate::sh::head(&mc.iter().map(|c| format!("{}: {}", c["by"].as_str().unwrap_or(""), c["t"].as_str().unwrap_or(""))).collect::<Vec<_>>().join("\n\n"), 6000), "branch": hrn, "head": hd, "test_cmd": p["d"]["test_cmd"],"source_head":source_head});
                let request = json!({"title":v["title"],"url":v["url"],"change":ch,"data":data,"reply":outbound});
                if !admit_comment_review(
                    a,
                    CommentReviewEvidence {
                        repo: &r,
                        number: n,
                        updated: &up,
                        login: me,
                        original: &v,
                        comments: &observed_comments,
                        authorized_review_ids: &cr,
                    },
                    &ack_ids,
                    &request,
                    attempt
                        .as_ref()
                        .ok_or_else(|| X::E("Missing review attempt".into()))?,
                )
                .await?
                {
                    a.say(
                        "watcher",
                        &format!("{tag}: new review deferred until active review finishes"),
                        None,
                    );
                    if let Some(attempt) = attempt {
                        attempt.release().map_err(|e| X::E(e.to_string()))?;
                    }
                    return Ok(());
                }
                batch_acked = true;
                a.flow("watcher", "fixer", "review");
                a.say(
                    "watcher",
                    &format!("{tag}: change requested by {by}, sent to Fixer"),
                    None,
                );
                a.note(
                    "Change requested",
                    &format!(
                        "{tag} ({by}): {ch}\n\nDraft reply:\n{}\n{}",
                        decision.draft.as_str().unwrap_or("-"),
                        v["url"].as_str().unwrap_or("")
                    ),
                    4,
                );
            } else {
                a.say(
                    "watcher",
                    &format!(
                        "{tag}: {by} commented{}",
                        if act && !ma {
                            " (not a maintainer, not applied)"
                        } else {
                            ""
                        }
                    ),
                    None,
                );
                a.note(
                    &format!("Comment on {tag}"),
                    &format!(
                        "{by}: {}\n\nDraft reply:\n{}\n{}",
                        crate::sh::head(
                            okc.last().and_then(|c| c["t"].as_str()).unwrap_or(""),
                            600
                        ),
                        decision.draft.as_str().unwrap_or("-"),
                        v["url"].as_str().unwrap_or("")
                    ),
                    3,
                );
            }
        }
    }
    // Advance the comment cursor only after successful analysis and queue persistence.
    if !batch_acked {
        acknowledge_comment_review(
            a,
            CommentReviewEvidence {
                repo: &r,
                number: n,
                updated: &up,
                login: me,
                original: &v,
                comments: &observed_comments,
                authorized_review_ids: &cr,
            },
            target,
            (&ack_ids, attempt.as_ref()),
            &outbound,
        )
        .await?;
    }

    if let Some(attempt) = attempt {
        attempt.release().map_err(|e| X::E(e.to_string()))?;
    }
    a.db.ks(&format!("ws:{tag}"), &json!(now()));
    Ok(())
}

// Retain the legacy permission: only a locally tracked open PR whose
// source branch belongs to the authenticated user. Do not require the
// newer auto-merge or repair opt-in for this existing conflict workflow.
fn conflict_request(listed: &Value, fresh: &Value, saved: &Value, login: &str) -> Option<Value> {
    let number = listed["number"].as_i64().filter(|n| *n > 0)?;
    let head = listed["headRefOid"]
        .as_str()
        .filter(|s| crate::db::valid_git_sha(s))?;
    let base_sha = listed["baseRefOid"]
        .as_str()
        .filter(|s| crate::db::valid_git_sha(s))?;
    let updated = listed["updatedAt"].as_str()?;
    chrono::DateTime::parse_from_rfc3339(updated).ok()?;
    let base = listed["baseRefName"]
        .as_str()
        .filter(|s| !s.trim().is_empty())?;
    let activation = saved["steward_activation"]
        .as_str()
        .filter(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))?;
    if login.trim().is_empty()
        || listed["mergeStateStatus"] != "DIRTY"
        || fresh["state"] != "OPEN"
        || fresh["mergeable"] != "CONFLICTING"
        || fresh["number"] != number
        || fresh["headRefOid"] != head
        || fresh["baseRefOid"] != base_sha
        || fresh["baseRefName"] != base
        || fresh["updatedAt"] != updated
        || fresh["isDraft"] != listed["isDraft"]
        || !fresh["isDraft"].is_boolean()
        || fresh["headRepositoryOwner"]["login"].as_str() != Some(login)
        || saved["st"] != "open"
        || saved["upd"] != updated
        || saved["d"]["watcher_head"] != head
        || saved["d"]["watcher_base_sha"] != base_sha
        // The existing Fixer can only rebase onto the default branch.
        || saved["d"]["default_branch"] != base
        || saved["d"]["base"] != base
    {
        return None;
    }
    let branch = fresh["headRefName"]
        .as_str()
        .filter(|s| !s.trim().is_empty())?;
    let source = fresh["headRepository"]["name"]
        .as_str()
        .filter(|s| !s.trim().is_empty())?;
    let title = fresh["title"].as_str()?;
    let url = fresh["url"].as_str().filter(|s| !s.trim().is_empty())?;
    Some(json!({
        "title":title,"url":url,"why":format!("merge conflict with {base}"),
        "data":{"branch":branch,"head":format!("{login}/{source}"),"test_cmd":saved["d"]["test_cmd"],
                "steward_rebase_base_ref":base,"steward_rebase_base_sha":base_sha,
                "steward_rebase_activation":activation}
    }))
}

async fn route_tracked_rebases(a: &Ax, repo: &str, listed: &[Value]) -> Result<(), String> {
    if !listed.iter().any(|pr| pr["mergeStateStatus"] == "DIRTY") {
        return Ok(());
    }
    let login = crate::gh::me(a).await?;
    let login = login["login"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or("GitHub identity unavailable")?;
    for pr in listed.iter().filter(|pr| pr["mergeStateStatus"] == "DIRTY") {
        if a.hold("watcher") || a.drain.load(std::sync::atomic::Ordering::Relaxed) {
            return Ok(());
        }
        let Some(number) = pr["number"].as_i64().filter(|n| *n > 0) else {
            continue;
        };
        let rows =
            a.db.try_all(
                "select prs.st,prs.upd,prs.d,rp.steward_activation
                 from prs join rp on rp.full=prs.repo
                 where prs.repo=? and prs.num=? and prs.st='open' and rp.on_=1",
                pa![repo.to_string(), number],
            )
            .map_err(|error| error.to_string())?;
        let Some(saved) = rows.first() else {
            continue;
        };
        let fresh = ghj(
            &["pr", "view", &number.to_string(), "-R", repo, "--json",
              "number,state,mergeable,title,url,isDraft,headRefOid,baseRefOid,baseRefName,updatedAt,headRepositoryOwner,headRepository,headRefName"],
            60,
        ).await?;
        let Some(request) = conflict_request(pr, &fresh, saved, login) else {
            continue;
        };
        if a.hold("watcher") || a.drain.load(std::sync::atomic::Ordering::Relaxed) {
            return Ok(());
        }
        let updated = fresh["updatedAt"]
            .as_str()
            .ok_or("PR timestamp unavailable")?;
        let head = fresh["headRefOid"].as_str().ok_or("PR HEAD unavailable")?;
        if a.db
            .queue_watcher_rebase(repo, number, updated, head, &request)
            .map_err(|error| error.to_string())?
        {
            a.flow("watcher", "fixer", "rebase");
            a.say(
                "watcher",
                &format!("{repo}#{number}: Steward confirmed merge conflict, sent to rebase"),
                None,
            );
        }
    }
    Ok(())
}

struct ScanPolicy {
    merge_enabled: bool,
    repair_enabled: bool,
    coderabbit_request_enabled: bool,
    coderabbit_repair_enabled: bool,
    close_enabled: bool,
    local_merge_enabled: bool,
}

fn plan_member_count(plan: &Value) -> usize {
    let mut numbers = BTreeSet::new();
    if let Some(groups) = plan["suggested_groups"].as_array() {
        for group in groups {
            if let Some(members) = group["pull_requests"].as_array() {
                numbers.extend(members.iter().filter_map(Value::as_i64));
            }
        }
    }
    if let Some(candidates) = plan["parallel_candidates"].as_array() {
        for candidate in candidates {
            if let Some(members) = candidate["pull_requests"].as_array() {
                numbers.extend(
                    members
                        .iter()
                        .filter_map(|member| member["number"].as_i64()),
                );
            }
        }
    }
    numbers.len()
}

fn scan_summary(report: &[Value], plan: &Value, plan_blocked_prs: usize) -> Value {
    json!({
        "review_requested": report.iter().filter(|pr| pr["review"] == "CHANGES_REQUESTED").count(),
        "ci_failed": report.iter().filter(|pr| pr["checks"] == "falhou").count(),
        "total": report.len(),
        "draft": report.iter().filter(|pr| pr["state"] == "draft").count(),
        "overlap": report.iter().filter(|pr| pr["state"] == "sobreposicao" || pr["state"] == "duplicado_possivel").count(),
        "blocked": report.iter().filter(|pr| pr["state"] != "revisao_final_necessaria").count(),
        "suggested_groups": plan["suggested_groups"].as_array().map_or(0, Vec::len),
        "parallel_candidates": plan["parallel_candidates"].as_array().map_or(0, Vec::len),
        "plan_blocked_prs": plan_blocked_prs,
        "states": state_counts(report)
    })
}

fn scan_report_snapshot(
    repo: &str,
    report: &[Value],
    plan: &Value,
    summary: &Value,
    policy: &ScanPolicy,
) -> Value {
    json!({
        "at": now(),
        "repo": repo,
        "summary": summary,
        "prs": report,
        "change_plan": plan,
            "read_only": !policy.merge_enabled,
        "merge_enabled": policy.merge_enabled,
        "local_merge_enabled": policy.local_merge_enabled,
        "repair_enabled": policy.repair_enabled,
        "coderabbit_request_enabled": policy.coderabbit_request_enabled,
        "coderabbit_repair_enabled": policy.coderabbit_repair_enabled,
        "close_enabled": policy.close_enabled
    })
}

fn scan_policy(db: &crate::db::Db, repo: &str) -> Result<ScanPolicy, String> {
    let rows = db
        .try_all(
            "select auto_merge,steward_repair,coderabbit_review,coderabbit_repair,local_merge,steward_close
             from rp where full=? and on_=1",
            pa![repo.to_string()],
        )
        .map_err(|error| format!("Steward policy unavailable: {error}"))?;
    let [row] = rows.as_slice() else {
        return Err("Steward repository is not uniquely active".into());
    };
    let flag = |name: &str| match row[name].as_i64() {
        Some(0) => Ok(false),
        Some(1) => Ok(true),
        _ => Err(format!("Invalid Steward policy flag: {name}")),
    };
    let merge_enabled = flag("auto_merge")?;
    let local_merge = flag("local_merge")?;
    Ok(ScanPolicy {
        merge_enabled,
        repair_enabled: flag("steward_repair")?,
        coderabbit_request_enabled: flag("coderabbit_review")?,
        coderabbit_repair_enabled: flag("coderabbit_repair")?,
        close_enabled: flag("steward_close")?,
        local_merge_enabled: merge_enabled && local_merge,
    })
}

fn persist_scan_report(db: &crate::db::Db, repo: &str, report: &Value) -> rusqlite::Result<()> {
    let key = format!("steward:{repo}");
    let error_key = format!("steward:error:{repo}");
    let serialized = report.to_string();
    let mut connection = db.0.lock().unwrap();
    let tx = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if tx.execute(
        "insert into kv(k,v) values(?1,?2) on conflict(k) do update set v=excluded.v",
        rusqlite::params![key, serialized],
    )? != 1
    {
        return Err(rusqlite::Error::InvalidQuery);
    }
    tx.execute("delete from kv where k=?1", [&error_key])?;
    let exact: bool = tx.query_row(
        "select exists(select 1 from kv where k=?1 and v=?2)
          and not exists(select 1 from kv where k=?3)",
        rusqlite::params![key, serialized, error_key],
        |row| row.get(0),
    )?;
    if !exact {
        return Err(rusqlite::Error::InvalidQuery);
    }
    tx.commit()?;
    crate::app::chg();
    Ok(())
}

fn persist_scan_error(db: &crate::db::Db, repo: &str, error: &str) -> rusqlite::Result<()> {
    let key = format!("steward:error:{repo}");
    let serialized = json!({"at": now(), "error": crate::sh::head(error, 500)}).to_string();
    let mut connection = db.0.lock().unwrap();
    let tx = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if tx.execute(
        "insert into kv(k,v) values(?1,?2) on conflict(k) do update set v=excluded.v",
        rusqlite::params![key, serialized],
    )? != 1
    {
        return Err(rusqlite::Error::InvalidQuery);
    }
    let exact: bool = tx.query_row(
        "select exists(select 1 from kv where k=?1 and v=?2)",
        rusqlite::params![key, serialized],
        |row| row.get(0),
    )?;
    if !exact {
        return Err(rusqlite::Error::InvalidQuery);
    }
    tx.commit()?;
    crate::app::chg();
    Ok(())
}

pub async fn scan(a: &Ax, repo: &str) -> Result<(), String> {
    let data = complete_open_prs(repo).await?;
    let list = data.as_slice();
    let report = assess(list);
    let mut plan = change_plan(list);
    let policy = scan_policy(&a.db, repo)?;
    let key = format!("steward:{repo}");
    let prev = a.db.kg(&key);

    let has_plan = plan_member_count(&plan) > 0;
    let mut preflight_blocked_plan_prs = None;
    if has_plan {
        // Persist the advisory snapshot before unrelated drop recovery. Its
        // members remain blocked until the identity check below.
        persist_scan_report(
            &a.db,
            repo,
            &scan_report_snapshot(
                repo,
                &report,
                &plan,
                &scan_summary(&report, &plan, plan_member_count(&plan)),
                &policy,
            ),
        )
        .map_err(|error| format!("Steward report persistence failed: {error}"))?;
        let blocked = revalidate_change_plan(repo, &mut plan, list).await;
        if blocked.is_empty() {
            // Drop recovery can queue work. Do not let a known-stale plan
            // reach its first effect; revalidate again after this I/O below.
            crate::drop_recovery::scan(a, repo, list).await;
        } else {
            preflight_blocked_plan_prs = Some(blocked);
        }
    }

    // A stable preflight may be followed by drop-recovery I/O, so check the
    // identity again before plan members reach any later effect route.
    let blocked_plan_prs = match preflight_blocked_plan_prs {
        Some(blocked) => blocked,
        None if has_plan => revalidate_change_plan(repo, &mut plan, list).await,
        None => BTreeSet::new(),
    };
    let summary = scan_summary(&report, &plan, blocked_plan_prs.len());
    let actionable: Vec<_> = list
        .iter()
        .zip(report.iter())
        .filter(|(pr, _)| {
            !pr["number"]
                .as_i64()
                .is_some_and(|number| blocked_plan_prs.contains(&number))
        })
        .collect();
    let actionable_list: Vec<_> = actionable.iter().map(|(pr, _)| (**pr).clone()).collect();
    let actionable_report: Vec<_> = actionable
        .iter()
        .map(|(_, status)| (**status).clone())
        .collect();
    persist_scan_report(
        &a.db,
        repo,
        &scan_report_snapshot(repo, &report, &plan, &summary, &policy),
    )
    .map_err(|error| format!("Steward report persistence failed: {error}"))?;
    if !has_plan {
        // Do not route any work when the current report could not be persisted.
        crate::drop_recovery::scan(a, repo, list).await;
    }
    // Independently confirm tracked conflict work before any repair or merge.
    route_tracked_rebases(a, repo, &actionable_list).await?;
    if policy.repair_enabled {
        crate::steward_repair::run(a, repo, &actionable_list, &actionable_report).await;
    }
    // Plan-blocked PRs are excluded; every close is revalidated remotely.
    if policy.close_enabled {
        if let Err(error) = crate::steward_close::run(a, repo, &actionable_list).await {
            record_diagnostic(
                a,
                &format!("steward:close_error:{repo}"),
                &json!({"at":now(),"error":crate::sh::head(&error,500)}),
            );
        }
    }
    if policy.coderabbit_request_enabled {
        crate::coderabbit::request_reviews(a, repo, &actionable_list).await;
    }
    if policy.coderabbit_repair_enabled {
        crate::coderabbit::route_findings(a, repo, &actionable_list, &actionable_report).await;
    }
    // Always reconcile existing merge attempts, even in read-only mode.
    crate::steward_merge::run(
        a,
        repo,
        list,
        &report,
        policy.merge_enabled,
        &blocked_plan_prs,
    )
    .await;
    if prev["summary"] != summary {
        a.say(
            "watcher",
            &format!(
                "{repo}: {} PRs abertas, {} com sobreposições; revisão independente necessária",
                summary["total"], summary["overlap"]
            ),
            None,
        );
    }
    Ok(())
}

// A revalidação aprovada deve antecipar a próxima reconciliação, sem dispensar gates.
// The wake is intentionally not an authorization or a queue of remote
// payloads. Recover outstanding observations from SQLite, and independently
// refresh their identity before entering the existing review workflow.
async fn review_observed_pr(a: &Ax, p: Value, me: &str) -> crate::app::R<()> {
    use crate::app::X;
    let repo = p["repo"]
        .as_str()
        .ok_or_else(|| X::E("missing PR repository".into()))?;
    let number = p["num"]
        .as_i64()
        .filter(|n| *n > 0)
        .ok_or_else(|| X::E("missing PR number".into()))?;
    let has_pending =
        a.db.has_pending_review(repo, number)
            .map_err(|error| X::E(error.to_string()))?;
    if !has_pending && p["d"]["seen"] == true && p["d"]["comment_seen_at"] == p["upd"] {
        return Ok(());
    }
    let Some(head) = p["d"]["watcher_head"]
        .as_str()
        .filter(|s| crate::db::valid_git_sha(s))
    else {
        return Ok(());
    };
    let Some(base) = p["d"]["watcher_base_sha"]
        .as_str()
        .filter(|s| crate::db::valid_git_sha(s))
    else {
        return Ok(());
    };
    let Some(updated) = p["upd"]
        .as_str()
        .filter(|s| chrono::DateTime::parse_from_rfc3339(s).is_ok())
    else {
        return Ok(());
    };
    let fresh = ghj(
        &["pr", "view", &number.to_string(), "-R", repo, "--json",
          "number,state,mergedAt,updatedAt,title,url,headRefName,headRepositoryOwner,headRepository,baseRefName,baseRefOid,reviewDecision,headRefOid"],
        60,
    ).await.map_err(X::E)?;
    if fresh["number"] != number
        || fresh["state"] != "OPEN"
        || !fresh["mergedAt"].is_null()
        || fresh["headRefOid"] != head
        || fresh["baseRefOid"] != base
        || fresh["baseRefName"] != p["d"]["base"]
        || fresh["updatedAt"] != updated
    {
        return Ok(());
    }
    if a.hold("watcher") || a.drain.load(std::sync::atomic::Ordering::SeqCst) {
        return Ok(());
    }
    let (updated, head) = (updated.to_string(), head.to_string());
    process_open_review(a, p, fresh, me, has_pending, updated, head).await
}

async fn review_observations(a: &Ax) -> crate::app::R<()> {
    use crate::app::X;
    let me = crate::gh::login(a).await;
    if me.trim().is_empty() {
        return Err(X::E("GitHub identity unavailable".into()));
    }
    let rows =
        a.db.try_all(
            "select prs.* from prs join rp on rp.full=prs.repo
         where prs.st='open' and rp.on_=1 order by prs.repo,prs.num",
            pa![],
        )
        .map_err(|error| X::E(error.to_string()))?;
    for p in rows {
        if a.hold("watcher") || a.drain.load(std::sync::atomic::Ordering::SeqCst) {
            break;
        }
        let tag = format!("{}#{}", p["repo"].as_str().unwrap_or("?"), p["num"]);
        if let Err(error) = review_observed_pr(a, p, &me).await {
            a.say(
                "watcher",
                &format!(
                    "{tag}: processing deferred: {}",
                    crate::sh::head(&crate::wk::errm(&error), 200)
                ),
                None,
            );
        }
    }
    Ok(())
}

// Single consumer: no provider fan-out, no unbounded notification queue.
// Periodic reconciliation recovers coalesced/lost wakes and restart gaps.
pub(crate) async fn run_open_reviews(a: Ax) {
    loop {
        if !a.hold("watcher") && !a.drain.load(std::sync::atomic::Ordering::SeqCst) {
            if let Err(error) = review_observations(&a).await {
                a.say("watcher", &crate::wk::errm(&error), None);
            }
        }
        tokio::select! {
            _ = a.steward_review_wake.notified() => {},
            _ = sl(600_000) => {},
        }
    }
}

async fn wait_for_next_scan(a: &Ax) {
    tokio::select! {
        _ = sl(300_000) => {},
        _ = a.steward_wake.notified() => {},
    }
}

pub async fn run(a: Ax) {
    loop {
        if !a.hold("watcher") && !a.drain.load(std::sync::atomic::Ordering::Relaxed) {
            let repos =
                a.db.all("select full from rp where on_=1 order by full", pa![]);
            for row in repos {
                if a.hold("watcher") {
                    break;
                }
                let Some(repo) = row["full"].as_str() else {
                    continue;
                };
                if let Err(err) = scan(&a, repo).await {
                    if let Err(storage_error) = persist_scan_error(&a.db, repo, &err) {
                        // The database may be full or unavailable. Report the
                        // failure independently, without logging remote text.
                        let phase = if err.starts_with("Steward report persistence failed:") {
                            "report persistence"
                        } else {
                            "scan"
                        };
                        eprintln!(
                            "Steward diagnostic persistence failed for {repo}: {phase}; SQLite code {:?}",
                            storage_error.sqlite_error_code()
                        );
                    }
                }
            }
        }
        wait_for_next_scan(&a).await;
    }
}

/// Persists a Steward diagnostic. The decision it explains has already
/// failed closed; a failed write must still leave a visible trace.
pub(crate) fn record_diagnostic(a: &Ax, key: &str, value: &Value) -> bool {
    match a.db.try_ks(key, value) {
        Ok(()) => true,
        Err(error) => {
            let message = format!("Steward diagnostic {key} not persisted: {error}");
            eprintln!("{message}");
            a.say("watcher", &message, None);
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steward_diagnostic_write_failure_is_reported_not_swallowed() {
        let a = std::sync::Arc::new(crate::app::App::new(
            crate::db::Db::mem(),
            std::env::temp_dir(),
            1,
            "x".into(),
        ));
        let key = "steward:merge_error:o/r";
        assert!(record_diagnostic(&a, key, &json!({"phase":"merge"})));
        assert_eq!(a.db.try_kg(key).unwrap().unwrap()["phase"], "merge");
        a.db.0
            .lock()
            .unwrap()
            .execute_batch("alter table kv rename to unavailable_kv")
            .unwrap();
        assert!(!record_diagnostic(
            &a,
            key,
            &json!({"phase":"reconciliation"})
        ));
        assert!(a.lv.lock().unwrap().w["watcher"]
            .say
            .contains("not persisted"));
        a.db.0
            .lock()
            .unwrap()
            .execute_batch("alter table unavailable_kv rename to kv")
            .unwrap();
        assert_eq!(a.db.try_kg(key).unwrap().unwrap()["phase"], "merge");
    }

    #[test]
    fn comment_authority_preserves_association_and_exact_review_permission() {
        let ids = vec!["review-1".to_string()];
        for association in ["OWNER", "MEMBER", "COLLABORATOR"] {
            let comment = json!({"as": association});
            assert!(maintainer_comment(&comment, &[]));
        }
        let mut review = json!({
            "as": "NONE",
            "k": "review",
            "t": "[review: CHANGES_REQUESTED] Fix",
            "rid": "review-1"
        });
        assert!(maintainer_comment(&review, &ids));
        assert!(!maintainer_comment(&review, &[]));
        review["rid"] = json!("review-2");
        assert!(!maintainer_comment(&review, &ids));
        review["rid"] = json!("review-1");
        review["k"] = json!("comment");
        assert!(!maintainer_comment(&review, &ids));
        review["k"] = json!("review");
        review["t"] = json!("[review: APPROVED] Fix");
        assert!(!maintainer_comment(&review, &ids));
        assert!(!maintainer_comment(&json!({}), &ids));
    }

    #[test]
    fn comment_review_decision_preserves_maintainer_boundary() {
        let verdict = json!({"act":true,"change":"fix","reply":"reply","draft":"draft"});
        let decision = comment_review_decision(&verdict, false, "owner").unwrap();
        assert!(decision.action_requested);
        assert!(decision.change.is_none());
        assert!(decision.reply.is_null());
        let decision = comment_review_decision(&verdict, true, "owner").unwrap();
        assert_eq!(decision.change.as_deref(), Some("fix"));
        assert_eq!(decision.reply, json!({"author":"owner","body":"reply"}));
        assert_eq!(decision.draft, "draft");
        assert!(comment_review_decision(&json!({"act":"true"}), true, "owner").is_err());
        assert!(comment_review_decision(&json!({"act":true}), true, "owner").is_err());
        let negative = json!({"act":false,"change":"ignored","reply":"ack"});
        let decision = comment_review_decision(&negative, true, "owner").unwrap();
        assert!(!decision.action_requested);
        assert!(decision.change.is_none());
        assert_eq!(decision.reply["body"], "ack");
    }

    #[tokio::test]
    async fn validacao_concluida_acorda_steward_sem_esperar_cinco_minutos() {
        let a = std::sync::Arc::new(crate::app::App::new(
            crate::db::Db::mem(),
            std::env::temp_dir(),
            47300,
            "apollo-office".into(),
        ));
        // Notify guarda a notificação recebida entre a validação e a espera.
        a.steward_wake.notify_one();
        tokio::time::timeout(
            std::time::Duration::from_millis(500),
            wait_for_next_scan(&a),
        )
        .await
        .expect("a revalidação deve antecipar a leitura");
    }

    fn sample(n: i64, path: &str, issue: &str) -> Value {
        json!({
            "number":n,
            "title":format!("Correção {n}"),
            "body":format!("Fixes #{issue}"),
            "url":format!("https://github.com/org/repo/pull/{n}"),
            "isDraft":false,
            "headRefOid":format!("{n:040x}"),
            "baseRefName":"main",
            "baseRefOid":"b".repeat(40),
            "updatedAt":"2026-12-03T00:00:00Z",
            "mergeStateStatus":"CLEAN",
            "reviewDecision":"APPROVED",
            "statusCheckRollup":[{"name":"test-suite","conclusion":"SUCCESS"}],
            "files":[{"path":path}]
        })
    }

    #[test]
    fn change_plan_shows_relationship_evidence_without_closing_issues() {
        let prs = [
            sample(1, "src/shared.rs", "42"),
            sample(2, "src/shared.rs", "43"),
            sample(3, "src/other.rs", "43"),
        ];
        let prior_bodies: Vec<_> = prs.iter().map(|pr| pr["body"].clone()).collect();
        let plan = change_plan(&prs);
        assert_eq!(plan["suggested_groups"].as_array().unwrap().len(), 1);
        let group = &plan["suggested_groups"][0];
        assert_eq!(group["pull_requests"], json!([1, 2, 3]));
        assert_eq!(group["semantic_common_cause"], "unclassified");
        assert_eq!(group["issues_auto_closed"], false);
        assert_eq!(group["execution_authorized"], false);
        assert_eq!(group["base_revalidation_required_before_execution"], true);
        assert_eq!(
            group["evidence"][0]["overlapping_work_files"],
            json!(["src/shared.rs"])
        );
        assert_eq!(
            group["evidence"][1]["shared_closing_issue_refs"],
            json!(["43"])
        );
        assert!(plan["parallel_candidates"].as_array().unwrap().is_empty());
        assert_eq!(
            prs.iter().map(|pr| pr["body"].clone()).collect::<Vec<_>>(),
            prior_bodies
        );
    }

    #[test]
    fn parallel_plan_requires_disjoint_explicit_work_and_same_observed_base() {
        let first = sample(11, "src/first.rs", "101");
        let second = sample(12, "src/second.rs", "102");
        let plan = change_plan(&[first.clone(), second.clone()]);
        assert!(plan["suggested_groups"].as_array().unwrap().is_empty());
        assert_eq!(plan["parallel_candidates"].as_array().unwrap().len(), 1);
        let candidate = &plan["parallel_candidates"][0];
        assert_eq!(candidate["pull_requests"][0]["number"], 11);
        assert_eq!(candidate["pull_requests"][1]["number"], 12);
        assert_eq!(candidate["common_base_snapshot"]["branch"], "main");
        assert_eq!(candidate["common_base_snapshot"]["sha"], "b".repeat(40));
        assert_eq!(
            candidate["base_revalidation_required_before_execution"],
            true
        );
        assert_eq!(candidate["execution_authorized"], false);
        assert_eq!(candidate["issues_auto_closed"], false);
        assert_eq!(candidate["base_revalidation"]["status"], "pending");

        let mut stale_base = second.clone();
        stale_base["baseRefOid"] = json!("c".repeat(40));
        assert!(
            change_plan(&[first.clone(), stale_base])["parallel_candidates"]
                .as_array()
                .unwrap()
                .is_empty()
        );

        let mut overlapping_files = second.clone();
        overlapping_files["files"] = json!([{"path":"src/first.rs"}]);
        assert!(
            change_plan(&[first.clone(), overlapping_files])["parallel_candidates"]
                .as_array()
                .unwrap()
                .is_empty()
        );

        let shared_issue = sample(12, "src/second.rs", "101");
        assert!(change_plan(&[first, shared_issue])["parallel_candidates"]
            .as_array()
            .unwrap()
            .is_empty());
    }

    #[test]
    fn parallel_plan_requires_exact_current_pr_inventory_identity() {
        let first = sample(21, "src/first.rs", "201");
        let second = sample(22, "src/second.rs", "202");
        let candidate =
            change_plan(&[first.clone(), second.clone()])["parallel_candidates"][0].clone();
        let identity = |pr: &Value| PrIdentity {
            head_sha: pr["headRefOid"].as_str().unwrap().to_string(),
            base_sha: pr["baseRefOid"].as_str().unwrap().to_string(),
            base_ref: pr["baseRefName"].as_str().unwrap().to_string(),
            updated_at: pr["updatedAt"].as_str().unwrap().to_string(),
        };
        let inventory = BTreeMap::from([(21, identity(&first)), (22, identity(&second))]);
        assert!(candidate_members_match_inventory(&candidate, &inventory));

        for (number, changed) in [
            (
                21,
                PrIdentity {
                    head_sha: "c".repeat(40),
                    ..identity(&first)
                },
            ),
            (
                21,
                PrIdentity {
                    base_sha: "c".repeat(40),
                    ..identity(&first)
                },
            ),
            (
                21,
                PrIdentity {
                    updated_at: "2026-12-03T00:00:01Z".to_string(),
                    ..identity(&first)
                },
            ),
            (
                21,
                PrIdentity {
                    base_ref: "release".to_string(),
                    ..identity(&first)
                },
            ),
        ] {
            let mut observed = inventory.clone();
            observed.insert(number, changed);
            assert!(!candidate_members_match_inventory(&candidate, &observed));
        }
        let mut missing = inventory;
        missing.remove(&22);
        assert!(!candidate_members_match_inventory(&candidate, &missing));
    }

    #[test]
    fn common_cause_group_requires_matching_statement_and_current_gates() {
        let cause = "A missing ownership check lets a foreign workspace write credentials.";
        let body = |issue: &str, statement: &str| {
            format!("Fixes #{issue}\n\n## Cause\n{statement}\n\n## Fix\nReject writes outside the workspace.\n\n## Verified\nRegression test passes.")
        };
        let mut first = sample(31, "src/first.rs", "301");
        let mut second = sample(32, "src/second.rs", "302");
        first["body"] = json!(body("301", cause));
        second["body"] = json!("Fixes #302\n\n## Root Cause\nA MISSING ownership check lets a foreign workspace write\ncredentials.\n\n## Fix\nReject writes outside the workspace.\n\n## Verified\nRegression test passes.");
        assert!(cause_statement_fingerprint(&first).is_some());

        let plan = change_plan(&[first.clone(), second.clone()]);
        assert_eq!(plan["suggested_groups"].as_array().unwrap().len(), 1);
        let group = &plan["suggested_groups"][0];
        assert_eq!(
            group["semantic_common_cause"],
            "cause_statement_match_candidate"
        );
        assert_eq!(group["common_cause_evidence"].as_array().unwrap().len(), 1);
        assert_eq!(
            group["common_cause_evidence"][0]["method"],
            "normalized_markdown_cause_section_match"
        );
        assert_eq!(group["issues_auto_closed"], false);
        assert_eq!(group["execution_authorized"], false);
        assert_eq!(group["observed_identities"][0]["number"], 31);
        assert_eq!(
            group["observed_identities"][0]["head_sha"],
            format!("{:040x}", 31)
        );
        assert_eq!(group["observed_identities"][0]["base_sha"], "b".repeat(40));
        assert_eq!(group["observed_identities"][0]["base"], "main");
        assert_eq!(
            group["observed_identities"][0]["updated_at"],
            "2026-12-03T00:00:00Z"
        );
        assert_eq!(group["execution_revalidation"]["status"], "pending");
        assert!(!plan.to_string().contains(cause));
        assert!(plan["parallel_candidates"].as_array().unwrap().is_empty());

        let identity = |pr: &Value| PrIdentity {
            head_sha: pr["headRefOid"].as_str().unwrap().to_string(),
            base_sha: pr["baseRefOid"].as_str().unwrap().to_string(),
            base_ref: pr["baseRefName"].as_str().unwrap().to_string(),
            updated_at: pr["updatedAt"].as_str().unwrap().to_string(),
        };
        let inventory = BTreeMap::from([(31, identity(&first)), (32, identity(&second))]);
        assert_eq!(
            suggested_group_identity_match(group, &inventory),
            Some(true)
        );
        for (number, changed) in [
            (
                31,
                PrIdentity {
                    head_sha: "c".repeat(40),
                    ..identity(&first)
                },
            ),
            (
                31,
                PrIdentity {
                    base_sha: "c".repeat(40),
                    ..identity(&first)
                },
            ),
            (
                31,
                PrIdentity {
                    base_ref: "release".to_string(),
                    ..identity(&first)
                },
            ),
            (
                31,
                PrIdentity {
                    updated_at: "2026-12-03T00:00:01Z".to_string(),
                    ..identity(&first)
                },
            ),
        ] {
            let mut observed = inventory.clone();
            observed.insert(number, changed);
            assert_eq!(
                suggested_group_identity_match(group, &observed),
                Some(false)
            );
        }

        let mut different_cause = second.clone();
        different_cause["body"] = json!(body(
            "302",
            "A missing tenant filter lets a foreign workspace write credentials."
        ));
        assert!(
            change_plan(&[first.clone(), different_cause])["suggested_groups"]
                .as_array()
                .unwrap()
                .is_empty()
        );

        let mut duplicate_cause = second.clone();
        duplicate_cause["body"] = json!(format!(
            "Closes #302\n\n## Cause\n{cause}\n\n## Fix\nReject writes outside the workspace.\n\n## Cause\nA second cause section is ambiguous."
        ));
        assert!(
            change_plan(&[first.clone(), duplicate_cause])["suggested_groups"]
                .as_array()
                .unwrap()
                .is_empty()
        );

        for (field, value) in [
            ("reviewDecision", json!("REVIEW_REQUIRED")),
            ("isDraft", json!(true)),
        ] {
            let mut unreviewed = second.clone();
            unreviewed[field] = value;
            assert!(
                change_plan(&[first.clone(), unreviewed])["suggested_groups"]
                    .as_array()
                    .unwrap()
                    .is_empty()
            );
        }

        let mut failed_tests = second.clone();
        failed_tests["statusCheckRollup"] = json!([
            {"name":"test-suite","conclusion":"FAILURE"}
        ]);
        assert!(
            change_plan(&[first.clone(), failed_tests])["suggested_groups"]
                .as_array()
                .unwrap()
                .is_empty()
        );

        let mut feature = first.clone();
        feature["body"] =
            json!("Closes #301\n\n## Why\nSame statement.\n\n## Change\nFeature body.");
        let mut other_feature = sample(33, "src/third.rs", "303");
        other_feature["body"] =
            json!("Closes #303\n\n## Why\nSame statement.\n\n## Change\nFeature body.");
        assert!(change_plan(&[feature, other_feature])["suggested_groups"]
            .as_array()
            .unwrap()
            .is_empty());

        let fenced_body = format!(
            "Closes #301\n\n````markdown\n```\n## Cause\n{cause}\n## Fix\nReject writes outside the workspace.\n```\n````"
        );
        let mut fenced_first = first.clone();
        fenced_first["body"] = json!(&fenced_body);
        assert!(cause_statement_fingerprint(&fenced_first).is_none());

        let valid_after_fence = format!(
            "````markdown\n## Cause\nnot a cause section\n`````\n\n{}",
            body("301", cause)
        );
        fenced_first["body"] = json!(valid_after_fence);
        assert!(cause_statement_fingerprint(&fenced_first).is_some());

        let mut fenced_second = second.clone();
        fenced_second["body"] = json!(format!(
            "Closes #302\n\n````markdown\n```\n## Cause\n{cause}\n## Fix\nReject writes outside the workspace.\n```\n````"
        ));
        assert!(
            change_plan(&[fenced_first, fenced_second])["suggested_groups"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn cause_fingerprint_accepts_only_allowlisted_explicit_headings() {
        let statement = "A missing ownership check lets a foreign workspace write credentials.";
        let mut pr = sample(31, "src/first.rs", "301");
        let body = |heading: &str| {
            format!(
                "Fixes #301\n\n## {heading}\n{statement}\n\n## Fix\nReject writes outside the workspace."
            )
        };
        pr["body"] = json!(body("Cause"));
        let expected = cause_statement_fingerprint(&pr);
        assert!(expected.is_some());

        for heading in ["Root Cause", "Underlying Cause", "rOoT cAuSe"] {
            pr["body"] = json!(body(heading));
            assert_eq!(cause_statement_fingerprint(&pr), expected);
        }

        for heading in ["Common Cause", "Primary Cause"] {
            pr["body"] = json!(body(heading));
            assert!(cause_statement_fingerprint(&pr).is_none());
        }

        pr["body"] = json!(format!(
            "Fixes #301\n\n## Cause\n{statement}\n\n## Root Cause\n{statement}\n\n## Fix\nReject writes outside the workspace."
        ));
        assert!(cause_statement_fingerprint(&pr).is_none());
    }

    #[test]
    fn change_plan_fails_closed_on_ambiguous_pr_inventory() {
        let first = sample(11, "src/first.rs", "101");
        let duplicate = sample(11, "src/second.rs", "102");
        assert_eq!(
            change_plan(&[first, duplicate]),
            json!({"suggested_groups":[],"parallel_candidates":[]})
        );
    }

    #[test]
    fn scan_report_and_error_cleanup_commit_together() {
        let db = crate::db::Db::mem();
        let key = "steward:o/r";
        let error = "steward:error:o/r";
        let prior = json!({"at":1,"prs":[]});
        let next = json!({"at":2,"prs":[{"number":42}]});
        db.ks(key, &prior);
        db.ks(error, &json!({"error":"prior failure"}));
        for sql in [
            "create trigger report_bad before update on kv
             when old.k='steward:o/r' begin select raise(ignore); end",
            "create trigger report_bad after update on kv
             when new.k='steward:o/r' begin
               update kv set v='{}' where k=new.k;
             end",
            "create trigger report_bad before delete on kv
             when old.k='steward:error:o/r' begin select raise(ignore); end",
        ] {
            db.0.lock().unwrap().execute_batch(sql).unwrap();
            assert!(persist_scan_report(&db, "o/r", &next).is_err());
            assert_eq!(db.kg(key), prior);
            assert_eq!(db.kg(error), json!({"error":"prior failure"}));
            db.run("drop trigger report_bad", pa![]);
        }
        persist_scan_report(&db, "o/r", &next).unwrap();
        assert_eq!(db.kg(key), next);
        assert!(db.kg(error).is_null());
    }

    #[test]
    fn scan_error_persistence_rejects_ignored_or_corrupted_writes() {
        let db = crate::db::Db::mem();
        let key = "steward:error:o/r";
        persist_scan_error(&db, "o/r", "prior").unwrap();
        let prior = db.kg(key);
        for sql in [
            "create trigger error_bad before update on kv
             when old.k='steward:error:o/r' begin select raise(ignore); end",
            "create trigger error_bad after update on kv
             when new.k='steward:error:o/r' begin
               update kv set v='{}' where k=new.k;
             end",
        ] {
            db.0.lock().unwrap().execute_batch(sql).unwrap();
            assert!(persist_scan_error(&db, "o/r", "next").is_err());
            assert_eq!(db.kg(key), prior);
            db.run("drop trigger error_bad", pa![]);
        }
        persist_scan_error(&db, "o/r", "next").unwrap();
        assert_eq!(db.kg(key)["error"], "next");
    }

    #[test]
    fn scan_policy_distinguishes_disabled_flags_from_unavailable_policy() {
        let db = crate::db::Db::mem();
        assert!(scan_policy(&db, "o/r").is_err());
        db.run(
            "insert into rp(full,on_,auto_merge,steward_repair,coderabbit_review,coderabbit_repair,local_merge)
             values('o/r',1,0,0,0,0,1)",
            pa![],
        );
        let policy = scan_policy(&db, "o/r").unwrap();
        assert!(!policy.merge_enabled);
        assert!(!policy.repair_enabled);
        assert!(!policy.coderabbit_request_enabled);
        assert!(!policy.coderabbit_repair_enabled);
        assert!(!policy.close_enabled);
        assert!(!policy.local_merge_enabled);
        db.run(
            "update rp set auto_merge=1,steward_repair=1,coderabbit_review=1,coderabbit_repair=1,steward_close=1",
            pa![],
        );
        let policy = scan_policy(&db, "o/r").unwrap();
        assert!(policy.merge_enabled);
        assert!(policy.repair_enabled);
        assert!(policy.coderabbit_request_enabled);
        assert!(policy.coderabbit_repair_enabled);
        assert!(policy.close_enabled);
        assert!(policy.local_merge_enabled);
        for flag in [
            "auto_merge",
            "steward_repair",
            "coderabbit_review",
            "coderabbit_repair",
            "local_merge",
            "steward_close",
        ] {
            db.run(&format!("update rp set {flag}=2"), pa![]);
            assert!(scan_policy(&db, "o/r").is_err(), "{flag}");
            db.run(&format!("update rp set {flag}=1"), pa![]);
        }
        db.run("update rp set on_=0", pa![]);
        assert!(scan_policy(&db, "o/r").is_err());
        db.run("alter table rp rename to unavailable_rp", pa![]);
        assert!(scan_policy(&db, "o/r")
            .err()
            .unwrap()
            .contains("policy unavailable"));
    }

    #[test]
    fn conflict_routing_requires_current_tracked_owned_pr() {
        let head = "a".repeat(40);
        let base = "b".repeat(40);
        let updated = "2026-01-01T00:00:00Z";
        let listed = json!({
            "number":1,"headRefOid":head,"baseRefOid":base,"updatedAt":updated,
            "baseRefName":"main","mergeStateStatus":"DIRTY","isDraft":false
        });
        let fresh = json!({
            "number":1,"state":"OPEN","mergeable":"CONFLICTING","headRefOid":head,
            "baseRefOid":base,"updatedAt":updated,"baseRefName":"main","isDraft":false,
            "headRepositoryOwner":{"login":"owner"},"headRepository":{"name":"fork"},
            "headRefName":"fix","title":"PR","url":"https://github.com/o/r/pull/1"
        });
        let db = crate::db::Db::mem();
        db.run(
            "insert into rp(full,on_,auto_merge,steward_repair) values('o/r',1,0,0)",
            pa![],
        );
        let token = db.one("select steward_activation from rp", pa![]).unwrap()
            ["steward_activation"]
            .clone();
        let saved = json!({"st":"open","upd":updated,"steward_activation":token,
            "d":{"watcher_head":head,"watcher_base_sha":base,"test_cmd":"cargo test","default_branch":"main","base":"main"}});
        let request = conflict_request(&listed, &fresh, &saved, "owner").unwrap();
        assert_eq!(request["data"]["head"], "owner/fork");
        assert_eq!(request["data"]["test_cmd"], "cargo test");
        assert_eq!(request["data"]["steward_rebase_base_ref"], "main");
        assert_eq!(request["data"]["steward_rebase_base_sha"], base);
        let mut other_listed = listed.clone();
        let mut other_fresh = fresh.clone();
        other_listed["baseRefName"] = json!("release");
        other_fresh["baseRefName"] = json!("release");
        assert!(conflict_request(&other_listed, &other_fresh, &saved, "owner").is_none());
        for (key, value) in [
            ("state", json!("CLOSED")),
            ("mergeable", json!("MERGEABLE")),
            ("number", json!(2)),
            ("headRefOid", json!("c".repeat(40))),
            ("baseRefOid", json!("c".repeat(40))),
            ("baseRefName", json!("other")),
            ("updatedAt", json!("2026-01-02T00:00:00Z")),
            ("isDraft", json!(true)),
            ("headRepositoryOwner", json!({"login":"other"})),
            ("headRefName", json!("")),
            ("headRepository", Value::Null),
        ] {
            let mut changed = fresh.clone();
            changed[key] = value;
            assert!(
                conflict_request(&listed, &changed, &saved, "owner").is_none(),
                "{key}"
            );
        }
        assert!(conflict_request(&listed, &fresh, &Value::Null, "owner").is_none());
        assert!(conflict_request(&listed, &fresh, &saved, "").is_none());
        let mut changed = saved.clone();
        changed["d"]["watcher_head"] = json!("c".repeat(40));
        assert!(conflict_request(&listed, &fresh, &changed, "owner").is_none());
        for base in [Value::Null, json!("c".repeat(40))] {
            let mut changed = saved.clone();
            changed["d"]["watcher_base_sha"] = base;
            assert!(conflict_request(&listed, &fresh, &changed, "owner").is_none());
        }
        // Preserve the legacy permission, but require the same activation
        // and tracked base inside the admission transaction.
        db.run(
            "insert into prs(repo,num,st,upd,d) values('o/r',1,'open',?,?)",
            pa![updated.to_string(), saved["d"].to_string()],
        );
        db.run(
            "update prs set d=json_set(d,'$.default_branch','release')",
            pa![],
        );
        assert!(db
            .queue_watcher_rebase("o/r", 1, updated, &head, &request)
            .is_err());
        db.run(
            "update prs set d=json_set(d,'$.default_branch','main')",
            pa![],
        );
        db.run("update rp set on_=0", pa![]);
        db.run("update rp set on_=1", pa![]);
        assert!(db
            .queue_watcher_rebase("o/r", 1, updated, &head, &request)
            .is_err());
        assert_eq!(db.n("select count(*) from jobs", pa![]), 0);
        let mut saved = saved.clone();
        saved["steward_activation"] = db.one("select steward_activation from rp", pa![]).unwrap()
            ["steward_activation"]
            .clone();
        let request = conflict_request(&listed, &fresh, &saved, "owner").unwrap();
        assert!(db
            .queue_watcher_rebase("o/r", 1, updated, &head, &request)
            .unwrap());
        assert!(!db
            .queue_watcher_rebase("o/r", 1, updated, &head, &request)
            .unwrap());
        db.run("update rp set on_=0 where full='o/r'", pa![]);
        assert!(db
            .queue_watcher_rebase("o/r", 1, updated, &head, &request)
            .is_err());
    }

    #[test]
    fn inventory_accepts_more_than_one_thousand_prs_and_rejects_duplicates() {
        let rows: Vec<Value> = (1..=1001)
            .map(|n| {
                json!({
                    "number":n,"state":"open","head":{"sha":"a".repeat(40)},
                    "base":{"ref":"main","sha":"b".repeat(40)},"updated_at":"2026-01-01T00:00:00Z"
                })
            })
            .collect();
        let mut map = Inventory::new();
        for page in rows.chunks(100) {
            append_inventory(&mut map, page).unwrap();
        }
        assert_eq!(map.len(), 1001);
        assert!(append_inventory(&mut map, &rows[..1]).is_err());
        assert!(inventory_row(&json!({"number":2,"state":"open"})).is_err());
    }

    #[test]
    fn enrichment_must_match_inventory_head_base_and_timestamp() {
        let identity = PrIdentity {
            head_sha: "a".repeat(40),
            base_sha: "b".repeat(40),
            base_ref: "main".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
        };
        let mut row = sample(1, "src/a.rs", "1");
        row["headRefOid"] = json!(identity.head_sha);
        row["baseRefOid"] = json!(identity.base_sha);
        row["updatedAt"] = json!(identity.updated_at);
        assert!(detail_matches(&row, 1, &identity));
        row["baseRefOid"] = json!("c".repeat(40));
        assert!(!detail_matches(&row, 1, &identity));
        row["baseRefOid"] = json!(identity.base_sha);
        row["baseRefName"] = json!("release");
        assert!(!detail_matches(&row, 1, &identity));
    }

    #[test]
    fn enrichment_rejects_missing_or_malformed_issue_reference_source() {
        let identity = PrIdentity {
            head_sha: "a".repeat(40),
            base_sha: "b".repeat(40),
            base_ref: "main".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
        };
        let mut row = sample(1, "src/a.rs", "42");
        row["headRefOid"] = json!(identity.head_sha);
        row["baseRefOid"] = json!(identity.base_sha);
        row["updatedAt"] = json!(identity.updated_at);
        assert!(detail_matches(&row, 1, &identity));
        assert!(issue_refs(&row).contains("42"));
        for body in [Value::Null, json!(42), json!(["Fixes #42"])] {
            row["body"] = body;
            assert!(!detail_matches(&row, 1, &identity));
        }
        row.as_object_mut().unwrap().remove("body");
        assert!(!detail_matches(&row, 1, &identity));
        row["body"] = json!("");
        assert!(detail_matches(&row, 1, &identity));
        assert!(issue_refs(&row).is_empty());
    }

    #[test]
    fn state_summary_counts_every_pr_state_and_ignores_unknown_values() {
        let rows = [
            json!({"state":"draft"}),
            json!({"state":"ci_falhou"}),
            json!({"state":"ci_falhou"}),
            json!({"state":"revisao_final_necessaria"}),
            json!({"state":"future_state"}),
        ];
        assert_eq!(
            state_counts(&rows),
            json!({
                "draft":1,
                "conflito":0,
                "duplicado_possivel":0,
                "sobreposicao":0,
                "ci_falhou":2,
                "ci_pendente":0,
                "revisao_pendente":0,
                "revisao_final_necessaria":1
            })
        );
    }

    #[test]
    fn detects_all_github_issue_closing_keywords_without_false_issue_number() {
        for keyword in [
            "Fix", "Fixes", "Fixed", "Close", "Closes", "Closed", "Resolve", "Resolves", "Resolved",
        ] {
            let p = json!({"title":"Correção","body":format!("{keyword} #42")});
            assert_eq!(issue_refs(&p), BTreeSet::from(["42".to_string()]));
        }
        let p = json!({"title":"Correção","body":"Resolved: #42\nFixed #142"});
        assert_eq!(
            issue_refs(&p),
            BTreeSet::from(["42".to_string(), "142".to_string()])
        );
        assert!(!issue_refs(&json!({"body":"Referência à issue #42"})).contains("42"));
    }

    #[test]
    fn skipped_optional_checks_do_not_block_successful_tests() {
        let mut pr = sample(44, "src/abc.rs", "44");
        pr["statusCheckRollup"] = json!([
            {"name":"test-suite","conclusion":"SUCCESS"},
            {"name":"lint","conclusion":"SKIPPED"},
            {"name":"docs","conclusion":"NEUTRAL"}
        ]);
        assert_eq!(assess(&[pr.clone()])[0]["checks"], "aprovado");
        pr["statusCheckRollup"][0]["conclusion"] = json!("SKIPPED");
        assert_eq!(assess(&[pr.clone()])[0]["checks"], "pendente");
        pr["statusCheckRollup"][0]["conclusion"] = json!("FAILURE");
        assert_eq!(assess(&[pr])[0]["checks"], "falhou");
    }

    #[test]
    fn same_issue_marks_possible_duplicate_without_closing() {
        let rows = assess(&[
            sample(671, "shared/policy.ts", "42"),
            sample(673, "shared/policy.ts", "42"),
        ]);
        assert_eq!(rows[0]["state"], "duplicado_possivel");
        assert_eq!(rows[0]["possible_duplicates"], json!([673]));
        assert_eq!(rows[1]["possible_duplicates"], json!([671]));
    }

    #[test]
    fn overlapping_files_are_only_a_warning_not_a_merge_permission() {
        let rows = assess(&[
            sample(671, "shared/policy.ts", "42"),
            sample(673, "shared/policy.ts", "43"),
        ]);
        assert_eq!(rows[0]["state"], "sobreposicao");
        assert_eq!(rows[0]["overlaps"], json!([673]));
        assert_eq!(rows[0]["possible_duplicates"], json!([]));
    }

    #[test]
    fn draft_and_missing_checks_are_never_classified_as_ready() {
        let mut draft = sample(1, "src/a.ts", "1");
        draft["isDraft"] = json!(true);
        let mut missing = sample(2, "src/b.ts", "2");
        missing["statusCheckRollup"] = json!([]);
        let rows = assess(&[draft, missing]);
        assert_eq!(rows[0]["state"], "draft");
        assert_eq!(rows[1]["state"], "ci_pendente");
    }

    #[test]
    fn coderabbit_only_does_not_validate_ci() {
        let mut pr = sample(12, "src/a.ts", "12");
        pr["statusCheckRollup"] = json!([{
            "name":"CodeRabbit","conclusion":"SUCCESS",
            "app":{"slug":"coderabbitai"}
        }]);
        let rows = assess(&[pr.clone()]);
        assert_eq!(rows[0]["checks"], "nao_verificado");
        assert_eq!(rows[0]["state"], "ci_pendente");
        pr["statusCheckRollup"] = json!([
            {"name":"CodeRabbit","conclusion":"SUCCESS","app":{"slug":"coderabbitai"}},
            {"name":"test-suite","conclusion":"SUCCESS","app":{"slug":"ci-service"}}
        ]);
        let rows = assess(&[pr]);
        assert_eq!(rows[0]["checks"], "aprovado");
        assert_eq!(rows[0]["state"], "revisao_final_necessaria");
    }

    #[test]
    fn static_analysis_or_build_alone_cannot_prove_tests() {
        let mut pr = sample(14, "src/c.ts", "14");
        pr["statusCheckRollup"] = json!([
            {"name":"lint","conclusion":"SUCCESS"},
            {"name":"CodeQL","conclusion":"SUCCESS"},
            {"name":"build","conclusion":"SUCCESS"}
        ]);
        assert_eq!(assess(&[pr])[0]["checks"], "nao_verificado");
    }

    #[test]
    fn failing_lint_blocks_success_even_when_tests_pass() {
        let mut pr = sample(15, "src/c.ts", "15");
        pr["statusCheckRollup"] = json!([
            {"name":"test-suite","conclusion":"SUCCESS"},
            {"name":"lint","conclusion":"FAILURE"}
        ]);
        assert_eq!(assess(&[pr])[0]["checks"], "falhou");
    }

    #[test]
    fn nameless_statuses_do_not_claim_ci_success() {
        let mut pr = sample(13, "src/b.ts", "13");
        pr["statusCheckRollup"] = json!([{"conclusion":"SUCCESS"}]);
        assert_eq!(assess(&[pr])[0]["checks"], "nao_verificado");
    }

    #[test]
    fn even_approved_prs_require_independent_final_review() {
        let rows = assess(&[sample(1, "src/a.ts", "1")]);
        assert_eq!(rows[0]["state"], "revisao_final_necessaria");
    }
}
