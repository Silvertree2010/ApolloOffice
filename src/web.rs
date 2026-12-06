use crate::app::{Ax, WS};
use crate::db::now;
use crate::pa;
use axum::body::{to_bytes, Body};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{FromRequestParts, State};
use axum::http::{HeaderMap, Method, Request, Response, StatusCode};
use axum::response::IntoResponse;
use rust_embed::RustEmbed;
use serde_json::{json, Value};

#[derive(RustEmbed)]
#[folder = "ui/"]
struct Ui;

// Keep the authenticated session so the owner can configure the paused office.
fn wipe_office_data(db: &crate::db::Db) -> rusqlite::Result<()> {
    let mut c = db.0.lock().unwrap();
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    // An empty live worker inventory cannot prove that an outstanding
    // provider call has finished or that its usage has been reconciled.
    if crate::db::has_unresolved_provider_usage(&tx)? {
        return Err(rusqlite::Error::InvalidQuery);
    }
    tx.execute_batch(
        "delete from job_dependencies;
         delete from job_schedule;
         delete from watcher_inbox;
         delete from watcher_retry;
         delete from watcher_outbox;
         delete from github_issues;
         delete from vet_ready_intent_quarantine;
         delete from vet_ready_intents;
         delete from jobs;
         delete from ev;
         delete from prs;
         delete from cost;
         delete from fix_attempts;
         delete from coderabbit_requests;
         delete from coderabbit_findings;
         delete from coderabbit_cycles;
         delete from tok;
         delete from seen;
         delete from cm;
         delete from rp;
         delete from hs;
         delete from lnk;
         delete from kv;
         insert into kv(k,v) values('man','true');",
    )?;
    let rows_remain: bool = tx.query_row(
        "select exists(
           select 1 from job_dependencies
           union all select 1 from job_schedule
           union all select 1 from watcher_inbox
           union all select 1 from watcher_retry
           union all select 1 from watcher_outbox
           union all select 1 from github_issues
           union all select 1 from vet_ready_intent_quarantine
           union all select 1 from vet_ready_intents
           union all select 1 from jobs
           union all select 1 from ev
           union all select 1 from prs
           union all select 1 from cost
           union all select 1 from fix_attempts
           union all select 1 from coderabbit_requests
           union all select 1 from coderabbit_findings
           union all select 1 from coderabbit_cycles
           union all select 1 from tok
           union all select 1 from seen
           union all select 1 from cm
           union all select 1 from rp
           union all select 1 from hs
           union all select 1 from lnk
         )",
        [],
        |row| row.get(0),
    )?;
    let kv_rows: Vec<(String, String)> = {
        let mut statement = tx.prepare("select k,v from kv order by k")?;
        let rows = statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        rows
    };
    if rows_remain || kv_rows != [("man".to_string(), "true".to_string())] {
        return Err(rusqlite::Error::InvalidQuery);
    }
    tx.commit()?;
    crate::app::chg();
    Ok(())
}

// The candidate set is captured inside the cleanup transaction. A terminal
// job can still be needed to reconcile an outstanding provider receipt.
fn history_cleanup_has_unresolved_receipts(
    tx: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<bool> {
    let sql = format!(
        "select exists(select 1 from cost join temp.history_cleanup_jobs target
         on target.id=cost.job where state in ('reserved','uncertain') or ({}))",
        crate::db::INVALID_DAILY_COST_SQL
    );
    tx.query_row(&sql, [], |row| row.get(0))
}

// Preserve prerequisite evidence required by jobs that may still execute.
fn clear_job_history(db: &crate::db::Db) -> rusqlite::Result<()> {
    let mut c = db.0.lock().unwrap();
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    tx.execute_batch(
        "create temp table history_cleanup_jobs as
           select id from jobs where st in ('done','drop') and not exists(
             select 1 from job_dependencies dep join jobs dependent on dependent.id=dep.job
             where dep.prerequisite=jobs.id and (dependent.st is null or dependent.st not in ('done','drop')));
         create temp table history_cleanup_schedules as
           select s.job from job_schedule s
           where not exists(select 1 from jobs j where j.id=s.job)
             or s.job in (select id from history_cleanup_jobs);
         create temp table history_cleanup_dependencies as
           select dep.job,dep.prerequisite from job_dependencies dep
           where not exists(select 1 from jobs j where j.id=dep.job)
             or dep.job in (select id from history_cleanup_jobs);
         create temp table history_cleanup_quarantine as
           select q.id from vet_ready_intent_quarantine q
           where not exists(select 1 from jobs j where j.id=q.job)
             or q.job in (select id from history_cleanup_jobs);
         create temp table history_cleanup_vet_intents as
           select i.job from vet_ready_intents i
           where not exists(select 1 from jobs j where j.id=i.job and j.st='vet');
         create temp table history_cleanup_attempts as
           select f.id from fix_attempts f
           where not exists(select 1 from jobs j where j.id=f.job)
             or f.job in (select id from history_cleanup_jobs);
         create temp table history_cleanup_exposures as
           select k.rowid as rowid,k.k from kv k where k.k glob 'lesson_exposure:*' and (
             not exists(
               select 1 from fix_attempts f
               where k.k=printf('lesson_exposure:%lld:%lld:%lld',f.id,f.job,f.started))
             or exists(
               select 1 from fix_attempts f join history_cleanup_jobs j on j.id=f.job
               where k.k=printf('lesson_exposure:%lld:%lld:%lld',f.id,f.job,f.started))
             or exists(
               select 1 from fix_attempts f join history_cleanup_attempts t on t.id=f.id
               where k.k=printf('lesson_exposure:%lld:%lld:%lld',f.id,f.job,f.started)));
         create temp table history_cleanup_events as
           select e.id from ev e where e.j is null
             or not exists(select 1 from jobs j where j.id=e.j)
             or e.j in (select id from history_cleanup_jobs);",
    )?;
    if history_cleanup_has_unresolved_receipts(&tx)? {
        return Err(rusqlite::Error::InvalidQuery);
    }
    tx.execute_batch(
        "create temp table history_cleanup_counts as
         select
           (select count(*) from jobs) as jobs,
           (select count(*) from job_schedule) as schedules,
           (select count(*) from job_dependencies) as dependencies,
           (select count(*) from vet_ready_intent_quarantine) as quarantine,
           (select count(*) from vet_ready_intents) as vet_intents,
           (select count(*) from fix_attempts) as attempts,
           (select count(*) from kv) as kv_rows,
           (select count(*) from ev) as events;",
    )?;
    tx.execute_batch(
        "delete from jobs where st in ('done','drop') and not exists(
           select 1 from job_dependencies dep join jobs dependent on dependent.id=dep.job
           where dep.prerequisite=jobs.id and (dependent.st is null or dependent.st not in ('done','drop')));
         delete from job_schedule where job not in (select id from jobs);
         delete from job_dependencies where job not in (select id from jobs);
         delete from vet_ready_intent_quarantine where job not in (select id from jobs);
         delete from vet_ready_intents where job not in (select id from jobs where st='vet');
         delete from fix_attempts where job not in (select id from jobs);
         delete from kv where k glob 'lesson_exposure:*' and not exists(
           select 1 from fix_attempts f where kv.k=printf('lesson_exposure:%lld:%lld:%lld',f.id,f.job,f.started));
         delete from ev where j is null or j not in (select id from jobs);",
    )?;
    let cleanup_targets_remain: bool = tx.query_row(
        "select exists(
           select 1 from jobs j
           where j.st in ('done','drop') and not exists(
             select 1 from job_dependencies dep join jobs dependent on dependent.id=dep.job
             where dep.prerequisite=j.id and (dependent.st is null or dependent.st not in ('done','drop')))
           union all
           select 1 from job_schedule s where not exists(select 1 from jobs j where j.id=s.job)
           union all
           select 1 from job_dependencies dep where not exists(select 1 from jobs j where j.id=dep.job)
           union all
           select 1 from vet_ready_intent_quarantine q
           where not exists(select 1 from jobs j where j.id=q.job)
           union all
           select 1 from vet_ready_intents i
           where not exists(select 1 from jobs j where j.id=i.job and j.st='vet')
           union all
           select 1 from fix_attempts f where not exists(select 1 from jobs j where j.id=f.job)
           union all
           select 1 from kv k where k.k glob 'lesson_exposure:*' and not exists(
             select 1 from fix_attempts f
             where k.k=printf('lesson_exposure:%lld:%lld:%lld',f.id,f.job,f.started))
           union all
           select 1 from ev e where e.j is null or not exists(select 1 from jobs j where j.id=e.j)
         )",
        [],
        |row| row.get(0),
    )?;
    let captured_targets_remain: bool = tx.query_row(
        "select exists(
           select 1 from temp.history_cleanup_jobs t join jobs j on j.id=t.id
           union all
           select 1 from temp.history_cleanup_schedules t join job_schedule s on s.job=t.job
           union all
           select 1 from temp.history_cleanup_dependencies t
             join job_dependencies dep on dep.job=t.job and dep.prerequisite=t.prerequisite
           union all
           select 1 from temp.history_cleanup_quarantine t
             join vet_ready_intent_quarantine q on q.id=t.id
           union all
           select 1 from temp.history_cleanup_vet_intents t join vet_ready_intents i on i.job=t.job
           union all
           select 1 from temp.history_cleanup_attempts t join fix_attempts f on f.id=t.id
           union all
           select 1 from temp.history_cleanup_exposures t join kv k on k.rowid=t.rowid
           union all
           select 1 from temp.history_cleanup_events t join ev e on e.id=t.id
         )",
        [],
        |row| row.get(0),
    )?;
    let cleanup_counts_mismatch: bool = tx.query_row(
        "select exists(
           select 1 from temp.history_cleanup_counts c
           where (select count(*) from jobs) + (select count(*) from temp.history_cleanup_jobs) <> c.jobs
             or (select count(*) from job_schedule) + (select count(*) from temp.history_cleanup_schedules) <> c.schedules
             or (select count(*) from job_dependencies) + (select count(*) from temp.history_cleanup_dependencies) <> c.dependencies
             or (select count(*) from vet_ready_intent_quarantine) + (select count(*) from temp.history_cleanup_quarantine) <> c.quarantine
             or (select count(*) from vet_ready_intents) + (select count(*) from temp.history_cleanup_vet_intents) <> c.vet_intents
             or (select count(*) from fix_attempts) + (select count(*) from temp.history_cleanup_attempts) <> c.attempts
             or (select count(*) from kv) + (select count(*) from temp.history_cleanup_exposures) <> c.kv_rows
             or (select count(*) from ev) + (select count(*) from temp.history_cleanup_events) <> c.events
         )",
        [],
        |row| row.get(0),
    )?;
    if cleanup_targets_remain
        || captured_targets_remain
        || cleanup_counts_mismatch
        || history_cleanup_has_unresolved_receipts(&tx)?
    {
        return Err(rusqlite::Error::InvalidQuery);
    }
    tx.execute_batch(
        "drop table temp.history_cleanup_jobs;
         drop table temp.history_cleanup_counts;
         drop table temp.history_cleanup_schedules;
         drop table temp.history_cleanup_dependencies;
         drop table temp.history_cleanup_quarantine;
         drop table temp.history_cleanup_vet_intents;
         drop table temp.history_cleanup_attempts;
         drop table temp.history_cleanup_exposures;
         drop table temp.history_cleanup_events;",
    )?;
    tx.commit()?;
    crate::app::chg();
    Ok(())
}

// The caller serializes owner actions with worker admission.
fn owner_job_transition(
    db: &crate::db::Db,
    id: i64,
    approve: bool,
    assigned: bool,
    b: &Value,
) -> rusqlite::Result<()> {
    let mut c = db.0.lock().unwrap();
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let (st, raw): (String, String) =
        tx.query_row("select st,d from jobs where id=?", [id], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?;
    let metadata =
        crate::codex_usage::unique_json(&raw).map_err(|_| rusqlite::Error::InvalidQuery)?;
    if !metadata.is_object() {
        return Err(rusqlite::Error::InvalidQuery);
    }
    let publication_pending: bool = tx.query_row(
        "select exists(select 1 from kv where k=?)",
        [format!("submit_publication:{id}")],
        |row| row.get(0),
    )?;
    let publication_pending = publication_pending
        || metadata.get("fork_intent").is_some()
        || metadata.get("fix_push_intent").is_some()
        || metadata.get("local_rewrite_intent").is_some();
    if approve {
        if st != "approve" || publication_pending {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        let mut d: Value = serde_json::from_str(&raw).map_err(|_| rusqlite::Error::InvalidQuery)?;
        if !d.is_object() {
            return Err(rusqlite::Error::InvalidQuery);
        }
        for k in ["pt", "pb"] {
            if let Some(t) = b[k].as_str().filter(|s| !s.trim().is_empty()) {
                d[k] = json!(t.trim());
            }
        }
        d["ap"] = json!(true);
        let data = d.to_string();
        let at = now();
        let changed = tx.execute(
            "update jobs set st='submit',why='approved, submitting',d=?,t1=? where id=?",
            rusqlite::params![data, at, id],
        )?;
        let retained: bool = tx.query_row(
            "select exists(select 1 from jobs where id=?1 and st='submit'
             and why='approved, submitting' and d=?2 and t1=?3)",
            rusqlite::params![id, data, at],
            |row| row.get(0),
        )?;
        if changed != 1 || !retained {
            return Err(rusqlite::Error::InvalidQuery);
        }
    } else if !publication_pending
        && (st == "approve" || (!assigned && matches!(st.as_str(), "ready" | "vet" | "park")))
    {
        let at = now();
        let changed = tx.execute(
            "update jobs set st='drop',why='dropped by the owner',t1=? where id=?",
            rusqlite::params![at, id],
        )?;
        let retained: bool = tx.query_row(
            "select exists(select 1 from jobs where id=?1 and st='drop'
             and why='dropped by the owner' and d=?2 and t1=?3)",
            rusqlite::params![id, raw, at],
            |row| row.get(0),
        )?;
        if changed != 1 || !retained {
            return Err(rusqlite::Error::InvalidQuery);
        }
    } else if !matches!(st.as_str(), "done" | "drop") {
        let key = format!("kill:{id}");
        let changed = tx.execute(
            "insert into kv(k,v) values(?,'true') on conflict(k) do update set v='true'",
            [&key],
        )?;
        let retained: bool = tx.query_row(
            "select exists(select 1 from kv where k=?1 and v='true')
             and exists(select 1 from jobs where id=?2 and st=?3 and d=?4)",
            rusqlite::params![key, id, st, raw],
            |row| row.get(0),
        )?;
        if changed != 1 || !retained {
            return Err(rusqlite::Error::InvalidQuery);
        }
    }
    tx.commit()?;
    crate::app::chg();
    crate::app::schedule_wake();
    if !approve {
        crate::pipe::wake_ci_slots();
    }
    Ok(())
}

fn remove_repository(db: &crate::db::Db, repo: &str) -> rusqlite::Result<()> {
    let mut c = db.0.lock().unwrap();
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let active: bool = tx.query_row(
        "select exists(select 1 from jobs where repo=? and
          (st in ('hunt','repro','fix','ci','review','gate') or
           (st<>'done' and (json_type(d,'$.fork_intent') is not null
            or json_type(d,'$.fix_push_intent') is not null
            or json_type(d,'$.local_rewrite_intent') is not null
            or exists(select 1 from kv where k='submit_publication:'||jobs.id)))))",
        [repo],
        |row| row.get(0),
    )?;
    if active {
        return Err(rusqlite::Error::InvalidQuery);
    }
    tx.execute("delete from rp where full=?", [repo])?;
    tx.execute(
        "update jobs set st='drop', why='repository removed' where repo=? and st in ('vet','ready','approve','park','submit')",
        [repo],
    )?;
    tx.commit()?;
    crate::app::chg();
    Ok(())
}

// Called under update_transition, so no lane, Vet or merge can acquire
// a new reservation while removal is checking the existing reservations.
fn repository_removal_idle(a: &Ax, repo: &str) -> bool {
    if a.drain.load(std::sync::atomic::Ordering::SeqCst)
        || a.act
            .lock()
            .unwrap()
            .iter()
            .any(|entry| entry.split_once(' ').is_some_and(|(r, _)| r == repo))
        || a.merge_in_progress.lock().unwrap().contains(repo)
    {
        return false;
    }
    let mut reserved: Vec<i64> = a.lk.lock().unwrap().iter().copied().collect();
    reserved.extend(a.vtk.lock().unwrap().iter().copied());
    reserved.into_iter().all(|id| {
        matches!(
            a.db.try_n(
                "select count(*) from jobs where id=? and repo<>?",
                pa![id, repo.to_string()],
            ),
            Ok(1)
        )
    })
}

fn save_repo_settings(db: &crate::db::Db, repo: &str, b: &Value) -> rusqlite::Result<()> {
    let mut c = db.0.lock().unwrap();
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let exists: bool = tx.query_row(
        "select exists(select 1 from rp where full=?)",
        [repo],
        |row| row.get(0),
    )?;
    if !exists {
        return Err(rusqlite::Error::QueryReturnedNoRows);
    }
    for (k, kind) in [
        ("iss", 0),
        ("hunt", 0),
        ("feat", 0),
        ("nm", 0),
        ("on_", 0),
        ("merge", 0),
        ("auto_merge", 0),
        ("local_merge", 0),
        ("steward_repair", 0),
        ("steward_close", 0),
        ("coderabbit_free_confirmed", 0),
        ("coderabbit_review", 0),
        ("coderabbit_repair", 0),
        ("auto_recover_drops", 0),
        ("maxo", 1),
        ("maxd", 1),
        ("bud", 3),
        ("ci", 2),
        ("setup", 2),
        ("rules", 2),
        ("mode", 2),
        ("lang", 2),
        ("skl", 2),
    ] {
        let v = &b[k];
        if v.is_null() {
            continue;
        }
        match kind {
            3 => {
                let x = v.as_f64().unwrap_or(0.0).clamp(0.0, 100_000.0);
                tx.execute(
                    &format!("update rp set {k}=? where full=?"),
                    rusqlite::params![x, repo],
                )?;
            }
            0 => {
                let x = v
                    .as_bool()
                    .map(|x| x as i64)
                    .or(v.as_i64())
                    .unwrap_or(0)
                    .clamp(0, 1);
                if k == "on_" {
                    tx.execute(
                        "update rp set coderabbit_epoch=coderabbit_epoch + case when on_<>?1 then 1 else 0 end,coderabbit_review_since=case when on_<>?1 and ?1=1 and coderabbit_review=1 and coderabbit_free_confirmed=1 then ?2 else coderabbit_review_since end,on_=?1 where full=?3",
                        rusqlite::params![x, now(), repo],
                    )?;
                } else if k == "coderabbit_review" {
                    let at = now();
                    tx.execute(
                        "update rp set coderabbit_epoch=coderabbit_epoch + case when coderabbit_review<>? then 1 else 0 end,coderabbit_review_since=case when coderabbit_review<>? and ?=1 and on_=1 and coderabbit_free_confirmed=1 then ? else coderabbit_review_since end,coderabbit_review=? where full=?",
                        rusqlite::params![x, x, x, at, x, repo],
                    )?;
                } else if k == "coderabbit_free_confirmed" {
                    let at = now();
                    tx.execute(
                        "update rp set coderabbit_epoch=coderabbit_epoch + case when coderabbit_free_confirmed<>? then 1 else 0 end,coderabbit_review_since=case when coderabbit_free_confirmed<>? and ?=1 and on_=1 and coderabbit_review=1 then ? else coderabbit_review_since end,coderabbit_free_confirmed=? where full=?",
                        rusqlite::params![x, x, x, at, x, repo],
                    )?;
                } else if k == "coderabbit_repair" {
                    tx.execute(
                        "update rp set coderabbit_epoch=coderabbit_epoch + case when coderabbit_repair<>? then 1 else 0 end,coderabbit_repair=? where full=?",
                        rusqlite::params![x, x, repo],
                    )?;
                } else {
                    tx.execute(
                        &format!("update rp set {k}=? where full=?"),
                        rusqlite::params![x, repo],
                    )?;
                }
            }
            1 => {
                let x = v.as_i64().unwrap_or(3).clamp(0, 10000);
                tx.execute(
                    &format!("update rp set {k}=? where full=?"),
                    rusqlite::params![x, repo],
                )?;
            }
            _ => {
                let mut s = v.as_str().unwrap_or("").trim().to_string();
                if k == "mode" && s != "auto" {
                    s = "ask".into();
                }
                if k == "lang" {
                    s = pr_lang(&s).into();
                }
                s = crate::sh::head(&s, 4000);
                tx.execute(
                    &format!("update rp set {k}=? where full=?"),
                    rusqlite::params![s, repo],
                )?;
            }
        }
    }
    tx.execute(
        "delete from kv where k=? or k like ?",
        rusqlite::params![format!("cired:{repo}"), format!("cired:{repo}@%")],
    )?;
    tx.commit()?;
    crate::app::chg();
    Ok(())
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct HostRecord {
    id: String,
    ssh: String,
    dk: i64,
    ln: i64,
    ci: i64,
    gb: i64,
    raw: i64,
    on: i64,
    t0: i64,
    no: String,
    cpu: i64,
}

impl HostRecord {
    fn setup_receipt(&self) -> String {
        json!({
            "id": self.id,
            "ssh": self.ssh,
            "dk": self.dk,
            "ln": self.ln,
            "ci": self.ci,
            "gb": self.gb,
            "raw": self.raw,
            "on": self.on,
            "t0": self.t0,
            "no": self.no,
            "cpu": self.cpu,
        })
        .to_string()
    }

    fn worker_config(&self) -> crate::sh::Ho {
        crate::sh::Ho {
            id: self.id.clone(),
            ssh: self.ssh.clone(),
            dk: self.dk == 1,
            ln: self.ln.clamp(1, 8),
            ci: self.ci.clamp(1, 8),
            gb: self.gb.max(5),
            on: self.on == 1,
            no: self
                .no
                .split([',', ' '])
                .map(|value| value.trim().to_lowercase())
                .filter(|value| !value.is_empty())
                .collect(),
            cpu: self.cpu.max(0),
        }
    }
}

fn host_record(
    connection: &rusqlite::Connection,
    id: &str,
) -> rusqlite::Result<Option<HostRecord>> {
    use rusqlite::OptionalExtension;

    connection
        .query_row(
            "select id,ssh,dk,ln,ci,gb,raw,on_,t0,no,cpu from hs
             where id=? and typeof(id)='text' and typeof(ssh)='text'
             and typeof(dk)='integer' and typeof(ln)='integer' and typeof(ci)='integer'
             and typeof(gb)='integer' and typeof(raw)='integer' and typeof(on_)='integer'
             and typeof(t0)='integer' and typeof(no)='text' and typeof(cpu)='integer'",
            [id],
            |row| {
                Ok(HostRecord {
                    id: row.get(0)?,
                    ssh: row.get(1)?,
                    dk: row.get(2)?,
                    ln: row.get(3)?,
                    ci: row.get(4)?,
                    gb: row.get(5)?,
                    raw: row.get(6)?,
                    on: row.get(7)?,
                    t0: row.get(8)?,
                    no: row.get(9)?,
                    cpu: row.get(10)?,
                })
            },
        )
        .optional()
}

fn host_readiness_exists(connection: &rusqlite::Connection, id: &str) -> rusqlite::Result<bool> {
    connection.query_row(
        "select exists(select 1 from kv where k=?)",
        [format!("up:{id}")],
        |row| row.get(0),
    )
}

fn host_readiness_matches(
    connection: &rusqlite::Connection,
    id: &str,
    expected_ready: bool,
) -> rusqlite::Result<bool> {
    if !expected_ready {
        return Ok(!host_readiness_exists(connection, id)?);
    }
    use rusqlite::OptionalExtension;

    let value: Option<String> = connection
        .query_row(
            "select v from kv where k=? and typeof(v)='text'",
            [format!("up:{id}")],
            |row| row.get(0),
        )
        .optional()?;
    Ok(value.as_deref() == Some("true"))
}

fn host_setup_key(id: &str) -> String {
    format!("host_setup:{id}")
}

fn host_setup_exists(connection: &rusqlite::Connection, id: &str) -> rusqlite::Result<bool> {
    connection.query_row(
        "select exists(select 1 from kv where k=?)",
        [host_setup_key(id)],
        |row| row.get(0),
    )
}

fn host_setup_value(
    connection: &rusqlite::Connection,
    id: &str,
) -> rusqlite::Result<Option<String>> {
    use rusqlite::OptionalExtension;

    connection
        .query_row(
            "select v from kv where k=? and typeof(v)='text'",
            [host_setup_key(id)],
            |row| row.get(0),
        )
        .optional()
}

fn write_host_setup(
    transaction: &rusqlite::Transaction<'_>,
    expected: &HostRecord,
) -> rusqlite::Result<()> {
    let key = host_setup_key(&expected.id);
    let value = expected.setup_receipt();
    let changed = transaction.execute(
        "insert into kv(k,v) values(?,?) on conflict(k) do update set v=excluded.v",
        rusqlite::params![key, value],
    )?;
    if changed != 1 {
        return Err(rusqlite::Error::InvalidQuery);
    }
    let stored: String = transaction.query_row(
        "select v from kv where k=? and typeof(v)='text'",
        [host_setup_key(&expected.id)],
        |row| row.get(0),
    )?;
    if stored != expected.setup_receipt() {
        return Err(rusqlite::Error::InvalidQuery);
    }
    Ok(())
}

fn clear_host_setup(
    transaction: &rusqlite::Transaction<'_>,
    id: &str,
    expected: Option<&str>,
) -> rusqlite::Result<()> {
    use rusqlite::OptionalExtension;

    let key = host_setup_key(id);
    let current: Option<String> = transaction
        .query_row(
            "select v from kv where k=? and typeof(v)='text'",
            [&key],
            |row| row.get(0),
        )
        .optional()?;
    if expected.is_some_and(|expected| current.as_deref() != Some(expected)) {
        return Err(rusqlite::Error::InvalidQuery);
    }
    let existed: bool =
        transaction.query_row("select exists(select 1 from kv where k=?)", [&key], |row| {
            row.get(0)
        })?;
    let changed = transaction.execute("delete from kv where k=?", [&key])?;
    let expected_changes = if existed { 1 } else { 0 };
    if changed != expected_changes || host_setup_exists(transaction, id)? {
        return Err(rusqlite::Error::InvalidQuery);
    }
    Ok(())
}

fn write_host_readiness(transaction: &rusqlite::Transaction<'_>, id: &str) -> rusqlite::Result<()> {
    let key = format!("up:{id}");
    let value = json!(true).to_string();
    let changed = transaction.execute(
        "insert into kv(k,v) values(?,?) on conflict(k) do update set v=excluded.v",
        rusqlite::params![key, value],
    )?;
    if changed != 1 {
        return Err(rusqlite::Error::InvalidQuery);
    }
    let stored: String = transaction.query_row(
        "select v from kv where k=? and typeof(v)='text'",
        [format!("up:{id}")],
        |row| row.get(0),
    )?;
    if stored != "true" {
        return Err(rusqlite::Error::InvalidQuery);
    }
    Ok(())
}

fn preserve_host_setup_pending(db: &crate::db::Db, expected: &HostRecord) -> rusqlite::Result<()> {
    let mut connection = db.0.lock().unwrap();
    let transaction =
        connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if !host_setup_exists(&transaction, &expected.id)? {
        write_host_setup(&transaction, expected)?;
    }
    transaction.commit()?;
    if !host_setup_exists(&connection, &expected.id)? {
        return Err(rusqlite::Error::InvalidQuery);
    }
    Ok(())
}

fn clear_host_readiness(transaction: &rusqlite::Transaction<'_>, id: &str) -> rusqlite::Result<()> {
    let key = format!("up:{id}");
    let existed = host_readiness_exists(transaction, id)?;
    let changed = transaction.execute("delete from kv where k=?", [key.as_str()])?;
    let expected_changes = if existed { 1 } else { 0 };
    if changed != expected_changes || host_readiness_exists(transaction, id)? {
        return Err(rusqlite::Error::InvalidQuery);
    }
    Ok(())
}

fn save_host_config(db: &crate::db::Db, requested: HostRecord) -> rusqlite::Result<HostRecord> {
    use rusqlite::OptionalExtension;

    let mut connection = db.0.lock().unwrap();
    let transaction =
        connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let prior_t0: Option<i64> = transaction
        .query_row("select t0 from hs where id=?", [&requested.id], |row| {
            row.get(0)
        })
        .optional()?;
    let expected = HostRecord {
        t0: prior_t0.unwrap_or(requested.t0),
        ..requested.clone()
    };
    let changed = transaction.execute(
        "insert into hs(id,ssh,dk,ln,ci,gb,raw,on_,t0,no,cpu) values(?,?,?,?,?,?,?,?,?,?,?)
         on conflict(id) do update set ssh=excluded.ssh, dk=excluded.dk, ln=excluded.ln,
         ci=excluded.ci, gb=excluded.gb, raw=excluded.raw, on_=excluded.on_,
         no=excluded.no, cpu=excluded.cpu",
        rusqlite::params![
            requested.id,
            requested.ssh,
            requested.dk,
            requested.ln,
            requested.ci,
            requested.gb,
            requested.raw,
            requested.on,
            requested.t0,
            requested.no,
            requested.cpu
        ],
    )?;
    if changed != 1 || host_record(&transaction, &expected.id)? != Some(expected.clone()) {
        return Err(rusqlite::Error::InvalidQuery);
    }
    clear_host_readiness(&transaction, &expected.id)?;
    write_host_setup(&transaction, &expected)?;
    transaction.commit()?;

    let setup_value = expected.setup_receipt();
    if host_record(&connection, &expected.id)? != Some(expected.clone())
        || host_readiness_exists(&connection, &expected.id)?
        || host_setup_value(&connection, &expected.id)?.as_deref() != Some(&setup_value)
    {
        return Err(rusqlite::Error::InvalidQuery);
    }
    crate::app::chg();
    Ok(expected)
}

fn complete_host_setup(db: &crate::db::Db, expected: &HostRecord) -> rusqlite::Result<()> {
    let mut connection = db.0.lock().unwrap();
    let transaction =
        connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if host_record(&transaction, &expected.id)? != Some(expected.clone()) {
        return Err(rusqlite::Error::InvalidQuery);
    }
    let setup_value: String = transaction.query_row(
        "select v from kv where k=? and typeof(v)='text'",
        [host_setup_key(&expected.id)],
        |row| row.get(0),
    )?;
    if setup_value != expected.setup_receipt() {
        return Err(rusqlite::Error::InvalidQuery);
    }
    if expected.dk == 1 {
        write_host_readiness(&transaction, &expected.id)?;
    }
    clear_host_setup(&transaction, &expected.id, Some(&setup_value))?;
    if host_record(&transaction, &expected.id)? != Some(expected.clone())
        || host_setup_exists(&transaction, &expected.id)?
        || !host_readiness_matches(&transaction, &expected.id, expected.dk == 1)?
    {
        return Err(rusqlite::Error::InvalidQuery);
    }
    transaction.commit()?;

    let verified = host_record(&connection, &expected.id)? == Some(expected.clone())
        && !host_setup_exists(&connection, &expected.id)?
        && host_readiness_matches(&connection, &expected.id, expected.dk == 1)?;
    if !verified {
        drop(connection);
        preserve_host_setup_pending(db, expected)?;
        return Err(rusqlite::Error::InvalidQuery);
    }
    crate::app::chg();
    Ok(())
}

fn remove_host_config(db: &crate::db::Db, id: &str) -> rusqlite::Result<()> {
    let mut connection = db.0.lock().unwrap();
    let transaction =
        connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let existed: bool =
        transaction.query_row("select exists(select 1 from hs where id=?)", [id], |row| {
            row.get(0)
        })?;
    let changed = transaction.execute("delete from hs where id=?", [id])?;
    let expected_changes = if existed { 1 } else { 0 };
    if changed != expected_changes {
        return Err(rusqlite::Error::InvalidQuery);
    }
    let remains: bool =
        transaction.query_row("select exists(select 1 from hs where id=?)", [id], |row| {
            row.get(0)
        })?;
    if remains {
        return Err(rusqlite::Error::InvalidQuery);
    }
    clear_host_readiness(&transaction, id)?;
    clear_host_setup(&transaction, id, None)?;
    transaction.commit()?;

    let remains: bool =
        connection.query_row("select exists(select 1 from hs where id=?)", [id], |row| {
            row.get(0)
        })?;
    if remains || host_readiness_exists(&connection, id)? || host_setup_exists(&connection, id)? {
        return Err(rusqlite::Error::InvalidQuery);
    }
    crate::app::chg();
    Ok(())
}

// Serialize repository policy changes with worker admission and removal.
fn with_update_transition<T>(a: &Ax, operation: impl FnOnce() -> T) -> T {
    let _transition = a.update_transition.lock().unwrap();
    operation()
}

struct HostSetupGuard {
    a: Ax,
    id: String,
    release_on_drop: bool,
}

impl HostSetupGuard {
    fn claim(a: &Ax, id: &str) -> Option<Self> {
        if !a.host_setup.lock().unwrap().insert(id.to_string()) {
            return None;
        }
        Some(Self {
            a: a.clone(),
            id: id.to_string(),
            release_on_drop: true,
        })
    }

    fn retain_after_unconfirmed_recovery(&mut self) {
        self.release_on_drop = false;
        self.a
            .host_setup_uncertain
            .lock()
            .unwrap()
            .insert(self.id.clone());
    }
}

impl Drop for HostSetupGuard {
    fn drop(&mut self) {
        if self.release_on_drop {
            self.a.host_setup.lock().unwrap().remove(&self.id);
        }
    }
}

fn work_class(job: &Value) -> &'static str {
    match job["kind"].as_str().unwrap_or("") {
        "hunt" => "discovered_bug",
        "mergecheck" => "pr_recheck",
        "review" => "pr_review",
        "rebase" => "branch_update",
        "fix" if job["d"]["opt"] == true => "optimization",
        "fix" if job["d"]["feat"] == true => "feature",
        "fix" if crate::db::Job::of(job.clone()).valid_external_report() => "reported_bug",
        "fix" if job["num"].as_i64().unwrap_or(0) == 0 => "discovered_bug",
        "fix" => "issue_bug",
        _ => "other",
    }
}

fn external_job_source(job: &Value) -> Value {
    let job = crate::db::Job::of(job.clone());
    if job.valid_external_report() {
        json!(job.ext_source())
    } else {
        Value::Null
    }
}

fn rs(c: StatusCode, ct: &str, b: impl Into<Body>) -> Response<Body> {
    Response::builder()
        .status(c)
        .header("content-type", ct)
        .header("cache-control", "no-store")
        .header("x-content-type-options", "nosniff")
        .header("x-frame-options", "DENY")
        .header("referrer-policy", "same-origin")
        .header("content-security-policy", "default-src 'self'; img-src 'self' data:; style-src 'self' 'unsafe-inline'; script-src 'self'; connect-src 'self' ws://127.0.0.1:* ws://localhost:*; frame-ancestors 'none'; form-action 'self'; base-uri 'none'")
        .body(b.into())
        .unwrap()
}

fn js(v: Value) -> Response<Body> {
    rs(StatusCode::OK, "application/json", v.to_string())
}

fn er(c: StatusCode, m: &str) -> Response<Body> {
    rs(c, "application/json", json!({"error": m}).to_string())
}

// Parse OAuth query values as application/x-www-form-urlencoded, including
// percent-escapes and plus signs, without accepting a similarly named key.
fn query_value(query: &str, name: &str) -> String {
    reqwest::Url::parse(&format!("http://localhost/?{query}"))
        .ok()
        .and_then(|url| {
            url.query_pairs()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.into_owned())
        })
        .unwrap_or_default()
}

fn ck(h: &HeaderMap, n: &str) -> Option<String> {
    h.get_all("cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|s| s.split(';'))
        .map(|s| s.trim())
        .find_map(|s| s.strip_prefix(&format!("{n}=")).map(String::from))
}

fn host_ok(a: &Ax, h: &HeaderMap) -> bool {
    let hs = h.get("host").and_then(|v| v.to_str().ok()).unwrap_or("");
    hs == format!("127.0.0.1:{}", a.port)
        || hs == format!("localhost:{}", a.port)
        || hs == format!("[::1]:{}", a.port)
}

fn origin_ok(a: &Ax, h: &HeaderMap) -> bool {
    match h.get("origin").and_then(|v| v.to_str().ok()) {
        None => h
            .get("sec-fetch-site")
            .and_then(|v| v.to_str().ok())
            .map(|s| s == "same-origin" || s == "none")
            .unwrap_or(true),
        Some(o) => {
            o == format!("http://127.0.0.1:{}", a.port)
                || o == format!("http://localhost:{}", a.port)
                || o == format!("http://[::1]:{}", a.port)
        }
    }
}

fn authed(a: &Ax, h: &HeaderMap) -> bool {
    ck(h, "ao")
        .map(|s| {
            a.db.n(
                "select count(*) from ses where id=? and exp>?",
                pa![s, now()],
            ) > 0
        })
        .unwrap_or(false)
}

pub fn link_new(db: &crate::db::Db) -> rusqlite::Result<String> {
    let code = hex::encode(rand::random::<[u8; 16]>());
    let mut c = db.0.lock().unwrap();
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let at = now();
    tx.execute("delete from lnk where exp<?", [at])?;
    tx.execute(
        "insert into lnk(c,exp) values(?,?)",
        rusqlite::params![code, at + 600_000],
    )?;
    tx.commit()?;
    Ok(code)
}

// Consume the link only if its new session can be persisted. Concurrent
// redemptions are serialized by SQLite, including across processes.
fn redeem_login_link(db: &crate::db::Db, code: &str) -> rusqlite::Result<Option<String>> {
    let mut c = db.0.lock().unwrap();
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let at = now();
    if tx.execute(
        "delete from lnk where c=? and exp>?",
        rusqlite::params![code, at],
    )? != 1
    {
        return Ok(None);
    }
    let session = hex::encode(rand::random::<[u8; 32]>());
    tx.execute("delete from ses where exp<?", [at])?;
    tx.execute(
        "insert into ses(id,exp) values(?,?)",
        rusqlite::params![session, at + 30 * 86_400_000],
    )?;
    tx.commit()?;
    Ok(Some(session))
}

const LP: &str = "<!doctype html><meta charset=utf-8><meta name=viewport content='width=device-width,initial-scale=1'><title>ApolloOffice</title><style>body{margin:0;min-height:100vh;display:grid;place-items:center;background:#0b0c0e;color:#ecebe6;font:14px/1.5 ui-monospace,Menlo,Consolas,monospace}div{max-width:420px;padding:24px}button{font:inherit;color:#0b0c0e;background:#ecebe6;border:0;border-radius:6px;padding:8px 16px;cursor:pointer}code{color:#4fb3e0}</style><div>";

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn page(b: &str) -> Response<Body> {
    rs(
        StatusCode::OK,
        "text/html; charset=utf-8",
        format!("{LP}{b}</div>"),
    )
}

const ISSUE_STATE_CTE: &str = r#"
with issue_state as (
    select i.repo,i.num,i.title,i.url,i.author,i.updated,i.labels,
        case
            when j.st='drop' then 'blocked'
            when j.st='done' and p.st='open' then 'pr_open'
            when j.st='done' and p.st='merged' then 'integrated'
            when j.st='done' then 'done'
            when j.id is not null then 'queued'
            when coalesce(i.skip_reason,'')<>'' then 'filtered'
            when s.upd=i.updated then 'reviewed'
            else 'waiting'
        end status,
        case
            when j.id is not null then coalesce(j.why,'')
            when coalesce(i.skip_reason,'')<>'' then i.skip_reason
            when s.upd=i.updated then coalesce(nullif(s.why,''),'Scout já avaliou esta versão; uma nova atualização volta a ser triada.')
            else ''
        end reason,
        coalesce(j.st,'') job_stage,
        coalesce(j.id,0) job_id,
        coalesce(p.url,'') pr_url,
        i.seen_at
    from github_issues i
    left join jobs j on j.id=(select id from jobs where repo=i.repo and num=i.num and kind='fix' order by id desc limit 1)
    left join prs p on p.repo=j.repo and p.num=j.pr
    left join seen s on s.repo=i.repo and s.num=i.num
    where i.is_open=1 and exists(select 1 from rp where full=i.repo and on_=1 and iss=1)
)
"#;

fn issue_backlog(a: &Ax) -> (Vec<Value>, Vec<Value>) {
    let counts = a.db.all(
        &format!("{ISSUE_STATE_CTE} select repo,status,count(*) n from issue_state group by repo,status order by repo,status"),
        pa![],
    );
    let repos = a.db.all(
        "select full,ci from rp where on_=1 and iss=1 order by full",
        pa![],
    );
    let mut summary = Vec::with_capacity(repos.len());
    for row in repos {
        let repo = row["full"].as_str().unwrap_or("");
        let mut item = json!({
            "repo": repo,
            "intake_ready": !row["ci"].as_str().unwrap_or("").trim().is_empty(),
            "open": 0,
            "waiting": 0,
            "reviewed": 0,
            "filtered": 0,
            "queued": 0,
            "blocked": 0,
            "pr_open": 0,
            "integrated": 0,
            "done": 0,
            "scan": a.db.kg(&format!("iscan:{repo}")),
        });
        for count in counts.iter().filter(|x| x["repo"].as_str() == Some(repo)) {
            let status = count["status"].as_str().unwrap_or("");
            let n = count["n"].as_i64().unwrap_or(0);
            item["open"] = json!(item["open"].as_i64().unwrap_or(0) + n);
            if item.get(status).is_some() {
                item[status] = json!(n);
            }
        }
        summary.push(item);
    }
    let rows = a.db.all(
        &format!("{ISSUE_STATE_CTE} select repo,num,title,url,author,updated,labels,status,reason,job_stage,job_id,pr_url,seen_at from issue_state order by case status when 'waiting' then 0 when 'blocked' then 1 when 'queued' then 2 when 'pr_open' then 3 when 'reviewed' then 4 when 'filtered' then 5 else 6 end, updated asc limit 80"),
        pa![],
    );
    (rows, summary)
}

fn pr_steward_state(a: &Ax) -> Value {
    let repos =
        a.db.all("select full from rp where on_=1 order by full", pa![]);
    let mut summaries = Vec::with_capacity(repos.len());
    let mut prs = Vec::new();
    let mut total = 0_i64;
    let mut review_requested = 0_i64;
    let mut ci_failed = 0_i64;
    let mut draft = 0_i64;
    let mut overlap = 0_i64;
    let mut blocked = 0_i64;
    let mut final_check = 0_i64;
    let mut states = crate::steward::state_counts(&[]);
    for row in repos {
        let repo = row["full"].as_str().unwrap_or("");
        let report = a.db.kg(&format!("steward:{repo}"));
        let summary = &report["summary"];
        let report_prs = report["prs"].as_array().cloned().unwrap_or_default();
        let report_total = summary["total"].as_i64().unwrap_or(report_prs.len() as i64);
        let report_blocked = summary["blocked"].as_i64().unwrap_or(report_total);
        let report_states = if summary["states"].is_object() {
            summary["states"].clone()
        } else {
            crate::steward::state_counts(&report_prs)
        };
        total += report_total;
        review_requested += summary["review_requested"].as_i64().unwrap_or(0);
        ci_failed += summary["ci_failed"].as_i64().unwrap_or(0);
        draft += summary["draft"].as_i64().unwrap_or(0);
        overlap += summary["overlap"].as_i64().unwrap_or(0);
        blocked += report_blocked;
        final_check += (report_total - report_blocked).max(0);
        for state in crate::steward::STATES {
            states[state] = json!(
                states[state].as_i64().unwrap_or(0) + report_states[state].as_i64().unwrap_or(0)
            );
        }
        summaries.push(json!({
            "repo": repo,
            "at": report["at"],
            "total": report_total,
            "review_requested": summary["review_requested"],
            "ci_failed": summary["ci_failed"],
            "draft": summary["draft"],
            "overlap": summary["overlap"],
            "blocked": report_blocked,
            "final_check": (report_total - report_blocked).max(0),
            "states": report_states,
            "error": a.db.kg(&format!("steward:error:{repo}")),
        }));
        for pr in report_prs {
            prs.push(json!({
                "repo": repo,
                "num": pr["number"],
                "title": pr["title"],
                "url": pr["url"],
                "state": pr["state"],
                "priority": pr["priority"],
                "next_action": pr["next_action"],
            }));
        }
    }
    prs.sort_by_key(|pr| pr["priority"].as_i64().unwrap_or(9));
    prs.truncate(40);
    json!({
        "total": total,
        "review_requested": review_requested,
        "ci_failed": ci_failed,
        "draft": draft,
        "overlap": overlap,
        "blocked": blocked,
        "final_check": final_check,
        "states": states,
        "repos": summaries,
        "prs": prs,
    })
}

const WORK_CLASS_SQL: &str = r#"case
  when kind='hunt' then 'discovered_bug'
  when kind='mergecheck' then 'pr_recheck'
  when kind='review' then 'pr_review'
  when kind='rebase' then 'branch_update'
  when kind='fix' then case when typeof(d)='text' and json_valid(d) then case
    when json_type(d,'$.opt')='true' then 'optimization'
    when json_type(d,'$.feat')='true' then 'feature'
    when num=0 and pr is null and typeof(repo)='text'
      and length(trim(repo,char(9)||char(10)||char(11)||char(12)||char(13)||char(32)||char(133)||char(160)||char(5760)||char(8192)||char(8193)||char(8194)||char(8195)||char(8196)||char(8197)||char(8198)||char(8199)||char(8200)||char(8201)||char(8202)||char(8232)||char(8233)||char(8239)||char(8287)||char(12288)))>0
      and json_type(d)='object'
      and json_type(d,'$.title')='text'
      and length(trim(json_extract(d,'$.title'),char(9)||char(10)||char(11)||char(12)||char(13)||char(32)||char(133)||char(160)||char(5760)||char(8192)||char(8193)||char(8194)||char(8195)||char(8196)||char(8197)||char(8198)||char(8199)||char(8200)||char(8201)||char(8202)||char(8232)||char(8233)||char(8239)||char(8287)||char(12288)))>0
      and json_type(d,'$.body')='text'
      and length(trim(json_extract(d,'$.body'),char(9)||char(10)||char(11)||char(12)||char(13)||char(32)||char(133)||char(160)||char(5760)||char(8192)||char(8193)||char(8194)||char(8195)||char(8196)||char(8197)||char(8198)||char(8199)||char(8200)||char(8201)||char(8202)||char(8232)||char(8233)||char(8239)||char(8287)||char(12288)))>0
      and json_type(d,'$.hunt') is null
      and json_type(d,'$.ext')='object'
      and json_type(d,'$.ext.src')='text'
      and length(trim(json_extract(d,'$.ext.src'),char(9)||char(10)||char(11)||char(12)||char(13)||char(32)||char(133)||char(160)||char(5760)||char(8192)||char(8193)||char(8194)||char(8195)||char(8196)||char(8197)||char(8198)||char(8199)||char(8200)||char(8201)||char(8202)||char(8232)||char(8233)||char(8239)||char(8287)||char(12288)))>0
      and ((json_type(d,'$.after') is null and json_type(d,'$.source_comments') is null)
        or (json_type(d,'$.after')='integer'
          and typeof(json_extract(d,'$.after'))='integer'
          and json_extract(d,'$.after')>0
          and json_type(d,'$.source_comments')='array'
          and json_array_length(d,'$.source_comments')>0
          and json_extract(d,'$.ext.src')='merged PR ' || repo || ' comments'
          and not exists(select 1 from json_each(d,'$.source_comments')
            where type<>'text'
              or length(trim(value,char(9)||char(10)||char(11)||char(12)||char(13)||char(32)||char(133)||char(160)||char(5760)||char(8192)||char(8193)||char(8194)||char(8195)||char(8196)||char(8197)||char(8198)||char(8199)||char(8200)||char(8201)||char(8202)||char(8232)||char(8233)||char(8239)||char(8287)||char(12288)))=0
              or length(cast(value as blob))>128))) then 'reported_bug'
    when num=0 and pr is null and typeof(repo)='text'
      and length(trim(repo,char(9)||char(10)||char(11)||char(12)||char(13)||char(32)||char(133)||char(160)||char(5760)||char(8192)||char(8193)||char(8194)||char(8195)||char(8196)||char(8197)||char(8198)||char(8199)||char(8200)||char(8201)||char(8202)||char(8232)||char(8233)||char(8239)||char(8287)||char(12288)))>0
      and json_type(d)='object'
      and json_type(d,'$.title')='text'
      and length(trim(json_extract(d,'$.title'),char(9)||char(10)||char(11)||char(12)||char(13)||char(32)||char(133)||char(160)||char(5760)||char(8192)||char(8193)||char(8194)||char(8195)||char(8196)||char(8197)||char(8198)||char(8199)||char(8200)||char(8201)||char(8202)||char(8232)||char(8233)||char(8239)||char(8287)||char(12288)))>0
      and json_type(d,'$.body')='text'
      and length(trim(json_extract(d,'$.body'),char(9)||char(10)||char(11)||char(12)||char(13)||char(32)||char(133)||char(160)||char(5760)||char(8192)||char(8193)||char(8194)||char(8195)||char(8196)||char(8197)||char(8198)||char(8199)||char(8200)||char(8201)||char(8202)||char(8232)||char(8233)||char(8239)||char(8287)||char(12288)))>0
      and json_type(d,'$.hunt') is null and json_type(d,'$.ext') is null
      and json_type(d,'$.after')='integer'
      and typeof(json_extract(d,'$.after'))='integer'
      and json_extract(d,'$.after')>0
      and json_type(d,'$.source_comments')='array'
      and json_array_length(d,'$.source_comments')>0
      and not exists(select 1 from json_each(d,'$.source_comments')
        where type<>'text'
          or length(trim(value,char(9)||char(10)||char(11)||char(12)||char(13)||char(32)||char(133)||char(160)||char(5760)||char(8192)||char(8193)||char(8194)||char(8195)||char(8196)||char(8197)||char(8198)||char(8199)||char(8200)||char(8201)||char(8202)||char(8232)||char(8233)||char(8239)||char(8287)||char(12288)))=0
          or length(cast(value as blob))>128)
      then 'reported_bug'
    when num=0 then 'discovered_bug'
    else 'issue_bug' end
    when num=0 then 'discovered_bug'
    else 'issue_bug' end
  else 'other' end"#;

fn state(a: &Ax) -> Value {
    let d = crate::db::day();
    let mut tk = json!({});
    for t in
        a.db.all("select w, tin+tout n from tok where day=?", pa![d.clone()])
    {
        tk[t["w"].as_str().unwrap_or("")] = t["n"].clone();
    }
    let (w, o, fl, ln, cil, hst) = {
        let l = a.lv.lock().unwrap();
        (
            json!(l.w),
            json!(l.o),
            json!(l
                .fl
                .iter()
                .filter(|f| now() - f.t < 8000)
                .collect::<Vec<_>>()),
            json!(l
                .ln
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect::<std::collections::HashMap<_, _>>()),
            json!(l
                .cil
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect::<std::collections::HashMap<_, _>>()),
            json!(l.hst),
        )
    };
    let mut cs = json!({});
    for t in a.db.all("select w, sum(case when sub=0 then usd end) a, sum(case when sub=1 then usd end) v from cost where day=? group by w", pa![d.clone()]) {
        cs[t["w"].as_str().unwrap_or("")] = json!([t["a"], t["v"]]);
    }
    let mut wv = w;
    for x in WS {
        wv[*x]["tk"] = tk[*x].clone();
        wv[*x]["cs"] = cs[*x].clone();
        if wv[*x]["md"].as_str().map(|s| s.is_empty()).unwrap_or(true)
            && *x != "ci"
            && *x != "submit"
        {
            wv[*x]["md"] = json!(a.md(x));
        }
    }
    // A queued submission is not running merely because its state is 'submit'.
    // Snapshot IDs before DB reads to avoid reversing the lock order.
    let admitted_ids: Vec<i64> = a.lk.lock().unwrap().iter().copied().collect();
    let active_submits: Vec<i64> = admitted_ids
        .into_iter()
        .filter(|id| a.db.jg(*id).is_some_and(|job| job.st == "submit"))
        .collect();
    for x in a.db.all("select st, count(*) n, max(id) j from jobs where st in ('hunt','repro','fix','ci','review','gate','submit') group by st", pa![]) {
        let w = match x["st"].as_str().unwrap_or("") {
            "hunt" => "hunter",
            "fix" => "fixer",
            "review" => "reviewer",
            "gate" => "submit",
            s => s,
        };
        let is_submit = x["st"] == "submit";
        let count = if is_submit {
            active_submits.len() as i64
        } else {
            x["n"].as_i64().unwrap_or(0)
        };
        if wv[w].is_object() && count > 0 {
            wv[w]["n"] = json!(wv[w]["n"].as_i64().unwrap_or(0) + count);
            if wv[w]["st"] != "work" {
                wv[w]["st"] = json!("work");
                wv[w]["job"] = if is_submit {
                    json!(active_submits.iter().max())
                } else {
                    x["j"].clone()
                };
            }
        }
    }
    // Distinguish an available agent from one that is deliberately paused,
    // waiting for admission or blocked by an environment failure.
    let queued = a.db.all(
        "select id, st from jobs where st in ('ready','submit')",
        pa![],
    );
    // An admitted job can remain in 'ready' or 'submit' during execution.
    let admitted = a.lk.lock().unwrap();
    let waiting = queued
        .iter()
        .filter(|job| !admitted.contains(&job["id"].as_i64().unwrap_or(0)))
        .count() as i64;
    std::mem::drop(admitted);
    let paused = o["man"] == true || o["pause"].as_str().is_some_and(|reason| !reason.is_empty());
    let blocked_hunts = crate::hunt_health::blocked_repos(a);
    // Diagnostics: a host may be ready or still running `ensure`; a repository
    // may have hunting or issue intake switched off. These were previously
    // invisible, leaving the office looking idle for no stated reason.
    let (ens_ids, ing_ids) = crate::pipe::ensure_state(a);
    let hosts_diag: Vec<Value> =
        a.db.all(
            "select id, dk, on_ from hs order by id='local' desc, id",
            pa![],
        )
        .into_iter()
        .map(|h| {
            let id = h["id"].as_str().unwrap_or("").to_string();
            let setup_uncertain = a.host_setup_uncertain.lock().unwrap().contains(&id);
            let setup_active = a.host_setup.lock().unwrap().contains(&id) && !setup_uncertain;
            let setup_pending = !setup_active
                && !setup_uncertain
                && !matches!(
                    a.db.try_n(
                        "select exists(select 1 from kv where k=?)",
                        pa![host_setup_key(&id)],
                    ),
                    Ok(0)
                );
            let up = a.db.kg(&format!("up:{id}")) == json!(true) || ens_ids.contains(&id);
            json!({
                "id": id,
                "dk": h["dk"].as_i64().unwrap_or(0) == 1,
                "on": h["on_"].as_i64().unwrap_or(0) == 1,
                "up": up,
                "preparing": setup_active || ing_ids.contains(&id),
                "setup_pending": setup_pending,
                "setup_uncertain": setup_uncertain,
            })
        })
        .collect();
    let hunt_off: Vec<Value> = a.db.all(
        "select full from rp where on_=1 and (hunt=0 or ci='')",
        pa![],
    );
    let iss_off: Vec<Value> = a.db.all("select full from rp where on_=1 and iss=0", pa![]);
    let hunt_enabled = a.db.n(
        "select count(*) from rp where on_=1 and hunt=1 and ci<>''",
        pa![],
    );
    let preparing_hosts: Vec<&str> = hosts_diag
        .iter()
        .filter(|h| h["preparing"] == true)
        .filter_map(|h| h["id"].as_str())
        .collect();
    for role in WS {
        let idle = wv[*role]["st"] != "work";
        let reason = if !idle {
            ""
        } else if wv[*role]["hold"] == true {
            "Agente pausado"
        } else if paused {
            "Escritório em pausa"
        } else if !preparing_hosts.is_empty() {
            "A preparar o ambiente de build; a aguardar que a máquina fique pronta"
        } else if *role == "hunter" && hunt_enabled == 0 {
            "Caça desligada: nenhum repositório com caça ativa"
        } else if wv[*role]["st"] == "sleep" {
            "Em espera; consultar o último evento do agente"
        } else if *role == "hunter" && !blocked_hunts.is_empty() {
            "Existem pesquisas suspensas por falhas de preparação"
        } else if waiting > 0 {
            "Sem tarefa atribuída; existem trabalhos na fila"
        } else {
            "Sem tarefa atribuída"
        };
        wv[*role]["idle_reason"] = json!(reason);
    }
    let lm = a.db.kg("lm");
    let q = a.db.all(&format!("select id,repo,num,kind,title,url,st,why,pr,t0,t1,{WORK_CLASS_SQL} work_class,json_extract(d,'$.h') h,json_extract(d,'$.staged_red.stage') red_stage,json_extract(d,'$.staged_red.test_commit') red_commit,json_extract(d,'$.staged_green.commit') green_commit from jobs where st not in ('done','drop') order by st in ('hunt','repro','fix','ci','review','gate','submit') desc, st='approve' desc, st='vet', id limit 60"), pa![]);
    let dn = a.db.all(&format!("select id,repo,num,kind,title,url,st,why,pr,t1,{WORK_CLASS_SQL} work_class from jobs where st in ('done','drop') order by t1 desc limit 25"), pa![]);
    let (issue_backlog, issue_summary) = issue_backlog(a);
    let pr_steward = pr_steward_state(a);
    let mut pr_counts = json!({"open": 0, "merged": 0, "closed": 0});
    for row in a.db.all("select st,count(*) n from prs group by st", pa![]) {
        let status = row["st"].as_str().unwrap_or("");
        if pr_counts.get(status).is_some() {
            pr_counts[status] = row["n"].clone();
        }
    }
    let settings = a.codex_background_settings();
    let mut codex_usage = a
        .codex_usage
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let at = now();
    codex_usage["background_policy"] = match settings {
        Ok(settings) => {
            let mut status = crate::codex_usage::background_status(&codex_usage, at, &settings);
            status["policy_valid"] = json!(true);
            status
        }
        Err(_) => {
            let mut status = crate::codex_usage::background_status(&codex_usage, at, &json!({}));
            status["reason"] = json!("policy_unavailable");
            status["forecast_enabled"] = Value::Null;
            status["policy_valid"] = json!(false);
            status
        }
    };
    let durable_slot = a.db.codex_background_pending();
    let policy = &mut codex_usage["background_policy"];
    policy["slot_occupied"] =
        json!(a.codex_background_occupied() || matches!(&durable_slot, Ok(true)));
    policy["durable_slot_occupied"] = json!(durable_slot.as_ref().ok());
    if policy["reason"].is_null() {
        policy["reason"] = match durable_slot {
            Ok(true) => json!("durable_slot_occupied"),
            Ok(false) => Value::Null,
            Err(_) => json!("durable_slot_unavailable"),
        };
    }
    json!({
        "t": at, "v": crate::app::V,
        "codex_usage": codex_usage,
        "me": a.db.kg("name"),
        "o": o, "w": wv, "fl": fl, "ln": ln, "cil": cil, "hst": hst,
        "delivery": {
            "published_fixes": a.db.n("select count(distinct p.repo || '#' || p.num) from jobs j join prs p on p.repo=j.repo and p.num=j.pr where j.kind='fix' and j.st='done' and j.pr>0", pa![]),
            "open_fixes": a.db.n("select count(distinct p.repo || '#' || p.num) from jobs j join prs p on p.repo=j.repo and p.num=j.pr where j.kind='fix' and j.st='done' and p.st='open'", pa![]),
            "merged_fixes": a.db.n("select count(distinct p.repo || '#' || p.num) from jobs j join prs p on p.repo=j.repo and p.num=j.pr where j.kind='fix' and j.st='done' and p.st='merged' and coalesce(json_extract(p.d,'$.default_branch'),'')<>'' and json_extract(p.d,'$.base')=json_extract(p.d,'$.default_branch')", pa![])
        },
        "ops": {"waiting": waiting, "blocked_hunts": blocked_hunts, "paused": paused, "resources": crate::resources::status(a), "watcher_outbox": a.db.watcher_outbox_counts().ok()},
        "diag": {"hosts": hosts_diag, "hunt_off": hunt_off, "iss_off": iss_off, "hunt_enabled": hunt_enabled},
        "hs": a.db.all("select id, ln, dk, on_ from hs order by id='local' desc, id", pa![]),
        "rp": a.db.all("select full repo,on_ from rp order by full", pa![]),
        "q": q,
        "dn": dn,
        "issue_backlog": issue_backlog,
        "issue_summary": issue_summary,
        "pr": a.db.all("select repo,num,st,title,url,upd,merged from prs order by t0 desc limit 40", pa![]),
        "pr_counts": pr_counts,
        "pr_steward": pr_steward,
        "mg": a.db.all("select substr(merged,1,10) d, count(*) n from prs where merged is not null and merged >= date('now','-30 day') group by 1 order by 1", pa![]),
        "ev": a.db.all("select t,w,m,j from ev order by id desc limit 60", pa![]),
        "n": Value::Object(a.db.all("select st, count(*) n from jobs group by st", pa![]).into_iter().map(|x| (x["st"].as_str().unwrap_or("").to_string(), x["n"].clone())).collect()),
        "byRepo": a.db.all("select repo,st,count(*) n from jobs group by repo,st order by repo,st", pa![]),
        "done24": a.db.n("select count(*) from jobs where st='done' and t1>=?", pa![now() - 86_400_000]),
        "done24ByRepo": a.db.all("select repo,count(*) n from jobs where st='done' and t1>=? group by repo", pa![now() - 86_400_000]),
        "prod24": a.db.all("select cast((?1 - t1)/3600000 as int) g, count(*) n from jobs where st='done' and t1 between ?2 and ?1 group by g", pa![now(), now() - 86_400_000]),
        "tdd": crate::pipe::staged_ui_config(a),
        "lm": if now() - lm["t"].as_i64().unwrap_or(0) < 180_000 { lm } else { Value::Null },
        "nr": a.db.n("select count(*) from rp", pa![]),
        "star": crate::star::show(a),
    })
}

async fn checks(a: &Ax) -> Value {
    use crate::sh::{run, tool, Rq};
    let v = |p: &str, x: &[&str]| {
        let p = p.to_string();
        let x: Vec<String> = x.iter().map(|s| s.to_string()).collect();
        async move {
            run(
                &p,
                &x,
                Rq {
                    t: 30,
                    ..Default::default()
                },
            )
            .await
        }
    };
    let (g, h, c, d, b, codex) = tokio::join!(
        v(&tool("git"), &["--version"]),
        v(&tool("gh"), &["api", "user", "--jq", ".login"]),
        v(&tool("claude"), &["--version"]),
        v(&tool("docker"), &["info", "--format", "{{.ServerVersion}}"]),
        v(&crate::sh::bash(), &["-c", "echo ok"]),
        v(&tool("codex"), &["--version"])
    );
    let _ = a;
    json!({
        "git": {"ok": g.c == 0, "m": if g.c == 0 { g.o.trim().to_string() } else { "Install git: https://git-scm.com".into() }},
        "gh": {"ok": h.c == 0, "m": if h.c == 0 { format!("logged in as {}", h.o.trim()) } else { "Install the GitHub CLI and run: gh auth login".into() }},
        "claude": {"ok": c.c == 0, "m": if c.c == 0 { c.o.trim().to_string() } else { "Install Claude Code and log in: https://claude.com/claude-code".into() }},
        "codex": {"ok": codex.c == 0, "m": if codex.c == 0 { codex.o.trim().to_string() } else { "Install the Codex CLI and log in with codex login".into() }},
        "docker": {"ok": d.c == 0, "m": if d.c == 0 { format!("Docker {}", d.o.trim()) } else { "Docker is not running (optional, recommended)".into() }},
        "bash": {"ok": b.c == 0, "m": if b.c == 0 { "bash ok".to_string() } else { "bash not found (on Windows it comes with Git for Windows)".to_string() }},
    })
}

fn cfg(a: &Ax) -> Value {
    let rs: Vec<Value> =
        a.db.all("select * from rp order by full", pa![])
            .into_iter()
            .map(|mut r| {
                let f = r["full"].as_str().unwrap_or("").to_string();
                r["st"] = rst(a, &f);
                r
            })
            .collect();
    let hosts: Vec<Value> =
        a.db.all("select * from hs order by id='local' desc, id", pa![])
            .into_iter()
            .map(|mut host| {
                let id = host["id"].as_str().unwrap_or("").to_string();
                let setup_uncertain = a.host_setup_uncertain.lock().unwrap().contains(&id);
                let setup_active = a.host_setup.lock().unwrap().contains(&id) && !setup_uncertain;
                host["setup_pending"] = json!(
                    !setup_active
                        && !setup_uncertain
                        && !matches!(
                            a.db.try_n(
                                "select exists(select 1 from kv where k=?)",
                                pa![host_setup_key(&id)],
                            ),
                            Ok(0)
                        )
                );
                host["setup_uncertain"] = json!(setup_uncertain);
                host
            })
            .collect();
    json!({"repos": rs, "hosts": hosts, "set": a.set(), "data": a.dd.display().to_string(), "auto": crate::sys::autostart_on(&a.dd), "prov": crate::prov::status(a), "google": crate::goog::linked(a)["email"], "upd": crate::upd::info(a), "asset": crate::upd::asset(), "api": {"on": a.db.kg("api")["h"].is_string(), "t0": a.db.kg("api")["t0"], "last": a.db.kg("api")["last"], "port": a.port}, "hook": {"on": a.db.kg("hook")["h"].is_string(), "t0": a.db.kg("hook")["t0"]}})
}

fn rst(a: &Ax, r: &str) -> Value {
    let t = now() - 14 * 86_400_000;
    let o = a.db.one("select sum(p.st='merged') mg, sum(p.st='open') op, sum(p.st='open' and p.t0<?) old from prs p where p.repo=? and p.t0>?", pa![now() - 7 * 86_400_000, r.to_string(), now() - 90 * 86_400_000]).unwrap_or(json!({}));
    let m14 = a.db.n("select count(*) from prs where repo=? and st='merged' and merged>strftime('%Y-%m-%dT%H:%M:%SZ','now','-14 days')", pa![r.to_string()]);
    let is = a.db.n(
        "select count(*) from jobs where repo=? and num>0 and kind='fix' and t0>?",
        pa![r.to_string(), t],
    );
    let ik = a.db.n("select count(*) from jobs j join prs p on p.repo=j.repo and p.num=j.pr where j.repo=? and j.num>0 and j.kind='fix' and j.t0>?", pa![r.to_string(), t]);
    let q = a.db.n(
        "select count(*) from jobs where repo=? and st in ('vet','ready')",
        pa![r.to_string()],
    );
    let usd =
        a.db.one(
            "select sum(usd) u from cost where repo=? and t>?",
            pa![r.to_string(), t],
        )
        .map(|x| x["u"].as_f64().unwrap_or(0.0))
        .unwrap_or(0.0);
    json!({"m14": m14, "op": o["op"], "old": o["old"], "is": is, "ik": ik, "q": q, "usd": usd, "hy": crate::pipe::hy(a, r), "iv": crate::wk::ivl(a, r) / 60_000, "red": crate::pipe::ci_storage_pending(a, r) || !a.db.kg(&format!("cired:{r}")).is_null(), "hunt_health": crate::hunt_health::status(a, r)})
}

fn costs(a: &Ax) -> Value {
    let at = now();
    let t30 = at - 30 * 86_400_000;
    let rows = a.db.all("select c.repo, c.w, c.md, count(distinct c.job) jobs, count(distinct case when j.pr is not null then c.job end) prs, count(distinct case when p.st='merged' then c.job end) mg, count(distinct case when p.st='closed' then c.job end) cl, sum(c.usd) usd, max(c.sub) sub from cost c join jobs j on j.id=c.job left join prs p on p.repo=j.repo and p.num=j.pr where c.job is not null and c.t>=? group by 1,2,3 order by 1,2,4 desc", pa![now() - 90 * 86_400_000]);
    let mut st = vec![];
    for r in &rows {
        let mut x = r.clone();
        x["nm"] = json!(crate::prov::name(r["md"].as_str().unwrap_or("")));
        st.push(x);
    }
    let attempts = a.db.all(
        "select a.model, count(*) attempts, sum(case when a.outcome='accepted' then 1 else 0 end) accepted, sum(case when a.attempt=1 and a.outcome='accepted' then 1 else 0 end) first_pass, sum(case when a.attempt=1 and exists(select 1 from fix_attempts b where b.job=a.job and b.attempt>1 and b.model<>a.model) then 1 else 0 end) escalated, sum(case when a.gate='verification' and a.outcome in ('rejected','failed') then 1 else 0 end) verification_failures, sum(case when a.gate='ci' and a.outcome in ('rejected','failed') then 1 else 0 end) ci_failures, sum(case when a.gate='review' and a.outcome='rejected' then 1 else 0 end) review_rejections, avg(a.elapsed_ms) avg_ms from fix_attempts a where a.started>=? group by a.model order by attempts desc, a.model",
        pa![now() - 90 * 86_400_000],
    );
    let mut fm = vec![];
    for r in &attempts {
        let mut x = r.clone();
        x["nm"] = json!(crate::prov::name(r["model"].as_str().unwrap_or("")));
        fm.push(x);
    }
    json!({
        "today": a.db.one("select sum(case when sub=0 then usd end) usd, sum(case when sub=1 then usd end) val, sum(case when usd is null then 1 else 0 end) unk from cost where day=?", pa![crate::db::day()]),
        "days": a.db.all("select day, sum(case when sub=0 then usd end) usd, sum(case when sub=1 then usd end) val from cost where day>=date('now','localtime','-13 day') group by day order by day desc", pa![]),
        "repos": a.db.all("select repo, sum(case when sub=0 then usd end) usd, sum(case when sub=1 then usd end) val, count(distinct job) jobs from cost where t>=? and repo<>'' group by repo order by 2 desc", pa![t30]),
        "stats": st,
        "fixer_metrics": fm,
        "first_pass_by_repo": a.db.try_all("select j.repo,f.model,count(*) samples,sum(f.outcome='accepted') accepted,avg(f.elapsed_ms) avg_ms from fix_attempts f join jobs j on j.id=f.job where j.kind='fix' and f.attempt=1 and f.finished is not null and f.outcome in ('accepted','rejected','failed') and f.started>=? group by j.repo,f.model order by j.repo,f.model",pa![now()-90*86_400_000]).ok(),
        "lesson_exposure_metrics": a.db.try_all("select j.repo,f.model,
        case json_type(k.v,'$.included') when 'true' then 'included' when 'false' then 'not_included' else 'unknown' end exposure,
        count(*) samples,sum(f.outcome='accepted') accepted,
        sum(f.gate='verification' and f.outcome in ('failed','rejected')) verification_failures,
        sum(f.gate='review' and f.outcome='rejected') review_rejections
        from fix_attempts f join jobs j on j.id=f.job
        left join kv k on k.k=printf('lesson_exposure:%lld:%lld:%lld',f.id,f.job,f.started)
        and json_valid(k.v)
        where j.kind='fix' and f.attempt=1 and f.started>0
        and f.finished>=f.started and f.finished<=?2
        and f.outcome in ('accepted','failed','rejected') and f.started>=?1
        and not exists(select 1 from fix_attempts other
          where other.job=f.job and other.attempt=1 and other.id<>f.id)
        group by j.repo,f.model,exposure order by j.repo,f.model,exposure",pa![at-90*86_400_000,at]).ok(),
        "hints": hints(&rows),
        "budday": a.set()["budday"],
        "px": a.set()["px"],
    })
}

pub fn hints(rows: &[Value]) -> Vec<String> {
    let f = |v: &Value, k: &str| v[k].as_f64().unwrap_or(0.0);
    let mut o = vec![];
    for x in rows {
        for y in rows {
            if x["repo"] != y["repo"]
                || x["w"] != y["w"]
                || x["md"] == y["md"]
                || f(x, "jobs") < 5.0
                || f(y, "jobs") < 5.0
            {
                continue;
            }
            let (cx, cy) = (f(x, "usd") / f(x, "jobs"), f(y, "usd") / f(y, "jobs"));
            let (rx, ry) = (f(x, "mg") / f(x, "jobs"), f(y, "mg") / f(y, "jobs"));
            if cy > 0.0 && cx >= cy * 2.0 && ry + 0.05 >= rx {
                o.push(format!(
                    "{} on {}: {} gets as many merges per job as {} at {:.0}× lower cost",
                    x["w"].as_str().unwrap_or(""),
                    x["repo"].as_str().unwrap_or(""),
                    crate::prov::name(y["md"].as_str().unwrap_or("")),
                    crate::prov::name(x["md"].as_str().unwrap_or("")),
                    cx / cy
                ));
            }
        }
    }
    o
}

fn save_settings(tx: &rusqlite::Transaction<'_>, b: &Value) -> rusqlite::Result<()> {
    let raw: String = tx.query_row(
        "select coalesce((select v from kv where k='set'),'{}')",
        [],
        |r| r.get(0),
    )?;
    let mut s: Value = serde_json::from_str(&raw).map_err(|_| rusqlite::Error::InvalidQuery)?;
    if !s.is_object() {
        s = json!({});
    }
    if let Some(m) = b["md"].as_object() {
        let valid_model = regex::Regex::new(r"^[A-Za-z0-9._:/\[\]-]{0,120}$").unwrap();
        for (k, v) in m {
            if let Some(x) = v.as_str() {
                if valid_model.is_match(x.trim()) {
                    s["md"][k] = json!(x.trim());
                }
            }
        }
    }
    if let Some(x) = b["supervised_lessons"].as_bool() {
        s["supervised_lessons"] = json!(x);
    }
    if let Some(x) = b["adaptive_routing"].as_bool() {
        s["adaptive_routing"] = json!(x);
    }
    if let Some(x) = b["adaptive_support_routing"].as_bool() {
        s["adaptive_support_routing"] = json!(x);
    }
    if let Some(x) = b["big"].as_bool() {
        s["big"] = json!(x);
    }
    if let Some(x) = b["resource_profile"]
        .as_str()
        .filter(|p| crate::resources::PROFILES.contains(p))
    {
        s["resource_profile"] = json!(x);
    }
    if let Some(x) = b["codex_forecast_deferral"].as_bool() {
        s["codex_forecast_deferral"] = json!(x);
    }
    if let Some(x) = b["codex_hunt_reserve_percent"]
        .as_f64()
        .filter(|v| v.is_finite() && (0.0..=100.0).contains(v))
    {
        s["codex_hunt_reserve_percent"] = json!(x);
    }
    if let Some(x) = b["hunters"].as_i64() {
        s["hunters"] = json!(x.clamp(0, 12));
    }
    if let Some(x) = b["updates"].as_bool() {
        s["updates"] = json!(x && crate::upd::configured());
    }
    if let Some(x) = b["cckc"].as_str() {
        if regex::Regex::new(r"^[A-Za-z0-9._ -]{0,100}$")
            .unwrap()
            .is_match(x.trim())
        {
            s["prov"]["cc"]["kc"] = json!(x.trim());
        }
    }
    if let Some(x) = b["octx"].as_i64() {
        s["prov"]["ollama"]["ctx"] = json!(x.clamp(2048, 1_048_576));
    }
    if let Some(x) = b["ollama"].as_str() {
        let x = x.trim();
        if x.is_empty() || x.starts_with("http://") || x.starts_with("https://") {
            s["prov"]["ollama"]["base"] = json!(x);
        }
    }
    if let Some(x) = b["tokday"].as_i64() {
        s["tokday"] = json!(x.max(0));
    }
    if let Some(x) = b["budday"].as_f64() {
        s["budday"] = json!(x.clamp(0.0, 100_000.0));
    }
    if let Some(o) = b["px"].as_object() {
        let valid_price_key = regex::Regex::new(r"^[a-z0-9._:/-]{1,100}$").unwrap();
        let mut px = json!({});
        for (k, v) in o.iter().take(100) {
            let k = k.trim().to_lowercase();
            let x: Vec<f64> = v
                .as_array()
                .map(|v| {
                    v.iter()
                        .filter_map(|x| x.as_f64())
                        .filter(|x| x.is_finite() && *x >= 0.0 && *x < 10_000.0)
                        .collect()
                })
                .unwrap_or_default();
            if valid_price_key.is_match(&k) && (x.len() == 2 || x.len() == 4) {
                px[k] = json!(x);
            }
        }
        s["px"] = px;
    }
    for k in ["ntfy", "discord"] {
        if let Some(x) = b[k].as_str() {
            let x = x.trim();
            if x.is_empty() || x.starts_with("https://") || k == "ntfy" && x.starts_with("http://")
            {
                s[k] = json!(x);
            }
        }
    }
    if let Some(w) = b["wh"].as_object() {
        let re = regex::Regex::new(r"^([01]\d|2[0-3]):[0-5]\d$").unwrap();
        let (f, t) = (
            w.get("from").and_then(|x| x.as_str()).unwrap_or(""),
            w.get("to").and_then(|x| x.as_str()).unwrap_or(""),
        );
        if re.is_match(f) && re.is_match(t) {
            s["wh"] = json!({"on": w.get("on").and_then(|x| x.as_bool()).unwrap_or(false), "from": f, "to": t});
        }
    }
    tx.execute(
        "insert into kv(k,v) values('set',?) on conflict(k) do update set v=excluded.v",
        [s.to_string()],
    )?;
    Ok(())
}

fn sets(a: &Ax, b: &Value) -> rusqlite::Result<()> {
    {
        let _transition = a.update_transition.lock().unwrap();
        if a.drain.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let mut c = a.db.0.lock().unwrap();
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        save_settings(&tx, b)?;
        tx.commit()?;
    }
    crate::app::chg();
    a.tick();
    Ok(())
}

fn pr_lang(value: &str) -> &'static str {
    if value == "pt-PT" {
        "pt-PT"
    } else {
        "en"
    }
}

const RPF: &[&str] = &[
    "iss",
    "hunt",
    "feat",
    "nm",
    "on_",
    "merge",
    "auto_merge",
    "local_merge",
    "steward_repair",
    "steward_close",
    "coderabbit_free_confirmed",
    "coderabbit_review",
    "coderabbit_repair",
    "auto_recover_drops",
    "maxo",
    "maxd",
    "bud",
    "ci",
    "setup",
    "rules",
    "mode",
    "lang",
    "skl",
];
const HSF: &[&str] = &["id", "ssh", "dk", "ln", "ci", "gb", "raw", "no", "cpu"];

fn export(a: &Ax) -> Value {
    let mut s = a.db.kg("set");
    if let Some(o) = s.as_object_mut() {
        o.remove("ntfy");
        o.remove("discord");
    }
    let pick = |r: &Value, ks: &[&str]| {
        Value::Object(ks.iter().map(|k| (k.to_string(), r[*k].clone())).collect())
    };
    json!({
        "apollo_office": crate::app::V,
        "t": now(),
        "set": s,
        "repos": a.db.all("select * from rp order by full", pa![]).iter().map(|r| { let mut x = pick(r, RPF); x["full"] = r["full"].clone(); x }).collect::<Vec<_>>(),
        "hosts": a.db.all("select * from hs order by id", pa![]).iter().map(|r| pick(r, HSF)).collect::<Vec<_>>(),
    })
}

fn import(a: &Ax, b: &Value) -> Result<String, String> {
    if !b["apollo_office"].is_string() {
        return Err("this is not an ApolloOffice export".into());
    }
    let s = &b["set"];
    let mut x = json!({});
    for k in ["md", "hunters", "tokday", "budday", "updates", "px", "wh"] {
        if !s[k].is_null() {
            x[k] = s[k].clone();
        }
    }
    if let Some(v) = s["prov"]["ollama"]["base"].as_str() {
        x["ollama"] = json!(v);
    }
    if let Some(v) = s["prov"]["ollama"]["ctx"].as_i64() {
        x["octx"] = json!(v);
    }
    if let Some(v) = s["prov"]["cc"]["kc"].as_str() {
        x["cckc"] = json!(v);
    }
    let (nr, nh) = import_config(a, b, &x)
        .map_err(|e| format!("configuration import failed; no changes saved: {e}"))?;
    crate::app::chg();
    a.tick();
    a.sw.notify_one();
    Ok(format!("Imported settings, {nr} new repositories and {nh} new machines. Machines come in switched off: check them under Machines, then switch them on."))
}

fn import_config(a: &Ax, b: &Value, x: &Value) -> rusqlite::Result<(usize, usize)> {
    let _transition = a.update_transition.lock().unwrap();
    if a.drain.load(std::sync::atomic::Ordering::SeqCst) || !a.host_setup.lock().unwrap().is_empty()
    {
        return Err(rusqlite::Error::InvalidQuery);
    }
    let mut c = a.db.0.lock().unwrap();
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    save_settings(&tx, x)?;
    let mut nr = 0;
    for r in b["repos"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .take(500)
    {
        let Some(f) = rid(r["full"].as_str().unwrap_or("")) else {
            continue;
        };
        if tx.query_row("select count(*) from rp where full=?", [&f], |row| {
            row.get::<_, i64>(0)
        })? > 0
        {
            continue;
        }
        tx.execute(
            "insert into rp(full,t0,coderabbit_epoch) values(?,?,?)",
            rusqlite::params![f, now(), now()],
        )?;
        for k in RPF {
            // External review requests, autonomous repair and automatic closing
            // must be enabled explicitly on each installation after importing a backup.
            if matches!(
                *k,
                "coderabbit_free_confirmed"
                    | "coderabbit_review"
                    | "coderabbit_repair"
                    | "steward_close"
            ) {
                continue;
            }
            let v = &r[*k];
            // Impedir que valores numéricos contaminem o idioma persistido.
            if *k == "lang" && !v.is_string() {
                continue;
            }
            match v {
                Value::Number(n) if n.is_i64() && *k != "bud" => {
                    tx.execute(
                        &format!("update rp set {k}=? where full=?"),
                        rusqlite::params![n.as_i64().unwrap().clamp(0, 10000), f],
                    )?;
                }
                Value::Number(n) => {
                    tx.execute(
                        &format!("update rp set {k}=? where full=?"),
                        rusqlite::params![n.as_f64().unwrap_or(0.0).clamp(0.0, 100_000.0), f],
                    )?;
                }
                Value::String(t) if ["ci", "setup", "rules", "mode", "lang"].contains(k) => {
                    let t = if *k == "mode" && t != "auto" {
                        "ask".to_string()
                    } else if *k == "lang" {
                        pr_lang(t).to_string()
                    } else {
                        crate::sh::head(t.trim(), 4000)
                    };
                    tx.execute(
                        &format!("update rp set {k}=? where full=?"),
                        rusqlite::params![t, f],
                    )?;
                }
                _ => {}
            }
        }
        nr += 1;
    }
    let mut nh = 0;
    let idr = regex::Regex::new(r"^[A-Za-z0-9._-]{1,40}$").unwrap();
    let shr = regex::Regex::new(r"^[A-Za-z0-9._@-]{0,100}$").unwrap();
    for h in b["hosts"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .take(50)
    {
        let id = h["id"].as_str().unwrap_or("");
        let ssh = if id == "local" {
            ""
        } else {
            h["ssh"].as_str().unwrap_or("")
        };
        if !idr.is_match(id)
            || !shr.is_match(ssh)
            || tx.query_row("select count(*) from hs where id=?", [id], |row| {
                row.get::<_, i64>(0)
            })? > 0
        {
            continue;
        }
        let i = |k: &str, d: i64, lo: i64, hi: i64| h[k].as_i64().unwrap_or(d).clamp(lo, hi);
        tx.execute(
            "insert into hs(id,ssh,dk,ln,ci,gb,raw,on_,t0,no,cpu) values(?,?,?,?,?,?,?,0,?,?,?)",
            rusqlite::params![
                id.to_string(),
                ssh.to_string(),
                i("dk", 0, 0, 1),
                i("ln", 1, 1, 8),
                i("ci", 1, 1, 8),
                i("gb", 50, 5, 10000),
                i("raw", 0, 0, 1),
                now(),
                crate::sh::head(h["no"].as_str().unwrap_or(""), 2000),
                i("cpu", 0, 0, 256)
            ],
        )?;
        nh += 1;
    }
    tx.commit()?;
    Ok((nr, nh))
}

async fn health(a: &Ax, f: bool) -> Value {
    if let Some(v) = crate::gh::cg(a, "health", 300_000).filter(|_| !f) {
        return v;
    }
    let ck = checks(a).await;
    let s = a.set();
    let mut us: Vec<&str> = vec![];
    if let Some(m) = s["md"].as_object() {
        for v in m.values() {
            let p = crate::prov::parse(v.as_str().unwrap_or("")).0;
            if !us.contains(&p) {
                us.push(p);
            }
        }
    }
    let ps = crate::prov::status(a);
    let mut ai = vec![];
    for p in &us {
        let st = ps
            .as_array()
            .and_then(|x| x.iter().find(|y| y["id"] == *p))
            .cloned()
            .unwrap_or(json!({}));
        let nm = st["nm"].as_str().unwrap_or(p).to_string();
        let (ok, m) = match *p {
            "cc" => (
                ck["claude"]["ok"].as_bool().unwrap_or(false),
                if ck["claude"]["ok"] == true {
                    "Claude Code found".to_string()
                } else {
                    "Claude Code is not installed or not on PATH. Install it and log in with claude.".to_string()
                },
            ),
            "codex" => {
                let r = crate::sh::run(
                    &crate::sh::tool("codex"),
                    &["--version".to_string()],
                    crate::sh::Rq {
                        t: 20,
                        ..Default::default()
                    },
                )
                .await;
                (
                    r.c == 0,
                    if r.c == 0 {
                        "Codex CLI found".to_string()
                    } else {
                        "Codex CLI is not installed. Install it and log in with codex login."
                            .to_string()
                    },
                )
            }
            "ollama" => (true, "local, checked when used".to_string()),
            _ => (
                st["has"] == true,
                if st["has"] == true {
                    "API key saved".to_string()
                } else {
                    format!("No API key for {nm}. Add it under Settings → Providers.")
                },
            ),
        };
        ai.push(json!({"k": nm, "ok": ok, "m": m}));
    }
    let net = a.lv.lock().unwrap().o.net.clone();
    let hs = a.db.all("select id, dk from hs where on_=1", pa![]);
    let ms: Vec<Value> = hs.iter().map(|h| { let id = h["id"].as_str().unwrap_or(""); let ok = *net.get(id).unwrap_or(&true); json!({"k": id, "ok": ok, "m": if ok { "reachable".to_string() } else if id == "local" { "this computer reports a problem, see the log".to_string() } else { format!("{id} is not reachable over ssh. Check that it is on and that ssh {id} works.") }}) }).collect();
    let dk = hs.iter().any(|h| h["dk"] == 1 && h["id"] == "local");
    let v = json!({
        "gh": {"ok": ck["gh"]["ok"], "m": ck["gh"]["m"]},
        "ai": {"ok": ai.iter().all(|x| x["ok"] == true), "m": ai},
        "docker": {"ok": !dk || ck["docker"]["ok"] == true, "m": if dk { ck["docker"]["m"].clone() } else { json!("not used on this computer") }},
        "hosts": {"ok": !ms.is_empty() && ms.iter().all(|x| x["ok"] == true), "m": if ms.is_empty() { json!([{"k": "none", "ok": false, "m": "No machine is switched on. Add one under Machines."}]) } else { json!(ms) }},
        "t": now(),
    });
    crate::gh::cs(a, "health", &v);
    v
}

fn th(t: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(t.as_bytes()))
}

fn tok_ok(a: &Ax, h: &HeaderMap) -> bool {
    let t = h
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .unwrap_or("")
        .trim()
        .to_string();
    if t.len() < 20 {
        return false;
    }
    // Match and update the current token in a single statement. An old
    // request must never recreate a revoked token or overwrite a rotation.
    let c = a.db.0.lock().unwrap();
    matches!(
        c.execute(
            "update kv set v=json_set(v,'$.last',?) where k='api' and json_extract(v,'$.h')=?",
            rusqlite::params![now(), th(&t)],
        ),
        Ok(1)
    )
}

fn cut(s: &str, n: usize) -> String {
    if s.len() <= n {
        return s.to_string();
    }
    let h = crate::sh::head(s, n / 5);
    let mut i = s.len() - (n - n / 5);
    while !s.is_char_boundary(i) {
        i += 1;
    }
    format!("{h}\n[...]\n{}", &s[i..])
}

// Serialize report admission, including deduplication and the global cap.
fn admit_report(
    db: &crate::db::Db,
    repo: &str,
    issue: i64,
    title: &str,
    why: &str,
    data: &Value,
) -> Result<(i64, bool), (StatusCode, String)> {
    use rusqlite::OptionalExtension;
    let storage = |error: rusqlite::Error| {
        eprintln!("report admission: {error}");
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "report storage unavailable".to_string(),
        )
    };
    let conflict = || (StatusCode::CONFLICT, "report admission changed".to_string());
    let mut c = db.0.lock().unwrap();
    let tx = c
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(storage)?;
    let enabled = || {
        tx.query_row(
            "select exists(select 1 from rp where full=? and on_=1)",
            [repo],
            |row| row.get::<_, bool>(0),
        )
        .map_err(storage)
    };
    if !enabled()? {
        return Err((
            StatusCode::BAD_REQUEST,
            "this repository is not added to the office or is switched off".into(),
        ));
    }
    let fp = data["ext"]["fp"].as_str().unwrap_or("");
    type Duplicate = (i64, String, String, i64, Option<i64>);
    let duplicate: Option<Duplicate> = if issue > 0 {
        tx.query_row(
            "select id,d,st,t0,pr from jobs where repo=? and num=? and kind='fix' and st<>'drop' order by id limit 1",
            rusqlite::params![repo, issue], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
        ).optional().map_err(storage)?
    } else if !fp.is_empty() {
        tx.query_row(
            "select id,d,st,t0,pr from jobs where repo=? and num=0 and kind='fix'
             and json_extract(d,'$.api')=1 and json_extract(d,'$.ext.fp')=?
             and st not in ('done','drop') order by id limit 1",
            rusqlite::params![repo, fp],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional()
        .map_err(storage)?
    } else {
        None
    };
    if let Some((id, raw, state, created, pr)) = duplicate {
        let mut current: Value = serde_json::from_str(&raw).map_err(|_| conflict())?;
        // A report token cannot obtain the identity of an unrelated internal job.
        if current["api"] != 1 {
            return Err(conflict());
        }
        if issue == 0 {
            let count = match current["ext"].get("n") {
                None => 1,
                Some(value) => value.as_i64().filter(|n| *n > 0).ok_or_else(conflict)?,
            };
            current["ext"]["n"] = json!(count.checked_add(1).ok_or_else(conflict)?);
            let expected = current.to_string();
            let at = now();
            let changed = tx
                .execute(
                    "update jobs set d=?,t1=? where id=? and repo=? and num=0 and kind='fix'
                     and st=? and t0=? and pr is ? and d=?",
                    rusqlite::params![expected, at, id, repo, state, created, pr, raw],
                )
                .map_err(storage)?;
            let exact = tx.query_row(
                "select exists(select 1 from jobs where id=? and repo=? and num=0 and kind='fix'
                 and st=? and t0=? and pr is ? and d=? and t1=?)",
                rusqlite::params![id, repo, state, created, pr, expected, at], |row| row.get::<_, bool>(0),
            ).map_err(storage)?;
            if changed != 1 || !exact || !enabled()? {
                return Err(conflict());
            }
        }
        tx.commit().map_err(storage)?;
        return Ok((id, false));
    }
    let count: i64 = tx.query_row(
        "select count(*) from jobs where json_extract(d,'$.api')=1 and st not in ('done','drop')",
        [], |row| row.get(0),
    ).map_err(storage)?;
    if count >= 20 {
        return Err((
            StatusCode::TOO_MANY_REQUESTS,
            "20 reports are already open, try again later".into(),
        ));
    }
    let url = if issue > 0 {
        format!("https://github.com/{repo}/issues/{issue}")
    } else {
        format!("https://github.com/{repo}")
    };
    let at = now();
    let raw = data.to_string();
    let changed = tx
        .execute(
            "insert into jobs(repo,num,kind,title,url,st,why,d,prio,t0,t1)
         values(?,?,'fix',?,?,'vet',?,?,-0.7,?,?)",
            rusqlite::params![repo, issue, title, url, why, raw, at, at],
        )
        .map_err(storage)?;
    let id = tx.last_insert_rowid();
    let exact = tx
        .query_row(
            "select exists(select 1 from jobs where id=? and repo=? and num=? and kind='fix'
         and title=? and url=? and st='vet' and why=? and d=? and pr is null
         and prio=-0.7 and t0=? and t1=?)",
            rusqlite::params![id, repo, issue, title, url, why, raw, at, at],
            |row| row.get::<_, bool>(0),
        )
        .map_err(storage)?;
    if changed != 1 || id <= 0 || !exact || !enabled()? {
        return Err(conflict());
    }
    tx.commit().map_err(storage)?;
    Ok((id, true))
}

fn rep(a: &Ax, b: &Value) -> Result<Value, (StatusCode, String)> {
    let bad = |m: &str| Err((StatusCode::BAD_REQUEST, m.to_string()));
    let Some(r) = rid(b["repo"].as_str().unwrap_or("")) else {
        return bad("repo must be owner/name");
    };
    let src: String = b["src"]
        .as_str()
        .unwrap_or("")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || " ._-".contains(*c))
        .take(40)
        .collect::<String>()
        .trim()
        .to_string();
    if let Some(n) = b["issue"].as_i64() {
        if n <= 0 {
            return bad("issue must be a positive number");
        }
        let why = format!(
            "sent through the API{}",
            if src.is_empty() {
                String::new()
            } else {
                format!(" by {src}")
            }
        );
        let (id, new) = admit_report(
            &a.db,
            &r,
            n,
            &format!("Issue #{n}"),
            &why,
            &json!({"api":1,"gi":true}),
        )?;
        if !new {
            return Ok(json!({"id":id,"new":false}));
        }
        a.flow("scout", "vet", &format!("{r}#{n}"));
        a.say(
            "scout",
            &format!("{r}#{n} sent through the API → Vet"),
            Some(id),
        );
        return Ok(json!({"id": id, "new": true}));
    }
    let ti: String = b["title"]
        .as_str()
        .unwrap_or("")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(200)
        .collect();
    let bd = b["body"].as_str().unwrap_or("").trim().to_string();
    if ti.is_empty() || bd.is_empty() {
        return bad("title and body are required (or issue)");
    }
    let fp: String = b["fp"]
        .as_str()
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_control())
        .take(300)
        .collect();
    let wh: String = b["where"]
        .as_str()
        .unwrap_or("")
        .trim()
        .chars()
        .take(300)
        .collect();
    let lg = b["logs"].as_str().unwrap_or("").trim();
    let mut body = cut(&bd, 20000);
    if !wh.is_empty() {
        body.push_str(&format!("\n\nWhere: {wh}"));
    }
    if !lg.is_empty() {
        body.push_str(&format!("\n\nLogs:\n```\n{}\n```", cut(lg, 20000)));
    }
    let why = format!(
        "reported{}",
        if src.is_empty() {
            String::new()
        } else {
            format!(" by {src}")
        }
    );
    let data = json!({"api":1,"ext":{"src":if src.is_empty() {"an external tool".to_string()} else {src.clone()},"where":wh,"fp":fp},"title":ti,"body":body});
    let (id, new) = admit_report(&a.db, &r, 0, &ti, &why, &data)?;
    if !new {
        return Ok(json!({"id":id,"new":false}));
    }
    a.flow("scout", "vet", &r);
    a.say(
        "scout",
        &format!(
            "{r} report {id} received{}: {ti}",
            if src.is_empty() {
                String::new()
            } else {
                format!(" from {src}")
            }
        ),
        Some(id),
    );
    Ok(json!({"id": id, "new": true}))
}

// Report tokens may submit reports but do not grant private source/review access.
fn repst(a: &Ax, id: i64) -> Option<Value> {
    let mut j=a.db.one("select id,repo,num,st,why,pr,t0,t1,json_extract(d,'$.acceptance_proof.ok') acceptance_ok from jobs where id=? and json_extract(d,'$.api')=1",pa![id])?;
    j["routing_models"] = json!(a
        .db
        .all(
            "select distinct json_extract(v,'$.model') model from kv where k like ? limit 32",
            pa![format!("routing:{id}:%")]
        )
        .iter()
        .filter_map(|r| r["model"].as_str().map(str::to_string))
        .collect::<Vec<_>>());
    Some(j)
}

fn repdetail(a: &Ax, id: i64) -> Option<Value> {
    let j = a.db.one(
        "select id,repo,num,st,why,pr,t0,t1 from jobs where id=? and json_extract(d,'$.api')=1",
        pa![id],
    )?;
    let pu = j["pr"].as_i64().map(|n| {
        format!(
            "https://github.com/{}/pull/{n}",
            j["repo"].as_str().unwrap_or("")
        )
    });
    let detail = a.db.jg(id).map(|j| j.d).unwrap_or(Value::Null);
    let lessons =
        a.db.all(
            "select v from kv where k like ?",
            pa![format!("lesson:{id}:%")],
        )
        .iter()
        .filter_map(|r| serde_json::from_str::<Value>(r["v"].as_str()?).ok())
        .collect::<Vec<_>>();
    let routing =
        a.db.all(
            "select v from kv where k like ?",
            pa![format!("routing:{id}:%")],
        )
        .iter()
        .filter_map(|r| serde_json::from_str::<Value>(r["v"].as_str()?).ok())
        .collect::<Vec<_>>();
    let evidence =
        crate::routing::evidence_summary(&routing, &detail, j["st"].as_str().unwrap_or(""));
    Some(
        json!({"evidence_summary":evidence,"requirements":{"base":detail["preflight"]["base"],"tools":detail["preflight"]["tools"],"min_sdk":detail["preflight"]["min_sdk"],"unresolved_dependencies":detail["preflight"]["unresolved_dependencies"]},"acceptance":detail["acceptance_proof"],"diff":detail["df"],"proof":detail["proof"],"result":detail["f"],"review":detail["last_review"],"lessons":lessons,"routing":routing,"id": j["id"], "repo": j["repo"], "issue": if j["num"].as_i64().unwrap_or(0) > 0 { j["num"].clone() } else { Value::Null }, "st": j["st"], "why": j["why"], "pr": pu, "t0": j["t0"], "t1": j["t1"]}),
    )
}

pub fn trk(v: &Value) -> Option<Value> {
    let s = |x: &Value| x.as_str().unwrap_or("").trim().to_string();
    if let Some(at) = v["attachments"].as_array().and_then(|x| x.first()) {
        let ti = s(&at["title"]);
        if ti.is_empty() {
            return None;
        }
        let mut b = format!("Error tracker alert from GlitchTip: {ti}");
        if !s(&at["text"]).is_empty() {
            b.push_str(&format!("\n\nCulprit: {}", s(&at["text"])));
        }
        for f in at["fields"].as_array().cloned().unwrap_or_default() {
            b.push_str(&format!("\n{}: {}", s(&f["title"]), s(&f["value"])));
        }
        let ln = s(&at["title_link"]);
        if !ln.is_empty() {
            b.push_str(&format!("\nLink: {ln}"));
        }
        return Some(
            json!({"title": ti, "body": b, "where": s(&at["text"]), "src": "GlitchTip", "fp": format!("gt:{ln}")}),
        );
    }
    let d = &v["data"];
    let e = if d["event"].is_object() {
        &d["event"]
    } else {
        &d["error"]
    };
    let i = &d["issue"];
    let ti = [s(&e["title"]), s(&i["title"])]
        .into_iter()
        .find(|x| !x.is_empty())?;
    let wh = [s(&e["culprit"]), s(&i["culprit"]), s(&e["location"])]
        .into_iter()
        .find(|x| !x.is_empty())
        .unwrap_or_default();
    let mut b = format!("Error tracker alert from Sentry: {ti}");
    if !wh.is_empty() {
        b.push_str(&format!("\n\nCulprit: {wh}"));
    }
    let msg = [s(&e["message"]), s(&e["logentry"]["formatted"])]
        .into_iter()
        .find(|x| !x.is_empty())
        .unwrap_or_default();
    if !msg.is_empty() && msg != ti {
        b.push_str(&format!("\nMessage: {msg}"));
    }
    for (k, n) in [
        ("release", "Release"),
        ("environment", "Environment"),
        ("platform", "Platform"),
    ] {
        if !s(&e[k]).is_empty() {
            b.push_str(&format!("\n{n}: {}", s(&e[k])));
        }
    }
    let mut st = String::new();
    for x in e["exception"]["values"]
        .as_array()
        .cloned()
        .unwrap_or_default()
    {
        st.push_str(&format!("\n{}: {}", s(&x["type"]), s(&x["value"])));
        let fr = x["stacktrace"]["frames"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let ap: Vec<&Value> = fr
            .iter()
            .filter(|f| f["in_app"].as_bool().unwrap_or(false))
            .collect();
        let fs: Vec<&Value> = if ap.is_empty() {
            fr.iter().collect()
        } else {
            ap
        };
        for f in fs.iter().rev().take(15) {
            st.push_str(&format!(
                "\n  at {} ({}:{})",
                s(&f["function"]),
                [s(&f["filename"]), s(&f["abs_path"]), s(&f["module"])]
                    .into_iter()
                    .find(|x| !x.is_empty())
                    .unwrap_or_default(),
                f["lineno"]
                    .as_i64()
                    .map(|n| n.to_string())
                    .unwrap_or_default()
            ));
        }
    }
    if st.is_empty() && i["metadata"].is_object() {
        let m = &i["metadata"];
        st = format!(
            "\n{}: {} in {} ({})",
            s(&m["type"]),
            s(&m["value"]),
            s(&m["function"]),
            s(&m["filename"])
        );
    }
    let ln = [s(&e["web_url"]), s(&i["web_url"]), s(&i["permalink"])]
        .into_iter()
        .find(|x| !x.is_empty())
        .unwrap_or_default();
    if !ln.is_empty() {
        b.push_str(&format!("\nLink: {ln}"));
    }
    let id = [
        s(&i["id"]),
        s(&e["issue_id"]),
        s(&e["groupID"]),
        e["issue_id"]
            .as_i64()
            .map(|n| n.to_string())
            .unwrap_or_default(),
        i["id"].as_i64().map(|n| n.to_string()).unwrap_or_default(),
    ]
    .into_iter()
    .find(|x| !x.is_empty())
    .unwrap_or_else(|| ti.clone());
    Some(
        json!({"title": ti, "body": b, "where": wh, "logs": st.trim(), "src": "Sentry", "fp": format!("sentry:{id}")}),
    )
}

async fn hook(a: &Ax, q: &str, hd: &HeaderMap, b: Body) -> Response<Body> {
    let qv = |k: &str| {
        q.split('&')
            .find_map(|x| x.strip_prefix(&format!("{k}=")))
            .unwrap_or("")
            .to_string()
    };
    let k = a.db.kg("hook");
    let hk = hd
        .get("x-hook-key")
        .or(hd.get("authorization"))
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim_start_matches("Bearer ").trim().to_string())
        .unwrap_or_default();
    let t = if hk.is_empty() { qv("key") } else { hk };
    if t.len() < 20 || k["h"].as_str() != Some(&th(&t)) {
        return er(
            StatusCode::UNAUTHORIZED,
            "missing or wrong key (Settings → Error trackers)",
        );
    }
    let Ok(by) = to_bytes(b, 1 << 20).await else {
        return er(StatusCode::PAYLOAD_TOO_LARGE, "body larger than 1 MB");
    };
    let Ok(v) = serde_json::from_slice::<Value>(&by) else {
        return er(StatusCode::BAD_REQUEST, "body must be JSON");
    };
    if v["action"]
        .as_str()
        .is_some_and(|x| !matches!(x, "created" | "triggered"))
    {
        return js(json!({"ok": true, "skip": "action"}));
    }
    let Some(mut r) = trk(&v) else {
        return js(json!({"ok": true, "skip": "no error in payload"}));
    };
    r["repo"] = json!(qv("repo").replace("%2F", "/").replace("%2f", "/"));
    match rep(a, &r) {
        Ok(x) => js(x),
        Err((c, e)) => er(c, &e),
    }
}

async fn v1(a: &Ax, m: &Method, p: &str, q: &str, hd: &HeaderMap, b: Body) -> Response<Body> {
    if m == Method::POST && p == "/v1/hook" {
        return hook(a, q, hd, b).await;
    }
    if !tok_ok(a, hd) {
        return er(
            StatusCode::UNAUTHORIZED,
            "missing or wrong API token (Settings → API)",
        );
    }
    let qv = |k: &str| {
        q.split('&')
            .find_map(|x| x.strip_prefix(&format!("{k}=")))
            .unwrap_or("")
            .to_string()
    };
    match (m.as_str(), p) {
        ("POST", "/v1/report") => {
            let Ok(by) = to_bytes(b, 1 << 20).await else {
                return er(StatusCode::PAYLOAD_TOO_LARGE, "body larger than 1 MB");
            };
            let Ok(v) = serde_json::from_slice::<Value>(&by) else {
                return er(StatusCode::BAD_REQUEST, "body must be JSON");
            };
            match rep(a, &v) {
                Ok(r) => js(r),
                Err((c, e)) => er(c, &e),
            }
        }
        ("GET", "/v1/report") => match repst(a, qv("id").parse().unwrap_or(0)) {
            Some(v) => js(v),
            None => er(StatusCode::NOT_FOUND, "no report with this id"),
        },
        ("GET", "/v1/reports") => js(json!(a
            .db
            .all(
                "select id from jobs where json_extract(d,'$.api')=1 order by id desc limit 50",
                pa![]
            )
            .iter()
            .filter_map(|x| repst(a, x["id"].as_i64().unwrap_or(0)))
            .collect::<Vec<_>>())),
        ("GET", "/v1/repos") => js(json!(a
            .db
            .all("select full from rp where on_=1 order by full", pa![])
            .iter()
            .filter_map(|x| x["full"].as_str().map(String::from))
            .collect::<Vec<_>>())),
        _ => er(StatusCode::NOT_FOUND, "unknown endpoint"),
    }
}

async fn ws(a: Ax, mut s: WebSocket) {
    let mut last = String::new();
    loop {
        let n = crate::app::CHG.notified();
        tokio::pin!(n);
        n.as_mut().enable();
        let mut v = state(&a);
        v["t"] = json!(0);
        let k = v.to_string();
        if k != last {
            v["t"] = json!(now());
            if s.send(Message::Text(v.to_string().into())).await.is_err() {
                return;
            }
            last = k;
        }
        tokio::select! {
            _ = &mut n => tokio::time::sleep(std::time::Duration::from_millis(200)).await,
            _ = tokio::time::sleep(std::time::Duration::from_secs(2)) => {}
            m = s.recv() => if !matches!(m, Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Text(_) | Message::Binary(_)))) { return },
            _ = a.quit.notified() => return,
        }
    }
}

fn rid(s: &str) -> Option<String> {
    let s = s
        .trim()
        .trim_start_matches("https://github.com/")
        .trim_end_matches('/')
        .trim_end_matches(".git");
    let re = regex::Regex::new(r"^[A-Za-z0-9-]+/[A-Za-z0-9._-]+$").unwrap();
    if re.is_match(s) {
        Some(s.to_string())
    } else {
        None
    }
}

fn branch_update_matches_pr(update: &Value, head: &Value, base: &Value) -> bool {
    let same_sha = |left: &Value, right: &Value| {
        left.as_str()
            .is_some_and(|sha| !sha.is_empty() && right.as_str() == Some(sha))
    };
    match update["status"].as_str() {
        Some("attempted" | "accepted" | "uncertain" | "error" | "blocked") => {
            same_sha(&update["head"], head)
        }
        Some("observed") => same_sha(&update["observed_head"], head),
        // Legacy success records did not include the observed HEAD.
        Some("updated") => same_sha(&update["head"], head) || same_sha(&update["base"], base),
        _ => false,
    }
}

fn steward_report(a: &Ax, repo: &str) -> Value {
    let mut report = a.db.kg(&format!("steward:{repo}"));
    if !report.is_object() {
        return report;
    }
    let jobs = a.db.all(
        "select id,st,t0,t1,why,d,pr from jobs where repo=? and kind='mergecheck' and (st not in ('done','drop') or t0>=?) order by id desc",
        pa![repo.to_string(), now() - 90 * 86_400_000],
    );
    let at = now();
    let active: Vec<_> = jobs
        .iter()
        .filter(|j| !matches!(j["st"].as_str(), Some("done" | "drop")))
        .collect();
    if let Some(prs) = report["prs"].as_array_mut() {
        for pr in prs {
            let number = pr["number"].as_i64().unwrap_or(0);
            pr["coderabbit_previous"] = crate::coderabbit::previous(&a.db, repo, number);
            pr["coderabbit_request"] = crate::coderabbit::request_history(&a.db, repo, number);
            pr["coderabbit_findings"] = crate::coderabbit::finding_status(&a.db, repo, number);
            let latest = jobs.iter().find(|j| j["pr"].as_i64() == Some(number));
            pr["recheck"] = latest.map(|job| {
                let expected_head = job["d"]["expected_head"].as_str().unwrap_or("");
                let expected_base = job["d"]["expected_base"].as_str().unwrap_or("");
                let started_at = job["t0"].as_i64().unwrap_or(at);
                let age_ms = if matches!(job["st"].as_str(), Some("done" | "drop")) {
                    job["t1"]
                        .as_i64()
                        .filter(|updated| *updated > 0)
                        .map(|updated| updated.saturating_sub(started_at))
                        .unwrap_or_else(|| at.saturating_sub(started_at))
                } else {
                    at.saturating_sub(started_at)
                };
                json!({
                    "id":job["id"], "state":job["st"], "started_at":job["t0"], "updated_at":job["t1"],
                    "age_ms":age_ms, "why":job["why"],
                    "expected_head":expected_head, "expected_base":expected_base,
                    "matches_head":expected_head == pr["head_sha"].as_str().unwrap_or(""),
                    "matches_base":expected_base == pr["base_sha"].as_str().unwrap_or("")
                })
            }).unwrap_or(Value::Null);
            let update = a.db.kg(&format!("steward:update:{repo}#{number}"));
            let blocked = a.db.kg(&format!("steward:update_blocked:{repo}#{number}"));
            let matches =
                |record: &Value| branch_update_matches_pr(record, &pr["head_sha"], &pr["base_sha"]);
            pr["branch_update"] = if matches(&update) {
                update
            } else if matches(&blocked) {
                blocked
            } else {
                Value::Null
            };
        }
    }
    report["queue"] = json!({
        "pending_rechecks":active.len(),
        "oldest_age_ms":active.iter().map(|j| at.saturating_sub(j["t0"].as_i64().unwrap_or(at))).max().unwrap_or(0)
    });
    report
}

/// Routes authenticated application commands, including safe manual updates.
async fn api(a: &Ax, m: &Method, p: &str, q: &str, b: Value) -> Response<Body> {
    let qv = |k: &str| {
        q.split('&')
            .find_map(|x| x.strip_prefix(&format!("{k}=")))
            .unwrap_or("")
            .to_string()
    };
    match (m.as_str(), p) {
        ("GET", "/api/state") => js(state(a)),
        ("GET", "/api/cfg") => js(cfg(a)),
        ("GET", "/api/check") => js(checks(a).await),
        ("GET", "/api/failures") => js(json!({
            "jobs": a.db.all(
                "select id,repo,kind,title,why,t1, json_extract(d,'$.failure.stage') stage, json_extract(d,'$.failure.exit_code') exit_code from jobs where st='drop' and coalesce(why,'') not in ('dropped by the owner','repository removed') order by t1 desc limit 80",
                pa![],
            ),
            "blocked": crate::hunt_health::blocked_repos(a),
        })),
        ("GET", "/api/report") => match repdetail(a, qv("id").parse().unwrap_or(0)) {
            Some(value) => js(value),
            None => er(StatusCode::NOT_FOUND, "no report with this id"),
        },
        ("GET", "/api/job") => {
            let id: i64 = qv("id").parse().unwrap_or(0);
            match a.db.one("select * from jobs where id=?", pa![id]) {
                Some(j) => js(
                    json!({"id": j["id"], "repo": j["repo"], "num": j["num"], "kind": j["kind"], "work_class": work_class(&j), "title": j["title"], "url": j["url"], "st": j["st"], "why": j["why"], "schedule": a.db.one("select manual_priority,retry_after,retry_reason from job_schedule where job=?",pa![id]), "adaptive_route": j["d"]["adaptive_route"], "schedule_editable": j["st"]=="ready" && j["kind"]=="fix" && j["d"]["rs"]!=true && j["d"]["rp"]!=true && !a.lk.lock().unwrap().contains(&id), "dependencies": a.db.all("select d.prerequisite,j.st,p.st pr_state from job_dependencies d left join jobs j on j.id=d.prerequisite left join prs p on p.repo=j.repo and p.num=j.pr where d.job=? order by d.prerequisite",pa![id]), "failure": j["d"]["failure"], "pt": j["d"]["pt"], "pb": j["d"]["pb"], "df": j["d"]["df"], "proof": j["d"]["proof"], "known": j["d"]["known"], "h": j["d"]["h"], "ext": external_job_source(&j), "cost": a.db.one("select sum(case when sub=0 then usd end) usd, sum(case when sub=1 then usd end) val, sum(tin+tcw+tcr) ti, sum(tout) tou, count(*) n from cost where job=?", pa![id]), "ev": a.db.all("select t,w,m from ev where j=? order by id desc limit 80", pa![id])}),
                ),
                None => er(StatusCode::NOT_FOUND, "no such job"),
            }
        }
        ("POST", "/api/act") => {
            let id = b["id"].as_i64().unwrap_or(0);
            match b["a"].as_str().unwrap_or("") {
                "schedule" => {
                    let priority = if b["priority"].is_null() {
                        None
                    } else {
                        match b["priority"].as_i64().filter(|p| (0..=3).contains(p)) {
                            Some(p) => Some(p),
                            None => {
                                return er(StatusCode::BAD_REQUEST, "priority must be 0–3 or null")
                            }
                        }
                    };
                    let Some(dependencies) = b["dependencies"].as_array().and_then(|rows| {
                        rows.iter().map(Value::as_i64).collect::<Option<Vec<_>>>()
                    }) else {
                        return er(
                            StatusCode::BAD_REQUEST,
                            "dependencies must be an array of job ids",
                        );
                    };
                    let result = {
                        let _transition = a.update_transition.lock().unwrap();
                        if a.lk.lock().unwrap().contains(&id)
                            || a.drain.load(std::sync::atomic::Ordering::SeqCst)
                        {
                            return er(
                                StatusCode::CONFLICT,
                                "job already assigned or office draining",
                            );
                        }
                        a.db.set_job_schedule(id, priority, &dependencies)
                    };
                    if let Err(error) = result {
                        eprintln!("job schedule {id}: {error}");
                        return er(
                            StatusCode::CONFLICT,
                            "invalid job, dependencies, cycle, or scheduling database unavailable",
                        );
                    }
                    a.sw.notify_one();
                }
                "reset-hunt" => {
                    let repo = b["repo"].as_str().unwrap_or("");
                    if a.db.n(
                        "select count(*) from rp where full=?",
                        pa![repo.to_string()],
                    ) != 1
                    {
                        return er(StatusCode::BAD_REQUEST, "unknown repository");
                    }
                    if crate::hunt_health::reset(a, repo).is_err() {
                        return er(StatusCode::CONFLICT, "Hunter reset was not saved");
                    }
                }
                "pause" => {
                    let Some(on) = b["on"].as_bool() else {
                        return er(StatusCode::BAD_REQUEST, "pause requires a boolean");
                    };
                    let _transition = a.update_transition.lock().unwrap();
                    if let Err(error) = a.db.try_ks("man", &json!(on)) {
                        eprintln!("office pause: {error}");
                        return er(StatusCode::CONFLICT, "office pause was not saved");
                    }
                    a.lv.lock().unwrap().o.man = on;
                    a.say(
                        "scout",
                        if on {
                            "office paused"
                        } else {
                            "office resumed"
                        },
                        None,
                    );
                }
                "hold" => {
                    let w = b["w"].as_str().unwrap_or("");
                    let Some(on) = b["on"].as_bool() else {
                        return er(StatusCode::BAD_REQUEST, "hold requires a boolean");
                    };
                    if !WS.contains(&w) {
                        return er(StatusCode::BAD_REQUEST, "unknown agent");
                    }
                    let _transition = a.update_transition.lock().unwrap();
                    if let Err(error) = a.db.try_update_agent_hold(w, on) {
                        eprintln!("agent hold {w}: {error}");
                        return er(StatusCode::CONFLICT, "agent hold was not saved");
                    }
                    if let Some(x) = a.lv.lock().unwrap().w.get_mut(w) {
                        x.hold = on;
                    }
                }
                "drop" | "approve" => {
                    let _transition = a.update_transition.lock().unwrap();
                    if a.drain.load(std::sync::atomic::Ordering::SeqCst) {
                        return er(StatusCode::CONFLICT, "update is in progress");
                    }
                    let approve = b["a"] == "approve";
                    if a.vtk.lock().unwrap().contains(&id) {
                        return er(StatusCode::CONFLICT, "Vet is processing this job");
                    }
                    let assigned = a.lk.lock().unwrap().contains(&id);
                    if owner_job_transition(&a.db, id, approve, assigned, &b).is_err() {
                        return er(StatusCode::CONFLICT, "job transition was not saved");
                    }
                    a.sw.notify_one();
                }
                "requeue" => match crate::drop_recovery::retry_manual(a, id).await {
                    Ok(true) => {}
                    Ok(false) => {
                        return er(StatusCode::CONFLICT, "Job alterado durante a recuperação");
                    }
                    Err(reason) => return er(StatusCode::CONFLICT, &reason),
                },
                _ => return er(StatusCode::BAD_REQUEST, "unknown action"),
            }
            js(state(a))
        }
        ("POST", "/api/repo") => {
            let op = b["op"].as_str().unwrap_or("");
            let Some(r) = rid(b["full"].as_str().unwrap_or("")) else {
                return er(StatusCode::BAD_REQUEST, "use owner/name");
            };
            match op {
                "add" => {
                    let mt = match crate::gh::meta(a, &r).await {
                        Ok(v) => v,
                        Err(e) => {
                            return er(StatusCode::BAD_REQUEST, &format!("cannot read {r}: {e}"))
                        }
                    };
                    if mt["arch"].as_bool().unwrap_or(false) {
                        return er(StatusCode::BAD_REQUEST, "repository is archived");
                    }
                    let r = mt["full"].as_str().unwrap_or(&r).to_string();
                    let (c, s) = crate::gh::detect(&r).await;
                    if a.db.run(
                        "insert or ignore into rp(full,ci,setup,mode,t0,coderabbit_epoch) values(?,?,?,?,?,?)",
                        pa![r.clone(), c.clone(), s.clone(), "ask".to_string(), now(), now()],
                    ) < 0 {
                        return er(StatusCode::CONFLICT, "repository was not added");
                    }
                    a.sw.notify_one();
                    js(json!({"full": r, "ci": c, "setup": s, "cfg": cfg(a)}))
                }
                "set" => {
                    if with_update_transition(a, || save_repo_settings(&a.db, &r, &b)).is_err() {
                        return er(StatusCode::CONFLICT, "repository settings were not saved");
                    }
                    a.sw.notify_one();
                    a.steward_wake.notify_one();
                    js(cfg(a))
                }
                "detect" => {
                    let (c, s) = crate::gh::detect(&r).await;
                    js(json!({"ci": c, "setup": s}))
                }
                "del" => {
                    let _transition = a.update_transition.lock().unwrap();
                    if !repository_removal_idle(a, &r) {
                        return er(StatusCode::CONFLICT, "wait for repository work to finish");
                    }
                    if remove_repository(&a.db, &r).is_err() {
                        return er(StatusCode::CONFLICT, "repository was not removed");
                    }
                    js(cfg(a))
                }
                _ => er(StatusCode::BAD_REQUEST, "unknown op"),
            }
        }
        ("POST", "/api/host") => {
            let op = b["op"].as_str().unwrap_or("");
            let id = b["id"].as_str().unwrap_or("").trim().to_string();
            if !regex::Regex::new(r"^[A-Za-z0-9._-]{1,40}$")
                .unwrap()
                .is_match(&id)
            {
                return er(StatusCode::BAD_REQUEST, "name: letters, digits, . _ - only");
            }
            match op {
                "add" | "set" => {
                    let ssh = if id == "local" {
                        String::new()
                    } else {
                        b["ssh"].as_str().unwrap_or(&id).trim().to_string()
                    };
                    if !ssh.is_empty()
                        && !regex::Regex::new(r"^[A-Za-z0-9._@-]{1,100}$")
                            .unwrap()
                            .is_match(&ssh)
                    {
                        return er(
                            StatusCode::BAD_REQUEST,
                            "ssh: use a host alias from ~/.ssh/config or user@host",
                        );
                    }
                    let dk = b["dk"].as_bool().unwrap_or(false);
                    if !dk && !b["raw"].as_bool().unwrap_or(false) {
                        return er(StatusCode::BAD_REQUEST, "without Docker the workers run repository code directly on this machine; confirm that first");
                    }
                    let no = crate::sh::head(b["no"].as_str().unwrap_or("").trim(), 2000);
                    let requested = HostRecord {
                        id: id.clone(),
                        ssh,
                        dk: dk as i64,
                        ln: b["ln"].as_i64().unwrap_or(1).clamp(1, 8),
                        ci: b["ci"].as_i64().unwrap_or(1).clamp(1, 8),
                        gb: b["gb"].as_i64().unwrap_or(50).clamp(5, 10000),
                        raw: (!dk) as i64,
                        on: b["on"].as_bool().unwrap_or(true) as i64,
                        t0: now(),
                        no,
                        cpu: b["cpu"].as_i64().unwrap_or(0).clamp(0, 256),
                    };
                    let (host, mut setup_guard) = {
                        let _transition = a.update_transition.lock().unwrap();
                        if a.drain.load(std::sync::atomic::Ordering::SeqCst)
                            || !a.act.lock().unwrap().is_empty()
                            || !a.cache_maintenance.lock().unwrap().is_empty()
                        {
                            return er(StatusCode::CONFLICT,"wait until active workers and maintenance finish before changing machines");
                        }
                        let Some(setup_guard) = HostSetupGuard::claim(a, &id) else {
                            return er(
                                StatusCode::CONFLICT,
                                "machine setup is already in progress",
                            );
                        };
                        match save_host_config(&a.db, requested) {
                            Ok(host) => {
                                a.host_ens.lock().unwrap().remove(&id);
                                (host, setup_guard)
                            }
                            Err(error) => {
                                eprintln!("host configuration persistence failed: {error}");
                                return er(
                                    StatusCode::INTERNAL_SERVER_ERROR,
                                    "could not save machine",
                                );
                            }
                        }
                    };
                    a.lv.lock().unwrap().o.net.remove(&id);
                    match crate::sh::ensure_configured_for_setup(a, &host.worker_config()).await {
                        Ok(()) => {
                            let finalized = {
                                let _transition = a.update_transition.lock().unwrap();
                                complete_host_setup(&a.db, &host).map(|()| {
                                    if host.dk == 1 {
                                        a.host_ens
                                            .lock()
                                            .unwrap()
                                            .insert(host.id.clone(), host.worker_config());
                                    }
                                })
                            };
                            if let Err(error) = finalized {
                                eprintln!("host readiness persistence failed: {error}");
                                if !matches!(
                                    a.db.try_n(
                                        "select exists(select 1 from kv where k=?)",
                                        pa![host_setup_key(&host.id)],
                                    ),
                                    Ok(1)
                                ) {
                                    setup_guard.retain_after_unconfirmed_recovery();
                                }
                                return er(
                                    StatusCode::INTERNAL_SERVER_ERROR,
                                    "machine readiness could not be confirmed; verify before retrying",
                                );
                            }
                            a.lv.lock().unwrap().o.net.insert(host.id.clone(), true);
                            js(json!({"ok": true, "cfg": cfg(a)}))
                        }
                        Err(m) => js(json!({"ok": false, "m": m, "cfg": cfg(a)})),
                    }
                }
                "del" => {
                    {
                        let _transition = a.update_transition.lock().unwrap();
                        if a.drain.load(std::sync::atomic::Ordering::SeqCst)
                            || !a.act.lock().unwrap().is_empty()
                            || !a.cache_maintenance.lock().unwrap().is_empty()
                            || a.host_setup.lock().unwrap().contains(&id)
                        {
                            return er(StatusCode::CONFLICT,"wait until active workers and maintenance finish before removing machines");
                        }
                        if let Err(error) = remove_host_config(&a.db, &id) {
                            eprintln!("host configuration removal failed: {error}");
                            return er(
                                StatusCode::INTERNAL_SERVER_ERROR,
                                "could not remove machine",
                            );
                        }
                        a.host_ens.lock().unwrap().remove(&id);
                    }
                    a.lv.lock().unwrap().o.net.remove(&id);
                    js(cfg(a))
                }
                _ => er(StatusCode::BAD_REQUEST, "unknown op"),
            }
        }
        ("POST", "/api/set") => {
            if sets(a, &b).is_err() {
                return er(StatusCode::CONFLICT, "settings were not saved");
            }
            if b["test"].as_bool().unwrap_or(false) {
                crate::ntf::send(a, "ApolloOffice", "Test notification", 3).await;
            }
            if let Some(x) = b["auto"].as_bool() {
                let _ = crate::sys::autostart(x, &a.me, &a.dd, a.port);
            }
            js(cfg(a))
        }
        ("POST", "/api/prov") => {
            let id = b["id"].as_str().unwrap_or("");
            let Some(p) = crate::prov::pv(id) else {
                return er(StatusCode::BAD_REQUEST, "unknown provider");
            };
            if let Some(k) = b["key"].as_str() {
                if !p.key && id != "cc" {
                    return er(StatusCode::BAD_REQUEST, "this provider has no API key");
                }
                if let Err(e) = crate::vault::put(a, id, k.trim()) {
                    return er(StatusCode::INTERNAL_SERVER_ERROR, &e);
                }
            }
            js(cfg(a))
        }
        ("GET", "/api/models") => match crate::prov::models(a, &qv("p")).await {
            Ok(v) => js(json!({"ms": v})),
            Err(e) => js(json!({"ms": [], "error": e})),
        },
        ("POST", "/api/test") => {
            let md = b["md"].as_str().unwrap_or("").to_string();
            match crate::prov::test(a, &md).await {
                Ok(t) => js(json!({"ok": true, "m": t})),
                Err(e) => js(json!({"ok": false, "m": crate::wk::errm(&e)})),
            }
        }
        ("POST", "/api/steward/coderabbit") => {
            let repo = b["repo"].as_str().unwrap_or("");
            let number = b["number"].as_i64().unwrap_or(0);
            let head = b["head"].as_str().unwrap_or("");
            if !crate::coderabbit::valid_scope(repo, number, head) {
                return er(StatusCode::BAD_REQUEST, "invalid observation scope");
            }
            // Limit manual reads to PRs actually present in the current Steward snapshot.
            let report = a.db.kg(&format!("steward:{repo}"));
            if !report["prs"].as_array().is_some_and(|rows| {
                rows.iter()
                    .any(|pr| pr["number"].as_i64() == Some(number) && pr["head_sha"] == head)
            }) {
                return er(StatusCode::CONFLICT, "refresh Steward before observing");
            }
            let Ok(ticket) = crate::coderabbit::reserve(&a.db, repo, number) else {
                return er(StatusCode::CONFLICT, "observation unavailable");
            };
            match crate::coderabbit::observe(repo, number, head).await {
                Ok(value) => match crate::coderabbit::save(&a.db, repo, number, &ticket, &value) {
                    Ok(true) => js(value),
                    _ => js(json!({"state":"unavailable","head":head})),
                },
                Err(error) if error == crate::coderabbit::RATE_LIMITED => {
                    js(json!({"state":"rate_limited","head":head}))
                }
                Err(error) if error == crate::coderabbit::OBSERVATION_BUSY => {
                    js(json!({"state":"busy","head":head}))
                }
                Err(_) => js(json!({"state":"unavailable","head":head})),
            }
        }
        ("GET", "/api/steward") => js(json!({
            "repos": a.db.all("select full from rp where on_=1 order by full", pa![])
                .iter()
                .map(|row| {
                    let repo = row["full"].as_str().unwrap_or("");
                    json!({
                        "repo": repo,
                        "report": steward_report(a, repo),
                        "error": a.db.kg(&format!("steward:error:{repo}")),
                        "merge_error": a.db.kg(&format!("steward:merge_error:{repo}")),
                        "repair_error": a.db.kg(&format!("steward:repair_error:{repo}")),
                        "close_error": a.db.kg(&format!("steward:close_error:{repo}")),
                        "drops": crate::drop_recovery::report(a, repo)
                    })
                })
                .collect::<Vec<Value>>()
        })),
        ("GET", "/api/watcher-outbox") => {
            let offset = if qv("offset").is_empty() {
                0
            } else {
                match qv("offset").parse::<i64>() {
                    Ok(n) if (0..=100_000).contains(&n) => n,
                    _ => return er(StatusCode::BAD_REQUEST, "invalid page offset"),
                }
            };
            match (
                a.db.watcher_outbox_page(offset),
                a.db.watcher_outbox_counts(),
            ) {
                (Ok(mut rows), Ok(counts)) => {
                    let more = rows.len() > 50;
                    rows.truncate(50);
                    js(json!({"rows":rows,"counts":counts,"offset":offset,"more":more}))
                }
                _ => er(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "outbox inventory unavailable",
                ),
            }
        }
        ("POST", "/api/watcher-outbox") => {
            let Some(id) = b["id"]
                .as_str()
                .filter(|s| s.len() == 64 && s.bytes().all(|c| c.is_ascii_hexdigit()))
            else {
                return er(StatusCode::BAD_REQUEST, "invalid reply identifier");
            };
            match b["action"].as_str() {
                Some("cancel") => {
                    // CAS refuses cancellation once a worker has claimed a send.
                    let rows = match a.db.try_all(
                        "select * from watcher_outbox where id=? and state='pending'",
                        pa![id.to_string()],
                    ) {
                        Ok(rows) => rows,
                        Err(_) => {
                            return er(
                                StatusCode::INTERNAL_SERVER_ERROR,
                                "outbox inventory unavailable",
                            )
                        }
                    };
                    let Some(row) = rows.first() else {
                        return er(StatusCode::CONFLICT, "reply is no longer pending");
                    };
                    match a.db.finish_watcher_reply_for_snapshot(row, "cancelled") {
                        Ok(true) => {
                            a.say("watcher", "owner cancelled a pending reply", None);
                            js(json!({"ok":true,"state":"cancelled"}))
                        }
                        Ok(false) => er(StatusCode::CONFLICT, "reply is no longer pending"),
                        Err(_) => er(StatusCode::INTERNAL_SERVER_ERROR, "could not cancel reply"),
                    }
                }
                Some("verify") => {
                    let rows = match a.db.try_all(
                        "select * from watcher_outbox where id=? and state='uncertain'",
                        pa![id.to_string()],
                    ) {
                        Ok(rows) => rows,
                        Err(_) => {
                            return er(
                                StatusCode::INTERNAL_SERVER_ERROR,
                                "outbox inventory unavailable",
                            )
                        }
                    };
                    let Some(row) = rows.first() else {
                        return er(StatusCode::CONFLICT, "reply is no longer uncertain");
                    };
                    let (Some(repo), Some(number), Some(author), Some(body)) = (
                        row["repo"].as_str(),
                        row["num"].as_i64(),
                        row["author"].as_str(),
                        row["body"].as_str(),
                    ) else {
                        return er(StatusCode::INTERNAL_SERVER_ERROR, "invalid stored reply");
                    };
                    let comments = match crate::sh::apip_unique(&format!(
                        "repos/{repo}/issues/{number}/comments?per_page=100"
                    ))
                    .await
                    {
                        Ok(rows) => rows,
                        Err(_) => {
                            return er(
                                StatusCode::BAD_GATEWAY,
                                "could not obtain complete GitHub comments",
                            )
                        }
                    };
                    if !crate::wk::reply_confirmed(&comments, author, body) {
                        return js(json!({"ok":true,"state":"uncertain","confirmed":false}));
                    }
                    match a.db.finish_watcher_reply_for_snapshot(row, "sent") {
                        Ok(true) => {
                            a.say("watcher", "owner verified reply delivery on GitHub", None);
                            js(json!({"ok":true,"state":"sent","confirmed":true}))
                        }
                        Ok(false) => er(
                            StatusCode::CONFLICT,
                            "reply state changed; refresh inventory",
                        ),
                        Err(_) => er(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "could not persist confirmation",
                        ),
                    }
                }
                _ => er(StatusCode::BAD_REQUEST, "unsupported outbox action"),
            }
        }
        ("GET", "/api/lessons") => match crate::routing::lessons(a) {
            Ok(rows) => js(json!({"lessons":rows})),
            Err(error) => {
                eprintln!("lesson inventory: {error}");
                er(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "lesson inventory unavailable",
                )
            }
        },
        ("POST", "/api/lessons") => match crate::routing::review_lesson(
            a,
            b["key"].as_str().unwrap_or(""),
            b["action"].as_str().unwrap_or(""),
            b["note"].as_str().unwrap_or(""),
            b["days"].as_i64().unwrap_or(30),
        ) {
            Ok(()) => js(json!({"ok":true})),
            Err(error) => er(StatusCode::CONFLICT, &error),
        },
        ("GET", "/api/cost") => js(costs(a)),
        ("GET", "/api/provider-reconciliation") => {
            let raw = qv("after");
            let after = if raw.is_empty() {
                None
            } else {
                match raw.parse::<i64>() {
                    Ok(id) => Some(id),
                    Err(_) => return er(StatusCode::BAD_REQUEST, "invalid receipt cursor"),
                }
            };
            match a.db.unresolved_provider_usage_page(after) {
                Ok(page) => js(page),
                Err(_) => er(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "provider receipt inventory unavailable",
                ),
            }
        }
        ("GET", "/api/health") => js(health(a, qv("f") == "1").await),
        ("GET", "/api/export") => js(export(a)),
        ("POST", "/api/import") => match import(a, &b) {
            Ok(m) => js(json!({"ok": true, "m": m, "cfg": cfg(a)})),
            Err(e) => er(StatusCode::BAD_REQUEST, &e),
        },
        ("POST", "/api/danger") => {
            let op = b["op"].as_str().unwrap_or("");
            match op {
                "logout" => {
                    if a.db.run("delete from ses", pa![]) < 0 {
                        return er(StatusCode::CONFLICT, "sessions were not revoked");
                    }
                    a.say("scout", "signed out everywhere", None);
                }
                "history" => {
                    if clear_job_history(&a.db).is_err() {
                        return er(StatusCode::CONFLICT, "job history was not cleared");
                    }
                    a.say(
                        "scout",
                        "job history cleared; active prerequisites retained",
                        None,
                    );
                }
                "reset" => {
                    {
                        let _transition = a.update_transition.lock().unwrap();
                        if a.drain.load(std::sync::atomic::Ordering::SeqCst) {
                            return er(StatusCode::CONFLICT, "update is in progress");
                        }
                        if let Err(error) = a.db.try_reset_control_settings() {
                            eprintln!("settings reset: {error}");
                            return er(StatusCode::CONFLICT, "settings were not reset");
                        }
                        let mut l = a.lv.lock().unwrap();
                        l.o.man = false;
                        for w in l.w.values_mut() {
                            w.hold = false;
                        }
                    }
                    a.tick();
                    a.say("scout", "settings reset to defaults", None);
                }
                "wipe" => {
                    if b["sure"].as_str() != Some("delete") {
                        return er(StatusCode::BAD_REQUEST, "type delete to confirm");
                    }
                    let _transition = a.update_transition.lock().unwrap();
                    if a.drain.load(std::sync::atomic::Ordering::SeqCst)
                        || !crate::upd::manually_paused(a)
                        || !crate::upd::idle(a)
                        || !a.cache_maintenance.lock().unwrap().is_empty()
                        || !a.host_setup.lock().unwrap().is_empty()
                    {
                        return er(
                            StatusCode::CONFLICT,
                            "pause the office and wait for active work before deleting data",
                        );
                    }
                    if wipe_office_data(&a.db).is_err() {
                        return er(
                            StatusCode::CONFLICT,
                            "data deletion blocked or failed; reconcile pending provider receipts before retrying; office remains paused",
                        );
                    }
                    a.host_ens.lock().unwrap().clear();
                    a.host_ing.lock().unwrap().clear();
                    *a.vk.lock().unwrap() = None;
                    for worker in a.lv.lock().unwrap().w.values_mut() {
                        worker.hold = false;
                    }
                    a.say("scout", "all data deleted, the office is paused", None);
                }
                _ => return er(StatusCode::BAD_REQUEST, "unknown op"),
            }
            js(json!({"ok": true}))
        }
        ("POST", "/api/hooktok") => match b["op"].as_str().unwrap_or("") {
            "new" => {
                let t = hex::encode(rand::random::<[u8; 24]>());
                if a.db.run(
                    "insert into kv(k,v) values('hook',?) on conflict(k) do update set v=excluded.v",
                    pa![json!({"h": th(&t), "t0": now()}).to_string()],
                ) < 0 {
                    return er(StatusCode::CONFLICT, "token was not saved");
                }
                a.say("scout", "new error tracker link created", None);
                js(json!({"ok": true, "tok": t}))
            }
            "off" => {
                if a.db.run("delete from kv where k='hook'", pa![]) < 0 {
                    return er(StatusCode::CONFLICT, "token was not revoked");
                }
                a.say("scout", "error tracker link revoked", None);
                js(json!({"ok": true}))
            }
            _ => er(StatusCode::BAD_REQUEST, "op"),
        },
        ("POST", "/api/apitok") => match b["op"].as_str().unwrap_or("") {
            "new" => {
                let t = format!("ao_{}", hex::encode(rand::random::<[u8; 24]>()));
                if a.db.run(
                    "insert into kv(k,v) values('api',?) on conflict(k) do update set v=excluded.v",
                    pa![json!({"h": th(&t), "t0": now()}).to_string()],
                ) < 0
                {
                    return er(StatusCode::CONFLICT, "token was not saved");
                }
                a.say("scout", "new API token created", None);
                js(json!({"ok": true, "tok": t}))
            }
            "off" => {
                if a.db.run("delete from kv where k='api'", pa![]) < 0 {
                    return er(StatusCode::CONFLICT, "token was not revoked");
                }
                a.say("scout", "API token revoked", None);
                js(json!({"ok": true}))
            }
            _ => er(StatusCode::BAD_REQUEST, "op"),
        },
        ("POST", "/api/google") => match b["op"].as_str().unwrap_or("") {
            "link" => {
                if !crate::goog::available() {
                    er(
                        StatusCode::CONFLICT,
                        "Configure APOLLO_OFFICE_GOOGLE_SECRET before linking Google",
                    )
                } else {
                    js(json!({"url": crate::goog::start(a, "link")}))
                }
            }
            "unlink" => {
                if a.db.run("delete from kv where k='google'", pa![]) < 0 {
                    return er(StatusCode::CONFLICT, "Google account was not unlinked");
                }
                js(cfg(a))
            }
            _ => er(StatusCode::BAD_REQUEST, "unknown op"),
        },
        ("POST", "/api/star") => match b["op"].as_str().unwrap_or("") {
            "star" => match crate::star::star(a).await {
                Ok(()) => js(state(a)),
                Err(e) => er(StatusCode::BAD_GATEWAY, &e),
            },
            "later" => {
                crate::star::later(a);
                js(state(a))
            }
            _ => er(StatusCode::BAD_REQUEST, "unknown op"),
        },
        ("POST", "/api/update") => match b["op"].as_str().unwrap_or("") {
            "check-main" => match crate::upd::check_main().await {
                Ok(v) => js(json!({"ok": true, "r": v})),
                Err(e) => js(json!({"ok": false, "m": e})),
            },
            "check" => match crate::upd::check(a).await {
                Ok(v) => js(json!({"ok": true, "r": v, "cfg": cfg(a)})),
                Err(e) => js(json!({"ok": false, "m": e, "cfg": cfg(a)})),
            },
            "apply" => {
                if !crate::upd::ready(a) {
                    return er(StatusCode::CONFLICT, "no trusted update downloaded");
                }
                if !crate::upd::manually_paused(a) {
                    return er(
                        StatusCode::CONFLICT,
                        "Select Pause office before installing an update",
                    );
                }
                if !crate::upd::idle(a) {
                    return er(
                        StatusCode::CONFLICT,
                        "Wait for all running jobs and merges to finish",
                    );
                }
                if !crate::upd::apply(a, true) {
                    return er(StatusCode::CONFLICT, "Update interrupted by a running task");
                }
                js(json!({"ok": true}))
            }
            _ => er(StatusCode::BAD_REQUEST, "unknown op"),
        },
        _ => er(StatusCode::NOT_FOUND, "not found"),
    }
}

pub async fn h(State(a): State<Ax>, req: Request<Body>) -> Response<Body> {
    let (mut pt, b) = req.into_parts();
    if pt.uri.path() == "/api/ws" {
        if !host_ok(&a, &pt.headers) || !authed(&a, &pt.headers) {
            return er(StatusCode::UNAUTHORIZED, "login");
        }
        if !origin_ok(&a, &pt.headers) {
            return er(StatusCode::FORBIDDEN, "forbidden");
        }
        return match WebSocketUpgrade::from_request_parts(&mut pt, &a).await {
            Ok(u) => {
                let a2 = a.clone();
                u.on_upgrade(move |s| ws(a2, s)).into_response()
            }
            Err(e) => e.into_response(),
        };
    }
    if pt.uri.path().starts_with("/v1/") {
        let (m, p, q) = (
            pt.method.clone(),
            pt.uri.path().to_string(),
            pt.uri.query().unwrap_or("").to_string(),
        );
        return v1(&a, &m, &p, &q, &pt.headers, b).await;
    }
    let m = pt.method.clone();
    let p = pt.uri.path().to_string();
    let q = pt.uri.query().unwrap_or("").to_string();
    let hd = pt.headers;
    if p == "/int/mcp" && m == Method::POST {
        let t = hd
            .get("x-run")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let Ok(by) = to_bytes(b, 16 << 20).await else {
            return er(StatusCode::BAD_REQUEST, "body");
        };
        let v: Value = serde_json::from_slice(&by).unwrap_or(Value::Null);
        return js(crate::mcp::handle(&a, &t, &v).await);
    }
    if !host_ok(&a, &hd) {
        return er(StatusCode::MISDIRECTED_REQUEST, "use http://127.0.0.1");
    }
    if p == "/auth/google" && m == Method::GET {
        if !crate::goog::available() {
            return page("Google sign-in is disabled until APOLLO_OFFICE_GOOGLE_SECRET is configured. Use <code>apollo-office login-link</code> instead.");
        }
        if crate::goog::linked(&a)["sub"].is_null() {
            return page("No Google account is connected yet. Log in with <code>apollo-office login-link</code>, then connect Google in Settings.");
        }
        return Response::builder()
            .status(StatusCode::SEE_OTHER)
            .header("location", crate::goog::start(&a, "login"))
            .header("cache-control", "no-store")
            .body(Body::empty())
            .unwrap();
    }
    if p == "/auth/google/cb" && m == Method::GET {
        let qv = |k: &str| query_value(&q, k);
        if !qv("error").is_empty() {
            return page("Google sign-in was cancelled. <a href='/'>Back</a>");
        }
        return match crate::goog::back(&a, &qv("code"), &qv("state")).await {
            Ok((md, sub, em)) if md == "link" => {
                if crate::goog::link(&a, &sub, &em).is_err() {
                    return er(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "Google account was not saved",
                    );
                }
                a.say(
                    "scout",
                    &format!("Google account {em} connected for sign-in"),
                    None,
                );
                rs(StatusCode::OK, "text/html; charset=utf-8", format!("{LP}<meta http-equiv=refresh content='1;url=/'><p>Connected <b>{}</b>. You can now sign in with this Google account.</p></div>", esc(&em)))
            }
            Ok((_, sub, em)) => {
                if !crate::goog::ok(&a, &sub) {
                    return page(&format!("<b>{}</b> is not the Google account connected to this ApolloOffice. <a href='/'>Back</a>", esc(&em)));
                }
                let s = match crate::goog::session(&a.db, &sub) {
                    Ok(Some(s)) => s,
                    Ok(None) => {
                        return er(
                            StatusCode::UNAUTHORIZED,
                            "Google account is no longer linked",
                        )
                    }
                    Err(_) => return er(StatusCode::SERVICE_UNAVAILABLE, "session was not saved"),
                };
                Response::builder().status(StatusCode::OK).header("content-type", "text/html; charset=utf-8").header("cache-control", "no-store").header("set-cookie", format!("ao={s}; HttpOnly; SameSite=Strict; Path=/; Max-Age={}", 30 * 86400)).body(Body::from(format!("{LP}<meta http-equiv=refresh content='0;url=/'><p>Signed in as {}.</p></div>", esc(&em)))).unwrap()
            }
            Err(e) => page(&format!("{} <a href='/'>Back</a>", esc(&e))),
        };
    }
    if p == "/auth/link" {
        let c = q
            .split('&')
            .find_map(|x| x.strip_prefix("c="))
            .unwrap_or("")
            .to_string();
        if !c.chars().all(|x| x.is_ascii_hexdigit()) || c.len() != 32 {
            return page("This login link is not valid. Run <code>apollo-office login-link</code> for a new one.");
        }
        if m == Method::GET {
            return page(&format!("<p>Log in to ApolloOffice on this computer?</p><form method=post action='/auth/link?c={c}'><button>Log in</button></form>"));
        }
        if m == Method::POST && origin_ok(&a, &hd) {
            let s = match redeem_login_link(&a.db, &c) {
                Ok(Some(s)) => s,
                Ok(None) => return page("This login link was already used or has expired. Run <code>apollo-office login-link</code> for a new one."),
                Err(_) => return er(StatusCode::SERVICE_UNAVAILABLE, "login could not be saved; retry the link"),
            };
            return Response::builder()
                .status(StatusCode::SEE_OTHER)
                .header("location", "/")
                .header(
                    "set-cookie",
                    format!(
                        "ao={s}; HttpOnly; SameSite=Strict; Path=/; Max-Age={}",
                        30 * 86400
                    ),
                )
                .body(Body::empty())
                .unwrap();
        }
        return er(StatusCode::FORBIDDEN, "forbidden");
    }
    if p.starts_with("/api/") {
        if !authed(&a, &hd) {
            return er(StatusCode::UNAUTHORIZED, "login");
        }
        if m != Method::GET && (!origin_ok(&a, &hd) || hd.get("x-ao").is_none()) {
            return er(StatusCode::FORBIDDEN, "forbidden");
        }
        let b: Value = if m == Method::POST {
            match to_bytes(b, 1 << 20).await {
                Ok(by) => serde_json::from_slice(&by).unwrap_or(json!({})),
                Err(_) => return er(StatusCode::BAD_REQUEST, "body"),
            }
        } else {
            Value::Null
        };
        return api(&a, &m, &p, &q, b).await;
    }
    if p == "/api/wait" {
        return er(StatusCode::NOT_FOUND, "");
    }
    let f = if p == "/" {
        "index.html".to_string()
    } else {
        p.trim_start_matches('/').to_string()
    };
    if f == "index.html" && !authed(&a, &hd) {
        let g = if crate::goog::linked(&a)["sub"].is_string() {
            "<p><a href='/auth/google'><button>Sign in with Google</button></a></p><p>or, in a terminal, run</p>"
        } else {
            "<p>Not logged in. In a terminal, run</p>"
        };
        return page(&format!("<p><b>ApolloOffice</b></p>{g}<p><code>apollo-office login-link</code></p><p>and open the link it prints.</p>"));
    }
    match Ui::get(&f) {
        Some(x) => rs(
            StatusCode::OK,
            mime_guess::from_path(&f).first_or_octet_stream().as_ref(),
            x.data.into_owned(),
        ),
        None => er(StatusCode::NOT_FOUND, "not found"),
    }
}

#[cfg(test)]
mod t {
    use super::*;

    #[cfg(unix)]
    fn host_setup_pending(a: &Ax, id: &str) -> bool {
        a.db.n(
            "select exists(select 1 from kv where k=?)",
            pa![host_setup_key(id)],
        ) == 1
    }

    fn host_config(a: &Ax, id: &str) -> Value {
        a.db.one(
            "select id,ssh,dk,ln,ci,gb,raw,on_,t0,no,cpu from hs where id=?",
            pa![id.to_string()],
        )
        .expect("host row should exist")
    }

    async fn post_host(a: &Ax, body: Value) -> Response<Body> {
        api(a, &Method::POST, "/api/host", "", body).await
    }

    #[test]
    fn host_setup_completion_requires_exact_readback_and_preserves_pending_state() {
        let db = crate::db::Db::mem();
        let expected = HostRecord {
            id: "docker".into(),
            ssh: "".into(),
            dk: 1,
            ln: 1,
            ci: 1,
            gb: 50,
            raw: 0,
            on: 1,
            t0: 1,
            no: String::new(),
            cpu: 0,
        };
        let saved = save_host_config(&db, expected.clone()).unwrap();

        db.0.lock()
            .unwrap()
            .execute_batch(
                "create trigger ignore_host_up before insert on kv when new.k='up:docker'
             begin select raise(ignore); end;",
            )
            .unwrap();
        assert!(complete_host_setup(&db, &saved).is_err());
        assert!(host_setup_exists(&db.0.lock().unwrap(), "docker").unwrap());
        assert!(!host_readiness_exists(&db.0.lock().unwrap(), "docker").unwrap());
        db.0.lock()
            .unwrap()
            .execute_batch("drop trigger ignore_host_up")
            .unwrap();

        db.0.lock()
            .unwrap()
            .execute_batch(
                "create trigger mutate_host_after_up after insert on kv when new.k='up:docker'
             begin update hs set cpu=1 where id='docker'; end;",
            )
            .unwrap();
        assert!(complete_host_setup(&db, &saved).is_err());
        assert_eq!(db.n("select cpu from hs where id='docker'", pa![]), 0);
        assert!(host_setup_exists(&db.0.lock().unwrap(), "docker").unwrap());
        assert!(!host_readiness_exists(&db.0.lock().unwrap(), "docker").unwrap());
        db.0.lock()
            .unwrap()
            .execute_batch("drop trigger mutate_host_after_up")
            .unwrap();

        db.0.lock()
            .unwrap()
            .execute_batch(
                "create trigger mutate_readiness_after_setup_clear after delete on kv
                 when old.k='host_setup:docker'
                 begin update kv set v='false' where k='up:docker'; end;",
            )
            .unwrap();
        assert!(complete_host_setup(&db, &saved).is_err());
        assert!(host_setup_exists(&db.0.lock().unwrap(), "docker").unwrap());
        assert!(!host_readiness_exists(&db.0.lock().unwrap(), "docker").unwrap());
        db.0.lock()
            .unwrap()
            .execute_batch("drop trigger mutate_readiness_after_setup_clear")
            .unwrap();

        complete_host_setup(&db, &saved).unwrap();
        assert!(!host_setup_exists(&db.0.lock().unwrap(), "docker").unwrap());
        assert!(host_readiness_matches(&db.0.lock().unwrap(), "docker", true).unwrap());
    }

    #[tokio::test]
    async fn unconfirmed_host_setup_exposes_restart_recovery_state() {
        let root =
            std::env::temp_dir().join(format!("apollo-host-uncertain-{}", rand::random::<u64>()));
        let db = crate::db::Db::mem();
        db.0.lock()
            .unwrap()
            .execute_batch(
                "insert into hs(id,ssh,dk,ln,ci,gb,raw,on_,t0,no,cpu)
                 values('worker','',0,1,1,50,1,1,1,'',0);",
            )
            .unwrap();
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            root.clone(),
            47304,
            "apollo-office".into(),
        ));
        let mut guard = HostSetupGuard::claim(&a, "worker").unwrap();
        guard.retain_after_unconfirmed_recovery();
        drop(guard);

        let status = cfg(&a)["hosts"][0].clone();
        assert_eq!(status["setup_pending"], false);
        assert_eq!(status["setup_uncertain"], true);
        assert!(!crate::pipe::admit(&a, "o/r", "worker", 1));
        assert!(a.host_setup.lock().unwrap().contains("worker"));
        let retry = post_host(
            &a,
            json!({
                "op":"set", "id":"worker", "ssh":"", "dk":false, "raw":true,
                "ln":1, "ci":1, "gb":50, "on":true, "no":"", "cpu":0
            }),
        )
        .await;
        assert_eq!(retry.status(), StatusCode::CONFLICT);
        let remove = post_host(&a, json!({"op":"del", "id":"worker"})).await;
        assert_eq!(remove.status(), StatusCode::CONFLICT);
        assert_eq!(host_config(&a, "worker")["id"], "worker");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn host_route_verifies_persistence_before_ensure_and_removal() {
        let root =
            std::env::temp_dir().join(format!("apollo-host-persistence-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&root).unwrap();
        let cleanup = crate::test_support::TempDirGuard::new(root.clone());
        let db = crate::db::Db::mem();
        db.0.lock()
            .unwrap()
            .execute_batch(
                "insert into hs(id,ssh,dk,ln,ci,gb,raw,on_,t0,no,cpu)
                 values('worker','',0,1,1,50,1,1,1,'',0);",
            )
            .unwrap();
        db.ks("up:worker", &json!(true));
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            root.clone(),
            47302,
            "apollo-office".into(),
        ));
        let work = root.join("work");
        let original = host_config(&a, "worker");
        let set_worker = || {
            json!({
                "op":"set", "id":"worker", "ssh":"", "dk":false, "raw":true,
                "ln":2, "ci":3, "gb":80, "on":true, "no":"owner/repo", "cpu":4
            })
        };

        a.db.0
            .lock()
            .unwrap()
            .execute_batch(
                "create trigger ignore_host_update before update on hs when old.id='worker'
                 begin select raise(ignore); end;",
            )
            .unwrap();
        assert_eq!(
            post_host(&a, set_worker()).await.status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(host_config(&a, "worker"), original);
        assert_eq!(a.db.kg("up:worker"), json!(true));
        assert!(!work.exists());
        a.db.0
            .lock()
            .unwrap()
            .execute_batch("drop trigger ignore_host_update")
            .unwrap();

        a.db.0
            .lock()
            .unwrap()
            .execute_batch(
                "create trigger mutate_host_after_update after update on hs when new.id='worker'
                 begin update hs set cpu=99 where id=new.id; end;",
            )
            .unwrap();
        assert_eq!(
            post_host(&a, set_worker()).await.status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(host_config(&a, "worker"), original);
        assert_eq!(a.db.kg("up:worker"), json!(true));
        assert!(!work.exists());
        a.db.0
            .lock()
            .unwrap()
            .execute_batch("drop trigger mutate_host_after_update")
            .unwrap();

        a.db.0
            .lock()
            .unwrap()
            .execute_batch(
                "create trigger ignore_host_readiness_delete before delete on kv
                 when old.k='up:worker' begin select raise(ignore); end;",
            )
            .unwrap();
        assert_eq!(
            post_host(&a, set_worker()).await.status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(host_config(&a, "worker"), original);
        assert_eq!(a.db.kg("up:worker"), json!(true));
        assert!(!work.exists());
        a.db.0
            .lock()
            .unwrap()
            .execute_batch("drop trigger ignore_host_readiness_delete")
            .unwrap();

        a.db.0
            .lock()
            .unwrap()
            .execute_batch(
                "create trigger ignore_host_insert before insert on hs when new.id='new-worker'
                 begin select raise(ignore); end;",
            )
            .unwrap();
        assert_eq!(
            post_host(
                &a,
                json!({
                    "op":"add", "id":"new-worker", "ssh":"", "dk":false,
                    "raw":true, "on":true
                }),
            )
            .await
            .status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(
            a.db.n("select count(*) from hs where id='new-worker'", pa![]),
            0
        );
        assert!(!work.exists());
        a.db.0
            .lock()
            .unwrap()
            .execute_batch("drop trigger ignore_host_insert")
            .unwrap();

        std::fs::write(&work, "not a directory").unwrap();
        let failed_setup = post_host(&a, set_worker()).await;
        assert_eq!(failed_setup.status(), StatusCode::OK);
        let failed_body = to_bytes(failed_setup.into_body(), 4096).await.unwrap();
        let failed_value: Value = serde_json::from_slice(&failed_body).unwrap();
        assert_eq!(failed_value["ok"], false);
        assert!(host_setup_pending(&a, "worker"));
        assert!(a.host_setup.lock().unwrap().is_empty());
        assert!(a.db.kg("up:worker").is_null());
        std::fs::remove_file(&work).unwrap();

        let success = post_host(&a, set_worker()).await;
        assert_eq!(success.status(), StatusCode::OK);
        let bytes = to_bytes(success.into_body(), 4096).await.unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["ok"], true);
        assert_eq!(host_config(&a, "worker")["ln"], 2);
        assert_eq!(host_config(&a, "worker")["cpu"], 4);
        assert_eq!(host_config(&a, "worker")["t0"], 1);
        assert!(a.db.kg("up:worker").is_null());
        assert!(!host_setup_pending(&a, "worker"));
        assert!(work.is_dir());

        a.db.0
            .lock()
            .unwrap()
            .execute_batch(
                "insert into hs(id,ssh,dk,ln,ci,gb,raw,on_,t0,no,cpu)
                 values('delete-me','',0,1,1,50,1,1,2,'',0);",
            )
            .unwrap();
        a.db.ks("up:delete-me", &json!(true));
        a.db.ks("host_setup:delete-me", &json!({"pending": true}));
        a.db.0
            .lock()
            .unwrap()
            .execute_batch(
                "create trigger ignore_host_delete before delete on hs when old.id='delete-me'
                 begin select raise(ignore); end;",
            )
            .unwrap();
        assert_eq!(
            post_host(&a, json!({"op":"del","id":"delete-me"}))
                .await
                .status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(
            a.db.n("select count(*) from hs where id='delete-me'", pa![]),
            1
        );
        assert_eq!(a.db.kg("up:delete-me"), json!(true));
        assert!(host_setup_pending(&a, "delete-me"));
        a.db.0
            .lock()
            .unwrap()
            .execute_batch("drop trigger ignore_host_delete")
            .unwrap();

        assert_eq!(
            post_host(&a, json!({"op":"del","id":"delete-me"}))
                .await
                .status(),
            StatusCode::OK
        );
        assert_eq!(
            a.db.n("select count(*) from hs where id='delete-me'", pa![]),
            0
        );
        assert!(a.db.kg("up:delete-me").is_null());
        assert!(!host_setup_pending(&a, "delete-me"));
        assert_eq!(
            post_host(&a, json!({"op":"del","id":"delete-me"}))
                .await
                .status(),
            StatusCode::OK
        );

        std::mem::drop(a);
        cleanup.cleanup().unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pending_host_setup_survives_reopen_and_can_be_retried() {
        let root =
            std::env::temp_dir().join(format!("apollo-host-reopen-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&root).unwrap();
        let cleanup = crate::test_support::TempDirGuard::new(root.clone());
        let database = root.join("office.db");
        let db = crate::db::Db::open(&database).unwrap();
        db.0.lock()
            .unwrap()
            .execute_batch(
                "insert into hs(id,ssh,dk,ln,ci,gb,raw,on_,t0,no,cpu)
                 values('worker','',0,1,1,50,1,1,1,'',0);
                 insert into rp(full,ci,on_) values('o/r','true',1);",
            )
            .unwrap();
        let job = db.jnew(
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
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            root.clone(),
            47303,
            "apollo-office".into(),
        ));
        let work = root.join("work");
        std::fs::write(&work, "not a directory").unwrap();
        let set_worker = || {
            json!({
                "op":"set", "id":"worker", "ssh":"", "dk":false, "raw":true,
                "ln":2, "ci":3, "gb":80, "on":true, "no":"owner/repo", "cpu":4
            })
        };

        let failed = post_host(&a, set_worker()).await;
        assert_eq!(failed.status(), StatusCode::OK);
        let failed_body = to_bytes(failed.into_body(), 4096).await.unwrap();
        let failed_value: Value = serde_json::from_slice(&failed_body).unwrap();
        assert_eq!(failed_value["ok"], false);
        assert!(host_setup_pending(&a, "worker"));
        assert!(a.host_setup.lock().unwrap().is_empty());
        assert!(!crate::pipe::admit(&a, "o/r", "worker", job));
        assert_eq!(cfg(&a)["hosts"][0]["setup_pending"], true);
        drop(a);

        std::fs::remove_file(&work).unwrap();
        let reopened = crate::db::Db::open(&database).unwrap();
        let b = std::sync::Arc::new(crate::app::App::new(
            reopened,
            root.clone(),
            47303,
            "apollo-office".into(),
        ));
        assert!(host_setup_pending(&b, "worker"));
        let status = cfg(&b)["hosts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|host| host["id"] == "worker")
            .unwrap()
            .clone();
        assert_eq!(status["setup_pending"], true);
        assert!(!crate::pipe::admit(&b, "o/r", "worker", job));

        let retry = post_host(&b, set_worker()).await;
        assert_eq!(retry.status(), StatusCode::OK);
        let retry_body = to_bytes(retry.into_body(), 4096).await.unwrap();
        let retry_value: Value = serde_json::from_slice(&retry_body).unwrap();
        assert_eq!(retry_value["ok"], true);
        assert!(!host_setup_pending(&b, "worker"));
        assert!(work.is_dir());
        let ready = cfg(&b)["hosts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|host| host["id"] == "worker")
            .unwrap()
            .clone();
        assert_eq!(ready["setup_pending"], false);
        assert!(crate::pipe::admit(&b, "o/r", "worker", job));
        drop(b);
        cleanup.cleanup().unwrap();
    }

    #[test]
    fn legacy_merged_followups_keep_reported_bug_provenance() {
        let legacy = json!({
            "id": 1,
            "repo": "o/r",
            "num": 0,
            "kind": "fix",
            "d": {
                "title": "follow-up",
                "body": "verified request",
                "after": 17,
                "source_comments": ["review-comment-1"]
            }
        });
        assert_eq!(work_class(&legacy), "reported_bug");
        assert_eq!(
            external_job_source(&legacy),
            json!("merged PR o/r comments")
        );

        let current = json!({
            "id": 2,
            "repo": "o/r",
            "num": 0,
            "kind": "fix",
            "d": {
                "title": "follow-up",
                "body": "verified request",
                "after": 17,
                "source_comments": ["review-comment-1"],
                "ext": {"src": "merged PR o/r comments"}
            }
        });
        assert_eq!(work_class(&current), "reported_bug");
        assert_eq!(
            external_job_source(&current),
            json!("merged PR o/r comments")
        );

        let malformed = json!({
            "id": 3,
            "repo": "o/r",
            "num": 0,
            "kind": "fix",
            "d": {"title":"follow-up", "body":"verified", "ext":{}}
        });
        assert_eq!(work_class(&malformed), "discovered_bug");
        assert_eq!(external_job_source(&malformed), Value::Null);

        let padded_source = json!({
            "id": 4,
            "repo": "o/r",
            "num": 0,
            "kind": "fix",
            "d": {
                "title": "follow-up",
                "body": "verified request",
                "after": 17,
                "source_comments": ["review-comment-1"],
                "ext": {"src": " merged PR o/r comments "}
            }
        });
        assert_eq!(work_class(&padded_source), "discovered_bug");
        assert_eq!(external_job_source(&padded_source), Value::Null);

        let db = crate::db::Db::mem();
        for (job, expected) in [
            (&legacy, "reported_bug"),
            (&current, "reported_bug"),
            (&malformed, "discovered_bug"),
            (&padded_source, "discovered_bug"),
        ] {
            db.run(
                "insert into jobs(repo,num,kind,st,d) values('o/r',0,'fix','vet',?)",
                pa![job["d"].to_string()],
            );
            let work_class = db.one(
                &format!("select {WORK_CLASS_SQL} as class from jobs order by id desc limit 1"),
                pa![],
            );
            assert_eq!(work_class.unwrap()["class"], expected);
        }
    }

    #[test]
    fn work_class_sql_matches_rust_for_typed_flags_and_invalid_data() {
        let db = crate::db::Db::mem();
        let cases = [
            ("numeric opt", 1_i64, json!({"opt": 1}), "issue_bug"),
            ("numeric feat", 1_i64, json!({"feat": 1}), "issue_bug"),
            ("boolean opt", 1_i64, json!({"opt": true}), "optimization"),
            ("boolean feat", 1_i64, json!({"feat": true}), "feature"),
            ("array data", 0_i64, json!([]), "discovered_bug"),
        ];

        for (label, number, data, expected) in cases {
            let id = db.run(
                "insert into jobs(repo,num,kind,st,d) values('o/r',?,'fix','vet',?)",
                pa![number, data.to_string()],
            );
            let job = db.one("select * from jobs where id=?", pa![id]).unwrap();
            let detail_class = work_class(&job);
            let list_class = db.one(
                &format!("select {WORK_CLASS_SQL} as class from jobs where id=?"),
                pa![id],
            );
            assert_eq!(detail_class, expected, "Rust detail class for {label}");
            assert_eq!(
                list_class.unwrap()["class"],
                expected,
                "list/history SQL class for {label}"
            );
        }

        let id = db.run(
            "insert into jobs(repo,num,kind,st,d) values('o/r',0,'fix','vet',?)",
            pa!["not-json"],
        );
        let job = db.one("select * from jobs where id=?", pa![id]).unwrap();
        assert_eq!(work_class(&job), "discovered_bug");
        let list_class = db.one(
            &format!("select {WORK_CLASS_SQL} as class from jobs where id=?"),
            pa![id],
        );
        assert_eq!(list_class.unwrap()["class"], "discovered_bug");
    }

    #[test]
    fn steward_state_reports_full_totals_even_when_pr_preview_is_limited() {
        let db = crate::db::Db::mem();
        db.run(
            "insert into rp(full,on_) values('o/large',1),('o/legacy',1)",
            pa![],
        );
        let large_prs: Vec<Value> = (1..=60)
            .map(|number| json!({"number":number,"state":"draft","priority":8}))
            .collect();
        db.ks(
            "steward:o/large",
            &json!({
                "summary":{
                    "total":112,"blocked":108,"review_requested":1,"ci_failed":2,
                    "draft":4,"overlap":3,
                    "states":{"draft":4,"conflito":1,"duplicado_possivel":2,"sobreposicao":1,
                        "ci_falhou":2,"ci_pendente":80,"revisao_pendente":18,"revisao_final_necessaria":4}
                },
                "prs":large_prs
            }),
        );
        db.ks(
            "steward:o/legacy",
            &json!({"summary":{"total":2},"prs":[{"state":"conflito"},{"state":"draft"}]}),
        );
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "x".into(),
        ));

        let state = pr_steward_state(&a);
        assert_eq!(state["total"], 114);
        assert_eq!(state["blocked"], 110);
        assert_eq!(state["states"]["draft"], 5);
        assert_eq!(state["states"]["ci_pendente"], 80);
        assert_eq!(state["states"]["conflito"], 2);
        assert_eq!(state["prs"].as_array().unwrap().len(), 40);
        assert_eq!(state["repos"][0]["total"], 112);
        assert_eq!(state["repos"][0]["states"]["revisao_pendente"], 18);
    }

    #[test]
    fn state_exposes_staged_route_and_only_checkpoint_summaries() {
        let db = crate::db::Db::mem();
        db.ks(
            "set",
            &json!({
                "staged_tdd": true,
                "staged_repos": ["o/r"],
                "md": {"fixer": "ollama:qwen3:8b", "reviewer": "cc:opus"}
            }),
        );
        db.run(
            "insert into rp(full,on_) values(?,1)",
            pa!["o/r".to_string()],
        );
        db.jnew("o/r", 1, "fix", "bug", "", "fix", "", json!({
            "staged_red": {"stage": "committed", "test_commit": "red-sha", "test_cmd": "private command"},
            "staged_green": {"commit": "green-sha", "js": {"private": "result"}}
        }), None, 0.0);
        db.run(
            "insert into jobs(id,repo,num,kind,title,url,st,t1) values(?,?,?,?,?,?,?,?)",
            pa![
                99,
                "o/r".to_string(),
                2,
                "fix".to_string(),
                "recent done".to_string(),
                "".to_string(),
                "done".to_string(),
                now()
            ],
        );
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "x".into(),
        ));

        let snapshot = state(&a);
        assert_eq!(snapshot["tdd"]["active"], true);
        assert_eq!(snapshot["tdd"]["primary"], "ollama:qwen3:8b");
        assert_eq!(snapshot["tdd"]["reviewer"], "cc:opus");
        assert_eq!(snapshot["q"][0]["red_stage"], "committed");
        assert_eq!(snapshot["q"][0]["red_commit"], "red-sha");
        assert_eq!(snapshot["q"][0]["green_commit"], "green-sha");
        assert_eq!(snapshot["rp"][0]["repo"], "o/r");
        assert_eq!(snapshot["done24"], 1);
        assert_eq!(snapshot["done24ByRepo"][0]["n"], 1);
        assert_eq!(snapshot["byRepo"][0]["repo"], "o/r");
        assert!(!snapshot.to_string().contains("private command"));
        assert!(!snapshot.to_string().contains("private result"));
    }

    #[test]
    fn history_cleanup_preserves_active_dependencies_and_rolls_back() {
        let db = crate::db::Db::mem();
        db.0.lock().unwrap().execute_batch(
            "insert into jobs(id,repo,st,pr) values(1,'o/r','done',1),(2,'o/r','ready',null),(3,'o/r','done',3);
             insert into prs(repo,num,st) values('o/r',1,'merged');
             insert into job_dependencies(job,prerequisite) values(2,1);
             insert into job_schedule(job) values(1),(2),(3);
             create trigger fail_history before delete on job_schedule begin select raise(abort,'injected'); end;",
        ).unwrap();
        assert!(clear_job_history(&db).is_err());
        assert_eq!(db.n("select count(*) from jobs", pa![]), 3);
        db.0.lock()
            .unwrap()
            .execute_batch("drop trigger fail_history")
            .unwrap();
        clear_job_history(&db).unwrap();
        assert_eq!(db.n("select count(*) from jobs", pa![]), 2);
        assert_eq!(db.n("select count(*) from job_schedule", pa![]), 2);
        assert!(db.schedule_eligible(2, "o/r", now()).unwrap());
        db.run("update jobs set st='done' where id=2", pa![]);
        clear_job_history(&db).unwrap();
        assert_eq!(db.n("select count(*) from jobs", pa![]), 0);
        assert_eq!(db.n("select count(*) from job_dependencies", pa![]), 0);
        assert_eq!(db.n("select count(*) from job_schedule", pa![]), 0);
    }

    #[test]
    fn history_cleanup_preserves_receipt_job_evidence() {
        let root =
            std::env::temp_dir().join(format!("apollo-history-receipts-{}", rand::random::<u64>()));
        std::fs::create_dir(&root).unwrap();
        let cleanup = crate::test_support::TempDirGuard::new(root.clone());
        let database = root.join("office.db");
        let writer = crate::db::Db::open(&database).unwrap();
        let reader = crate::db::Db::open(&database).unwrap();
        writer
            .0
            .lock()
            .unwrap()
            .execute_batch(
                "insert into rp(full) values('o/r');
                 insert into jobs(id,repo,st) values(1,'o/r','done'),(2,'o/r','drop');
                 insert into job_schedule(job) values(1),(2);",
            )
            .unwrap();
        let receipt = writer
            .reserve_provider_usage(
                Some(1),
                "o/r".into(),
                "guard".into(),
                "anthropic:fixture".into(),
                false,
            )
            .unwrap();
        let before = writer.try_all("select * from cost", pa![]).unwrap();
        assert!(clear_job_history(&reader).is_err());
        assert_eq!(reader.try_all("select * from cost", pa![]).unwrap(), before);
        assert_eq!(reader.n("select count(*) from jobs", pa![]), 2);
        assert_eq!(reader.n("select count(*) from job_schedule", pa![]), 2);
        writer
            .finish_provider_usage(&receipt, [1, 0, 0, 0], Some(0.0), true)
            .unwrap();

        // Simulate an unresolved or malformed receipt without changing real usage.
        for (state, complete) in [("uncertain", 0), ("settled", 0)] {
            writer.run(
                "update cost set state=?,usage_complete=?",
                pa![state.to_string(), complete],
            );
            let before = writer.try_all("select * from cost", pa![]).unwrap();
            assert!(clear_job_history(&reader).is_err());
            assert_eq!(reader.try_all("select * from cost", pa![]).unwrap(), before);
            assert_eq!(reader.n("select count(*) from jobs", pa![]), 2);
            assert_eq!(reader.n("select count(*) from job_schedule", pa![]), 2);
        }
        writer.run("update cost set usage_complete=1", pa![]);
        writer.run(
            "create trigger inject_pending after delete on jobs when old.id=1 begin insert into cost(job,state,usage_complete) values(old.id,'uncertain',0); end",
            pa![],
        );
        let before = writer.try_all("select * from cost", pa![]).unwrap();
        assert!(clear_job_history(&reader).is_err());
        assert_eq!(reader.try_all("select * from cost", pa![]).unwrap(), before);
        assert_eq!(reader.n("select count(*) from jobs", pa![]), 2);
        writer.run("drop trigger inject_pending", pa![]);
        clear_job_history(&reader).unwrap();
        assert_eq!(writer.n("select count(*) from jobs", pa![]), 0);
        assert_eq!(writer.n("select count(*) from job_schedule", pa![]), 0);
        assert_eq!(writer.try_all("select * from cost", pa![]).unwrap(), before);
        drop(reader);
        drop(writer);
        cleanup.cleanup().unwrap();
    }

    #[tokio::test]
    async fn history_cleanup_rolls_back_if_orphan_quarantine_delete_is_ignored() {
        let db = crate::db::Db::mem();
        db.0.lock()
            .unwrap()
            .execute_batch(
                "insert into jobs(id,repo,st,pr) values(1,'o/r','done',1);
             insert into vet_ready_intent_quarantine(job,reason,payload,record_key,quarantined_at)
               values(999,'fixture','{}','[]',1);
             create trigger ignore_history_quarantine before delete on vet_ready_intent_quarantine
               when old.job=999 begin select raise(ignore); end;",
            )
            .unwrap();
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "x".into(),
        ));
        let request = || {
            api(
                &a,
                &Method::POST,
                "/api/danger",
                "",
                json!({"op":"history"}),
            )
        };

        assert_eq!(request().await.status(), StatusCode::CONFLICT);
        assert_eq!(a.db.n("select count(*) from jobs where id=1", pa![]), 1);
        assert_eq!(
            a.db.n(
                "select count(*) from vet_ready_intent_quarantine where job=999",
                pa![]
            ),
            1
        );
        assert_eq!(
            a.db.n(
                "select count(*) from ev where m like 'job history cleared%'",
                pa![]
            ),
            0
        );

        a.db.0
            .lock()
            .unwrap()
            .execute_batch("drop trigger ignore_history_quarantine")
            .unwrap();
        assert_eq!(request().await.status(), StatusCode::OK);
        assert_eq!(a.db.n("select count(*) from jobs where id=1", pa![]), 0);
        assert_eq!(
            a.db.n(
                "select count(*) from vet_ready_intent_quarantine where job=999",
                pa![]
            ),
            0
        );
        assert_eq!(
            a.db.n(
                "select count(*) from ev where m like 'job history cleared%'",
                pa![]
            ),
            1
        );
    }

    #[test]
    fn history_cleanup_rolls_back_and_recovers_for_ignored_delete_targets() {
        let cases = [
            (
                "eligible jobs",
                "insert into jobs(id,repo,st,pr) values(1,'o/r','done',1);",
                "create trigger ignore_history before delete on jobs when old.id=1 begin select raise(ignore); end;",
                "select count(*) from jobs where id=1",
            ),
            (
                "orphan schedules",
                r#"insert into jobs(id,repo,st,pr) values(1,'o/r','done',1);
                   insert into job_schedule(job) values(999);"#,
                r#"create trigger ignore_history before delete on job_schedule
                   when old.job=999 begin select raise(ignore); end;"#,
                "select count(*) from job_schedule where job=999",
            ),
            (
                "orphan dependencies",
                r#"insert into jobs(id,repo,st,pr) values(1,'o/r','done',1);
                   insert into job_dependencies(job,prerequisite) values(999,1);"#,
                r#"create trigger ignore_history before delete on job_dependencies
                   when old.job=999 begin select raise(ignore); end;"#,
                "select count(*) from job_dependencies where job=999",
            ),
            (
                "quarantine records",
                r#"insert into jobs(id,repo,st,pr) values(1,'o/r','done',1);
                   insert into vet_ready_intent_quarantine(job,reason,payload,record_key,quarantined_at)
                   values(999,'fixture','{}','[]',1);"#,
                r#"create trigger ignore_history before delete on vet_ready_intent_quarantine
                   when old.job=999 begin select raise(ignore); end;"#,
                "select count(*) from vet_ready_intent_quarantine where job=999",
            ),
            (
                "Vet intents",
                r#"insert into jobs(id,repo,st,pr) values(1,'o/r','ready',1);
                   insert into vet_ready_intents(
                     job,repo,kind,num,source_title,source_url,source_why,source_d,source_prio,
                     source_t0,source_t1,title,why,data,prio,flow_target,message,created_at
                   ) values(
                     1,'o/r','fix',1,'source','https://example.test/1','','{}',0,1,1,
                     'title','','{}',0,'flow','message',1
                   );"#,
                r#"create trigger ignore_history before delete on vet_ready_intents
                   when old.job=1 begin select raise(ignore); end;"#,
                "select count(*) from vet_ready_intents where job=1",
            ),
            (
                "fix attempts",
                r#"insert into jobs(id,repo,st,pr) values(1,'o/r','done',1);
                   insert into fix_attempts(id,job,attempt,model,started)
                   values(99,999,1,'fixture',1);"#,
                r#"create trigger ignore_history before delete on fix_attempts
                   when old.id=99 begin select raise(ignore); end;"#,
                "select count(*) from fix_attempts where id=99",
            ),
            (
                "lesson exposures",
                r#"insert into jobs(id,repo,st,pr) values(1,'o/r','done',1);
                   insert into kv(k,v) values('lesson_exposure:99:999:1','{}');"#,
                r#"create trigger ignore_history before delete on kv
                   when old.k='lesson_exposure:99:999:1' begin select raise(ignore); end;"#,
                "select count(*) from kv where k='lesson_exposure:99:999:1'",
            ),
            (
                "events",
                r#"insert into jobs(id,repo,st,pr) values(1,'o/r','done',1);
                   insert into ev(id,t,w,m,j) values(99,1,'fixture','fixture',null);"#,
                r#"create trigger ignore_history before delete on ev
                   when old.id=99 begin select raise(ignore); end;"#,
                "select count(*) from ev where id=99",
            ),
        ];

        for (name, setup_sql, trigger_sql, remaining_sql) in cases {
            let db = crate::db::Db::mem();
            {
                let c = db.0.lock().unwrap();
                c.execute_batch(setup_sql).unwrap();
                c.execute_batch(trigger_sql).unwrap();
            }
            assert!(clear_job_history(&db).is_err(), "{name}");
            assert_eq!(db.n(remaining_sql, pa![]), 1, "{name}");
            db.0.lock()
                .unwrap()
                .execute_batch("drop trigger ignore_history")
                .unwrap();
            clear_job_history(&db).unwrap();
            assert_eq!(db.n(remaining_sql, pa![]), 0, "{name}");
        }
    }

    #[test]
    fn history_cleanup_rejects_triggers_that_recreate_deleted_targets() {
        let cases = [
            (
                "terminal job",
                "insert into jobs(id,repo,st,pr) values(1,'o/r','done',1);",
                r#"create trigger restore_history_job after delete on jobs when old.id=1
                   begin insert into jobs(id,repo,st,pr) values(old.id,old.repo,'ready',old.pr); end;"#,
                "select count(*) from jobs where id=1 and st='done'",
                "select count(*) from jobs where id=1",
            ),
            (
                "orphan schedule",
                r#"insert into jobs(id,repo,st,pr) values(1,'o/r','done',1);
                   insert into job_schedule(job) values(999);"#,
                r#"create trigger restore_history_schedule after delete on job_schedule when old.job=999
                   begin
                     insert into jobs(id,repo,st,pr) values(old.job,'o/r','ready',null);
                     insert into job_schedule(job) values(old.job);
                   end;"#,
                "select count(*) from job_schedule where job=999",
                "select count(*) from job_schedule where job=999",
            ),
            (
                "attempt moved to active job",
                r#"insert into jobs(id,repo,st,pr) values(1,'o/r','done',1),(2,'o/r','ready',2);
                   insert into fix_attempts(id,job,attempt,model,started)
                   values(99,1,1,'fixture',1);"#,
                r#"create trigger move_history_attempt after delete on jobs when old.id=1
                   begin update fix_attempts set job=2 where id=99; end;"#,
                "select count(*) from fix_attempts where id=99 and job=1",
                "select count(*) from fix_attempts where id=99",
            ),
            (
                "exposure reattributed by trigger",
                r#"insert into jobs(id,repo,st,pr) values(2,'o/r','ready',2);
                   insert into fix_attempts(id,job,attempt,model,started)
                   values(99,999,1,'fixture',1),(100,2,1,'fixture',1);
                   insert into kv(k,v) values('lesson_exposure:99:999:1','{}');"#,
                r#"create trigger move_history_exposure after delete on fix_attempts when old.id=99
                   begin
                     update kv set rowid=rowid+10000,k='lesson_exposure:100:2:1'
                     where k='lesson_exposure:99:999:1';
                   end;"#,
                "select count(*) from kv where k='lesson_exposure:99:999:1'",
                "select count(*) from kv where k in ('lesson_exposure:99:999:1','lesson_exposure:100:2:1')",
            ),
        ];

        for (name, setup_sql, trigger_sql, rollback_sql, remaining_sql) in cases {
            let db = crate::db::Db::mem();
            {
                let c = db.0.lock().unwrap();
                c.execute_batch(setup_sql).unwrap();
                c.execute_batch(trigger_sql).unwrap();
            }
            assert!(clear_job_history(&db).is_err(), "{name}");
            assert_eq!(db.n(rollback_sql, pa![]), 1, "{name} rollback");
            if name == "orphan schedule" {
                assert_eq!(db.n("select count(*) from jobs where id=999", pa![]), 0);
            }
            if name == "exposure reattributed by trigger" {
                assert_eq!(
                    db.n(
                        "select count(*) from kv where k='lesson_exposure:100:2:1'",
                        pa![]
                    ),
                    0
                );
            }
            db.0.lock()
                .unwrap()
                .execute_batch(
                    "drop trigger if exists restore_history_job;
                     drop trigger if exists restore_history_schedule;
                     drop trigger if exists move_history_attempt;
                     drop trigger if exists move_history_exposure;",
                )
                .unwrap();
            clear_job_history(&db).unwrap();
            assert_eq!(db.n(remaining_sql, pa![]), 0, "{name} recovery");
        }
    }

    #[test]
    fn history_cleanup_preserves_jobs_with_unknown_dependent_state() {
        let db = crate::db::Db::mem();
        db.0.lock()
            .unwrap()
            .execute_batch(
                "insert into jobs(id,repo,st,pr) values(1,'o/r','done',1),(2,'o/r',null,2);
             insert into job_dependencies(job,prerequisite) values(2,1);",
            )
            .unwrap();

        clear_job_history(&db).unwrap();

        assert_eq!(db.n("select count(*) from jobs", pa![]), 2);
    }

    #[test]
    fn owner_cancellation_and_repository_removal_preserve_publication_intents() {
        let db = crate::db::Db::mem();
        db.run("insert into rp(full) values('o/r')", pa![]);
        for (id, key) in [
            (1, "fork_intent"),
            (2, "fix_push_intent"),
            (3, "local_rewrite_intent"),
        ] {
            let mut data = json!({"ap":true});
            data[key] = json!({"uncertain":true});
            db.run(
                "insert into jobs(id,repo,kind,st,d) values(?,'o/r','fix','ready',?)",
                pa![id, data.to_string()],
            );
            owner_job_transition(&db, id, false, false, &json!({})).unwrap();
            assert_eq!(db.jg(id).unwrap().st, "ready");
            assert_eq!(db.jg(id).unwrap().d, data);
            assert_eq!(db.kg(&format!("kill:{id}")), true);
            assert!(remove_repository(&db, "o/r").is_err());
        }
        assert_eq!(db.n("select count(*) from rp where full='o/r'", pa![]), 1);
    }

    #[test]
    fn repository_removal_is_atomic_and_cancels_parked_jobs() {
        let db = crate::db::Db::mem();
        db.0.lock().unwrap().execute_batch(
            "insert into rp(full) values('o/r'),('other/r');
             insert into jobs(repo,st) values('o/r','ready'),('o/r','park'),('other/r','ready');
             create trigger fail_drop before update of st on jobs begin select raise(abort,'injected'); end;",
        ).unwrap();
        assert!(remove_repository(&db, "o/r").is_err());
        assert_eq!(db.n("select count(*) from rp", pa![]), 2);
        assert_eq!(db.n("select count(*) from jobs where st='drop'", pa![]), 0);
        db.0.lock()
            .unwrap()
            .execute_batch("drop trigger fail_drop")
            .unwrap();
        remove_repository(&db, "o/r").unwrap();
        assert_eq!(db.n("select count(*) from rp where full='o/r'", pa![]), 0);
        assert_eq!(db.n("select count(*) from jobs where st='drop'", pa![]), 2);
        assert_eq!(
            db.n(
                "select count(*) from jobs where repo='other/r' and st='ready'",
                pa![]
            ),
            1
        );
    }

    #[test]
    fn repository_deactivation_serializes_with_vet_admission() {
        let db = crate::db::Db::mem();
        db.run("insert into rp(full,on_) values('o/r',1)", pa![]);
        db.run("insert into jobs(id,repo,st) values(42,'o/r','vet')", pa![]);
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "x".into(),
        ));
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let settings_app = std::sync::Arc::clone(&a);
        let settings = std::thread::spawn(move || {
            with_update_transition(&settings_app, || {
                entered_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                save_repo_settings(&settings_app.db, "o/r", &json!({"on_": false}))
            })
        });
        entered_rx.recv().unwrap();
        assert!(a.update_transition.try_lock().is_err());

        let vet_app = std::sync::Arc::clone(&a);
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let vet = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            crate::wk::admit_vet(&vet_app, 42)
        });
        started_rx.recv().unwrap();
        release_tx.send(()).unwrap();

        assert!(settings.join().unwrap().is_ok());
        assert!(!vet.join().unwrap());
        assert_eq!(a.db.n("select on_ from rp where full='o/r'", pa![]), 0);
        assert!(a.vtk.lock().unwrap().is_empty());
    }

    #[test]
    fn vet_admission_finishes_before_repository_deactivation() {
        let db = crate::db::Db::mem();
        db.run("insert into rp(full,on_) values('o/r',1)", pa![]);
        db.run("insert into jobs(id,repo,st) values(42,'o/r','vet')", pa![]);
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "x".into(),
        ));
        let (admitted_tx, admitted_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let vet_app = std::sync::Arc::clone(&a);
        let vet = std::thread::spawn(move || {
            with_update_transition(&vet_app, || {
                let admitted = crate::wk::admit_vet_locked(&vet_app, 42);
                admitted_tx.send(admitted).unwrap();
                release_rx.recv().unwrap();
                admitted
            })
        });
        assert!(admitted_rx.recv().unwrap());

        let settings_app = std::sync::Arc::clone(&a);
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (saved_tx, saved_rx) = std::sync::mpsc::channel();
        let settings = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            let result = with_update_transition(&settings_app, || {
                save_repo_settings(&settings_app.db, "o/r", &json!({"on_": false}))
            });
            saved_tx.send(result.is_ok()).unwrap();
            result
        });
        started_rx.recv().unwrap();
        assert!(saved_rx
            .recv_timeout(std::time::Duration::from_millis(25))
            .is_err());
        assert!(a.update_transition.try_lock().is_err());

        release_tx.send(()).unwrap();
        assert!(vet.join().unwrap());
        assert!(saved_rx
            .recv_timeout(std::time::Duration::from_secs(1))
            .unwrap());
        assert!(settings.join().unwrap().is_ok());
        assert_eq!(a.db.n("select on_ from rp where full='o/r'", pa![]), 0);
        assert!(a.vtk.lock().unwrap().contains(&42));
    }

    #[tokio::test]
    async fn repository_removal_blocks_reserved_work_and_cancels_queued_submission() {
        let db = crate::db::Db::mem();
        db.run("insert into rp(full) values('o/r'),('other/r')", pa![]);
        db.run(
            "insert into jobs(id,repo,st) values(1,'o/r','ready'),(2,'o/r','vet'),(3,'o/r','submit'),(4,'other/r','ready')",
            pa![],
        );
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "x".into(),
        ));
        let request = || {
            api(
                &a,
                &Method::POST,
                "/api/repo",
                "",
                json!({"op":"del","full":"o/r"}),
            )
        };
        a.lk.lock().unwrap().insert(1);
        assert_eq!(request().await.status(), StatusCode::CONFLICT);
        a.lk.lock().unwrap().clear();
        a.vtk.lock().unwrap().insert(2);
        assert_eq!(request().await.status(), StatusCode::CONFLICT);
        a.vtk.lock().unwrap().clear();
        a.merge_in_progress.lock().unwrap().insert("o/r".into());
        assert_eq!(request().await.status(), StatusCode::CONFLICT);
        a.merge_in_progress.lock().unwrap().clear();
        a.db.run("update jobs set st='fix' where id=1", pa![]);
        assert_eq!(request().await.status(), StatusCode::CONFLICT);
        a.db.run("update jobs set st='ready' where id=1", pa![]);
        a.lk.lock().unwrap().insert(4);
        assert_eq!(request().await.status(), StatusCode::OK);
        assert_eq!(a.db.n("select count(*) from rp where full='o/r'", pa![]), 0);
        assert_eq!(a.db.jg(3).unwrap().st, "drop");
        assert_eq!(a.db.jg(4).unwrap().st, "ready");
    }

    #[test]
    fn owner_transitions_refuse_stale_approval_and_rollback_on_failure() {
        let db = crate::db::Db::mem();
        db.0.lock().unwrap().execute_batch(
            "insert into jobs(id,st,d) values(1,'approve','{\"h\":\"local\"}'),(2,'park','{}'),(3,'fix','{}');
             create trigger fail_owner before update on jobs begin select raise(abort,'injected'); end;",
        ).unwrap();
        assert!(owner_job_transition(&db, 1, true, false, &json!({"pt":"title"})).is_err());
        assert_eq!(db.jg(1).unwrap().st, "approve");
        assert!(owner_job_transition(&db, 2, false, false, &json!({})).is_err());
        assert_eq!(db.jg(2).unwrap().st, "park");
        db.0.lock()
            .unwrap()
            .execute_batch("drop trigger fail_owner")
            .unwrap();
        owner_job_transition(&db, 1, true, false, &json!({"pt":"title"})).unwrap();
        let j = db.jg(1).unwrap();
        assert_eq!(j.st, "submit");
        assert_eq!(j.d["h"], "local");
        assert_eq!(j.d["pt"], "title");
        assert_eq!(j.d["ap"], true);
        assert!(owner_job_transition(&db, 1, true, false, &json!({})).is_err());
        owner_job_transition(&db, 2, false, false, &json!({})).unwrap();
        assert_eq!(db.jg(2).unwrap().st, "drop");
        owner_job_transition(&db, 3, false, false, &json!({})).unwrap();
        assert_eq!(db.kg("kill:3"), json!(true));
        assert!(owner_job_transition(&db, 999, false, false, &json!({})).is_err());
        db.run(
            "insert into jobs(id,st) values(4,'ready'),(5,'approve'),(6,'approve')",
            pa![],
        );
        owner_job_transition(&db, 4, false, true, &json!({})).unwrap();
        assert_eq!(db.jg(4).unwrap().st, "ready");
        assert_eq!(db.kg("kill:4"), true);
        // A worker may still be cleaning the checkout after publishing approval.
        owner_job_transition(&db, 5, true, true, &json!({"pt":"owner title"})).unwrap();
        assert_eq!(db.jg(5).unwrap().st, "submit");
        assert_eq!(db.jg(5).unwrap().d["pt"], "owner title");
        owner_job_transition(&db, 6, false, true, &json!({})).unwrap();
        assert_eq!(db.jg(6).unwrap().st, "drop");
    }

    #[test]
    fn owner_actions_require_exact_persisted_effects() {
        let db = crate::db::Db::mem();
        db.run(
            "insert into jobs(id,st,d) values(1,'approve','{}'),(2,'park','{}'),(3,'fix','{}')",
            vec![],
        );
        for fault in [
            "create trigger owner_fault before update on jobs begin select raise(ignore); end;",
            "create trigger owner_fault after update on jobs begin update jobs set d=old.d,st=old.st where id=new.id; end;",
            "create trigger owner_fault after update on jobs begin delete from jobs where id=new.id; end;",
        ] {
            db.0.lock().unwrap().execute_batch(fault).unwrap();
            assert!(owner_job_transition(&db, 1, true, false, &json!({"pt":"title"})).is_err());
            assert!(owner_job_transition(&db, 2, false, false, &json!({})).is_err());
            assert_eq!(db.jg(1).unwrap().st, "approve");
            assert_eq!(db.jg(1).unwrap().d, json!({}));
            assert_eq!(db.jg(2).unwrap().st, "park");
            db.0.lock()
                .unwrap()
                .execute_batch("drop trigger owner_fault")
                .unwrap();
        }
        for fault in [
            "create trigger owner_fault before insert on kv begin select raise(ignore); end;",
            "create trigger owner_fault after insert on kv begin update kv set v='false' where k=new.k; end;",
            "create trigger owner_fault after insert on kv begin delete from jobs where id=3; end;",
        ] {
            db.0.lock().unwrap().execute_batch(fault).unwrap();
            assert!(owner_job_transition(&db, 3, false, true, &json!({})).is_err());
            assert!(db.kg("kill:3").is_null());
            assert_eq!(db.jg(3).unwrap().st, "fix");
            db.0.lock()
                .unwrap()
                .execute_batch("drop trigger owner_fault")
                .unwrap();
        }
        owner_job_transition(&db, 1, true, false, &json!({"pt":"title"})).unwrap();
        assert_eq!(db.jg(1).unwrap().d["ap"], true);
        owner_job_transition(&db, 2, false, false, &json!({})).unwrap();
        assert_eq!(db.jg(2).unwrap().st, "drop");
        owner_job_transition(&db, 3, false, true, &json!({})).unwrap();
        assert_eq!(db.kg("kill:3"), true);
        owner_job_transition(&db, 3, false, true, &json!({})).unwrap();
        assert_eq!(db.kg("kill:3"), true);
    }

    #[tokio::test]
    async fn agent_hold_is_persisted_before_changing_live_state() {
        let db = crate::db::Db::mem();
        db.ks("hold", &json!({"hunter":true}));
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "x".into(),
        ));
        let request = |w: &str, on: bool| {
            api(
                &a,
                &Method::POST,
                "/api/act",
                "",
                json!({"a":"hold","w":w,"on":on}),
            )
        };
        assert_eq!(
            request("unknown", true).await.status(),
            StatusCode::BAD_REQUEST
        );
        a.db.0
            .lock()
            .unwrap()
            .execute(
                "update kv set v=' {\"hunter\":\"true\"}' where k='hold'",
                [],
            )
            .unwrap();
        assert_eq!(request("fixer", true).await.status(), StatusCode::CONFLICT);
        assert!(!a.lv.lock().unwrap().w["fixer"].hold);
        assert_eq!(a.db.try_kg("hold").unwrap(), Some(json!({"hunter":"true"})));
        a.db.try_ks("hold", &json!({"hunter":true})).unwrap();
        a.db.0.lock().unwrap().execute_batch(
            "create trigger fail_hold before update on kv when old.k='hold' begin select raise(abort,'injected'); end;",
        ).unwrap();
        assert_eq!(request("fixer", true).await.status(), StatusCode::CONFLICT);
        assert!(!a.lv.lock().unwrap().w["fixer"].hold);
        assert_eq!(a.db.kg("hold"), json!({"hunter":true}));
        a.db.0
            .lock()
            .unwrap()
            .execute_batch("drop trigger fail_hold")
            .unwrap();
        a.db.0.lock().unwrap().execute_batch(
            "create trigger ignore_hold before update on kv when old.k='hold' begin select raise(ignore); end;",
        ).unwrap();
        assert_eq!(request("fixer", true).await.status(), StatusCode::CONFLICT);
        assert!(!a.lv.lock().unwrap().w["fixer"].hold);
        assert_eq!(a.db.kg("hold"), json!({"hunter":true}));
        a.db.0
            .lock()
            .unwrap()
            .execute_batch("drop trigger ignore_hold")
            .unwrap();
        assert_eq!(request("fixer", true).await.status(), StatusCode::OK);
        assert!(a.lv.lock().unwrap().w["fixer"].hold);
        assert_eq!(a.db.kg("hold"), json!({"hunter":true,"fixer":true}));
        assert_eq!(request("fixer", false).await.status(), StatusCode::OK);
        assert!(!a.lv.lock().unwrap().w["fixer"].hold);
        assert_eq!(a.db.kg("hold"), json!({"hunter":true,"fixer":false}));

        let empty_db = crate::db::Db::mem();
        let empty_app = std::sync::Arc::new(crate::app::App::new(
            empty_db,
            std::env::temp_dir(),
            1,
            "x".into(),
        ));
        let insert_request = || {
            api(
                &empty_app,
                &Method::POST,
                "/api/act",
                "",
                json!({"a":"hold","w":"vet","on":true}),
            )
        };
        empty_app.db.0.lock().unwrap().execute_batch(
            "create trigger ignore_hold_insert before insert on kv when new.k='hold' begin select raise(ignore); end;",
        ).unwrap();
        assert_eq!(insert_request().await.status(), StatusCode::CONFLICT);
        assert!(!empty_app.lv.lock().unwrap().w["vet"].hold);
        assert_eq!(empty_app.db.try_kg("hold").unwrap(), None);
        empty_app
            .db
            .0
            .lock()
            .unwrap()
            .execute_batch("drop trigger ignore_hold_insert")
            .unwrap();
        assert_eq!(insert_request().await.status(), StatusCode::OK);
        assert!(empty_app.lv.lock().unwrap().w["vet"].hold);
        assert_eq!(empty_app.db.kg("hold"), json!({"vet":true}));
    }

    #[tokio::test]
    async fn office_pause_changes_live_state_only_after_verified_persistence() {
        let db = crate::db::Db::mem();
        db.ks("man", &json!(false));
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "x".into(),
        ));
        let request = |on: Value| {
            api(
                &a,
                &Method::POST,
                "/api/act",
                "",
                json!({"a":"pause","on":on}),
            )
        };
        assert_eq!(
            request(json!("true")).await.status(),
            StatusCode::BAD_REQUEST
        );
        assert!(!a.lv.lock().unwrap().o.man);
        assert_eq!(a.db.kg("man"), json!(false));

        a.db.0.lock().unwrap().execute_batch(
            "create trigger ignore_pause before update on kv when old.k='man' begin select raise(ignore); end;",
        ).unwrap();
        assert_eq!(request(json!(true)).await.status(), StatusCode::CONFLICT);
        assert!(!a.lv.lock().unwrap().o.man);
        assert_eq!(a.db.kg("man"), json!(false));
        a.db.0
            .lock()
            .unwrap()
            .execute_batch("drop trigger ignore_pause")
            .unwrap();

        assert_eq!(request(json!(true)).await.status(), StatusCode::OK);
        assert!(a.lv.lock().unwrap().o.man);
        assert_eq!(a.db.kg("man"), json!(true));
    }

    #[tokio::test]
    async fn reset_hunt_reports_conflict_and_keeps_hold_when_delete_fails() {
        let db = crate::db::Db::mem();
        db.run("insert into rp(full) values('o/r')", pa![]);
        db.ks("hunt-fail:o/r", &json!({"failures":1,"until":0}));
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "x".into(),
        ));
        let request = || {
            api(
                &a,
                &Method::POST,
                "/api/act",
                "",
                json!({"a":"reset-hunt","repo":"o/r"}),
            )
        };
        assert!(!crate::hunt_health::blocked(&a, "o/r"));
        a.db.0.lock().unwrap().execute_batch(
            "create trigger fail_reset_hunt before delete on kv when old.k='hunt-fail:o/r' begin select raise(abort,'injected'); end;",
        ).unwrap();
        assert_eq!(request().await.status(), StatusCode::CONFLICT);
        assert!(crate::hunt_health::blocked(&a, "o/r"));
        assert_eq!(a.db.kg("hunt-fail:o/r")["failures"], 1);
        a.db.0
            .lock()
            .unwrap()
            .execute_batch("drop trigger fail_reset_hunt")
            .unwrap();
        assert!(crate::hunt_health::blocked(&a, "o/r"));
        assert_eq!(request().await.status(), StatusCode::OK);
        assert!(!crate::hunt_health::blocked(&a, "o/r"));
        assert_eq!(crate::hunt_health::status(&a, "o/r")["failures"], 0);
    }

    #[tokio::test]
    async fn settings_reset_preserves_pause_on_failure_and_during_drain() {
        let db = crate::db::Db::mem();
        db.ks("man", &json!(true));
        db.ks("hold", &json!({"fixer":true}));
        db.ks("set", &json!({"hunters":1}));
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "x".into(),
        ));
        let request = || api(&a, &Method::POST, "/api/danger", "", json!({"op":"reset"}));
        a.drain.store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(request().await.status(), StatusCode::CONFLICT);
        a.drain.store(false, std::sync::atomic::Ordering::SeqCst);
        a.db.0.lock().unwrap().execute_batch(
            "create trigger fail_reset before delete on kv when old.k='hold' begin select raise(abort,'injected'); end;",
        ).unwrap();
        assert_eq!(request().await.status(), StatusCode::CONFLICT);
        assert!(a.lv.lock().unwrap().o.man);
        assert_eq!(a.db.kg("man"), json!(true));
        assert_eq!(a.db.kg("hold"), json!({"fixer":true}));
        assert_eq!(a.db.kg("set"), json!({"hunters":1}));
        a.db.0
            .lock()
            .unwrap()
            .execute_batch("drop trigger fail_reset")
            .unwrap();
        a.db.0.lock().unwrap().execute_batch(
            "create trigger ignore_reset before delete on kv when old.k='hold' begin select raise(ignore); end;",
        ).unwrap();
        assert_eq!(request().await.status(), StatusCode::CONFLICT);
        assert!(a.lv.lock().unwrap().o.man);
        assert!(a.lv.lock().unwrap().w["fixer"].hold);
        assert_eq!(
            a.db.n(
                "select count(*) from kv where k in ('set','hold','man')",
                pa![]
            ),
            3
        );
        a.db.0
            .lock()
            .unwrap()
            .execute_batch("drop trigger ignore_reset")
            .unwrap();
        assert_eq!(request().await.status(), StatusCode::OK);
        assert!(!a.lv.lock().unwrap().o.man);
        assert!(!a.lv.lock().unwrap().w.values().any(|w| w.hold));
        assert_eq!(
            a.db.n(
                "select count(*) from kv where k in ('set','hold','man')",
                pa![]
            ),
            0
        );
    }

    #[tokio::test]
    async fn wipe_requires_pause_and_idle_workers() {
        let db = crate::db::Db::mem();
        db.ks("hold", &json!({"fixer":true}));
        db.run("insert into rp(full) values('o/r')", pa![]);
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "x".into(),
        ));
        let request = || {
            api(
                &a,
                &Method::POST,
                "/api/danger",
                "",
                json!({"op":"wipe","sure":"delete"}),
            )
        };
        assert_eq!(request().await.status(), StatusCode::CONFLICT);
        assert!(a.lv.lock().unwrap().w["fixer"].hold);
        let receipt = a
            .db
            .reserve_provider_usage(None, String::new(), "hunter".into(), "codex:".into(), true)
            .unwrap();
        let pause = api(
            &a,
            &Method::POST,
            "/api/act",
            "",
            json!({"a":"pause","on":true}),
        );
        assert_eq!(pause.await.status(), StatusCode::OK);
        a.act.lock().unwrap().insert("o/r local".into());
        assert_eq!(request().await.status(), StatusCode::CONFLICT);
        assert_eq!(a.db.n("select count(*) from rp", pa![]), 1);
        a.act.lock().unwrap().clear();
        let before = a.db.try_all("select * from cost", pa![]).unwrap();
        assert_eq!(request().await.status(), StatusCode::CONFLICT);
        assert_eq!(a.db.try_all("select * from cost", pa![]).unwrap(), before);
        assert_eq!(a.db.n("select count(*) from rp", pa![]), 1);
        assert!(a
            .db
            .reserve_provider_usage(None, String::new(), "guard".into(), "codex:".into(), true)
            .is_err());
        a.db.finish_provider_usage(&receipt, [0; 4], None, true)
            .unwrap();
        assert_eq!(request().await.status(), StatusCode::OK);
        assert_eq!(a.db.n("select count(*) from rp", pa![]), 0);
        assert_eq!(a.db.kg("man"), json!(true));
        assert_eq!(a.db.try_kg("hold").unwrap(), None);
        assert!(a.lv.lock().unwrap().o.man);
        assert!(!a.lv.lock().unwrap().w.values().any(|worker| worker.hold));

        let resume = api(
            &a,
            &Method::POST,
            "/api/act",
            "",
            json!({"a":"pause","on":false}),
        );
        assert_eq!(resume.await.status(), StatusCode::OK);
        assert!(!a.lv.lock().unwrap().o.man);
        assert!(!a.hold("fixer"));
    }

    #[tokio::test]
    async fn wipe_preserves_uncertain_provider_usage_after_reopen() {
        let root =
            std::env::temp_dir().join(format!("apollo-wipe-uncertain-{}", rand::random::<u64>()));
        std::fs::create_dir(&root).unwrap();
        let cleanup = crate::test_support::TempDirGuard::new(root.clone());
        let database = root.join("office.db");
        let db = crate::db::Db::open(&database).unwrap();
        db.run("insert into rp(full) values('o/r')", pa![]);
        db.ks("set", &json!({"tokday":10,"budday":0}));
        let receipt = db
            .reserve_provider_usage(
                None,
                "o/r".into(),
                "guard".into(),
                "anthropic:fixture".into(),
                false,
            )
            .unwrap();
        db.finish_provider_usage(&receipt, [1, 0, 0, 0], None, false)
            .unwrap();
        let before = db.try_all("select * from cost", pa![]).unwrap();
        db.ks("man", &json!(true));
        drop(db);

        let reopened = crate::db::Db::open(&database).unwrap();
        let a = std::sync::Arc::new(crate::app::App::new(reopened, root.clone(), 1, "x".into()));
        assert!(crate::upd::idle(&a));
        assert_eq!(
            api(
                &a,
                &Method::POST,
                "/api/danger",
                "",
                json!({"op":"wipe","sure":"delete"}),
            )
            .await
            .status(),
            StatusCode::CONFLICT
        );
        assert_eq!(a.db.try_all("select * from cost", pa![]).unwrap(), before);
        assert_eq!(a.db.n("select count(*) from rp", pa![]), 1);
        assert_eq!(a.db.kg("set"), json!({"tokday":10,"budday":0}));
        assert_eq!(a.db.kg("man"), json!(true));
        drop(a);
        cleanup.cleanup().unwrap();
    }

    #[test]
    fn wipe_rejects_malformed_receipts_across_connections() {
        let root =
            std::env::temp_dir().join(format!("apollo-wipe-integrity-{}", rand::random::<u64>()));
        std::fs::create_dir(&root).unwrap();
        let cleanup = crate::test_support::TempDirGuard::new(root.clone());
        let database = root.join("office.db");
        let writer = crate::db::Db::open(&database).unwrap();
        let reader = crate::db::Db::open(&database).unwrap();
        writer.run("insert into rp(full) values('o/r')", pa![]);
        writer.run(
            "insert into cost(state,usage_complete,tin) values('settled',0,1)",
            pa![],
        );
        let before = writer.try_all("select * from cost", pa![]).unwrap();
        assert_eq!(before.len(), 1);
        assert!(wipe_office_data(&reader).is_err());
        assert_eq!(reader.try_all("select * from cost", pa![]).unwrap(), before);
        assert_eq!(reader.n("select count(*) from rp", pa![]), 1);

        for value in ["-1", "null"] {
            writer.run(
                &format!("update cost set usage_complete=1,tin={value}"),
                pa![],
            );
            let before = writer.try_all("select * from cost", pa![]).unwrap();
            assert!(wipe_office_data(&reader).is_err());
            assert_eq!(reader.try_all("select * from cost", pa![]).unwrap(), before);
            assert_eq!(reader.n("select count(*) from rp", pa![]), 1);
        }

        // Synthetic fixture correction only; never settle real uncertain usage.
        writer.run("update cost set usage_complete=1,tin=1", pa![]);
        wipe_office_data(&reader).unwrap();
        assert_eq!(writer.n("select count(*) from cost", pa![]), 0);
        assert_eq!(writer.n("select count(*) from rp", pa![]), 0);
        assert_eq!(writer.kg("man"), json!(true));
        drop(reader);
        drop(writer);
        cleanup.cleanup().unwrap();
    }

    #[tokio::test]
    async fn provider_reconciliation_inventory_is_authenticated_bounded_and_read_only() {
        let db = crate::db::Db::mem();
        db.0.lock()
            .unwrap()
            .execute_batch(
                "insert into cost(id,state,usage_complete) values
                (-1,'settled',0),(0,'settled',1),(101,'uncertain',0);
             with recursive n(i) as (select 1 union all select i+1 from n where i<100)
             insert into cost(id,state,usage_complete) select i,'reserved',0 from n;
             update cost set repo=printf('%0600d',1) where id=-1;",
            )
            .unwrap();
        db.run(
            "insert into ses(id,exp) values('fixture',?)",
            pa![now() + 60_000],
        );
        let before = db.try_all("select * from cost order by id", pa![]).unwrap();
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "x".into(),
        ));
        let request = |path: &str, authenticated: bool| {
            let mut builder = Request::builder().uri(path).header("host", "localhost:1");
            if authenticated {
                builder = builder.header("cookie", "ao=fixture");
            }
            h(State(a.clone()), builder.body(Body::empty()).unwrap())
        };
        let path = "/api/provider-reconciliation";
        assert_eq!(
            request(path, false).await.status(),
            StatusCode::UNAUTHORIZED
        );
        let response = request(path, true).await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 262_144).await.unwrap();
        let page: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(page["read_only"], true);
        assert_eq!(page["scope"], "wipe_blocking_receipts");
        assert_eq!(page["rows"].as_array().unwrap().len(), 100);
        assert_eq!(page["rows"][0]["receipt_id"], "-1");
        assert_eq!(page["rows"][0]["reason"], "malformed");
        assert!(page["rows"][0]["repo"].is_null());
        assert_eq!(page["rows"][99]["receipt_id"], "99");
        assert_eq!(page["truncated"], true);
        assert_eq!(page["next_after"], "99");

        let response = request("/api/provider-reconciliation?after=99", true).await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 262_144).await.unwrap();
        let page: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(page["rows"].as_array().unwrap().len(), 2);
        assert_eq!(page["rows"][0]["receipt_id"], "100");
        assert_eq!(page["rows"][0]["reason"], "reserved");
        assert_eq!(page["rows"][1]["receipt_id"], "101");
        assert_eq!(page["rows"][1]["reason"], "uncertain");
        assert_eq!(page["truncated"], false);
        assert!(page["next_after"].is_null());

        let response = request("/api/provider-reconciliation?after=101", true).await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 262_144).await.unwrap();
        let page: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(page["rows"], json!([]));
        assert_eq!(
            request("/api/provider-reconciliation?after=invalid", true)
                .await
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            a.db.try_all("select * from cost order by id", pa![])
                .unwrap(),
            before
        );
        a.db.run("alter table cost rename to unavailable_cost", pa![]);
        assert_eq!(
            request(path, true).await.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[test]
    fn full_wipe_rolls_back_and_does_not_restore_old_coderabbit_history() {
        let db = crate::db::Db::mem();
        db.0.lock().unwrap().execute_batch(
            "insert into rp(full) values('o/r');
             insert into jobs(id,repo,kind,pr,d) values(7,'o/r','review',1,'{\"coderabbit_source\":\"coderabbit\"}');
             insert into jobs(id,repo,num,kind,title,url,st,why,d,prio,t0,t1)
               values(8,'o/r',1,'fix','Issue','url','vet','','{}',0,1,1);
             insert into vet_ready_intents(
               job,repo,kind,num,source_title,source_url,source_why,source_d,
               source_prio,source_t0,source_t1,title,why,data,prio,flow_target,message,created_at
             ) values(8,'o/r','fix',1,'Issue','url','','{}',0,1,1,'Issue','approved','{}',0,'o/r','approved',1);
             insert into vet_ready_intent_quarantine(job,reason,payload,record_key,quarantined_at)
               values(8,'fixture','{}','[]',1);
             insert into coderabbit_requests(repo,number,head,status,requested_at,activation) values('o/r',1,'old','sent',1,1);
             insert into coderabbit_findings(repo,number,comment_id,review_id,head,state,severity,body_hash,activation,job,created_at,updated_at) values('o/r',1,1,1,'old','queued','high','hash',1,7,1,1);
             insert into job_schedule(job) values(7);
             insert into watcher_outbox(id,repo,num,author,body,state,created,updated) values('old','o/r',1,'owner','old','pending',1,1);
             insert into kv(k,v) values('man','true'),('hold','{\"fixer\":true}'),('set','{}');
             create trigger fail_wipe before delete on coderabbit_requests begin select raise(abort,'injected'); end;",
        ).unwrap();
        assert!(wipe_office_data(&db).is_err());
        assert_eq!(db.n("select count(*) from jobs", pa![]), 2);
        assert_eq!(db.n("select count(*) from watcher_outbox", pa![]), 1);
        assert_eq!(db.n("select count(*) from coderabbit_cycles", pa![]), 1);
        assert_eq!(db.n("select count(*) from vet_ready_intents", pa![]), 1);
        assert_eq!(
            db.n("select count(*) from vet_ready_intent_quarantine", pa![]),
            1
        );
        db.0.lock()
            .unwrap()
            .execute_batch("drop trigger fail_wipe")
            .unwrap();
        db.0.lock().unwrap().execute_batch(
            "create trigger ignore_wipe before delete on coderabbit_requests begin select raise(ignore); end;",
        ).unwrap();
        assert!(wipe_office_data(&db).is_err());
        assert_eq!(db.n("select count(*) from jobs", pa![]), 2);
        assert_eq!(db.n("select count(*) from coderabbit_requests", pa![]), 1);
        assert_eq!(db.kg("hold"), json!({"fixer":true}));
        assert_eq!(db.kg("man"), json!(true));
        db.0.lock()
            .unwrap()
            .execute_batch("drop trigger ignore_wipe")
            .unwrap();
        wipe_office_data(&db).unwrap();
        db.run("insert into rp(full) values('o/r')", pa![]);
        for table in [
            "jobs",
            "vet_ready_intents",
            "vet_ready_intent_quarantine",
            "job_schedule",
            "watcher_outbox",
            "coderabbit_requests",
            "coderabbit_findings",
            "coderabbit_cycles",
        ] {
            assert_eq!(db.n(&format!("select count(*) from {table}"), pa![]), 0);
        }
        assert_eq!(db.kg("man"), json!(true));
        assert_eq!(db.n("select count(*) from kv", pa![]), 1);
    }

    #[tokio::test]
    async fn coderabbit_route_reports_busy_without_remote_request() {
        let db = crate::db::Db::mem();
        db.run("insert into rp(full) values('o/r')", pa![]);
        let head = "a".repeat(40);
        db.ks(
            "steward:o/r",
            &json!({"prs":[{"number":1,"head_sha":head}]}),
        );
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "x".into(),
        ));
        let _permits = crate::coderabbit::OBSERVATIONS
            .acquire_many(2)
            .await
            .unwrap();
        let response = api(
            &a,
            &Method::POST,
            "/api/steward/coderabbit",
            "",
            json!({"repo":"o/r","number":1,"head":head}),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["state"], "busy");
        assert_eq!(value["head"], head);
    }

    #[test]
    fn repository_reactivation_starts_new_review_eligibility_window() {
        let db = crate::db::Db::mem();
        db.run(
            "insert into rp(full,on_,coderabbit_review,coderabbit_free_confirmed,coderabbit_review_since) values('o/r',1,1,1,100)",
            pa![],
        );
        save_repo_settings(&db, "o/r", &json!({"on_":false})).unwrap();
        let row = db.one("select * from rp where full='o/r'", pa![]).unwrap();
        assert_eq!(row["coderabbit_review_since"], 100);
        let before = now();
        save_repo_settings(&db, "o/r", &json!({"on_":true})).unwrap();
        let row = db.one("select * from rp where full='o/r'", pa![]).unwrap();
        assert!(row["coderabbit_review_since"].as_i64().unwrap() >= before);
        save_repo_settings(&db, "o/r", &json!({"on_":true})).unwrap();
        let unchanged = db.one("select * from rp where full='o/r'", pa![]).unwrap();
        assert_eq!(
            row["coderabbit_review_since"],
            unchanged["coderabbit_review_since"]
        );
        assert_eq!(row["coderabbit_epoch"], unchanged["coderabbit_epoch"]);
    }

    #[test]
    fn repo_settings_rollback_preserves_activation_and_confirmation() {
        let db = crate::db::Db::mem();
        db.0.lock().unwrap().execute(
            "insert into rp(full,coderabbit_review,coderabbit_free_confirmed,coderabbit_epoch,coderabbit_review_since) values('o/r',1,1,7,100)",
            [],
        ).unwrap();
        db.0.lock().unwrap().execute_batch(
            "create trigger fail_review before update of coderabbit_review on rp begin select raise(abort,'injected'); end;",
        ).unwrap();
        let changes = json!({"coderabbit_free_confirmed":false,"coderabbit_review":false});
        assert!(save_repo_settings(&db, "o/r", &changes).is_err());
        let state = db.one("select * from rp where full='o/r'", pa![]).unwrap();
        assert_eq!(state["coderabbit_free_confirmed"], 1);
        assert_eq!(state["coderabbit_review"], 1);
        assert_eq!(state["coderabbit_epoch"], 7);
        assert_eq!(state["coderabbit_review_since"], 100);
        db.0.lock()
            .unwrap()
            .execute_batch("drop trigger fail_review")
            .unwrap();
        save_repo_settings(&db, "o/r", &changes).unwrap();
        let state = db.one("select * from rp where full='o/r'", pa![]).unwrap();
        assert_eq!(state["coderabbit_free_confirmed"], 0);
        assert_eq!(state["coderabbit_review"], 0);
        assert_eq!(state["coderabbit_epoch"], 9);
    }

    #[test]
    fn repository_language_and_steward_close_are_saved() {
        let db = crate::db::Db::mem();
        db.run("insert into rp(full) values('o/r')", pa![]);
        save_repo_settings(&db, "o/r", &json!({"lang":"pt-PT","steward_close":true})).unwrap();
        let state = db.one("select * from rp where full='o/r'", pa![]).unwrap();
        assert_eq!(state["lang"], "pt-PT");
        assert_eq!(state["steward_close"], 1);
        save_repo_settings(&db, "o/r", &json!({"lang":"invalid","steward_close":false})).unwrap();
        let state = db.one("select * from rp where full='o/r'", pa![]).unwrap();
        assert_eq!(state["lang"], "en");
        assert_eq!(state["steward_close"], 0);
    }

    #[test]
    fn repository_auto_merge_setting_is_configurable_and_exported() {
        let db = crate::db::Db::mem();
        db.run(
            "insert into rp(full) values(?)",
            pa!["owner/repo".to_string()],
        );
        let a = std::sync::Arc::new(crate::app::App::new(
            db.clone(),
            std::env::temp_dir(),
            1,
            "x".into(),
        ));
        assert_eq!(cfg(&a)["repos"][0]["merge"], 1);
        assert_eq!(export(&a)["repos"][0]["merge"], 1);
        db.run(
            "update rp set merge=0 where full=?",
            pa!["owner/repo".to_string()],
        );
        assert_eq!(cfg(&a)["repos"][0]["merge"], 0);
        assert_eq!(export(&a)["repos"][0]["merge"], 0);
    }

    #[test]
    fn report_token_summary_does_not_expose_private_patch_or_review() {
        let db = crate::db::Db::mem();
        let id=db.jnew("o/private",0,"fix","bug","","approve","",json!({"api":1,"df":"PRIVATE_PATCH","proof":{"secret":"PRIVATE_PROOF"},"acceptance_proof":{"ok":true},"last_review":{"verdict":{"ok":true}}}),None,0.0);
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "x".into(),
        ));
        let public = repst(&a, id).unwrap();
        assert_eq!(public["st"], "approve");
        assert!(!public.to_string().contains("PRIVATE_"));
        for field in [
            "diff",
            "proof",
            "result",
            "review",
            "lessons",
            "routing",
            "evidence_summary",
        ] {
            assert!(public.get(field).is_none());
        }
        assert_eq!(repdetail(&a, id).unwrap()["diff"], "PRIVATE_PATCH");
    }

    #[test]
    fn public_queue_labels_bug_optimization_and_feature_origins_without_job_data() {
        let db = crate::db::Db::mem();
        let cases = [
            ("fix", 1, json!({}), "issue_bug"),
            ("fix", 0, json!({}), "discovered_bug"),
            ("fix", 2, json!({"opt":true}), "optimization"),
            ("fix", 3, json!({"feat":true}), "feature"),
            (
                "fix",
                0,
                json!({
                    "title":"reported bug",
                    "body":"reproducible",
                    "ext":{"src":"error-tracker"}
                }),
                "reported_bug",
            ),
            ("hunt", 0, json!({}), "discovered_bug"),
            ("mergecheck", 2, json!({}), "pr_recheck"),
        ];
        let mut ids = Vec::new();
        for (kind, number, details, expected) in cases {
            let id = db.jnew(
                "owner/repo",
                number,
                kind,
                "example work",
                "",
                "ready",
                "",
                details,
                None,
                0.0,
            );
            ids.push((id, expected));
        }
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "x".into(),
        ));
        let public = state(&a);
        for (id, expected) in ids {
            let job = public["q"]
                .as_array()
                .unwrap()
                .iter()
                .find(|job| job["id"] == id)
                .unwrap();
            assert_eq!(job["work_class"], expected);
            assert!(job.get("d").is_none());
            assert!(job.get("ext").is_none());
        }
    }

    #[test]
    fn steward_report_exposes_head_base_and_recheck_diagnostics() {
        let db = crate::db::Db::mem();
        let repo = "owner/repo";
        db.jnew(
            repo,
            7,
            "mergecheck",
            "Revalidar PR",
            "",
            "ready",
            "aguarda worker",
            json!({
                "expected_head":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "expected_base":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
            }),
            Some(42),
            -5.0,
        );
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "x".into(),
        ));
        a.db.ks(
            &format!("steward:{repo}"),
            &json!({"prs":[{
                "number":42,
                "head_sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "base_sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
            }]}),
        );
        a.db.ks(
            &format!("steward:update:{repo}#42"),
            &json!({"status":"updated","head":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","base":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","at":now()}),
        );
        let finished_at = now() - 30_000;
        let done_id = a.db.jnew(
            repo,
            2,
            "mergecheck",
            "Completed recheck",
            "",
            "done",
            "",
            json!({"expected_head":"cccccccccccccccccccccccccccccccccccccccc","expected_base":"dddddddddddddddddddddddddddddddddddddddd"}),
            Some(43),
            -5.0,
        );
        a.db.run(
            "update jobs set t0=?,t1=? where id=?",
            pa![finished_at - 25_000, finished_at, done_id],
        );
        let drop_id = a.db.jnew(
            repo,
            3,
            "mergecheck",
            "Dropped recheck",
            "",
            "drop",
            "",
            json!({"expected_head":"eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee","expected_base":"ffffffffffffffffffffffffffffffffffffffff"}),
            Some(44),
            -5.0,
        );
        a.db.run(
            "update jobs set t0=?,t1=? where id=?",
            pa![finished_at - 40_000, finished_at, drop_id],
        );
        a.db.ks(
            &format!("steward:{repo}"),
            &json!({"prs":[
                {"number":42,"head_sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","base_sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"},
                {"number":43,"head_sha":"cccccccccccccccccccccccccccccccccccccccc","base_sha":"dddddddddddddddddddddddddddddddddddddddd"},
                {"number":44,"head_sha":"eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee","base_sha":"ffffffffffffffffffffffffffffffffffffffff"}
            ]}),
        );
        let report = steward_report(&a, repo);
        assert_eq!(report["queue"]["pending_rechecks"], 1);
        assert_eq!(report["prs"][0]["recheck"]["state"], "ready");
        assert_eq!(report["prs"][0]["recheck"]["matches_head"], true);
        assert_eq!(report["prs"][0]["recheck"]["matches_base"], true);
        assert_eq!(report["prs"][0]["branch_update"]["status"], "updated");
        assert_eq!(report["prs"][1]["recheck"]["age_ms"], 25_000);
        assert_eq!(report["prs"][2]["recheck"]["age_ms"], 40_000);

        let key = format!("steward:update:{repo}#42");
        let blocked_key = format!("steward:update_blocked:{repo}#42");
        let head = "a".repeat(40);
        let base = "b".repeat(40);
        let old = "c".repeat(40);
        let blocked = json!({"status":"blocked","head":head,"base":base,"at":now()});
        for status in ["attempted", "accepted", "uncertain", "error", "blocked"] {
            a.db.ks(
                &key,
                &json!({"status":status,"head":old,"base":base,"at":now()}),
            );
            assert!(steward_report(&a, repo)["prs"][0]["branch_update"].is_null());
        }
        a.db.ks(&blocked_key, &blocked);
        assert_eq!(steward_report(&a, repo)["prs"][0]["branch_update"], blocked);
        let observed =
            json!({"status":"observed","head":old,"base":base,"observed_head":head,"at":now()});
        a.db.ks(&key, &observed);
        assert_eq!(
            steward_report(&a, repo)["prs"][0]["branch_update"],
            observed
        );
        a.db.ks(
            &key,
            &json!({"status":"observed","head":old,"base":base,"observed_head":old}),
        );
        a.db.ks(
            &blocked_key,
            &json!({"status":"blocked","head":old,"base":base}),
        );
        assert!(steward_report(&a, repo)["prs"][0]["branch_update"].is_null());
        assert!(!branch_update_matches_pr(
            &json!({"status":"updated"}),
            &Value::Null,
            &Value::Null
        ));
    }

    #[test]
    fn stale_branch_update_errors_do_not_follow_a_new_pr_head() {
        let head = json!("new-head");
        let base = json!("same-base");
        let error = json!({"status":"error","head":"old-head","base":"same-base"});
        let blocked = json!({"status":"blocked","head":"old-head","base":"same-base"});
        let updated = json!({"status":"updated","head":"old-head","base":"same-base"});
        assert!(!branch_update_matches_pr(&error, &head, &base));
        assert!(!branch_update_matches_pr(&blocked, &head, &base));
        assert!(branch_update_matches_pr(&updated, &head, &base));
    }

    #[test]
    fn trackers() {
        let s = json!({"action": "triggered", "data": {"event": {"title": "TypeError: x is undefined", "culprit": "app/main.js in run", "issue_id": "42", "release": "1.2.0", "exception": {"values": [{"type": "TypeError", "value": "x is undefined", "stacktrace": {"frames": [{"function": "lib", "filename": "node_modules/a.js", "lineno": 1, "in_app": false}, {"function": "run", "filename": "app/main.js", "lineno": 7, "in_app": true}]}}]}, "web_url": "https://sentry.io/i/42"}}});
        let r = trk(&s).unwrap();
        assert_eq!(r["fp"], "sentry:42");
        assert_eq!(r["where"], "app/main.js in run");
        assert!(r["logs"]
            .as_str()
            .unwrap()
            .contains("at run (app/main.js:7)"));
        assert!(!r["logs"].as_str().unwrap().contains("node_modules"));
        assert!(r["body"].as_str().unwrap().contains("Release: 1.2.0"));
        let i = json!({"action": "created", "data": {"issue": {"id": "9", "title": "ZeroDivisionError", "culprit": "calc.py", "permalink": "https://x/9", "metadata": {"type": "ZeroDivisionError", "value": "division by zero", "function": "div", "filename": "calc.py"}}}});
        let r = trk(&i).unwrap();
        assert_eq!(r["fp"], "sentry:9");
        assert!(r["logs"].as_str().unwrap().contains("division by zero"));
        let g = json!({"text": "GlitchTip Alert", "attachments": [{"title": "KeyError: 'id'", "title_link": "https://gt/issues/5", "text": "views.get", "fields": [{"title": "Project", "value": "web"}]}]});
        let r = trk(&g).unwrap();
        assert_eq!(r["src"], "GlitchTip");
        assert_eq!(r["fp"], "gt:https://gt/issues/5");
        assert!(trk(&json!({"data": {}})).is_none());
    }

    #[test]
    fn hint() {
        let r = |md: &str, jobs: i64, mg: i64, usd: f64| json!({"repo": "o/r", "w": "fixer", "md": md, "jobs": jobs, "mg": mg, "usd": usd});
        let h = hints(&[
            r("anthropic:claude-opus-5-5", 6, 3, 6.0),
            r("anthropic:claude-sonnet-5-5", 6, 3, 1.5),
        ]);
        assert_eq!(h.len(), 1);
        assert!(
            h[0].contains("Claude Sonnet 5.5") && h[0].contains("4×"),
            "{}",
            h[0]
        );
        assert!(hints(&[
            r("anthropic:claude-opus-5-5", 6, 5, 6.0),
            r("anthropic:claude-sonnet-5-5", 6, 2, 1.5)
        ])
        .is_empty());
        assert!(hints(&[
            r("anthropic:claude-opus-5-5", 6, 3, 6.0),
            r("anthropic:claude-sonnet-5-5", 4, 3, 1.0)
        ])
        .is_empty());
    }

    #[test]
    fn report_admission_rolls_back_silent_writes_and_enforces_cap() {
        let db = crate::db::Db::mem();
        db.run("insert into rp(full,on_) values('o/r',1)", pa![]);
        let data = json!({"api":1,"ext":{"fp":"event"}});
        for trigger in [
            "create trigger fault before insert on jobs begin select raise(ignore); end",
            "create trigger fault after insert on jobs begin update jobs set d='{}' where id=new.id; end",
            "create trigger fault after insert on jobs begin update rp set on_=0 where full='o/r'; end",
        ] {
            db.0.lock().unwrap().execute_batch(trigger).unwrap();
            assert!(admit_report(&db,"o/r",0,"t","reported",&data).is_err());
            assert_eq!(db.n("select count(*) from jobs",pa![]),0);
            assert_eq!(db.n("select on_ from rp where full='o/r'",pa![]),1);
            db.run("drop trigger fault",pa![]);
        }
        let (id, new) = admit_report(&db, "o/r", 0, "t", "reported", &data).unwrap();
        assert!(new);
        db.0.lock().unwrap().execute_batch(
            "create trigger fault after update on jobs begin update jobs set d=old.d where id=new.id; end"
        ).unwrap();
        assert!(admit_report(&db, "o/r", 0, "t", "reported", &data).is_err());
        assert_eq!(db.jg(id).unwrap().d, data);
        db.run("drop trigger fault", pa![]);
        for issue in 1..20 {
            assert!(
                admit_report(&db, "o/r", issue, "t", "reported", &json!({"api":1}))
                    .unwrap()
                    .1
            );
        }
        assert_eq!(
            admit_report(&db, "o/r", 20, "t", "reported", &json!({"api":1}))
                .unwrap_err()
                .0,
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(
            admit_report(&db, "o/r", 0, "t", "reported", &data).unwrap(),
            (id, false)
        );
        assert_eq!(db.jg(id).unwrap().d["ext"]["n"], 2);
        assert_eq!(db.n("select count(*) from jobs", pa![]), 20);
    }

    #[test]
    fn report_dedup_rejects_mutated_identity_and_invalid_counters() {
        let db = crate::db::Db::mem();
        db.run("insert into rp(full,on_) values('o/r',1)", pa![]);
        let data = json!({"api":1,"ext":{"fp":"event"}});
        let (id, _) = admit_report(&db, "o/r", 0, "t", "reported", &data).unwrap();
        for trigger in [
            "create trigger fault after update on jobs begin update jobs set st='review' where id=new.id; end",
            "create trigger fault after update on jobs begin update jobs set t1=-1 where id=new.id; end",
            "create trigger fault after update on jobs begin update jobs set num=7 where id=new.id; end",
            "create trigger fault after update on jobs begin update jobs set kind='review' where id=new.id; end",
            "create trigger fault after update on jobs begin update jobs set t0=-1 where id=new.id; end",
            "create trigger fault after update on jobs begin update jobs set pr=7 where id=new.id; end",
        ] {
            db.0.lock().unwrap().execute_batch(trigger).unwrap();
            let before = db.one("select * from jobs where id=?", pa![id]).unwrap();
            assert_eq!(
                admit_report(&db, "o/r", 0, "t", "reported", &data).unwrap_err().0,
                StatusCode::CONFLICT
            );
            assert_eq!(db.one("select * from jobs where id=?", pa![id]).unwrap(), before);
            db.run("drop trigger fault", pa![]);
        }
        for counter in [
            json!(0),
            json!(-1),
            json!("2"),
            Value::Null,
            json!(i64::MAX),
        ] {
            let malformed = json!({"api":1,"ext":{"fp":"event","n":counter}});
            db.run(
                "update jobs set d=? where id=?",
                pa![malformed.to_string(), id],
            );
            assert_eq!(
                admit_report(&db, "o/r", 0, "t", "reported", &data)
                    .unwrap_err()
                    .0,
                StatusCode::CONFLICT
            );
            assert_eq!(db.jg(id).unwrap().d, malformed);
        }
        db.run("update jobs set d=? where id=?", pa![data.to_string(), id]);
        assert_eq!(
            admit_report(&db, "o/r", 0, "t", "reported", &data).unwrap(),
            (id, false)
        );
        assert_eq!(db.jg(id).unwrap().d["ext"]["n"], 2);
    }

    #[test]
    fn report_admission_serializes_independent_connections() {
        let path =
            std::env::temp_dir().join(format!("apollo-report-race-{}", rand::random::<u64>()));
        std::fs::create_dir(&path).unwrap();
        let file = path.join("state.db");
        let db = crate::db::Db::open(&file).unwrap();
        db.run("insert into rp(full,on_) values('o/r',1)", pa![]);
        let data = json!({"api":1});
        for issue in 1..20 {
            admit_report(&db, "o/r", issue, "t", "reported", &data).unwrap();
        }
        let left = crate::db::Db::open(&file).unwrap();
        let right = crate::db::Db::open(&file).unwrap();
        right
            .0
            .lock()
            .unwrap()
            .busy_timeout(std::time::Duration::ZERO)
            .unwrap();
        {
            let mut connection = left.0.lock().unwrap();
            let tx = connection
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .unwrap();
            assert_eq!(
                admit_report(&right, "o/r", 20, "t", "reported", &data)
                    .unwrap_err()
                    .0,
                StatusCode::SERVICE_UNAVAILABLE
            );
            tx.rollback().unwrap();
        }
        assert_eq!(db.n("select count(*) from jobs", pa![]), 19);
        right
            .0
            .lock()
            .unwrap()
            .busy_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        let barrier = std::sync::Barrier::new(2);
        let (a, b) = std::thread::scope(|scope| {
            let first = scope.spawn(|| {
                barrier.wait();
                admit_report(&left, "o/r", 20, "t", "reported", &data)
            });
            let second = scope.spawn(|| {
                barrier.wait();
                admit_report(&right, "o/r", 21, "t", "reported", &data)
            });
            (first.join().unwrap(), second.join().unwrap())
        });
        let rejected = match (a, b) {
            (Ok((_, true)), Err(error)) | (Err(error), Ok((_, true))) => error,
            other => panic!("expected exactly one new report and one rejection: {other:?}"),
        };
        assert_eq!(rejected.0, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(db.n("select count(*) from jobs", pa![]), 20);
        std::mem::drop(left);
        std::mem::drop(right);
        std::mem::drop(db);
        let reopened = crate::db::Db::open(&file).unwrap();
        assert_eq!(reopened.n("select count(*) from jobs", pa![]), 20);
        std::mem::drop(reopened);
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn dedup() {
        let db = crate::db::Db::mem();
        db.run("insert into rp(full,on_) values('o/r',1)", pa![]);
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            1,
            "x".into(),
        ));
        let b = json!({"repo": "o/r", "title": "t", "body": "b", "fp": "sentry:1"});
        let x = rep(&a, &b).unwrap();
        let y = rep(&a, &b).unwrap();
        assert_eq!(x["id"], y["id"]);
        assert_eq!(y["new"], false);
        assert_eq!(a.db.jg(x["id"].as_i64().unwrap()).unwrap().d["ext"]["n"], 2);
        let z = rep(
            &a,
            &json!({"repo": "o/r", "title": "t", "body": "b", "fp": "sentry:2"}),
        )
        .unwrap();
        assert_ne!(x["id"], z["id"]);
    }

    #[test]
    fn configuration_import_rolls_back_settings_repositories_and_hosts() {
        let a = std::sync::Arc::new(crate::app::App::new(
            crate::db::Db::mem(),
            std::env::temp_dir(),
            47302,
            "apollo-office".into(),
        ));
        a.db.ks("set", &json!({"hunters":1}));
        a.db.0.lock().unwrap().execute_batch(
            "create trigger fail_import before insert on hs begin select raise(abort,'injected'); end;",
        ).unwrap();
        let backup = json!({
            "apollo_office": "0.10.0",
            "set": {"hunters":4,"wh":{"on":true,"from":"08:00","to":"18:00"}},
            "repos": [{"full":"owner/repo","coderabbit_review":1,"coderabbit_free_confirmed":1}],
            "hosts": [{"id":"worker1"}]
        });
        assert!(import(&a, &backup).is_err());
        assert_eq!(a.db.kg("set"), json!({"hunters":1}));
        assert_eq!(a.db.n("select count(*) from rp", pa![]), 0);
        assert_eq!(a.db.n("select count(*) from hs", pa![]), 0);
        a.db.0
            .lock()
            .unwrap()
            .execute_batch("drop trigger fail_import")
            .unwrap();
        import(&a, &backup).unwrap();
        assert_eq!(a.db.kg("set")["hunters"], 4);
        assert_eq!(a.db.kg("set")["wh"]["from"], "08:00");
        assert_eq!(a.db.n("select count(*) from rp", pa![]), 1);
        assert_eq!(a.db.n("select count(*) from hs where on_=0", pa![]), 1);
        assert_eq!(
            a.db.n(
                "select coderabbit_review + coderabbit_free_confirmed from rp",
                pa![]
            ),
            0
        );
    }

    #[test]
    fn import_skips_non_string_pull_request_language() {
        let a = std::sync::Arc::new(crate::app::App::new(
            crate::db::Db::mem(),
            std::env::temp_dir(),
            47302,
            "apollo-office".into(),
        ));
        import(
            &a,
            &json!({
                "apollo_office": "0.10.0",
                "set": {},
                "repos": [{"full": "owner/repo", "lang": 1}],
                "hosts": []
            }),
        )
        .unwrap();
        let row =
            a.db.one(
                "select lang from rp where full=?",
                pa!["owner/repo".to_string()],
            )
            .unwrap();
        assert_eq!(row["lang"], "en");
    }

    #[test]
    fn pull_request_language_has_a_strict_fallback() {
        assert_eq!(pr_lang("pt-PT"), "pt-PT");
        for invalid in ["", "pt", "pt-BR", "en-US", "../pt-PT"] {
            assert_eq!(pr_lang(invalid), "en");
        }
    }

    #[test]
    fn lesson_metrics_distinguish_missing_exposure_and_completed_first_attempts() {
        let db = crate::db::Db::mem();
        let at = now() - 1000;
        for (id, outcome, gate) in [
            (1, "accepted", ""),
            (2, "rejected", "review"),
            (3, "failed", "verification"),
            (4, "accepted", ""),
        ] {
            let job = db.jnew(
                "o/r",
                id,
                "fix",
                "test",
                "",
                "done",
                "",
                json!({}),
                None,
                0.0,
            );
            db.run(
                "insert into fix_attempts(id,job,attempt,model,started,finished,outcome,gate) values(?,?,?,?,?,?,?,?)",
                pa![id,job,if id==4 {2} else {1}, "cc:sonnet".to_string(),at,at+1,outcome.to_string(),gate.to_string()],
            );
            if id != 3 {
                db.ks(
                    &format!("lesson_exposure:{id}:{job}:{at}"),
                    &json!({"included":id==1}),
                );
            }
        }
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            47304,
            "apollo-office".into(),
        ));
        for (id, started, finished) in [(5, at, at - 1), (6, at, at + 86_400_000), (7, at, at + 1)]
        {
            let job = a.db.jnew(
                "o/r",
                id,
                "fix",
                "invalid sample",
                "",
                "done",
                "",
                json!({}),
                None,
                0.0,
            );
            a.db.run(
                "insert into fix_attempts(id,job,attempt,model,started,finished,outcome) values(?,?,1,'cc:sonnet',?,?,'accepted')",
                pa![id,job,started,finished],
            );
            if id == 7 {
                a.db.run(
                    "insert into fix_attempts(job,attempt,model,started,finished,outcome) values(?,1,'cc:sonnet',?,?,'rejected')",
                    pa![job,started,finished],
                );
            }
        }
        let report = costs(&a);
        let rows = report["lesson_exposure_metrics"].as_array().unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0]["exposure"], "included");
        assert_eq!(rows[0]["accepted"], 1);
        assert_eq!(rows[1]["exposure"], "not_included");
        assert_eq!(rows[1]["review_rejections"], 1);
        assert_eq!(rows[2]["exposure"], "unknown");
        assert_eq!(rows[2]["verification_failures"], 1);
        assert!(rows.iter().all(|r| r["samples"] == 1));
    }

    #[test]
    fn only_prs_merged_into_the_default_branch_count_as_integrated_fixes() {
        let db = crate::db::Db::mem();
        let make_fix = |num| {
            db.jnew(
                "o/r",
                num,
                "fix",
                "correction",
                "",
                "done",
                "",
                json!({}),
                None,
                0.0,
            )
        };
        let open = make_fix(42);
        let release_branch = make_fix(43);
        let main = make_fix(44);
        db.jset(open, &[("pr", json!(200))]);
        db.jset(release_branch, &[("pr", json!(201))]);
        db.jset(main, &[("pr", json!(202))]);
        db.run(
            "insert into prs(repo,num,st,title,t0,d) values('o/r',200,'open','Open PR',1,'{\"base\":\"main\",\"default_branch\":\"main\"}'),('o/r',201,'merged','Release PR',1,'{\"base\":\"release/1.0\",\"default_branch\":\"main\"}'),('o/r',202,'merged','Main PR',1,'{\"base\":\"main\",\"default_branch\":\"main\"}')",
            pa![],
        );
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            47303,
            "apollo-office".into(),
        ));
        let observed = state(&a);
        assert_eq!(observed["delivery"]["published_fixes"], 3);
        assert_eq!(observed["delivery"]["open_fixes"], 1);
        assert_eq!(observed["delivery"]["merged_fixes"], 1);
    }

    #[tokio::test]
    async fn token_rotation_and_revocation_fail_closed() {
        let a = std::sync::Arc::new(crate::app::App::new(
            crate::db::Db::mem(),
            std::env::temp_dir(),
            47302,
            "apollo-office".into(),
        ));
        let old = "ao_old_fixture_token_for_regression";
        let new = "ao_new_fixture_token_for_regression";
        let mut headers = HeaderMap::new();
        headers.insert("authorization", format!("Bearer {old}").parse().unwrap());
        a.db.ks("api", &json!({"h":th(old),"t0":1}));
        assert!(tok_ok(&a, &headers));
        assert!(a.db.kg("api")["last"].is_i64());
        a.db.ks("api", &json!({"h":th(new),"t0":2}));
        assert!(!tok_ok(&a, &headers));
        assert_eq!(a.db.kg("api")["h"], th(new));
        headers.insert("authorization", format!("Bearer {new}").parse().unwrap());
        a.db.0.lock().unwrap().execute_batch(
            "create trigger fail_token_update before update on kv when old.k='api' begin select raise(abort,'injected'); end;
             create trigger fail_token_delete before delete on kv when old.k='api' begin select raise(abort,'injected'); end;",
        ).unwrap();
        assert!(!tok_ok(&a, &headers));
        assert_eq!(
            api(&a, &Method::POST, "/api/apitok", "", json!({"op":"new"}))
                .await
                .status(),
            StatusCode::CONFLICT
        );
        assert_eq!(
            api(&a, &Method::POST, "/api/apitok", "", json!({"op":"off"}))
                .await
                .status(),
            StatusCode::CONFLICT
        );
        assert_eq!(a.db.kg("api")["h"], th(new));
        a.db.0
            .lock()
            .unwrap()
            .execute_batch("drop trigger fail_token_update; drop trigger fail_token_delete;")
            .unwrap();
        assert!(tok_ok(&a, &headers));
        assert_eq!(
            api(&a, &Method::POST, "/api/apitok", "", json!({"op":"off"}))
                .await
                .status(),
            StatusCode::OK
        );
        assert!(!tok_ok(&a, &headers));
        assert!(a.db.kg("api").is_null());
    }

    #[test]
    fn login_link_redemption_is_atomic_and_single_use() {
        let db = crate::db::Db::mem();
        let code = link_new(&db).unwrap();
        db.0.lock().unwrap().execute_batch(
            "create trigger fail_session before insert on ses begin select raise(abort,'injected'); end;",
        ).unwrap();
        assert!(redeem_login_link(&db, &code).is_err());
        assert_eq!(db.n("select count(*) from lnk", pa![]), 1);
        assert_eq!(db.n("select count(*) from ses", pa![]), 0);
        db.0.lock()
            .unwrap()
            .execute_batch("drop trigger fail_session")
            .unwrap();
        let session = redeem_login_link(&db, &code).unwrap().unwrap();
        assert_eq!(session.len(), 64);
        assert!(redeem_login_link(&db, &code).unwrap().is_none());
        assert_eq!(db.n("select count(*) from ses", pa![]), 1);
        let expired = link_new(&db).unwrap();
        db.run("update lnk set exp=0", pa![]);
        assert!(redeem_login_link(&db, &expired).unwrap().is_none());
        db.0.lock().unwrap().execute_batch(
            "create trigger fail_link before insert on lnk begin select raise(abort,'injected'); end;",
        ).unwrap();
        assert!(link_new(&db).is_err());
        assert_eq!(db.n("select count(*) from lnk", pa![]), 1);
    }

    #[test]
    fn google_callback_decodes_encoded_authorization_code() {
        assert_eq!(query_value("code=a%2Fb%2Bc%3D&state=123", "code"), "a/b+c=");
        assert_eq!(query_value("code=a+b&state=x%252Fy", "code"), "a b");
        assert_eq!(query_value("code=a&code=b&state=x", "code"), "a");
        assert_eq!(query_value("error=access_denied", "code"), "");
        assert_eq!(
            query_value("other_code=malicious&code=safe", "code"),
            "safe"
        );
        assert_eq!(query_value("state=s%2Bt%3D", "state"), "s+t=");
    }
}
