use rusqlite::{params_from_iter, types::ValueRef, Connection, OptionalExtension, ToSql};
use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::{json, Map, Value};
use std::path::Path;
use std::sync::{Arc, Mutex};

const ISSUE_FULL_RECONCILIATION_MS: i64 = 15 * 60 * 1000;

#[derive(Clone)]
pub struct Db(pub Arc<Mutex<Connection>>);

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ProviderUsageReceipt {
    pub(crate) attempt: String,
    pub(crate) at: i64,
    pub(crate) day: String,
    pub(crate) job: Option<i64>,
    pub(crate) repo: String,
    pub(crate) worker: String,
    pub(crate) model: String,
    pub(crate) subscription: bool,
    codex_background: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct DailyBudgetLimits {
    pub(crate) token_limit: i64,
    pub(crate) usd_limit: f64,
}

pub struct RetryObservation {
    pub job: Job,
    raw_data: String,
    updated_at: i64,
}

impl RetryObservation {
    // Read-only compare-and-swap token for guarded recovery transitions.
    pub(crate) fn version(&self) -> (&str, i64) {
        (&self.raw_data, self.updated_at)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum HunterFinding {
    Queued,
    Duplicate,
    Revoked,
}

pub enum ProviderAdmission {
    Ready,
    Probe(String),
    Blocked,
}

#[derive(Clone, Copy)]
enum ProviderProbeResolution {
    Healthy,
    Unhealthy,
    Released,
}

/// Ownership of one persisted analysis attempt. Dropping it leaves the
/// retry deadline intact. A crash leaves the ticket for startup recovery.
pub struct ReviewAttempt {
    db: Db,
    repo: String,
    number: i64,
    ticket: String,
    base_sha: Option<String>,
}

impl ReviewAttempt {
    fn matches(
        &self,
        tx: &rusqlite::Transaction<'_>,
        db: &Db,
        repo: &str,
        number: i64,
        updated: &str,
        head: &str,
    ) -> rusqlite::Result<bool> {
        if !Arc::ptr_eq(&self.db.0, &db.0) || self.repo != repo || self.number != number {
            return Ok(false);
        }
        if let Some(base) = &self.base_sha {
            if !Db::review_base_matches(tx, repo, number, base)? {
                return Ok(false);
            }
        }
        tx.query_row(
            "select exists(select 1 from watcher_retry where repo=? and num=? and head=? and snapshot=? and analysis_ticket=?)",
            rusqlite::params![repo, number, head, updated, self.ticket],
            |row| row.get(0),
        )
    }

    fn release_ticket(&self) -> rusqlite::Result<()> {
        let mut c = self.db.0.lock().unwrap();
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "update watcher_retry set analysis_ticket=null where repo=? and num=? and analysis_ticket=?",
            rusqlite::params![self.repo, self.number, self.ticket],
        )?;
        let retained: bool = tx.query_row(
            "select exists(select 1 from watcher_retry where repo=? and num=? and analysis_ticket=?)",
            rusqlite::params![self.repo, self.number, self.ticket],
            |row| row.get(0),
        )?;
        if retained {
            return Err(rusqlite::Error::InvalidQuery);
        }
        tx.commit()
    }

    pub(crate) fn release(mut self) -> rusqlite::Result<()> {
        self.release_ticket()?;
        self.ticket.clear();
        Ok(())
    }
}

impl Drop for ReviewAttempt {
    fn drop(&mut self) {
        if self.ticket.is_empty() {
            return;
        }
        if let Err(error) = self.release_ticket() {
            eprintln!("watcher attempt release failed; restart recovery required: {error}");
        }
    }
}

const SCH: &str = "
create table if not exists kv(k text primary key, v text);
create table if not exists ses(id text primary key, exp int);
create table if not exists lnk(c text primary key, exp int);
create table if not exists rp(id integer primary key, full text unique, iss int default 1, hunt int default 0, ci text default '', setup text default '', rules text default '', mode text default 'ask', merge int default 1, maxo int default 3, maxd int default 5, ai int default 1, on_ int default 1, t0 int, coderabbit_review int default 0, coderabbit_repair int default 0, coderabbit_epoch int default 0, coderabbit_review_since int default 0, coderabbit_free_confirmed int default 0);
create table if not exists hs(id text primary key, ssh text default '', dk int default 0, ln int default 1, ci int default 1, gb int default 50, raw int default 0, on_ int default 1, t0 int);
create table if not exists jobs(id integer primary key autoincrement, repo text, num int, kind text default 'fix', title text, url text, st text, why text default '', d text default '{}', pr int, prio real default 0, t0 int, t1 int);
create index if not exists jobs_st on jobs(st);
create table if not exists ci_pr_budget(repo text not null, number integer not null check(number>0), job integer not null, charged integer not null check(typeof(charged)='integer' and charged between 0 and 3), primary key(repo,number,job));
create table if not exists job_schedule(job integer primary key, manual_priority integer check(manual_priority between 0 and 3), retry_after integer not null default 0, retry_reason text not null default '', admitted_at integer not null default 0);
create table if not exists job_dependencies(job integer not null, prerequisite integer not null, primary key(job,prerequisite), check(job<>prerequisite));
create index if not exists job_dependencies_prerequisite on job_dependencies(prerequisite);
create index if not exists jobs_issue_latest on jobs(repo, num, kind, id desc);
create table if not exists ev(id integer primary key, t int, w text, m text, j int);
create table if not exists prs(repo text, num int, st text, title text, url text, upd text, merged text, d text default '{}', t0 int, primary key(repo, num));
create table if not exists github_issues(repo text not null, num int not null, title text not null, url text not null, author text default '', updated text default '', labels text default '[]', assignees text default '[]', seen_at int not null default 0, is_open int not null default 1, skip_reason text default '', primary key(repo, num));
create index if not exists github_issues_open on github_issues(repo,is_open,updated);
create table if not exists tok(day text, w text, tin int default 0, tout int default 0, primary key(day, w));
create table if not exists seen(repo text, num int, upd text, primary key(repo, num));
create table if not exists cm(id text primary key, t int);
create table if not exists watcher_inbox(repo text not null,num integer not null,head text not null,comment_id text not null,snapshot text not null,state text not null check(state in ('received','done','superseded')),received_at integer not null,updated_at integer not null,primary key(repo,num,head,comment_id));
create table if not exists watcher_retry(repo text not null,num integer not null,head text not null,snapshot text not null,attempts integer not null,next_attempt_at integer not null,analysis_ticket text,primary key(repo,num));
create index if not exists watcher_inbox_pending on watcher_inbox(repo,num,state,updated_at);
create table if not exists watcher_outbox(id text primary key, repo text not null, num int not null, author text not null, body text not null, state text not null check(state in ('pending','uncertain','sent','cancelled')), created int not null, updated int not null);
create index if not exists watcher_outbox_pending on watcher_outbox(state,updated);
create index if not exists watcher_outbox_pr on watcher_outbox(repo,num,created);
create table if not exists cost(id integer primary key, t int, day text, job int, repo text default '', w text, md text, sub int default 0, tin int default 0, tcw int default 0, tcr int default 0, tout int default 0, usd real, attempt text, state text not null default 'settled' check(state in ('reserved','settled','uncertain')), usage_complete int not null default 1 check(usage_complete in (0,1)), codex_background int check(codex_background in (0,1)));
create index if not exists cost_day on cost(day);
create index if not exists cost_job on cost(job);
create table if not exists fix_attempts(id integer primary key, job int not null, attempt int not null, model text not null, started int not null, finished int, elapsed_ms int, outcome text not null default 'running', gate text not null default '');
create index if not exists fix_attempts_started on fix_attempts(started);
create index if not exists fix_attempts_job on fix_attempts(job, attempt);
create table if not exists coderabbit_requests(repo text not null, number int not null, head text not null, status text not null, requested_at int not null, activation int not null, comment_id int, error text default '', primary key(repo,number,head));
create index if not exists coderabbit_requests_recent on coderabbit_requests(requested_at,status);
create table if not exists coderabbit_findings(repo text not null, number int not null, comment_id int not null, review_id int not null, head text not null, state text not null, severity text not null, body_hash text not null, activation int not null, job int, created_at int not null, updated_at int not null, guard_ticket text, primary key(repo,number,comment_id,head));
create index if not exists coderabbit_findings_pr on coderabbit_findings(repo,number,head,state);
create table if not exists coderabbit_cycles(repo text not null, number integer not null, cycles integer not null check(cycles>=0), primary key(repo,number));
";

const SCHEMA_VERSION: i64 = 16;

pub(crate) type CiMarkerRow = (String, String, String);

pub(crate) fn invalidate_gate_ci(data: &mut Value) {
    for key in ["ci_tree", "ci_verified_at", "ci_evidence"] {
        data[key] = Value::Null;
    }
    data["known"] = json!([]);
}

pub(crate) fn valid_git_sha(sha: &str) -> bool {
    sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit())
}

// Version 0 includes legacy installations with any subset of these columns.
// Inspect the schema rather than swallowing every ALTER TABLE error.
const LEGACY_COLUMNS: &[(&str, &str, &str)] = &[
    ("rp", "on_", "alter table rp add column on_ int default 0"),
    ("rp", "nm", "alter table rp add column nm int default 1"),
    ("hs", "no", "alter table hs add column no text default ''"),
    ("hs", "cpu", "alter table hs add column cpu int default 0"),
    ("rp", "bud", "alter table rp add column bud real default 0"),
    ("rp", "feat", "alter table rp add column feat int default 0"),
    ("rp", "skl", "alter table rp add column skl text default ''"),
    (
        "rp",
        "tests",
        "alter table rp add column tests text default ''",
    ),
    (
        "rp",
        "tcmd",
        "alter table rp add column tcmd text default ''",
    ),
    (
        "rp",
        "green",
        "alter table rp add column green text default ''",
    ),
    (
        "rp",
        "lang",
        "alter table rp add column lang text default 'en'",
    ),
    // Keep all existing opt-in permissions. Missing columns default to OFF.
    (
        "rp",
        "auto_merge",
        "alter table rp add column auto_merge int default 0",
    ),
    (
        "rp",
        "steward_repair",
        "alter table rp add column steward_repair int default 0",
    ),
    (
        "rp",
        "steward_activation",
        "alter table rp add column steward_activation text not null default ''",
    ),
    (
        "rp",
        "recovery_activation",
        "alter table rp add column recovery_activation text not null default ''",
    ),
    (
        "rp",
        "local_merge",
        "alter table rp add column local_merge int default 0",
    ),
    (
        "rp",
        "merge_activation",
        "alter table rp add column merge_activation text not null default ''",
    ),
    (
        "rp",
        "steward_close",
        "alter table rp add column steward_close int default 0",
    ),
    (
        "rp",
        "coderabbit_review",
        "alter table rp add column coderabbit_review int default 0",
    ),
    (
        "rp",
        "coderabbit_repair",
        "alter table rp add column coderabbit_repair int default 0",
    ),
    (
        "rp",
        "coderabbit_epoch",
        "alter table rp add column coderabbit_epoch int default 0",
    ),
    (
        "rp",
        "coderabbit_review_since",
        "alter table rp add column coderabbit_review_since int default 0",
    ),
    (
        "rp",
        "coderabbit_free_confirmed",
        "alter table rp add column coderabbit_free_confirmed int default 0",
    ),
    (
        "rp",
        "auto_recover_drops",
        "alter table rp add column auto_recover_drops int default 0",
    ),
    (
        "coderabbit_findings",
        "guard_ticket",
        "alter table coderabbit_findings add column guard_ticket text",
    ),
    (
        "seen",
        "why",
        "alter table seen add column why text default ''",
    ),
    (
        "watcher_retry",
        "analysis_ticket",
        "alter table watcher_retry add column analysis_ticket text",
    ),
    (
        "watcher_outbox",
        "source_head",
        "alter table watcher_outbox add column source_head text not null default ''",
    ),
    ("cost", "attempt", "alter table cost add column attempt text"),
    (
        "cost",
        "state",
        "alter table cost add column state text not null default 'settled' check(state in ('reserved','settled','uncertain'))",
    ),
    (
        "cost",
        "usage_complete",
        "alter table cost add column usage_complete int not null default 1 check(usage_complete in (0,1))",
    ),
    (
        "cost",
        "codex_background",
        "alter table cost add column codex_background int check(codex_background in (0,1))",
    ),
];

// CREATE INDEX IF NOT EXISTS does not validate an existing index. The
// canonical definitions below are generated by SQLite from our own DDL;
// an incompatible pre-existing object must not silently weaken admission.
fn validate_provider_indexes(c: &Connection) -> anyhow::Result<()> {
    for (name, expected) in [
        ("cost_attempt_unique", "CREATE UNIQUE INDEX cost_attempt_unique on cost(attempt) where attempt is not null"),
        ("cost_codex_background_slot", "CREATE UNIQUE INDEX cost_codex_background_slot on cost(codex_background) where codex_background=1 and state='reserved'"),
    ] {
        let sql: String = c.query_row(
            "select sql from sqlite_master where type='index' and tbl_name='cost' and name=?",
            [name],
            |row| row.get(0),
        )?;
        anyhow::ensure!(
            sql.split_ascii_whitespace().eq(expected.split_ascii_whitespace()),
            "incompatible provider index {name}; backup and schema repair required"
        );
    }
    Ok(())
}

fn init(c: &mut Connection) -> anyhow::Result<()> {
    c.execute_batch("pragma journal_mode=wal; pragma busy_timeout=5000;")?;
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let version: i64 = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
    anyhow::ensure!(
        version <= SCHEMA_VERSION,
        "database schema {version} is newer than supported {SCHEMA_VERSION}"
    );
    tx.execute_batch(SCH)?;
    for &(table, column, sql) in LEGACY_COLUMNS {
        let exists: bool = tx.query_row(
            "select exists(select 1 from pragma_table_info(?) where name=?)",
            rusqlite::params![table, column],
            |r| r.get(0),
        )?;
        if !exists {
            tx.execute(sql, [])?;
        }
    }
    tx.execute_batch(
        "create unique index if not exists cost_attempt_unique on cost(attempt) where attempt is not null;
         create index if not exists cost_day_repo on cost(day,repo);
         create index if not exists cost_attempt_scope on cost(job,repo,w,md,state);
         create unique index if not exists cost_codex_background_slot on cost(codex_background) where codex_background=1 and state='reserved';",
    )?;
    validate_provider_indexes(&tx)?;
    // SQLite may reuse a deleted maximum ROWID without AUTOINCREMENT.
    // Existing job references must never authorize a different future job.
    if version < 5 {
        let autoincrement: bool = tx.query_row(
            "select instr(upper(sql),'AUTOINCREMENT')>0 from sqlite_master where type='table' and name='jobs'",
            [],
            |r| r.get(0),
        )?;
        if !autoincrement {
            let columns: i64 =
                tx.query_row("select count(*) from pragma_table_info('jobs')", [], |r| {
                    r.get(0)
                })?;
            anyhow::ensure!(
                columns == 13,
                "unexpected legacy jobs schema; backup required"
            );
            tx.execute_batch(
                "create table jobs_v5(id integer primary key autoincrement, repo text, num int, kind text default 'fix', title text, url text, st text, why text default '', d text default '{}', pr int, prio real default 0, t0 int, t1 int);
                 insert into jobs_v5(id,repo,num,kind,title,url,st,why,d,pr,prio,t0,t1)
                   select id,repo,num,kind,title,url,st,why,d,pr,prio,t0,t1 from jobs;
                 drop table jobs;
                 alter table jobs_v5 rename to jobs;
                 create index jobs_st on jobs(st);
                 create index jobs_issue_latest on jobs(repo,num,kind,id desc);",
            )?;
        }
        // Include surviving historical references, even when the job is gone.
        tx.execute_batch(
            "insert into sqlite_sequence(name,seq)
               select 'jobs',0 where not exists(select 1 from sqlite_sequence where name='jobs');
             update sqlite_sequence set seq=max(seq,coalesce((select max(id) from jobs),0),
               coalesce((select max(job) from job_schedule),0),
               coalesce((select max(job) from job_dependencies),0),
               coalesce((select max(prerequisite) from job_dependencies),0),
               coalesce((select max(job) from coderabbit_findings),0),
               coalesce((select max(job) from fix_attempts),0),
               coalesce((select max(job) from cost),0),
               coalesce((select max(j) from ev),0))
               where name='jobs';",
        )?;
    }
    // Keep an approved Vet decision separate from the public job payload. If
    // the final state transition cannot commit, the daemon can resume the
    // stored decision without spending another provider attempt.
    tx.execute_batch(
        "create table if not exists vet_ready_intents(
           job integer primary key references jobs(id) on delete cascade,
           repo text not null check(length(trim(repo))>0),
           kind text not null check(kind='fix'),
           num integer not null check(typeof(num)='integer' and num>=0),
           pr integer check(pr is null or (typeof(pr)='integer' and pr>0)),
           source_title text not null,
           source_url text not null,
           source_why text not null,
           source_d text not null check(json_valid(source_d) and json_type(source_d)='object'),
           source_prio real not null check(typeof(source_prio) in ('integer','real')),
           source_t0 integer not null check(typeof(source_t0)='integer'),
           source_t1 integer not null check(typeof(source_t1)='integer'),
           title text not null check(length(trim(title))>0),
           why text not null,
           data text not null check(json_valid(data) and json_type(data)='object'),
           prio real not null check(typeof(prio) in ('integer','real')),
           flow_target text not null check(length(trim(flow_target))>0),
           message text not null check(length(trim(message))>0),
           created_at integer not null check(typeof(created_at)='integer')
         );",
    )?;
    tx.execute_batch(
        "create table if not exists vet_ready_intent_quarantine(
           id integer primary key,
           job integer not null check(typeof(job)='integer' and job>0),
           reason text not null check(length(trim(reason))>0),
           payload text not null check(json_valid(payload) and json_type(payload)='object'),
           record_key text not null check(json_valid(record_key) and json_type(record_key)='array'),
           quarantined_at integer not null check(typeof(quarantined_at)='integer')
         );
         create index if not exists vet_ready_intent_quarantine_job
           on vet_ready_intent_quarantine(job,id);",
    )?;
    tx.execute_batch(
        "create trigger if not exists vet_ready_intent_status_cleanup
           after update of st on jobs when new.st<>'vet'
           begin delete from vet_ready_intents where job=new.id; end;
         create trigger if not exists vet_ready_intent_job_cleanup
           after delete on jobs
           begin
             delete from vet_ready_intents where job=old.id;
             delete from vet_ready_intent_quarantine where job=old.id;
           end;",
    )?;
    // A terminal/deleted tracked PR cannot retain executable review receipts.
    // Keep identifiers for audit; never write comment acknowledgements here.
    tx.execute_batch("
        drop trigger if exists watcher_inbox_pr_terminal;
        drop trigger if exists watcher_inbox_pr_deleted;
        create trigger if not exists watcher_inbox_pr_terminal_v2
        after update of st on prs when new.st in ('closed','merged') and old.st is not new.st
        begin
          update watcher_inbox set state='superseded',updated_at=cast(strftime('%s','now') as integer)*1000
            where repo=new.repo and num=new.num and state='received';
          delete from watcher_retry where repo=new.repo and num=new.num;
          select case when exists(select 1 from watcher_inbox where repo=new.repo and num=new.num and state='received')
            or exists(select 1 from watcher_retry where repo=new.repo and num=new.num)
            then raise(abort,'watcher PR retirement failed') end;
        end;
        create trigger if not exists watcher_inbox_pr_deleted_v2
        after delete on prs
        begin
          update watcher_inbox set state='superseded',updated_at=cast(strftime('%s','now') as integer)*1000
            where repo=old.repo and num=old.num and state='received';
          delete from watcher_retry where repo=old.repo and num=old.num;
          select case when exists(select 1 from watcher_inbox where repo=old.repo and num=old.num and state='received')
            or exists(select 1 from watcher_retry where repo=old.repo and num=old.num)
            then raise(abort,'watcher PR retirement failed') end;
        end;
        update watcher_inbox set state='superseded',updated_at=cast(strftime('%s','now') as integer)*1000
          where state='received' and not exists(select 1 from prs where prs.repo=watcher_inbox.repo and prs.num=watcher_inbox.num and prs.st='open');
        delete from watcher_retry where not exists(select 1 from prs where prs.repo=watcher_retry.repo and prs.num=watcher_retry.num and prs.st='open');
    ")?;
    let stale_watcher_receipts: bool = tx.query_row(
        "select exists(select 1 from watcher_inbox where state='received' and not exists(select 1 from prs where prs.repo=watcher_inbox.repo and prs.num=watcher_inbox.num and prs.st='open')) or exists(select 1 from watcher_retry where not exists(select 1 from prs where prs.repo=watcher_retry.repo and prs.num=watcher_retry.num and prs.st='open'))",
        [],
        |row| row.get(0),
    )?;
    anyhow::ensure!(!stale_watcher_receipts, "watcher PR retirement failed");
    // Invalidate observation tickets and remove historical metadata on activation
    // changes or removal, atomically with the repository mutation. Exact prefix,
    // not LIKE: repository names may contain wildcard characters.
    tx.execute_batch("
        create trigger if not exists coderabbit_repo_activation
        after update of on_,full on rp
        when old.on_ is not new.on_ or old.full is not new.full
        begin
          delete from kv where substr(k,1,length('coderabbit:observation:' || old.full || '#')) = 'coderabbit:observation:' || old.full || '#';
        end;
        create trigger if not exists coderabbit_repo_removed
        after delete on rp
        begin
          delete from kv where substr(k,1,length('coderabbit:observation:' || old.full || '#')) = 'coderabbit:observation:' || old.full || '#';
        end;
    ")?;
    // Invalidate active analysis ownership on repository lifecycle changes,
    // without resetting the retry deadline or discarding receipt history.
    tx.execute_batch(
        "
        create trigger if not exists watcher_attempt_base_changed
        after update of d on prs
        when case
          when json_valid(old.d) and json_valid(new.d)
            then json_extract(old.d,'$.watcher_base_sha') is not json_extract(new.d,'$.watcher_base_sha')
          else old.d is not new.d
        end
        begin
          update watcher_retry set analysis_ticket=null
            where repo=old.repo and num=old.num and analysis_ticket is not null;
          select case when exists(select 1 from watcher_retry
            where repo=old.repo and num=old.num and analysis_ticket is not null)
            then raise(abort,'watcher base attempt revocation failed') end;
        end;
        create trigger if not exists watcher_attempt_snapshot_changed
        after update of upd,d on prs
        when old.upd is not new.upd or case
          when json_valid(old.d) and json_valid(new.d)
            then json_extract(old.d,'$.watcher_head') is not json_extract(new.d,'$.watcher_head')
          else old.d is not new.d
        end
        begin
          update watcher_retry set analysis_ticket=null
            where repo=old.repo and num=old.num and analysis_ticket is not null;
          select case when exists(select 1 from watcher_retry
            where repo=old.repo and num=old.num and analysis_ticket is not null)
            then raise(abort,'watcher snapshot attempt revocation failed') end;
        end;
        create trigger if not exists watcher_attempt_repo_changed
        after update of on_,full on rp
        when old.on_ is not new.on_ or old.full is not new.full
        begin
          update watcher_retry set analysis_ticket=null
            where repo in (old.full,new.full) and analysis_ticket is not null;
          select case when exists(select 1 from watcher_retry
            where repo in (old.full,new.full) and analysis_ticket is not null)
            then raise(abort,'watcher attempt revocation failed') end;
        end;
        create trigger if not exists watcher_attempt_repo_removed
        after delete on rp
        begin
          update watcher_retry set analysis_ticket=null
            where repo=old.full and analysis_ticket is not null;
          select case when exists(select 1 from watcher_retry
            where repo=old.full and analysis_ticket is not null)
            then raise(abort,'watcher attempt revocation failed') end;
        end;
        create trigger if not exists watcher_attempt_repo_inserted
        after insert on rp
        begin
          update watcher_retry set analysis_ticket=null
            where repo=new.full and analysis_ticket is not null;
          select case when exists(select 1 from watcher_retry
            where repo=new.full and analysis_ticket is not null)
            then raise(abort,'watcher attempt revocation failed') end;
        end;
    ",
    )?;
    // In-flight Scout observations cannot survive a repository policy lifecycle.
    tx.execute_batch(
        "
        create trigger if not exists scout_scan_repo_changed
        after update of full,on_,iss,ci,feat,skl on rp
        when old.full is not new.full or old.on_ is not new.on_
          or old.iss is not new.iss or old.ci is not new.ci
          or old.feat is not new.feat or old.skl is not new.skl
        begin
          delete from kv where k in ('iscan_attempt:'||old.full,'iscan_attempt:'||new.full);
          select case when exists(select 1 from kv where k in
            ('iscan_attempt:'||old.full,'iscan_attempt:'||new.full))
            then raise(abort,'Scout scan revocation failed') end;
        end;
        create trigger if not exists scout_scan_repo_removed
        after delete on rp
        begin
          delete from kv where k='iscan_attempt:'||old.full;
          select case when exists(select 1 from kv where k='iscan_attempt:'||old.full)
            then raise(abort,'Scout scan revocation failed') end;
        end;
        create trigger if not exists scout_scan_repo_inserted
        after insert on rp
        begin
          delete from kv where k='iscan_attempt:'||new.full;
          select case when exists(select 1 from kv where k='iscan_attempt:'||new.full)
            then raise(abort,'Scout scan revocation failed') end;
        end;
    ",
    )?;
    // Cancel unsent replies when repository authorization is revoked. Never
    // discard uncertain deliveries: they may already have reached GitHub.
    tx.execute_batch("
        drop trigger if exists watcher_outbox_repo_removed;
        create trigger if not exists watcher_outbox_repo_removed_v2
        after delete on rp
        begin
          update watcher_outbox set state='cancelled',updated=cast(strftime('%s','now') as integer)*1000
            where repo=old.full and state='pending';
          select case when exists(select 1 from watcher_outbox where repo=old.full and state='pending')
            then raise(abort,'watcher reply revocation failed') end;
        end;
        drop trigger if exists watcher_outbox_repo_disabled;
        create trigger if not exists watcher_outbox_repo_disabled_v2
        after update of on_,full on rp
        when new.on_ is not 1 or old.full is not new.full
        begin
          update watcher_outbox set state='cancelled',updated=cast(strftime('%s','now') as integer)*1000
            where repo=old.full and state='pending';
          select case when exists(select 1 from watcher_outbox where repo=old.full and state='pending')
            then raise(abort,'watcher reply revocation failed') end;
        end;
        update watcher_outbox set state='cancelled',updated=cast(strftime('%s','now') as integer)*1000
          where state='pending' and not exists(select 1 from rp where full=watcher_outbox.repo and on_=1);
    ")?;
    // Terminal or deleted PRs cannot send previously queued replies. Keep
    // uncertain/sent deliveries for reconciliation; a reopen needs new work.
    tx.execute_batch("
        drop trigger if exists watcher_outbox_pr_terminal;
        create trigger if not exists watcher_outbox_pr_terminal_v2
        after update of st on prs when new.st is not 'open' and old.st is not new.st
        begin
          update watcher_outbox set state='cancelled',updated=cast(strftime('%s','now') as integer)*1000
            where repo=new.repo and num=new.num and state='pending';
          select case when exists(select 1 from watcher_outbox where repo=new.repo and num=new.num and state='pending')
            then raise(abort,'watcher reply revocation failed') end;
        end;
        drop trigger if exists watcher_outbox_pr_deleted;
        create trigger if not exists watcher_outbox_pr_deleted_v2
        after delete on prs
        begin
          update watcher_outbox set state='cancelled',updated=cast(strftime('%s','now') as integer)*1000
            where repo=old.repo and num=old.num and state='pending';
          select case when exists(select 1 from watcher_outbox where repo=old.repo and num=old.num and state='pending')
            then raise(abort,'watcher reply revocation failed') end;
        end;
        update watcher_outbox set state='cancelled',updated=cast(strftime('%s','now') as integer)*1000
          where state='pending' and not exists(select 1 from prs where repo=watcher_outbox.repo and num=watcher_outbox.num and st='open');
        drop trigger if exists watcher_outbox_pr_head_changed;
        create trigger if not exists watcher_outbox_pr_head_changed_v2
        after update of d on prs
        begin
          update watcher_outbox set state='cancelled',updated=cast(strftime('%s','now') as integer)*1000
            where repo=new.repo and num=new.num and state='pending' and
              (source_head='' or source_head is not case when json_valid(new.d) then json_extract(new.d,'$.watcher_head') end);
          select case when exists(select 1 from watcher_outbox where repo=new.repo and num=new.num and state='pending'
            and (source_head='' or source_head is not case when json_valid(new.d) then json_extract(new.d,'$.watcher_head') end))
            then raise(abort,'watcher reply revocation failed') end;
        end;
        update watcher_outbox set state='cancelled',updated=cast(strftime('%s','now') as integer)*1000
          where state='pending' and (source_head='' or not exists(
            select 1 from prs where repo=watcher_outbox.repo and num=watcher_outbox.num and st='open'
              and case when json_valid(d) then json_extract(d,'$.watcher_head') end=watcher_outbox.source_head));
    ")?;
    let stale_watcher_replies: bool = tx.query_row(
        "select exists(select 1 from watcher_outbox where state='pending' and (not exists(select 1 from rp where full=watcher_outbox.repo and on_=1) or source_head='' or not exists(select 1 from prs where repo=watcher_outbox.repo and num=watcher_outbox.num and st='open' and case when json_valid(d) then json_extract(d,'$.watcher_head') end=watcher_outbox.source_head)))",
        [],
        |row| row.get(0),
    )?;
    anyhow::ensure!(!stale_watcher_replies, "watcher reply revocation failed");
    // A fresh opaque token also fences deletion/recreation of a repository.
    // Existing permissions are preserved, but old jobs have no valid token.
    tx.execute_batch("
        update rp set steward_activation=lower(hex(randomblob(16))) where steward_activation='';
        create trigger if not exists steward_activation_insert
        after insert on rp
        begin
          update rp set steward_activation=lower(hex(randomblob(16))) where id=new.id;
        end;
        create trigger if not exists steward_activation_change
        after update of on_,steward_repair,full on rp
        when old.on_ is not new.on_ or old.steward_repair is not new.steward_repair or old.full is not new.full
        begin
          update rp set steward_activation=lower(hex(randomblob(16))) where id=new.id;
        end;
    ")?;
    // Recovery authorization is a separate epoch: changing CI or automatic
    // recovery and then restoring it must not revive a pre-I/O snapshot.
    tx.execute_batch(
        "
        update rp set recovery_activation=lower(hex(randomblob(16))) where recovery_activation='';
        create trigger if not exists recovery_activation_insert
        after insert on rp
        begin
          update rp set recovery_activation=lower(hex(randomblob(16))) where id=new.id;
        end;
        create trigger if not exists recovery_activation_change
        after update of on_,steward_repair,full,ci,auto_recover_drops on rp
        when old.on_ is not new.on_ or old.steward_repair is not new.steward_repair
          or old.full is not new.full or old.ci is not new.ci
          or old.auto_recover_drops is not new.auto_recover_drops
        begin
          update rp set recovery_activation=lower(hex(randomblob(16))) where id=new.id;
        end;
    ",
    )?;
    // Merge authorization is independent of repair/recovery authorization.
    // A disable/enable cycle or CI command change cannot revive an old recheck.
    tx.execute_batch("
        update rp set merge_activation=lower(hex(randomblob(16))) where merge_activation='';
        create trigger if not exists merge_activation_insert
        after insert on rp
        begin
          update rp set merge_activation=lower(hex(randomblob(16))) where id=new.id;
          select case when not exists(select 1 from rp where id=new.id and length(merge_activation)=32
            and merge_activation not glob '*[^0-9a-f]*' and merge_activation is not new.merge_activation)
            then raise(abort,'merge activation initialization failed') end;
        end;
        create trigger if not exists merge_activation_change
        after update of on_,full,auto_merge,local_merge,ci on rp
        when old.on_ is not new.on_ or old.full is not new.full
          or old.auto_merge is not new.auto_merge or old.local_merge is not new.local_merge or old.ci is not new.ci
        begin
          update rp set merge_activation=lower(hex(randomblob(16))) where id=new.id;
          select case when not exists(select 1 from rp where id=new.id and length(merge_activation)=32
            and merge_activation not glob '*[^0-9a-f]*' and merge_activation is not old.merge_activation)
            then raise(abort,'merge activation revocation failed') end;
        end;
    ")?;
    let invalid_merge_activation: bool = tx.query_row(
        "select exists(select 1 from rp where length(merge_activation)<>32 or merge_activation glob '*[^0-9a-f]*')",
        [],
        |row| row.get(0),
    )?;
    anyhow::ensure!(
        !invalid_merge_activation,
        "merge activation initialization failed"
    );
    // CI hold receipts are distinct even when a writer repeats the same
    // SHA, timestamp and raw JSON. Keep identity changes in the same transaction.
    tx.execute_batch(
        "
        create table if not exists ci_hold_epochs(k text primary key, token text not null);
        insert into ci_hold_epochs(k,token)
          select k,lower(hex(randomblob(16))) from kv where k glob 'cired:*'
          on conflict(k) do nothing;
        create trigger if not exists ci_hold_epoch_insert
        after insert on kv when new.k glob 'cired:*'
        begin
          insert into ci_hold_epochs(k,token) values(new.k,lower(hex(randomblob(16))))
            on conflict(k) do update set token=excluded.token;
        end;
        create trigger if not exists ci_hold_epoch_update
        after update of k,v on kv when old.k glob 'cired:*' or new.k glob 'cired:*'
        begin
          delete from ci_hold_epochs where k=old.k and old.k is not new.k;
          insert into ci_hold_epochs(k,token)
            select new.k,lower(hex(randomblob(16))) where new.k glob 'cired:*'
            on conflict(k) do update set token=excluded.token;
        end;
        create trigger if not exists ci_hold_epoch_delete
        after delete on kv when old.k glob 'cired:*'
        begin
          delete from ci_hold_epochs where k=old.k;
        end;
    ",
    )?;
    // Backfill recoverable history once; a cleared legacy job may only be
    // visible through its queued findings. Keep the larger observed count.
    if version < 4 {
        tx.execute_batch(
            "
            insert into coderabbit_cycles(repo,number,cycles)
            select repo,number,max(n) from (
                select repo,pr as number,count(*) as n from jobs
                  where kind='review' and pr>0 and json_valid(d)
                    and json_extract(d,'$.coderabbit_source')='coderabbit'
                  group by repo,pr
                union all
                select repo,number,count(distinct job) as n from coderabbit_findings
                  where job is not null group by repo,number
            ) group by repo,number
            on conflict(repo,number) do update set cycles=max(cycles,excluded.cycles);
        ",
        )?;
    }
    // Admission and the counter share the job insertion transaction.
    tx.execute_batch("
        create trigger if not exists coderabbit_cycle_admission
        after insert on jobs
        when new.kind='review' and new.pr>0 and
          case when json_valid(new.d) then json_extract(new.d,'$.coderabbit_source')='coderabbit' else 0 end
        begin
          insert into coderabbit_cycles(repo,number,cycles) values(new.repo,new.pr,1)
          on conflict(repo,number) do update set cycles=cycles+1;
        end;
    ")?;
    if version < 13 {
        // Retain each legacy job's debt; invalid counters consume its full
        // allowance. Do not clamp the combined PR total or discard history.
        tx.execute_batch(
            "insert into ci_pr_budget(repo,number,job,charged)
             select lower(repo),pr,id,case
               when d is null or not json_valid(d) then 3
               when json_type(d)<>'object' then 3
               when json_type(d,'$.ci_infra_attempts') is null then 0
               when json_type(d,'$.ci_infra_attempts')='integer'
                 and json_extract(d,'$.ci_infra_attempts') between 0 and 3
                 then json_extract(d,'$.ci_infra_attempts')
               else 3 end
             from jobs where pr>0 and repo is not null and repo<>''
             on conflict(repo,number,job) do update set charged=max(charged,excluded.charged);",
        )?;
    }
    tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    tx.commit()?;
    Ok(())
}

pub type P = Vec<Box<dyn ToSql + Send>>;

#[macro_export]
macro_rules! pa {
    ($($x:expr),* $(,)?) => { { let v: $crate::db::P = vec![$(Box::new($x)),*]; v } };
}

fn cv(v: ValueRef) -> Value {
    match v {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => json!(i),
        ValueRef::Real(f) => json!(f),
        ValueRef::Text(t) => Value::String(String::from_utf8_lossy(t).into()),
        ValueRef::Blob(_) => Value::Null,
    }
}

fn cost_total(c: &Connection, repo: Option<&str>, day: &str) -> rusqlite::Result<f64> {
    let total: Option<f64> = match repo {
        Some(repo) => c.query_row(
            "select case when count(case when sub is null or sub not in (0,1) or (sub=0 and (state is null or state<>'settled' or usage_complete is null or usage_complete<>1 or usd is null or usd<0 or typeof(usd) not in ('integer','real'))) then 1 end)>0 then null else coalesce(sum(case when sub=0 then usd end),0.0) end from cost where day=? and repo=?",
            rusqlite::params![day, repo],
            |row| row.get(0),
        )?,
        None => c.query_row(
            "select case when count(case when sub is null or sub not in (0,1) or (sub=0 and (state is null or state<>'settled' or usage_complete is null or usage_complete<>1 or usd is null or usd<0 or typeof(usd) not in ('integer','real'))) then 1 end)>0 then null else coalesce(sum(case when sub=0 then usd end),0.0) end from cost where day=?",
            [day],
            |row| row.get(0),
        )?,
    };
    total
        .filter(|value| value.is_finite() && *value >= 0.0)
        .ok_or(rusqlite::Error::InvalidQuery)
}

struct UniqueSettingsObject(Map<String, Value>);

impl<'de> Deserialize<'de> for UniqueSettingsObject {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct UniqueSettingsObjectVisitor;

        impl<'de> Visitor<'de> for UniqueSettingsObjectVisitor {
            type Value = UniqueSettingsObject;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a settings object with unique keys")
            }

            fn visit_map<A>(self, mut access: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut settings = Map::new();
                while let Some((key, value)) = access.next_entry::<String, Value>()? {
                    if settings.insert(key.clone(), value).is_some() {
                        return Err(de::Error::custom(format!("duplicate settings key: {key}")));
                    }
                }
                Ok(UniqueSettingsObject(settings))
            }
        }

        deserializer.deserialize_map(UniqueSettingsObjectVisitor)
    }
}

fn parse_daily_budget_limits(raw: Option<&str>) -> rusqlite::Result<DailyBudgetLimits> {
    let Some(raw) = raw else {
        return Ok(DailyBudgetLimits {
            token_limit: 0,
            usd_limit: 0.0,
        });
    };
    let mut deserializer = serde_json::Deserializer::from_str(raw);
    let UniqueSettingsObject(settings) = UniqueSettingsObject::deserialize(&mut deserializer)
        .map_err(|_| rusqlite::Error::InvalidQuery)?;
    deserializer
        .end()
        .map_err(|_| rusqlite::Error::InvalidQuery)?;

    let token_limit = match settings.get("tokday") {
        Some(value) => value
            .as_i64()
            .filter(|value| *value >= 0)
            .ok_or(rusqlite::Error::InvalidQuery)?,
        None => 0,
    };
    let usd_limit = match settings.get("budday") {
        Some(value) => value
            .as_f64()
            .filter(|value| value.is_finite() && *value >= 0.0)
            .ok_or(rusqlite::Error::InvalidQuery)?,
        None => 0.0,
    };
    Ok(DailyBudgetLimits {
        token_limit,
        usd_limit,
    })
}

fn global_daily_limits(c: &Connection) -> rusqlite::Result<DailyBudgetLimits> {
    let raw: Option<String> = c
        .query_row("select v from kv where k='set'", [], |row| row.get(0))
        .optional()?;
    parse_daily_budget_limits(raw.as_deref())
}

fn daily_token_usage(c: &Connection, day: &str) -> rusqlite::Result<i64> {
    let total: Option<i64> = c.query_row(
        "select case when count(case when tin is null or typeof(tin)<>'integer' or tin<0 or tout is null or typeof(tout)<>'integer' or tout<0 then 1 end)>0 then null else coalesce(sum(tin+tout),0) end from tok where day=?",
        [day],
        |row| row.get(0),
    )?;
    total
        .filter(|total| *total >= 0)
        .ok_or(rusqlite::Error::InvalidQuery)
}

pub(crate) const INVALID_DAILY_COST_SQL: &str = concat!(
    "state is null or typeof(state)<>'text' or state not in ('reserved','settled','uncertain') ",
    "or usage_complete is null or typeof(usage_complete)<>'integer' or usage_complete not in (0,1) ",
    "or (state='settled' and usage_complete<>1) ",
    "or (state in ('reserved','uncertain') and usage_complete<>0) ",
    "or typeof(tin)<>'integer' or tin<0 or typeof(tcw)<>'integer' or tcw<0 ",
    "or typeof(tcr)<>'integer' or tcr<0 or typeof(tout)<>'integer' or tout<0 ",
    "or (state='reserved' and (tin<>0 or tcw<>0 or tcr<>0 or tout<>0 or usd is not null))"
);

// Wipe may erase only structurally valid, completed receipts.
pub(crate) fn has_unresolved_provider_usage(c: &Connection) -> rusqlite::Result<bool> {
    let sql = format!(
        "select exists(select 1 from cost where state in ('reserved','uncertain') or ({INVALID_DAILY_COST_SQL}))"
    );
    c.query_row(&sql, [], |row| row.get(0))
}

fn has_unsettled_daily_cost(c: &Connection, day: &str) -> rusqlite::Result<bool> {
    let malformed_sql =
        format!("select exists(select 1 from cost where day=? and ({INVALID_DAILY_COST_SQL}))");
    let malformed: bool = c.query_row(&malformed_sql, [day], |row| row.get(0))?;
    if malformed {
        return Err(rusqlite::Error::InvalidQuery);
    }
    c.query_row(
        "select exists(select 1 from cost where day=? and state in ('reserved','uncertain'))",
        [day],
        |row| row.get(0),
    )
}

fn repository_daily_budget(c: &Connection, repo: &str) -> rusqlite::Result<f64> {
    let budget: f64 = c.query_row("select bud from rp where full=?", [repo], |row| row.get(0))?;
    if budget.is_finite() && budget >= 0.0 {
        Ok(budget)
    } else {
        Err(rusqlite::Error::InvalidQuery)
    }
}

#[derive(Debug, PartialEq)]
struct ProviderUsageRow {
    at: i64,
    day: String,
    job: Option<i64>,
    repo: String,
    worker: String,
    model: String,
    subscription: i64,
    input: i64,
    cache_write: i64,
    cache_read: i64,
    output: i64,
    usd: Option<f64>,
    state: String,
    usage_complete: i64,
    codex_background: Option<i64>,
}

pub(crate) fn codex_job_classification(raw: &str) -> rusqlite::Result<bool> {
    let payload =
        crate::codex_usage::unique_json(raw).map_err(|_| rusqlite::Error::InvalidQuery)?;
    let data = payload.as_object().ok_or(rusqlite::Error::InvalidQuery)?;
    match data.get("opt") {
        None => Ok(false),
        Some(value) => value.as_bool().ok_or(rusqlite::Error::InvalidQuery),
    }
}

fn provider_admission_unpaused(c: &Connection) -> rusqlite::Result<()> {
    let raw: Option<String> = c
        .query_row("select v from kv where k='man'", [], |row| row.get(0))
        .optional()?;
    match raw.as_deref() {
        None => Ok(()),
        Some("false") => Ok(()),
        Some(_) => Err(rusqlite::Error::InvalidQuery),
    }
}

fn codex_background_pending(c: &Connection, except: Option<&str>) -> rusqlite::Result<bool> {
    c.query_row(
        "select exists(select 1 from cost where state='reserved'
         and (?1 is null or attempt is not ?1)
         and (codex_background=1 or (codex_background is null and substr(md,1,6)='codex:')))",
        [except],
        |row| row.get(0),
    )
}

fn provider_usage_row_matches(
    c: &Connection,
    receipt: &ProviderUsageReceipt,
    state: &str,
    usage_complete: bool,
    tokens: [i64; 4],
    usd: Option<f64>,
) -> rusqlite::Result<bool> {
    let row: Option<ProviderUsageRow> = c
        .query_row(
            "select t,day,job,repo,w,md,sub,tin,tcw,tcr,tout,usd,state,usage_complete,codex_background from cost where attempt=?",
            [&receipt.attempt],
            |row| {
                Ok(ProviderUsageRow {
                    at: row.get(0)?,
                    day: row.get(1)?,
                    job: row.get(2)?,
                    repo: row.get(3)?,
                    worker: row.get(4)?,
                    model: row.get(5)?,
                    subscription: row.get(6)?,
                    input: row.get(7)?,
                    cache_write: row.get(8)?,
                    cache_read: row.get(9)?,
                    output: row.get(10)?,
                    usd: row.get(11)?,
                    state: row.get(12)?,
                    usage_complete: row.get(13)?,
                    codex_background: row.get(14)?,
                })
            },
        )
        .optional()?;
    Ok(row
        == Some(ProviderUsageRow {
            at: receipt.at,
            day: receipt.day.clone(),
            job: receipt.job,
            repo: receipt.repo.clone(),
            worker: receipt.worker.clone(),
            model: receipt.model.clone(),
            subscription: i64::from(receipt.subscription),
            input: tokens[0],
            cache_write: tokens[1],
            cache_read: tokens[2],
            output: tokens[3],
            usd,
            state: state.to_string(),
            usage_complete: i64::from(usage_complete),
            codex_background: receipt.codex_background.map(i64::from),
        }))
}

impl Db {
    pub fn open(f: &Path) -> anyhow::Result<Db> {
        let mut c = Connection::open(f)?;
        init(&mut c)?;
        Ok(Db(Arc::new(Mutex::new(c))))
    }

    #[cfg(test)]
    pub fn mem() -> Db {
        let mut c = Connection::open_in_memory().unwrap();
        init(&mut c).unwrap();
        Db(Arc::new(Mutex::new(c)))
    }

    /// Strict read for safety decisions. No malformed JSON or failed row can
    /// turn a partial result into an apparently complete inventory.
    pub fn try_all(&self, s: &str, p: P) -> rusqlite::Result<Vec<Value>> {
        let c = self.0.lock().unwrap();
        let mut st = c.prepare_cached(s)?;
        let names = st
            .column_names()
            .iter()
            .map(|v| v.to_string())
            .collect::<Vec<_>>();
        let rows = st.query_map(params_from_iter(p.iter().map(|x| x.as_ref())), |r| {
            let mut row = Map::new();
            for (i, key) in names.iter().enumerate() {
                let raw = r.get_ref(i)?;
                let value = if key == "d" {
                    let ValueRef::Text(bytes) = raw else {
                        return Err(rusqlite::Error::InvalidColumnType(
                            i,
                            key.clone(),
                            raw.data_type(),
                        ));
                    };
                    serde_json::from_slice::<Value>(bytes).map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(
                            i,
                            rusqlite::types::Type::Text,
                            Box::new(error),
                        )
                    })?
                } else {
                    cv(raw)
                };
                row.insert(key.clone(), value);
            }
            Ok(Value::Object(row))
        })?;
        rows.collect()
    }

    // Diagnostic inventory only; never authorize settlement from a displayed row.
    pub(crate) fn unresolved_provider_usage_page(
        &self,
        after: Option<i64>,
    ) -> rusqlite::Result<Value> {
        let sql = format!(
            "select cast(id as text) receipt_id,
             case when ({INVALID_DAILY_COST_SQL}) then 'malformed' else state end reason,
             case when typeof(attempt)='text' and length(cast(attempt as blob))<=256 then attempt end attempt,
             case when typeof(repo)='text' and length(cast(repo as blob))<=512 then repo end repo,
             case when typeof(w)='text' and length(cast(w as blob))<=128 then w end worker,
             case when typeof(md)='text' and length(cast(md as blob))<=512 then md end model,
             case when typeof(day)='text' and length(cast(day as blob))<=32 then day end day,
             case when typeof(job)='integer' then cast(job as text) end job,
             case when typeof(t)='integer' then cast(t as text) end started_at
             from cost where (?1 is null or id>?1)
             and (state in ('reserved','uncertain') or ({INVALID_DAILY_COST_SQL}))
             order by id limit 101"
        );
        let mut rows = self.try_all(&sql, crate::pa![after])?;
        let truncated = rows.len() > 100;
        rows.truncate(100);
        let next_after = if truncated {
            rows.last().map(|row| row["receipt_id"].clone())
        } else {
            None
        };
        Ok(json!({
            "scope":"wipe_blocking_receipts",
            "read_only":true,
            "rows":rows,
            "truncated":truncated,
            "next_after":next_after
        }))
    }

    pub fn try_n(&self, s: &str, p: P) -> rusqlite::Result<i64> {
        let c = self.0.lock().unwrap();
        c.query_row(s, params_from_iter(p.iter().map(|x| x.as_ref())), |r| {
            r.get(0)
        })
    }

    pub(crate) fn reserve_provider_usage(
        &self,
        job: Option<i64>,
        repo: String,
        worker: String,
        model: String,
        subscription: bool,
    ) -> rusqlite::Result<ProviderUsageReceipt> {
        self.reserve_provider_usage_checked(job, repo, worker, model, subscription, None)
    }

    pub(crate) fn codex_background_pending(&self) -> rusqlite::Result<bool> {
        codex_background_pending(&self.0.lock().unwrap(), None)
    }

    pub(crate) fn reserve_provider_usage_checked(
        &self,
        job: Option<i64>,
        repo: String,
        worker: String,
        model: String,
        subscription: bool,
        codex_class: Option<bool>,
    ) -> rusqlite::Result<ProviderUsageReceipt> {
        if worker.trim().is_empty()
            || model.trim().is_empty()
            || job.is_some_and(|id| id <= 0)
            || (job.is_some() && repo.trim().is_empty())
            || (codex_class.is_some() && job.is_none())
        {
            return Err(rusqlite::Error::InvalidQuery);
        }
        // A durable slot counts calls, not hypothetical tokens. Legacy
        // Codex reservations with unknown class are treated conservatively.
        let codex_background = if crate::prov::parse(&model).0 == "codex" {
            match worker.as_str() {
                "hunter" => Some(true),
                "fixer" | "repro" if job.is_some() => codex_class,
                _ => Some(false),
            }
        } else {
            None
        };
        let receipt = ProviderUsageReceipt {
            attempt: hex::encode(rand::random::<[u8; 16]>()).to_ascii_lowercase(),
            at: now(),
            day: day(),
            job,
            repo,
            worker,
            model,
            subscription,
            codex_background,
        };
        let mut c = self.0.lock().unwrap();
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        provider_admission_unpaused(&tx)?;
        if let Some(job) = receipt.job {
            let actual_repo: Option<String> = tx
                .query_row("select repo from jobs where id=?", [job], |row| row.get(0))
                .optional()?;
            if actual_repo.as_deref() != Some(receipt.repo.as_str()) {
                return Err(rusqlite::Error::InvalidQuery);
            }
        }

        let check_class = |tx: &rusqlite::Transaction<'_>| -> rusqlite::Result<()> {
            if let Some(expected) = codex_class {
                let raw: String = tx.query_row(
                    "select d from jobs where id=? and repo=?",
                    rusqlite::params![receipt.job, receipt.repo],
                    |row| row.get(0),
                )?;
                if codex_job_classification(&raw)? != expected {
                    return Err(rusqlite::Error::InvalidQuery);
                }
            }
            Ok(())
        };
        check_class(&tx)?;
        let check_background = |tx: &rusqlite::Transaction<'_>| -> rusqlite::Result<()> {
            if crate::prov::parse(&receipt.model).0 == "codex"
                && receipt.codex_background != Some(false)
                && codex_background_pending(tx, Some(&receipt.attempt))?
            {
                return Err(rusqlite::Error::InvalidQuery);
            }
            Ok(())
        };
        check_background(&tx)?;

        // Legacy unprefixed Claude models and explicit cc: names resolve
        // to the same provider/model. Preserve raw receipt identity, but
        // never admit a duplicate through an equivalent spelling.
        let (provider, model_name) = crate::prov::parse(&receipt.model);
        let equivalent_model = if provider == "cc" {
            let explicit = format!("cc:{model_name}");
            if receipt.model != explicit {
                explicit
            } else if crate::prov::parse(&model_name) == (provider, model_name.clone()) {
                model_name
            } else {
                receipt.model.clone()
            }
        } else {
            receipt.model.clone()
        };
        let unresolved_sql = format!(
            "select exists(select 1 from cost where job is ? and repo=? and w=? and md in (?,?) and (state in ('reserved','uncertain') or {INVALID_DAILY_COST_SQL}))"
        );
        let unresolved: bool = tx.query_row(
            &unresolved_sql,
            rusqlite::params![
                receipt.job,
                receipt.repo,
                receipt.worker,
                receipt.model,
                equivalent_model
            ],
            |row| row.get(0),
        )?;
        if unresolved {
            return Err(rusqlite::Error::InvalidQuery);
        }

        let limits = global_daily_limits(&tx)?;
        if limits.token_limit > 0
            && (has_unsettled_daily_cost(&tx, &receipt.day)?
                || daily_token_usage(&tx, &receipt.day)? >= limits.token_limit)
        {
            return Err(rusqlite::Error::InvalidQuery);
        }
        if limits.usd_limit > 0.0 && cost_total(&tx, None, &receipt.day)? >= limits.usd_limit {
            return Err(rusqlite::Error::InvalidQuery);
        }
        if !receipt.repo.is_empty() {
            let repo_budget = repository_daily_budget(&tx, &receipt.repo)?;
            if repo_budget > 0.0
                && cost_total(&tx, Some(&receipt.repo), &receipt.day)? >= repo_budget
            {
                return Err(rusqlite::Error::InvalidQuery);
            }
        }

        let inserted = tx.execute(
            "insert into cost(t,day,job,repo,w,md,sub,tin,tcw,tcr,tout,usd,attempt,state,usage_complete,codex_background) values(?,?,?,?,?,?,?,0,0,0,0,null,?,'reserved',0,?)",
            rusqlite::params![
                receipt.at,
                receipt.day,
                receipt.job,
                receipt.repo,
                receipt.worker,
                receipt.model,
                i64::from(receipt.subscription),
                receipt.attempt,
                receipt.codex_background.map(i64::from),
            ],
        )?;
        if inserted != 1
            || !provider_usage_row_matches(&tx, &receipt, "reserved", false, [0; 4], None)?
        {
            return Err(rusqlite::Error::InvalidQuery);
        }
        check_class(&tx)?;
        check_background(&tx)?;
        provider_admission_unpaused(&tx)?;
        tx.commit()?;
        if !provider_usage_row_matches(&c, &receipt, "reserved", false, [0; 4], None)? {
            return Err(rusqlite::Error::InvalidQuery);
        }
        crate::app::chg();
        Ok(receipt)
    }

    pub(crate) fn finish_provider_usage(
        &self,
        receipt: &ProviderUsageReceipt,
        tokens: [i64; 4],
        usd: Option<f64>,
        complete: bool,
    ) -> rusqlite::Result<()> {
        self.finish_provider_usage_after_commit(receipt, tokens, usd, complete, || {})
    }

    fn finish_provider_usage_after_commit(
        &self,
        receipt: &ProviderUsageReceipt,
        tokens: [i64; 4],
        usd: Option<f64>,
        complete: bool,
        after_commit: impl FnOnce(),
    ) -> rusqlite::Result<()> {
        if tokens.iter().any(|count| *count < 0)
            || usd.is_some_and(|value| !value.is_finite() || value < 0.0)
        {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let state = if complete { "settled" } else { "uncertain" };
        let mut c = self.0.lock().unwrap();
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if !provider_usage_row_matches(&tx, receipt, "reserved", false, [0; 4], None)? {
            return Err(rusqlite::Error::InvalidQuery);
        }

        let token_totals = if complete {
            let input = tokens[0]
                .checked_add(tokens[1])
                .and_then(|value| value.checked_add(tokens[2]))
                .ok_or(rusqlite::Error::InvalidQuery)?;
            let prior: Option<(i64, i64)> = tx
                .query_row(
                    "select tin,tout from tok where day=? and w=?",
                    rusqlite::params![receipt.day, receipt.worker],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let (prior_input, prior_output) = prior.unwrap_or((0, 0));
            if prior_input < 0 || prior_output < 0 {
                return Err(rusqlite::Error::InvalidQuery);
            }
            Some((
                prior_input
                    .checked_add(input)
                    .ok_or(rusqlite::Error::InvalidQuery)?,
                prior_output
                    .checked_add(tokens[3])
                    .ok_or(rusqlite::Error::InvalidQuery)?,
                input,
            ))
        } else {
            None
        };

        let updated = tx.execute(
            "update cost set tin=?,tcw=?,tcr=?,tout=?,usd=?,state=?,usage_complete=? where attempt=? and t=? and day=? and job is ? and repo=? and w=? and md=? and sub=? and codex_background is ? and state='reserved' and usage_complete=0 and tin=0 and tcw=0 and tcr=0 and tout=0 and usd is null",
            rusqlite::params![
                tokens[0],
                tokens[1],
                tokens[2],
                tokens[3],
                usd,
                state,
                i64::from(complete),
                receipt.attempt,
                receipt.at,
                receipt.day,
                receipt.job,
                receipt.repo,
                receipt.worker,
                receipt.model,
                i64::from(receipt.subscription),
                receipt.codex_background.map(i64::from),
            ],
        )?;
        if updated != 1 {
            return Err(rusqlite::Error::InvalidQuery);
        }

        if let Some((expected_input, expected_output, input_delta)) = token_totals {
            let affected = tx.execute(
                "insert into tok(day,w,tin,tout) values(?,?,?,?) on conflict(day,w) do update set tin=tin+excluded.tin,tout=tout+excluded.tout",
                rusqlite::params![receipt.day, receipt.worker, input_delta, tokens[3]],
            )?;
            let saved: (i64, i64) = tx.query_row(
                "select tin,tout from tok where day=? and w=?",
                rusqlite::params![receipt.day, receipt.worker],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            if affected != 1 || saved != (expected_input, expected_output) {
                return Err(rusqlite::Error::InvalidQuery);
            }
        }

        if !provider_usage_row_matches(&tx, receipt, state, complete, tokens, usd)? {
            return Err(rusqlite::Error::InvalidQuery);
        }
        tx.commit()?;
        after_commit();
        if !provider_usage_row_matches(&c, receipt, state, complete, tokens, usd)? {
            return Err(rusqlite::Error::InvalidQuery);
        }
        if let Some((expected_input, expected_output, _)) = token_totals {
            let retained: bool = c.query_row(
                "select exists(select 1 from tok where day=? and w=? and typeof(tin)='integer' and tin>=? and typeof(tout)='integer' and tout>=?)",
                rusqlite::params![
                    receipt.day,
                    receipt.worker,
                    expected_input,
                    expected_output
                ],
                |row| row.get(0),
            )?;
            if !retained {
                return Err(rusqlite::Error::InvalidQuery);
            }
        }
        crate::app::chg();
        Ok(())
    }

    pub fn try_usd(&self, r: Option<&str>) -> rusqlite::Result<f64> {
        let c = self.0.lock().unwrap();
        cost_total(&c, r, &day())
    }

    pub(crate) fn try_daily_budget_limits(&self) -> rusqlite::Result<DailyBudgetLimits> {
        let c = self.0.lock().unwrap();
        global_daily_limits(&c)
    }

    pub(crate) fn try_daily_token_usage(&self, day: &str) -> rusqlite::Result<i64> {
        let c = self.0.lock().unwrap();
        daily_token_usage(&c, day)
    }

    pub fn all(&self, s: &str, p: P) -> Vec<Value> {
        let c = self.0.lock().unwrap();
        let mut st = match c.prepare_cached(s) {
            Ok(x) => x,
            Err(e) => {
                eprintln!("sql {s}: {e}");
                return vec![];
            }
        };
        let n: Vec<String> = st.column_names().iter().map(|x| x.to_string()).collect();
        let r = st.query_map(params_from_iter(p.iter().map(|x| x.as_ref())), |r| {
            let mut m = Map::new();
            for (i, k) in n.iter().enumerate() {
                let mut v = cv(r.get_ref(i)?);
                if k == "d" {
                    if let Value::String(s) = &v {
                        v = serde_json::from_str(s).unwrap_or(json!({}));
                    }
                }
                m.insert(k.clone(), v);
            }
            Ok(Value::Object(m))
        });
        match r {
            Ok(it) => it.filter_map(|x| x.ok()).collect(),
            Err(e) => {
                eprintln!("sql {s}: {e}");
                vec![]
            }
        }
    }

    pub fn one(&self, s: &str, p: P) -> Option<Value> {
        self.all(s, p).into_iter().next()
    }

    pub fn n(&self, s: &str, p: P) -> i64 {
        self.one(s, p)
            .and_then(|v| v.as_object().and_then(|o| o.values().next().cloned()))
            .and_then(|v| v.as_i64())
            .unwrap_or(0)
    }

    pub fn run(&self, s: &str, p: P) -> i64 {
        let c = self.0.lock().unwrap();
        crate::app::chg();
        match c.execute(s, params_from_iter(p.iter().map(|x| x.as_ref()))) {
            Ok(_) => c.last_insert_rowid(),
            Err(e) => {
                eprintln!("sql {s}: {e}");
                -1
            }
        }
    }

    /// Persist the observation and its cursor invalidation before the Watcher
    /// emits events or admits work. The current row may have newer unrelated
    /// metadata, but it must still describe the previously observed target.
    pub(crate) fn persist_watcher_pr_metadata(
        &self,
        prior: &Value,
        remote: &Value,
        target: (&str, &str, &str),
        default_branch: &str,
    ) -> rusqlite::Result<()> {
        let invalid = || rusqlite::Error::InvalidQuery;
        let repo = prior["repo"].as_str().ok_or_else(invalid)?;
        let number = prior["num"]
            .as_i64()
            .filter(|n| *n > 0)
            .ok_or_else(invalid)?;
        let old_state = prior["st"].as_str().ok_or_else(invalid)?;
        let old_updated = prior["upd"].as_str();
        let (state, updated, base) = target;
        if remote["number"] != number
            || !matches!(
                (old_state, state),
                ("open", "open" | "closed" | "merged") | ("merged", "merged")
            )
            || !prior["d"].is_object()
        {
            return Err(invalid());
        }
        let mut c = self.0.lock().unwrap();
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let (old_title, old_merged, raw): (Option<String>, Option<String>, String) = tx.query_row(
            "select title,merged,d from prs where repo=? and num=? and st=? and upd is ?",
            rusqlite::params![repo, number, old_state, old_updated],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        let current: Value = serde_json::from_str(&raw).map_err(|_| invalid())?;
        if !current.is_object()
            || ["watcher_head", "watcher_base_sha", "base", "default_branch"]
                .iter()
                .any(|key| current.get(*key) != prior["d"].get(*key))
        {
            return Err(invalid());
        }
        let (title, merged, expected): (Option<String>, Option<String>, String) = if old_state
            == "merged"
        {
            let expected = tx.query_row(
                "select json_set(?1,'$.base',?2,'$.default_branch',?3)",
                rusqlite::params![raw, base, default_branch],
                |r| r.get(0),
            )?;
            (old_title, old_merged, expected)
        } else {
            let head = remote["headRefOid"]
                .as_str()
                .filter(|s| valid_git_sha(s))
                .unwrap_or("");
            let base_sha = remote["baseRefOid"].as_str();
            let expected = tx.query_row(
                    "select json_set(?1,'$.base',?2,'$.default_branch',?3,
                     '$.comment_seen_at',case when json_extract(?1,'$.watcher_head') is not ?4
                     or json_extract(?1,'$.watcher_base_sha') is not ?5 then null
                     else json_extract(?1,'$.comment_seen_at') end,'$.watcher_head',?4,'$.watcher_base_sha',?5)",
                    rusqlite::params![raw, base, default_branch, head, base_sha],
                    |r| r.get(0),
                )?;
            (
                Some(remote["title"].as_str().unwrap_or("").to_string()),
                remote["mergedAt"].as_str().map(String::from),
                expected,
            )
        };
        if tx.execute(
            "update prs set st=?3,title=?4,upd=?5,merged=?6,d=?7 where repo=?1 and num=?2",
            rusqlite::params![repo, number, state, title, updated, merged, expected],
        )? != 1
        {
            return Err(invalid());
        }
        let persisted: bool = tx.query_row(
            "select exists(select 1 from prs where repo=?1 and num=?2 and st=?3
             and title is ?4 and upd=?5 and merged is ?6 and d=?7)",
            rusqlite::params![repo, number, state, title, updated, merged, expected],
            |r| r.get(0),
        )?;
        if !persisted {
            return Err(invalid());
        }
        tx.commit()?;
        crate::app::chg();
        Ok(())
    }

    /// Persist only the merge observation for the exact current PR snapshot.
    /// No diagnostic may overwrite a newer observation or acknowledge work.
    pub(crate) fn persist_watcher_merge_diagnosis(
        &self,
        repo: &str,
        number: i64,
        remote: &Value,
        diagnosis: (&str, &str),
    ) -> rusqlite::Result<()> {
        let invalid = || rusqlite::Error::InvalidQuery;
        let head = remote["headRefOid"].as_str().ok_or_else(invalid)?;
        let base = remote["baseRefOid"].as_str().ok_or_else(invalid)?;
        let updated = remote["updatedAt"].as_str().ok_or_else(invalid)?;
        if number <= 0
            || remote["number"] != number
            || remote["state"] != "OPEN"
            || !valid_git_sha(head)
            || !valid_git_sha(base)
        {
            return Err(invalid());
        }
        let mut c = self.0.lock().unwrap();
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let (raw, title, merged): (String, Option<String>, Option<String>) = tx.query_row(
            "select d,title,merged from prs where repo=?1 and num=?2 and st='open'
             and upd=?3 and json_extract(d,'$.watcher_head')=?4
             and json_extract(d,'$.watcher_base_sha')=?5",
            rusqlite::params![repo, number, updated, head, base],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        let expected: String = tx.query_row(
            "select json_set(?1,'$.merge_status',?2,'$.merge_reason',?3,'$.merge_state_head',?4)",
            rusqlite::params![raw, diagnosis.0, diagnosis.1, head],
            |r| r.get(0),
        )?;
        if tx.execute(
            "update prs set d=?3 where repo=?1 and num=?2",
            rusqlite::params![repo, number, expected],
        )? != 1
        {
            return Err(invalid());
        }
        let exact: bool = tx.query_row(
            "select exists(select 1 from prs where repo=?1 and num=?2 and st='open'
             and upd=?3 and d=?4 and title is ?5 and merged is ?6)",
            rusqlite::params![repo, number, updated, expected, title, merged],
            |r| r.get(0),
        )?;
        if !exact {
            return Err(invalid());
        }
        tx.commit()?;
        crate::app::chg();
        Ok(())
    }

    // The attempt start orders both success and failure receipts. Missing
    // error_at is accepted for legacy successful scans, but malformed values
    // and equal timestamps cannot authorize a replacement.
    fn issue_scan_is_newer(prior: &Value, at: i64) -> bool {
        prior.is_object()
            && ["at", "error_at"]
                .iter()
                .all(|field| match prior.get(*field) {
                    None => *field == "error_at",
                    Some(Value::Null) => true,
                    Some(value) => value.as_i64().is_some_and(|t| t >= 0 && t < at),
                })
    }

    fn issue_snapshot_rows(
        tx: &rusqlite::Transaction<'_>,
        repo: &str,
    ) -> rusqlite::Result<std::collections::BTreeMap<i64, Value>> {
        let mut stmt = tx.prepare(
            "select num,title,url,author,updated,labels,assignees,seen_at,skip_reason
             from github_issues where repo=? and is_open=1",
        )?;
        let rows = stmt.query_map([repo], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                json!([
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, i64>(7)?,
                    row.get::<_, String>(8)?
                ]),
            ))
        })?;
        rows.collect::<rusqlite::Result<std::collections::BTreeMap<_, _>>>()
    }

    fn issue_snapshot_fingerprint(
        rows: &std::collections::BTreeMap<i64, Value>,
    ) -> rusqlite::Result<String> {
        use sha2::{Digest, Sha256};
        let source_rows = rows
            .iter()
            .map(|(number, row)| {
                (
                    *number,
                    json!([row[0], row[1], row[2], row[3], row[4], row[5]]),
                )
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        let bytes = serde_json::to_vec(&source_rows).map_err(|_| rusqlite::Error::InvalidQuery)?;
        Ok(hex::encode(Sha256::digest(bytes)))
    }

    /// Reserve a delta attempt only while the exact successful snapshot is
    /// still current and a full reconciliation remains recent.
    pub fn begin_issue_delta_scan(
        &self,
        repo: &str,
        at: i64,
    ) -> rusqlite::Result<Option<(String, Value, i64)>> {
        if at <= 0 {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let mut c = self.0.lock().unwrap();
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let enabled: bool = tx.query_row(
            "select exists(select 1 from rp where full=? and on_=1 and iss=1 and ci<>'')",
            [repo],
            |row| row.get(0),
        )?;
        if !enabled {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let key = format!("iscan:{repo}");
        let raw: Option<String> =
            tx.query_row("select (select v from kv where k=?1)", [&key], |row| {
                row.get(0)
            })?;
        let Some(raw) = raw else {
            return Ok(None);
        };
        let prior: Value = serde_json::from_str(&raw).map_err(|_| rusqlite::Error::InvalidQuery)?;
        let Some(cursor_at) = prior["at"].as_i64().filter(|value| *value > 0) else {
            return Ok(None);
        };
        let full_at = match prior.get("full_at") {
            None => cursor_at,
            Some(value) => {
                let Some(full_at) = value.as_i64().filter(|value| *value > 0) else {
                    return Ok(None);
                };
                full_at
            }
        };
        let Some(prior_ticket) = prior["ticket"].as_str() else {
            return Ok(None);
        };
        let fingerprint = prior["fingerprint"].as_str().unwrap_or("");
        if full_at <= 0
            || full_at > cursor_at
            || full_at > at
            || at.saturating_sub(full_at) >= ISSUE_FULL_RECONCILIATION_MS
            || prior.get("error") != Some(&Value::Null)
            || prior.get("error_at") != Some(&Value::Null)
            || prior["truncated"] != false
            || !prior["count"].as_i64().is_some_and(|count| count >= 0)
            || fingerprint.len() != 64
            || !fingerprint.bytes().all(|byte| byte.is_ascii_hexdigit())
            || prior_ticket.len() != 32
            || !prior_ticket.bytes().all(|byte| byte.is_ascii_hexdigit())
            || !Self::issue_scan_ticket_current(&tx, repo, Some(prior_ticket))?
        {
            return Ok(None);
        }
        let rows = Self::issue_snapshot_rows(&tx, repo)?;
        if rows.len() as i64 != prior["count"].as_i64().unwrap_or(-1)
            || Self::issue_snapshot_fingerprint(&rows)? != fingerprint
        {
            return Ok(None);
        }
        let error_at = prior["error_at"].as_i64().unwrap_or(0);
        let scan_at = at
            .max(cursor_at.saturating_add(1))
            .max(error_at.saturating_add(1));
        if !Self::issue_scan_is_newer(&prior, scan_at) {
            return Ok(None);
        }

        let ticket = format!("{:032x}", rand::random::<u128>());
        let attempt_key = format!("iscan_attempt:{repo}");
        let encoded_ticket = json!(ticket).to_string();
        if tx.execute(
            "insert into kv(k,v) select ?1,?2 where exists(
             select 1 from rp where full=?3 and on_=1 and iss=1 and ci<>'')
             on conflict(k) do update set v=excluded.v",
            rusqlite::params![attempt_key, encoded_ticket, repo],
        )? != 1
            || !Self::issue_scan_ticket_current(&tx, repo, Some(&ticket))?
        {
            return Err(rusqlite::Error::InvalidQuery);
        }
        tx.commit()?;
        Ok(Some((ticket, prior, scan_at)))
    }

    /// Reserve an opaque ticket before remote I/O. Starting another scan or
    /// changing repository policy revokes the previous observation.
    pub fn begin_issue_scan(&self, repo: &str) -> rusqlite::Result<String> {
        let mut c = self.0.lock().unwrap();
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let ticket = format!("{:032x}", rand::random::<u128>());
        let key = format!("iscan_attempt:{repo}");
        let encoded = json!(ticket).to_string();
        if tx.execute(
            "insert into kv(k,v) select ?1,?2 where exists(
             select 1 from rp where full=?3 and on_=1 and iss=1 and ci<>'')
             on conflict(k) do update set v=excluded.v",
            rusqlite::params![key, encoded, repo],
        )? != 1
            || !Self::issue_scan_ticket_current(&tx, repo, Some(&ticket))?
        {
            return Err(rusqlite::Error::InvalidQuery);
        }
        tx.commit()?;
        Ok(ticket)
    }

    fn issue_scan_ticket_current(
        tx: &rusqlite::Transaction<'_>,
        repo: &str,
        ticket: Option<&str>,
    ) -> rusqlite::Result<bool> {
        let Some(ticket) = ticket else {
            return Ok(cfg!(test));
        };
        tx.query_row(
            "select exists(select 1 from kv where k=?1 and v=?2)
             and exists(select 1 from rp where full=?3 and on_=1 and iss=1 and ci<>'')",
            rusqlite::params![
                format!("iscan_attempt:{repo}"),
                json!(ticket).to_string(),
                repo
            ],
            |row| row.get(0),
        )
    }

    #[cfg(test)]
    pub fn record_issue_scan_failure(
        &self,
        repo: &str,
        error: &str,
        at: i64,
    ) -> rusqlite::Result<()> {
        self.record_issue_scan_failure_with_ticket(repo, error, at, None)
    }

    /// Record a failed scan without replacing the last successful inventory.
    pub fn record_issue_scan_failure_with_ticket(
        &self,
        repo: &str,
        error: &str,
        at: i64,
        ticket: Option<&str>,
    ) -> rusqlite::Result<()> {
        let mut c = self.0.lock().unwrap();
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let enabled: bool = tx.query_row(
            "select exists(select 1 from rp where full=? and on_=1 and iss=1 and ci<>'')",
            [repo],
            |row| row.get(0),
        )?;
        if !enabled || at <= 0 || !Self::issue_scan_ticket_current(&tx, repo, ticket)? {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let key = format!("iscan:{repo}");
        let raw: Option<String> =
            tx.query_row("select (select v from kv where k=?1)", [&key], |row| {
                row.get(0)
            })?;
        let prior: Value = match raw {
            Some(raw) => serde_json::from_str(&raw).map_err(|_| rusqlite::Error::InvalidQuery)?,
            None => json!({"at":null,"count":null,"limit":null,"truncated":null}),
        };
        if !Self::issue_scan_is_newer(&prior, at) {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let receipt = json!({
            "at":prior["at"],"full_at":prior["full_at"].as_i64().or_else(|| prior["at"].as_i64()),
            "count":prior["count"],"limit":prior["limit"],"fingerprint":prior["fingerprint"],
            "truncated":prior["truncated"],"error":crate::sh::head(error,300),"error_at":at
        })
        .to_string();
        if tx.execute(
            "insert into kv(k,v) values(?,?) on conflict(k) do update set v=excluded.v",
            rusqlite::params![key, receipt],
        )? != 1
        {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let retained: bool = tx.query_row(
            "select exists(select 1 from kv where k=?1 and v=?2)
             and exists(select 1 from rp where full=?3 and on_=1 and iss=1 and ci<>'')",
            rusqlite::params![key, receipt, repo],
            |row| row.get(0),
        )?;
        if !retained || !Self::issue_scan_ticket_current(&tx, repo, ticket)? {
            return Err(rusqlite::Error::InvalidQuery);
        }
        tx.commit()?;
        crate::app::chg();
        Ok(())
    }

    /// Apply a complete paginated delta atomically against the exact captured
    /// baseline. A mismatch leaves the existing snapshot and cursor intact.
    pub fn apply_issue_delta_with_ticket(
        &self,
        repo: &str,
        baseline: &Value,
        issues: &[Value],
        at: i64,
        ticket: &str,
    ) -> rusqlite::Result<()> {
        let mut c = self.0.lock().unwrap();
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let enabled: bool = tx.query_row(
            "select exists(select 1 from rp where full=? and on_=1 and iss=1 and ci<>'')",
            [repo],
            |row| row.get(0),
        )?;
        if !enabled || at <= 0 || !Self::issue_scan_ticket_current(&tx, repo, Some(ticket))? {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let key = format!("iscan:{repo}");
        let raw: Option<String> =
            tx.query_row("select (select v from kv where k=?1)", [&key], |row| {
                row.get(0)
            })?;
        let Some(raw) = raw else {
            return Err(rusqlite::Error::InvalidQuery);
        };
        let prior: Value = serde_json::from_str(&raw).map_err(|_| rusqlite::Error::InvalidQuery)?;
        if &prior != baseline || !Self::issue_scan_is_newer(&prior, at) {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let cursor_at = prior["at"]
            .as_i64()
            .filter(|value| *value > 0)
            .ok_or(rusqlite::Error::InvalidQuery)?;
        let fingerprint = prior["fingerprint"]
            .as_str()
            .filter(|value| value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .ok_or(rusqlite::Error::InvalidQuery)?;
        let full_at = match prior.get("full_at") {
            None => cursor_at,
            Some(value) => value
                .as_i64()
                .filter(|value| *value > 0)
                .ok_or(rusqlite::Error::InvalidQuery)?,
        };
        prior["ticket"]
            .as_str()
            .filter(|value| value.len() == 32 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .ok_or(rusqlite::Error::InvalidQuery)?;
        if full_at > cursor_at
            || cursor_at > at
            || prior.get("error") != Some(&Value::Null)
            || prior.get("error_at") != Some(&Value::Null)
            || prior["truncated"] != false
            || !prior["count"].as_i64().is_some_and(|count| count >= 0)
            || !Self::issue_scan_is_newer(&prior, at)
        {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let initial_rows = Self::issue_snapshot_rows(&tx, repo)?;
        if initial_rows.len() as i64 != prior["count"].as_i64().unwrap_or(-1)
            || Self::issue_snapshot_fingerprint(&initial_rows)? != fingerprint
        {
            return Err(rusqlite::Error::InvalidQuery);
        }

        let mut expected_snapshot = initial_rows.clone();
        let mut seen = std::collections::BTreeSet::new();
        let mut expected = std::collections::BTreeMap::new();
        for issue in issues {
            let number = issue["number"]
                .as_i64()
                .filter(|number| *number > 0)
                .ok_or(rusqlite::Error::InvalidQuery)?;
            if !seen.insert(number) {
                return Err(rusqlite::Error::InvalidQuery);
            }
            let state = issue["state"]
                .as_str()
                .filter(|state| matches!(*state, "open" | "closed"))
                .ok_or(rusqlite::Error::InvalidQuery)?;
            let title = issue["title"]
                .as_str()
                .ok_or(rusqlite::Error::InvalidQuery)?;
            let url = issue["url"]
                .as_str()
                .filter(|url| !url.is_empty())
                .ok_or(rusqlite::Error::InvalidQuery)?;
            let author = match issue.get("author").ok_or(rusqlite::Error::InvalidQuery)? {
                Value::Null => "",
                value => value["login"]
                    .as_str()
                    .filter(|login| !login.is_empty())
                    .ok_or(rusqlite::Error::InvalidQuery)?,
            };
            let body = issue.get("body").ok_or(rusqlite::Error::InvalidQuery)?;
            if !body.is_null() && !body.is_string() {
                return Err(rusqlite::Error::InvalidQuery);
            }
            let updated = issue["updatedAt"]
                .as_str()
                .filter(|value| chrono::DateTime::parse_from_rfc3339(value).is_ok())
                .ok_or(rusqlite::Error::InvalidQuery)?;
            let updated_at = chrono::DateTime::parse_from_rfc3339(updated)
                .map_err(|_| rusqlite::Error::InvalidQuery)?;
            let labels: Vec<&str> = issue["labels"]
                .as_array()
                .ok_or(rusqlite::Error::InvalidQuery)?
                .iter()
                .map(|value| value["name"].as_str().ok_or(rusqlite::Error::InvalidQuery))
                .collect::<Result<_, _>>()?;
            let assignees: Vec<&str> = issue["assignees"]
                .as_array()
                .ok_or(rusqlite::Error::InvalidQuery)?
                .iter()
                .map(|value| value["login"].as_str().ok_or(rusqlite::Error::InvalidQuery))
                .collect::<Result<_, _>>()?;
            let labels = json!(labels).to_string();
            let assignees = json!(assignees).to_string();
            let (old_updated, old_skip): (String, String) = tx.query_row(
                "select coalesce((select updated from github_issues where repo=?1 and num=?2),''),
                 coalesce((select skip_reason from github_issues where repo=?1 and num=?2),'')",
                rusqlite::params![repo, number],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            if !old_updated.is_empty() {
                let old_at = chrono::DateTime::parse_from_rfc3339(&old_updated)
                    .map_err(|_| rusqlite::Error::InvalidQuery)?;
                if updated_at < old_at {
                    continue;
                }
            }
            let skip = if old_updated == updated {
                old_skip
            } else {
                String::new()
            };
            let is_open = i64::from(state == "open");
            if tx.execute(
                "insert into github_issues(repo,num,title,url,author,updated,labels,assignees,seen_at,is_open,skip_reason)
                 values(?,?,?,?,?,?,?,?,?,?,?) on conflict(repo,num) do update set title=excluded.title,
                 url=excluded.url,author=excluded.author,updated=excluded.updated,labels=excluded.labels,
                 assignees=excluded.assignees,seen_at=excluded.seen_at,is_open=excluded.is_open,
                 skip_reason=case when github_issues.updated<>excluded.updated then '' else github_issues.skip_reason end",
                rusqlite::params![repo, number, title, url, author, updated, labels, assignees, at, is_open, skip],
            )? != 1
            {
                return Err(rusqlite::Error::InvalidQuery);
            }
            if is_open == 1 {
                expected_snapshot.insert(
                    number,
                    json!([title, url, author, updated, labels, assignees, at, skip]),
                );
            } else {
                expected_snapshot.remove(&number);
            }
            expected.insert(
                number,
                json!([title, url, author, updated, labels, assignees, at, is_open, skip]),
            );
        }

        let observed = Self::issue_snapshot_rows(&tx, repo)?;
        if observed != expected_snapshot {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let count = observed.len();
        let digest = Self::issue_snapshot_fingerprint(&observed)?;
        let mut scan = prior.clone();
        scan["at"] = json!(at);
        scan["full_at"] = json!(full_at);
        scan["count"] = json!(count);
        scan["limit"] = Value::Null;
        scan["truncated"] = json!(false);
        scan["error"] = Value::Null;
        scan["error_at"] = Value::Null;
        scan["ticket"] = json!(ticket);
        scan["fingerprint"] = json!(digest);
        let scan = scan.to_string();
        if tx.execute(
            "insert into kv(k,v) values(?,?) on conflict(k) do update set v=excluded.v",
            rusqlite::params![key, scan],
        )? != 1
        {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let changed_rows = {
            let mut rows = std::collections::BTreeMap::new();
            for number in expected.keys() {
                let row: Value = tx.query_row(
                    "select title,url,author,updated,labels,assignees,seen_at,is_open,skip_reason
                     from github_issues where repo=?1 and num=?2",
                    rusqlite::params![repo, number],
                    |row| {
                        Ok(json!([
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, String>(3)?,
                            row.get::<_, String>(4)?,
                            row.get::<_, String>(5)?,
                            row.get::<_, i64>(6)?,
                            row.get::<_, i64>(7)?,
                            row.get::<_, String>(8)?
                        ]))
                    },
                )?;
                rows.insert(*number, row);
            }
            rows
        };
        let retained: bool = tx.query_row(
            "select exists(select 1 from kv where k=?1 and v=?2)
             and exists(select 1 from rp where full=?3 and on_=1 and iss=1 and ci<>'')
             and exists(select 1 from kv where k=?4 and v=?5)",
            rusqlite::params![
                key,
                scan,
                repo,
                format!("iscan_attempt:{repo}"),
                json!(ticket).to_string()
            ],
            |row| row.get(0),
        )?;
        if changed_rows != expected
            || !retained
            || Self::issue_snapshot_rows(&tx, repo)? != expected_snapshot
            || Self::issue_snapshot_fingerprint(&observed)? != digest
            || !Self::issue_scan_ticket_current(&tx, repo, Some(ticket))?
        {
            return Err(rusqlite::Error::InvalidQuery);
        }
        tx.commit()?;
        crate::app::chg();
        Ok(())
    }

    #[cfg(test)]
    pub fn replace_issue_snapshot(
        &self,
        repo: &str,
        issues: &[Value],
        at: i64,
    ) -> rusqlite::Result<()> {
        self.replace_issue_snapshot_with_ticket(repo, issues, at, None)
    }

    /// Apply a complete issue scan atomically. A failed write cannot close unseen issues.
    pub fn replace_issue_snapshot_with_ticket(
        &self,
        repo: &str,
        issues: &[Value],
        at: i64,
        ticket: Option<&str>,
    ) -> rusqlite::Result<()> {
        let mut c = self.0.lock().unwrap();
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let enabled: bool = tx.query_row(
            "select exists(select 1 from rp where full=? and on_=1 and iss=1 and ci<>'')",
            [repo],
            |row| row.get(0),
        )?;
        if !enabled || at <= 0 || !Self::issue_scan_ticket_current(&tx, repo, ticket)? {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let key = format!("iscan:{repo}");
        let previous: Option<String> =
            tx.query_row("select (select v from kv where k=?1)", [&key], |row| {
                row.get(0)
            })?;
        if let Some(raw) = previous {
            let prior: Value =
                serde_json::from_str(&raw).map_err(|_| rusqlite::Error::InvalidQuery)?;
            if !Self::issue_scan_is_newer(&prior, at) {
                return Err(rusqlite::Error::InvalidQuery);
            }
        }
        let mut expected = std::collections::BTreeMap::new();
        for issue in issues {
            let number = issue["number"]
                .as_i64()
                .filter(|n| *n > 0)
                .ok_or(rusqlite::Error::InvalidQuery)?;
            let labels: Vec<&str> = issue["labels"]
                .as_array()
                .ok_or(rusqlite::Error::InvalidQuery)?
                .iter()
                .map(|x| x["name"].as_str().ok_or(rusqlite::Error::InvalidQuery))
                .collect::<Result<_, _>>()?;
            let assignees: Vec<&str> = issue["assignees"]
                .as_array()
                .ok_or(rusqlite::Error::InvalidQuery)?
                .iter()
                .map(|x| x["login"].as_str().ok_or(rusqlite::Error::InvalidQuery))
                .collect::<Result<_, _>>()?;
            let title = issue["title"]
                .as_str()
                .ok_or(rusqlite::Error::InvalidQuery)?;
            let url = issue["url"].as_str().ok_or(rusqlite::Error::InvalidQuery)?;
            let author = issue["author"]["login"].as_str().unwrap_or("");
            let updated = issue["updatedAt"]
                .as_str()
                .ok_or(rusqlite::Error::InvalidQuery)?;
            let labels = json!(labels).to_string();
            let assignees = json!(assignees).to_string();
            let skip: String = tx.query_row(
                "select coalesce((select case when updated<>?3 then '' else skip_reason end
                 from github_issues where repo=?1 and num=?2),'')",
                rusqlite::params![repo, number, updated],
                |row| row.get(0),
            )?;
            if expected
                .insert(
                    number,
                    json!([title, url, author, updated, labels, assignees, at, skip]),
                )
                .is_some()
            {
                return Err(rusqlite::Error::InvalidQuery);
            }
            if tx.execute(
                "insert into github_issues(repo,num,title,url,author,updated,labels,assignees,seen_at,is_open,skip_reason) values(?,?,?,?,?,?,?,?,?,1,'') on conflict(repo,num) do update set title=excluded.title,url=excluded.url,author=excluded.author,labels=excluded.labels,assignees=excluded.assignees,seen_at=excluded.seen_at,is_open=1,skip_reason=case when github_issues.updated<>excluded.updated then '' else github_issues.skip_reason end,updated=excluded.updated",
                rusqlite::params![repo, number,title,url,author,updated,labels,assignees,at],
            )? != 1 {
                return Err(rusqlite::Error::InvalidQuery);
            }
        }
        // Membership, not wall-clock equality, determines absence from a
        // completed inventory. A future seen_at must not retain a missing row.
        let numbers = json!(expected.keys().copied().collect::<Vec<_>>()).to_string();
        tx.execute(
            "update github_issues set is_open=0 where repo=?1 and is_open=1
             and num not in (select value from json_each(?2))",
            rusqlite::params![repo, numbers],
        )?;
        let observed = Self::issue_snapshot_rows(&tx, repo)?;
        if observed != expected {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let fingerprint = Self::issue_snapshot_fingerprint(&observed)?;
        let mut scan = json!({"at":at,"full_at":at,"count":issues.len(),"limit":null,
            "truncated":false,"error":null,"error_at":null,"fingerprint":fingerprint});
        if let Some(ticket) = ticket {
            scan["ticket"] = json!(ticket);
        }
        let scan = scan.to_string();
        if tx.execute(
            "insert into kv(k,v) values(?,?) on conflict(k) do update set v=excluded.v",
            rusqlite::params![key, scan],
        )? != 1
        {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let retained_rows = Self::issue_snapshot_rows(&tx, repo)?;
        let retained: bool = tx.query_row(
            "select exists(select 1 from kv where k=?1 and v=?2)
             and exists(select 1 from rp where full=?3 and on_=1 and iss=1 and ci<>'')",
            rusqlite::params![key, scan, repo],
            |row| row.get(0),
        )?;
        if retained_rows != observed
            || Self::issue_snapshot_fingerprint(&retained_rows)? != fingerprint
            || !retained
            || !Self::issue_scan_ticket_current(&tx, repo, ticket)?
        {
            return Err(rusqlite::Error::InvalidQuery);
        }
        tx.commit()?;
        crate::app::chg();
        Ok(())
    }

    /// Persist provider-local transient failures without storing error text or secrets.
    /// A late response from an older request cannot shorten a newer cooldown.
    pub fn provider_failure(&self, provider: &str, kind: &str, at: i64) -> rusqlite::Result<()> {
        if !matches!(kind, "quota" | "network") || crate::prov::pv(provider).is_none() {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let key = format!("provider:cooldown:{provider}");
        let mut c = self.0.lock().unwrap();
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let previous = {
            let mut stmt = tx.prepare("select v from kv where k=?")?;
            let mut rows = stmt.query([&key])?;
            match rows.next()? {
                Some(row) => serde_json::from_str::<Value>(&row.get::<_, String>(0)?)
                    .map_err(|_| rusqlite::Error::InvalidQuery)?,
                None => Value::Null,
            }
        };
        let last = previous["at"].as_i64().unwrap_or(0);
        if last > at {
            return Ok(());
        }
        let count = if last > 0 && at.saturating_sub(last) <= 1_800_000 && previous["kind"] == kind
        {
            previous["count"]
                .as_i64()
                .unwrap_or(0)
                .saturating_add(1)
                .clamp(1, 6)
        } else {
            1
        };
        let base = if kind == "quota" { 60_000 } else { 30_000 };
        let delay =
            (base * (1_i64 << (count - 1))).min(if kind == "quota" { 600_000 } else { 300_000 });
        let until = at
            .saturating_add(delay)
            .max(previous["until"].as_i64().unwrap_or(0));
        let value = json!({"kind":kind,"at":at,"count":count,"until":until}).to_string();
        if tx.execute(
            "insert into kv(k,v) values(?,?) on conflict(k) do update set v=excluded.v",
            rusqlite::params![key, value],
        )? != 1
        {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let retained: bool = tx.query_row(
            "select exists(select 1 from kv where k=?1 and v=?2)",
            rusqlite::params![key, value],
            |row| row.get(0),
        )?;
        if !retained {
            return Err(rusqlite::Error::InvalidQuery);
        }
        tx.commit()?;
        crate::app::chg();
        Ok(())
    }

    /// After a cooldown, admit one recovery probe across all DB connections.
    /// The lease is bounded so an interrupted process cannot block recovery forever.
    pub fn provider_admission(
        &self,
        provider: &str,
        at: i64,
        lease_ms: i64,
    ) -> rusqlite::Result<ProviderAdmission> {
        if crate::prov::pv(provider).is_none() || !(1..=3_660_000).contains(&lease_ms) {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let key = format!("provider:cooldown:{provider}");
        let mut c = self.0.lock().unwrap();
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let raw: Option<String> = {
            let mut stmt = tx.prepare("select v from kv where k=?")?;
            let mut rows = stmt.query([&key])?;
            rows.next()?.map(|row| row.get(0)).transpose()?
        };
        let Some(raw) = raw else {
            return Ok(ProviderAdmission::Ready);
        };
        let mut value: Value =
            serde_json::from_str(&raw).map_err(|_| rusqlite::Error::InvalidQuery)?;
        let until = value["until"]
            .as_i64()
            .ok_or(rusqlite::Error::InvalidQuery)?;
        if !matches!(value["kind"].as_str(), Some("quota" | "network")) {
            return Err(rusqlite::Error::InvalidQuery);
        }
        if until > at || value["probe_until"].as_i64().unwrap_or(0) > at {
            return Ok(ProviderAdmission::Blocked);
        }
        let ticket = hex::encode(rand::random::<[u8; 16]>());
        value["probe_ticket"] = json!(ticket);
        value["probe_until"] = json!(at.saturating_add(lease_ms));
        let encoded = value.to_string();
        if tx.execute(
            "update kv set v=?1 where k=?2 and v=?3",
            rusqlite::params![encoded, key, raw],
        )? != 1
        {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let retained: bool = tx.query_row(
            "select exists(select 1 from kv where k=?1 and v=?2)",
            rusqlite::params![key, encoded],
            |row| row.get(0),
        )?;
        if !retained {
            return Err(rusqlite::Error::InvalidQuery);
        }
        tx.commit()?;
        Ok(ProviderAdmission::Probe(ticket))
    }

    /// A late or expired probe must not clear a newer failure or another probe.
    pub fn finish_provider_probe(
        &self,
        provider: &str,
        ticket: &str,
        at: i64,
        healthy: bool,
    ) -> rusqlite::Result<bool> {
        self.resolve_provider_probe(
            provider,
            ticket,
            at,
            if healthy {
                ProviderProbeResolution::Healthy
            } else {
                ProviderProbeResolution::Unhealthy
            },
        )
    }

    /// Releases an unobserved probe without changing the prior cooldown.
    pub fn release_provider_probe(
        &self,
        provider: &str,
        ticket: &str,
        at: i64,
    ) -> rusqlite::Result<bool> {
        self.resolve_provider_probe(provider, ticket, at, ProviderProbeResolution::Released)
    }

    fn resolve_provider_probe(
        &self,
        provider: &str,
        ticket: &str,
        at: i64,
        resolution: ProviderProbeResolution,
    ) -> rusqlite::Result<bool> {
        let key = format!("provider:cooldown:{provider}");
        let mut c = self.0.lock().unwrap();
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let raw: Option<String> = {
            let mut stmt = tx.prepare("select v from kv where k=?")?;
            let mut rows = stmt.query([&key])?;
            rows.next()?.map(|row| row.get(0)).transpose()?
        };
        let Some(raw) = raw else {
            return Ok(false);
        };
        let mut value: Value =
            serde_json::from_str(&raw).map_err(|_| rusqlite::Error::InvalidQuery)?;
        if value["probe_ticket"].as_str() != Some(ticket)
            || value["probe_until"].as_i64().unwrap_or(0) <= at
        {
            return Ok(false);
        }
        let until = value["until"]
            .as_i64()
            .ok_or(rusqlite::Error::InvalidQuery)?;
        if !matches!(value["kind"].as_str(), Some("quota" | "network")) {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let retained: bool = match resolution {
            ProviderProbeResolution::Healthy => {
                if tx.execute(
                    "delete from kv where k=?1 and v=?2",
                    rusqlite::params![key, raw],
                )? != 1
                {
                    return Err(rusqlite::Error::InvalidQuery);
                }
                tx.query_row(
                    "select not exists(select 1 from kv where k=?)",
                    [&key],
                    |row| row.get(0),
                )?
            }
            ProviderProbeResolution::Unhealthy | ProviderProbeResolution::Released => {
                if matches!(resolution, ProviderProbeResolution::Unhealthy) {
                    value["until"] = json!(until.max(at.saturating_add(30_000)));
                }
                let object = value.as_object_mut().ok_or(rusqlite::Error::InvalidQuery)?;
                object.remove("probe_ticket");
                object.remove("probe_until");
                let encoded = value.to_string();
                if tx.execute(
                    "update kv set v=?1 where k=?2 and v=?3",
                    rusqlite::params![encoded, key, raw],
                )? != 1
                {
                    return Err(rusqlite::Error::InvalidQuery);
                }
                tx.query_row(
                    "select exists(select 1 from kv where k=?1 and v=?2)",
                    rusqlite::params![key, encoded],
                    |row| row.get(0),
                )?
            }
        };
        if !retained {
            return Err(rusqlite::Error::InvalidQuery);
        }
        tx.commit()?;
        crate::app::chg();
        Ok(true)
    }

    pub fn provider_cooldown(&self, provider: &str, at: i64) -> rusqlite::Result<Option<Value>> {
        let rows = self.try_all(
            "select v from kv where k=?",
            crate::pa![format!("provider:cooldown:{provider}")],
        )?;
        let Some(row) = rows.first() else {
            return Ok(None);
        };
        let raw = row["v"].as_str().ok_or(rusqlite::Error::InvalidQuery)?;
        let value: Value = serde_json::from_str(raw).map_err(|_| rusqlite::Error::InvalidQuery)?;
        let until = value["until"]
            .as_i64()
            .ok_or(rusqlite::Error::InvalidQuery)?;
        if !matches!(value["kind"].as_str(), Some("quota" | "network")) {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let probe_until = value["probe_until"].as_i64().unwrap_or(0);
        if probe_until > at && probe_until > until {
            let mut pending = value;
            pending["until"] = json!(probe_until);
            return Ok(Some(pending));
        }
        Ok((until > at).then_some(value))
    }

    pub fn try_kg(&self, k: &str) -> rusqlite::Result<Option<Value>> {
        let c = self.0.lock().unwrap();
        let raw: Option<String> = c
            .query_row("select v from kv where k=?", [k], |row| row.get(0))
            .optional()?;
        raw.map(|raw| {
            serde_json::from_str(&raw).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })
        })
        .transpose()
    }

    pub fn kg(&self, k: &str) -> Value {
        self.try_kg(k).ok().flatten().unwrap_or(Value::Null)
    }

    pub fn try_ks(&self, k: &str, v: &Value) -> rusqlite::Result<()> {
        let value = v.to_string();
        let mut c = self.0.lock().unwrap();
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "insert into kv(k,v) values(?,?) on conflict(k) do update set v=excluded.v",
            rusqlite::params![k, value],
        )?;
        if changed != 1 {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let stored: String = tx.query_row("select v from kv where k=?", [k], |row| row.get(0))?;
        if stored != value {
            return Err(rusqlite::Error::InvalidQuery);
        }
        tx.commit()?;
        crate::app::chg();
        Ok(())
    }

    pub(crate) fn try_update_agent_hold(&self, worker: &str, on: bool) -> rusqlite::Result<()> {
        if !crate::app::WS.contains(&worker) {
            return Err(rusqlite::Error::InvalidQuery);
        }

        let mut c = self.0.lock().unwrap();
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let raw: Option<String> = tx
            .query_row("select v from kv where k='hold'", [], |row| row.get(0))
            .optional()?;
        let mut holds = match raw {
            Some(raw) => {
                let value: Value = serde_json::from_str(&raw).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        0,
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                })?;
                if !crate::app::valid_agent_hold_settings(&value) {
                    return Err(rusqlite::Error::InvalidQuery);
                }
                value
            }
            None => json!({}),
        };
        holds[worker] = json!(on);
        let value = holds.to_string();
        let changed = tx.execute(
            "insert into kv(k,v) values('hold',?) on conflict(k) do update set v=excluded.v",
            [value.as_str()],
        )?;
        if changed != 1 {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let stored: String =
            tx.query_row("select v from kv where k='hold'", [], |row| row.get(0))?;
        if stored != value {
            return Err(rusqlite::Error::InvalidQuery);
        }
        tx.commit()?;
        crate::app::chg();
        Ok(())
    }

    pub(crate) fn try_reset_control_settings(&self) -> rusqlite::Result<()> {
        let mut c = self.0.lock().unwrap();
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute("delete from kv where k in ('set','hold','man')", [])?;
        let remaining: i64 = tx.query_row(
            "select count(*) from kv where k in ('set','hold','man')",
            [],
            |row| row.get(0),
        )?;
        if remaining != 0 {
            return Err(rusqlite::Error::InvalidQuery);
        }
        tx.commit()?;
        crate::app::chg();
        Ok(())
    }

    pub fn ks(&self, k: &str, v: &Value) {
        self.run(
            "insert into kv(k,v) values(?,?) on conflict(k) do update set v=excluded.v",
            crate::pa![k.to_string(), v.to_string()],
        );
    }

    pub fn try_kd(&self, k: &str) -> rusqlite::Result<()> {
        let mut c = self.0.lock().unwrap();
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let existing: Option<String> = tx
            .query_row("select v from kv where k=?", [k], |row| row.get(0))
            .optional()?;
        if existing.is_none() {
            tx.commit()?;
            return Ok(());
        }
        let changed = tx.execute("delete from kv where k=?", [k])?;
        if changed != 1 {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let remaining: Option<String> = tx
            .query_row("select v from kv where k=?", [k], |row| row.get(0))
            .optional()?;
        if remaining.is_some() {
            return Err(rusqlite::Error::InvalidQuery);
        }
        tx.commit()?;
        crate::app::chg();
        Ok(())
    }

    #[cfg(test)]
    pub fn kd(&self, k: &str) {
        self.run("delete from kv where k=?", crate::pa![k.to_string()]);
    }

    /// Fail closed when a prerequisite has not completed and its PR has not merged.
    /// Missing/deleted prerequisites are blocked, not silently considered satisfied.
    pub fn schedule_eligible(&self, id: i64, repo: &str, at: i64) -> rusqlite::Result<bool> {
        let c = self.0.lock().unwrap();
        c.query_row(
            "select exists(select 1 from jobs j left join job_schedule s on s.job=j.id
             where j.id=? and j.repo=? and j.st in ('ready','submit')
             and coalesce(s.retry_after,0)<=?
             and not exists(select 1 from job_dependencies dep
               where dep.job=j.id and not exists(select 1 from jobs prior join prs p
                 on p.repo=prior.repo and p.num=prior.pr
                 where prior.id=dep.prerequisite and prior.st='done' and p.st='merged')))",
            rusqlite::params![id, repo, at],
            |r| r.get(0),
        )
    }

    /// Replace operator-defined scheduling constraints atomically. The caller
    /// holds update_transition and verifies that the job is not assigned.
    pub fn set_job_schedule(
        &self,
        id: i64,
        priority: Option<i64>,
        dependencies: &[i64],
    ) -> rusqlite::Result<()> {
        if priority.is_some_and(|p| !(0..=3).contains(&p))
            || dependencies.len() > 100
            || dependencies.iter().any(|d| *d <= 0 || *d == id)
            || dependencies
                .iter()
                .collect::<std::collections::BTreeSet<_>>()
                .len()
                != dependencies.len()
        {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let mut c = self.0.lock().unwrap();
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let (data, retry_after, retry_reason, admitted_at): (String, i64, String, i64) = tx
            .query_row(
                "select j.d,coalesce(s.retry_after,0),coalesce(s.retry_reason,''),coalesce(s.admitted_at,0)
                 from jobs j left join job_schedule s on s.job=j.id
                 where j.id=? and j.st='ready' and j.kind='fix'
                 and coalesce(json_extract(j.d,'$.rs'),0)=0 and coalesce(json_extract(j.d,'$.rp'),0)=0",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )?;
        tx.execute("delete from job_dependencies where job=?", [id])?;
        let remaining: i64 = tx.query_row(
            "select count(*) from job_dependencies where job=?",
            [id],
            |r| r.get(0),
        )?;
        if remaining != 0 {
            return Err(rusqlite::Error::InvalidQuery);
        }
        for dependency in dependencies {
            let exists: bool = tx.query_row("select exists(select 1 from jobs where id=? and kind in ('fix','review','rebase') and st<>'drop')",[dependency],|r|r.get(0))?;
            let cycle: bool = tx.query_row("with recursive ancestors(id) as (
                select ?1 union select d.prerequisite from job_dependencies d join ancestors a on d.job=a.id
            ) select exists(select 1 from ancestors where id=?2)",rusqlite::params![dependency,id],|r|r.get(0))?;
            if !exists || cycle {
                return Err(rusqlite::Error::InvalidQuery);
            }
            if tx.execute(
                "insert into job_dependencies(job,prerequisite) values(?,?)",
                rusqlite::params![id, dependency],
            )? != 1
            {
                return Err(rusqlite::Error::InvalidQuery);
            }
        }
        if tx.execute("insert into job_schedule(job,manual_priority) values(?,?) on conflict(job) do update set manual_priority=excluded.manual_priority",
            rusqlite::params![id,priority])? != 1 {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let actual = {
            let mut stmt = tx.prepare(
                "select prerequisite from job_dependencies where job=? order by prerequisite",
            )?;
            let rows = stmt.query_map([id], |r| r.get::<_, i64>(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut expected = dependencies.to_vec();
        expected.sort_unstable();
        let retained: bool = tx.query_row(
            "with recursive ancestors(id) as (
                select prerequisite from job_dependencies where job=?1
                union select d.prerequisite from job_dependencies d join ancestors a on d.job=a.id
             ) select exists(select 1 from jobs j join job_schedule s on s.job=j.id
                where j.id=?1 and j.st='ready' and j.kind='fix' and j.d=?2
                and s.manual_priority is ?3 and s.retry_after=?4
                and s.retry_reason=?5 and s.admitted_at=?6)
             and not exists(select 1 from ancestors where id=?1)
             and not exists(select 1 from job_dependencies dep where dep.job=?1
                and not exists(select 1 from jobs j where j.id=dep.prerequisite
                    and j.kind in ('fix','review','rebase') and j.st<>'drop'))",
            rusqlite::params![id, data, priority, retry_after, retry_reason, admitted_at],
            |r| r.get(0),
        )?;
        if actual != expected || !retained {
            return Err(rusqlite::Error::InvalidQuery);
        }
        tx.commit()?;
        crate::app::chg();
        crate::app::schedule_wake();
        Ok(())
    }

    /// Capture the exact stored metadata and state before preparing a retry.
    pub fn observe_retry(&self, id: i64) -> rusqlite::Result<RetryObservation> {
        let row = self
            .try_all(
                "select *,d as retry_raw_data from jobs where id=?",
                crate::pa![id],
            )?
            .into_iter()
            .next()
            .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        if !row["d"].is_object() {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let raw_data = row["retry_raw_data"]
            .as_str()
            .ok_or(rusqlite::Error::InvalidQuery)?
            .to_string();
        let updated_at = row["t1"].as_i64().ok_or(rusqlite::Error::InvalidQuery)?;
        Ok(RetryObservation {
            job: Job::of(row),
            raw_data,
            updated_at,
        })
    }

    /// Keep the retry deadline and queue transition atomic; reject stale
    /// observations rather than replacing a newer job or its CI budget.
    pub fn defer_host_retry(
        &self,
        observed: &RetryObservation,
        job: &Job,
        retry_after: i64,
        reason: &str,
    ) -> rusqlite::Result<()> {
        let mut c = self.0.lock().unwrap();
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let old = &observed.job;
        let st = if job.st == "submit" {
            "submit"
        } else {
            "ready"
        };
        if job.id != old.id
            || job.repo != old.repo
            || job.kind != old.kind
            || job.num != old.num
            || job.pr != old.pr
            || job.t0 != old.t0
            || !job.d.is_object()
            || job.d.get("ci_infra_attempts") != old.d.get("ci_infra_attempts")
        {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let data = job.d.to_string();
        let at = now();
        let changed = tx.execute(
            "update jobs set st=?1,d=?2,t1=?3 where id=?4 and repo=?5 and kind=?6 and num=?7 and pr is ?8 and t0=?9 and st=?10 and t1=?11 and d=?12 and st not in ('done','drop','approve','park')",
            rusqlite::params![st,data,at,old.id,old.repo,old.kind,old.num,old.pr,old.t0,old.st,observed.updated_at,observed.raw_data],
        )?;
        if changed != 1 {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        if tx.execute(
            "insert into job_schedule(job,retry_after,retry_reason) values(?,?,?) on conflict(job) do update set retry_after=excluded.retry_after,retry_reason=excluded.retry_reason",
            rusqlite::params![job.id,retry_after,reason],
        )? != 1 {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let persisted: bool = tx.query_row(
            "select exists(select 1 from jobs where id=?1 and repo=?2 and kind=?3 and num=?4 and pr is ?5 and t0=?6 and st=?7 and t1=?8 and d=?9) and exists(select 1 from job_schedule where job=?1 and retry_after=?10 and retry_reason=?11)",
            rusqlite::params![old.id,old.repo,old.kind,old.num,old.pr,old.t0,st,at,data,retry_after,reason],
            |row| row.get(0),
        )?;
        if !persisted {
            return Err(rusqlite::Error::InvalidQuery);
        }
        tx.commit()?;
        crate::app::chg();
        crate::app::schedule_wake();
        Ok(())
    }

    /// Enter CI only for the same active job and metadata observed by the
    /// worker. Never revive a terminal job or overwrite a newer snapshot.
    pub fn begin_ci_state(&self, job: &Job) -> rusqlite::Result<()> {
        self.enter_ci_state(job, false)
    }

    /// A ready job can enter CI only through the explicit recovery path.
    pub fn resume_ci_state(&self, job: &Job) -> rusqlite::Result<()> {
        self.enter_ci_state(job, true)
    }

    fn enter_ci_state(&self, job: &Job, resume: bool) -> rusqlite::Result<()> {
        let observed = self.observe_retry(job.id)?;
        let old = &observed.job;
        let eligible = if resume {
            job.st == "ready"
                && old.st == "ready"
                && (old.kind == "fix"
                    || (matches!(old.kind.as_str(), "review" | "rebase")
                        && old.d["pr_ci_checkpoint"].is_object()))
                && old.d["rs"] == true
                && !old.h().is_empty()
                && !old.s("br").is_empty()
        } else {
            matches!(old.st.as_str(), "repro" | "fix" | "review" | "gate" | "ci")
        };
        if old.repo != job.repo
            || old.kind != job.kind
            || old.num != job.num
            || old.pr != job.pr
            || old.t0 != job.t0
            || old.d != job.d
            || !eligible
        {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let mut c = self.0.lock().unwrap();
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let key = format!("kill:{}", old.id);
        let not_cancelled = || -> rusqlite::Result<bool> {
            let raw: String = tx.query_row(
                "select coalesce((select v from kv where k=?),'false')",
                [&key],
                |row| row.get(0),
            )?;
            serde_json::from_str::<bool>(&raw)
                .map(|cancelled| !cancelled)
                .map_err(|_| rusqlite::Error::InvalidQuery)
        };
        let at = now();
        if !not_cancelled()? || tx.execute(
            "update jobs set st='ci',t1=?1 where id=?2 and repo=?3 and kind=?4 and num=?5 and pr is ?6 and t0=?7 and st=?8 and t1=?9 and d=?10",
            rusqlite::params![at,old.id,old.repo,old.kind,old.num,old.pr,old.t0,old.st,observed.updated_at,observed.raw_data],
        )? != 1 {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let persisted: bool = tx.query_row(
            "select exists(select 1 from jobs where id=?1 and repo=?2 and kind=?3 and num=?4 and pr is ?5 and t0=?6 and st='ci' and t1=?7 and d=?8)",
            rusqlite::params![old.id,old.repo,old.kind,old.num,old.pr,old.t0,at,observed.raw_data],
            |row| row.get(0),
        )?;
        if !persisted || !not_cancelled()? {
            return Err(rusqlite::Error::InvalidQuery);
        }
        tx.commit()?;
        crate::app::chg();
        Ok(())
    }

    /// Commit the new base and invalidate old CI evidence together. The
    /// observation was captured before rebase; no stale metadata is copied.
    pub fn persist_gate_rebase(
        &self,
        observed: &RetryObservation,
        base: &str,
    ) -> rusqlite::Result<Value> {
        let old = &observed.job;
        let previous_base = old.d["base"].as_str().unwrap_or("");
        if old.st != "gate"
            || old.kind != "fix"
            || !valid_git_sha(previous_base)
            || !valid_git_sha(base)
            || previous_base == base
        {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let mut updated = old.d.clone();
        updated["base"] = json!(base);
        invalidate_gate_ci(&mut updated);
        let data = updated.to_string();
        let mut c = self.0.lock().unwrap();
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let key = format!("kill:{}", old.id);
        let not_cancelled = || -> rusqlite::Result<bool> {
            let raw: String = tx.query_row(
                "select coalesce((select v from kv where k=?),'false')",
                [&key],
                |row| row.get(0),
            )?;
            serde_json::from_str::<bool>(&raw)
                .map(|cancelled| !cancelled)
                .map_err(|_| rusqlite::Error::InvalidQuery)
        };
        let at = now();
        if !not_cancelled()? || tx.execute(
            "update jobs set d=?1,t1=?2 where id=?3 and repo=?4 and kind='fix' and num=?5 and pr is ?6 and t0=?7 and st='gate' and t1=?8 and d=?9",
            rusqlite::params![data,at,old.id,old.repo,old.num,old.pr,old.t0,observed.updated_at,observed.raw_data],
        )? != 1 {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let persisted: bool = tx.query_row(
            "select exists(select 1 from jobs where id=?1 and repo=?2 and kind='fix' and num=?3 and pr is ?4 and t0=?5 and st='gate' and t1=?6 and d=?7)",
            rusqlite::params![old.id,old.repo,old.num,old.pr,old.t0,at,data],
            |row| row.get(0),
        )?;
        if !persisted || !not_cancelled()? {
            return Err(rusqlite::Error::InvalidQuery);
        }
        tx.commit()?;
        crate::app::chg();
        Ok(updated)
    }

    /// Repository of a job without decoding its payload: `Ok(None)` only when
    /// the job does not exist; a non-text repository is a read failure.
    pub fn try_job_repo(&self, id: i64) -> rusqlite::Result<Option<String>> {
        let rows = self.try_all("select repo from jobs where id=?", crate::pa![id])?;
        match rows.as_slice() {
            [] => Ok(None),
            [row] => row["repo"]
                .as_str()
                .map(|repo| Some(repo.to_string()))
                .ok_or(rusqlite::Error::InvalidQuery),
            _ => Err(rusqlite::Error::InvalidQuery),
        }
    }

    /// Distinguishes a missing job (`Ok(None)`) from an unavailable read.
    pub fn try_jg(&self, id: i64) -> rusqlite::Result<Option<Job>> {
        let mut rows = self.try_all("select * from jobs where id=?", crate::pa![id])?;
        match rows.len() {
            0 => Ok(None),
            1 => Ok(rows.pop().map(Job::of)),
            _ => Err(rusqlite::Error::InvalidQuery),
        }
    }

    pub fn jg(&self, id: i64) -> Option<Job> {
        self.one("select * from jobs where id=?", crate::pa![id])
            .map(Job::of)
    }

    pub fn jset(&self, id: i64, f: &[(&str, Value)]) {
        if f.is_empty() {
            return;
        }
        let mut p: P = vec![];
        let mut s = vec![];
        for (k, v) in f {
            s.push(format!("{k}=?"));
            match v {
                Value::Null => p.push(Box::new(rusqlite::types::Null)),
                Value::Number(n) if n.is_i64() => p.push(Box::new(n.as_i64().unwrap())),
                Value::Number(n) => p.push(Box::new(n.as_f64().unwrap_or(0.0))),
                Value::String(x) => p.push(Box::new(x.clone())),
                o => p.push(Box::new(o.to_string())),
            }
        }
        p.push(Box::new(now()));
        p.push(Box::new(id));
        let result = self.run(
            &format!("update jobs set {}, t1=? where id=?", s.join(",")),
            p,
        );
        if result >= 0
            && f.iter().any(|(key, value)| {
                *key == "st" && matches!(value.as_str(), Some("ready" | "submit"))
            })
        {
            crate::app::schedule_wake();
        }
    }

    pub fn jd(&self, j: &Job) {
        self.jset(j.id, &[("d", j.d.clone())]);
    }

    // INSERT OR IGNORE is idempotent only if the intended receipt exists.
    fn persist_comment_ack(
        tx: &rusqlite::Transaction<'_>,
        repo: &str,
        id: &str,
    ) -> rusqlite::Result<()> {
        let key = format!("{repo}:{id}");
        tx.execute(
            "insert or ignore into cm(id,t) values(?,?)",
            rusqlite::params![key, now()],
        )?;
        let exists: bool = tx.query_row(
            "select exists(select 1 from cm where id=?)",
            [&key],
            |row| row.get(0),
        )?;
        if !exists {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        Ok(())
    }

    fn ack_comments_in_tx(
        tx: &rusqlite::Transaction<'_>,
        repo: &str,
        number: i64,
        updated: &str,
        ids: &[String],
    ) -> rusqlite::Result<()> {
        for id in ids {
            Self::persist_comment_ack(tx, repo, id)?;
        }
        let changed = tx.execute("update prs set d=json_set(d, '$.seen', json('true'), '$.comment_seen_at', ?) where repo=? and num=?", rusqlite::params![updated, repo, number])?;
        if changed != 1 {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        let persisted: bool = tx.query_row(
            "select exists(select 1 from prs where repo=? and num=? and json_type(d,'$.seen')='true' and json_extract(d,'$.comment_seen_at')=?)",
            rusqlite::params![repo, number, updated],
            |row| row.get(0),
        )?;
        if !persisted {
            return Err(rusqlite::Error::InvalidQuery);
        }
        Ok(())
    }

    /// Store the authorized reply within the same transaction as its source
    /// acknowledgements. Reserve the existing 24-hour per-PR reply budget.
    fn queue_watcher_reply(
        tx: &rusqlite::Transaction<'_>,
        repo: &str,
        number: i64,
        head: &str,
        ids: &[String],
        reply: &Value,
    ) -> rusqlite::Result<()> {
        if reply.is_null() {
            return Ok(());
        }
        let author = reply["author"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .ok_or(rusqlite::Error::InvalidQuery)?;
        let body = reply["body"]
            .as_str()
            .filter(|s| !s.trim().is_empty() && s.chars().count() <= 1500)
            .ok_or(rusqlite::Error::InvalidQuery)?;
        if ids.is_empty() {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let mut source = ids.to_vec();
        source.sort();
        source.dedup();
        let key = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(
            json!([repo, number, source]).to_string().as_bytes(),
        ));
        let marker = format!("<!-- apollo-office-reply:{key} -->");
        if body.contains("apollo-office-reply:") {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let body = format!("{body}\n\n{marker}");
        let at = now();
        let open: bool = tx.query_row(
            "select exists(select 1 from prs where repo=? and num=? and st='open')",
            rusqlite::params![repo, number],
            |r| r.get(0),
        )?;
        if !open {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let previous:Option<i64>=tx.query_row("select max(case when state='sent' then updated else created end) from watcher_outbox where repo=? and num=? and state<>'cancelled'",rusqlite::params![repo,number],|r|r.get(0))?;
        let legacy: Option<i64> = tx.query_row(
            "select max(case when json_valid(v) then cast(v as integer) end) from kv where k=?",
            [format!("wr:{repo}#{number}")],
            |r| r.get(0),
        )?;
        if previous
            .into_iter()
            .chain(legacy)
            .any(|t| at.saturating_sub(t) < 86_400_000)
        {
            return Ok(());
        }
        tx.execute("insert or ignore into watcher_outbox(id,repo,num,author,body,state,created,updated,source_head) select ?,?,?,?,?,'pending',?,?,? where exists(select 1 from rp where full=? and on_=1)",rusqlite::params![key,repo,number,author,body,at,at,head,repo])?;
        // A previous action with this key is a legitimate no-op, even if
        // cancelled. Never consume the batch if no durable action exists.
        let exists: bool = tx.query_row(
            "select exists(select 1 from watcher_outbox where id=? and repo=? and num=?)",
            rusqlite::params![key, repo, number],
            |row| row.get(0),
        )?;
        if !exists {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        Ok(())
    }

    /// Check the exact observed open PR snapshot within the same transaction
    /// as acknowledgement. A newer local observation invalidates old analysis.
    fn review_snapshot_matches(
        tx: &rusqlite::Transaction<'_>,
        repo: &str,
        number: i64,
        updated: &str,
        head: &str,
    ) -> rusqlite::Result<bool> {
        if !valid_git_sha(head) {
            return Err(rusqlite::Error::InvalidQuery);
        }
        tx.query_row("select exists(select 1 from prs where repo=? and num=? and st='open' and upd=? and json_extract(d,'$.watcher_head')=? and exists(select 1 from rp where full=prs.repo and on_=1))",rusqlite::params![repo,number,updated,head],|r|r.get(0))
    }

    /// Record receipt before invoking Guard/Watcher. Only identifiers are stored;
    /// comment bodies are always fetched again and never treated as authorization.
    #[cfg(test)]
    pub fn receive_review_batch(
        &self,
        repo: &str,
        number: i64,
        updated: &str,
        head: &str,
        ids: &[String],
    ) -> rusqlite::Result<()> {
        self.receive_review_batch_inner(repo, number, updated, (head, None), ids)
    }

    pub(crate) fn receive_review_batch_for_base(
        &self,
        repo: &str,
        number: i64,
        updated: &str,
        target: (&str, &str),
        ids: &[String],
    ) -> rusqlite::Result<()> {
        self.receive_review_batch_inner(repo, number, updated, (target.0, Some(target.1)), ids)
    }

    fn receive_review_batch_inner(
        &self,
        repo: &str,
        number: i64,
        updated: &str,
        (head, base): (&str, Option<&str>),
        ids: &[String],
    ) -> rusqlite::Result<()> {
        let mut c = self.0.lock().unwrap();
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if !Self::review_snapshot_matches(&tx, repo, number, updated, head)? {
            return Err(rusqlite::Error::InvalidQuery);
        }
        if let Some(base) = base {
            if !Self::review_base_matches(&tx, repo, number, base)? {
                return Err(rusqlite::Error::InvalidQuery);
            }
        }
        let unique = ids.iter().collect::<std::collections::HashSet<_>>();
        if unique.len() != ids.len() || ids.iter().any(|id| id.is_empty() || id.len() > 128) {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let at = now();
        // Retain the evidence that a prior HEAD was observed without reusing it
        // as permission to act on the current HEAD.
        tx.execute("update watcher_inbox set state='superseded',updated_at=? where repo=? and num=? and head<>? and state='received'",rusqlite::params![at,repo,number,head])?;
        let stale: bool = tx.query_row(
            "select exists(select 1 from watcher_inbox where repo=? and num=? and head<>? and state='received')",
            rusqlite::params![repo, number, head],
            |row| row.get(0),
        )?;
        if stale {
            return Err(rusqlite::Error::InvalidQuery);
        }
        for id in ids {
            tx.execute("insert into watcher_inbox(repo,num,head,comment_id,snapshot,state,received_at,updated_at) values(?,?,?,?,?,'received',?,?) on conflict(repo,num,head,comment_id) do update set snapshot=excluded.snapshot,state='received',updated_at=excluded.updated_at where watcher_inbox.state in ('received','superseded')",rusqlite::params![repo,number,head,id,updated,at,at])?;
            // Preserve completed receipts on replay; otherwise require the
            // current snapshot to have been persisted before analysis.
            let exists: bool = tx.query_row(
                "select exists(select 1 from watcher_inbox where repo=? and num=? and head=? and comment_id=? and (state='done' or (state='received' and snapshot=?)))",
                rusqlite::params![repo, number, head, id, updated],
                |row| row.get(0),
            )?;
            if !exists {
                return Err(rusqlite::Error::QueryReturnedNoRows);
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Reconcile previously received IDs only after a successful fresh comment
    /// read and remote snapshot recheck. Absence is NOT an acknowledgement;
    /// an ID seen again is eligible for a new receipt and authorization check.
    #[cfg(test)]
    pub fn reconcile_review_receipts(
        &self,
        repo: &str,
        number: i64,
        updated: &str,
        head: &str,
        observed: &[String],
    ) -> rusqlite::Result<usize> {
        self.reconcile_review_receipts_inner(repo, number, updated, (head, None), observed)
    }

    pub(crate) fn reconcile_review_receipts_for_base(
        &self,
        repo: &str,
        number: i64,
        updated: &str,
        target: (&str, &str),
        observed: &[String],
    ) -> rusqlite::Result<usize> {
        self.reconcile_review_receipts_inner(
            repo,
            number,
            updated,
            (target.0, Some(target.1)),
            observed,
        )
    }

    fn reconcile_review_receipts_inner(
        &self,
        repo: &str,
        number: i64,
        updated: &str,
        (head, base): (&str, Option<&str>),
        observed: &[String],
    ) -> rusqlite::Result<usize> {
        let mut c = self.0.lock().unwrap();
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if !Self::review_snapshot_matches(&tx, repo, number, updated, head)? {
            return Err(rusqlite::Error::InvalidQuery);
        }
        if let Some(base) = base {
            if !Self::review_base_matches(&tx, repo, number, base)? {
                return Err(rusqlite::Error::InvalidQuery);
            }
        }
        let unique = observed.iter().collect::<std::collections::HashSet<_>>();
        if unique.len() != observed.len()
            || observed.iter().any(|id| id.is_empty() || id.len() > 128)
        {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let inventory = json!(observed).to_string();
        let changed=tx.execute("update watcher_inbox set state='superseded',updated_at=? where repo=? and num=? and head=? and state='received' and not exists(select 1 from json_each(?) where value=watcher_inbox.comment_id)",rusqlite::params![now(),repo,number,head,inventory])?;
        let stale: bool = tx.query_row(
            "select exists(select 1 from watcher_inbox where repo=? and num=? and head=? and state='received' and not exists(select 1 from json_each(?) where value=watcher_inbox.comment_id))",
            rusqlite::params![repo, number, head, inventory],
            |row| row.get(0),
        )?;
        if stale {
            return Err(rusqlite::Error::InvalidQuery);
        }
        Self::clear_review_retry_if_complete(&tx, repo, number, head)?;
        tx.commit()?;
        Ok(changed)
    }

    /// Pending receipts override the normal timestamp/age polling shortcut.
    pub fn has_pending_review(&self, repo: &str, number: i64) -> rusqlite::Result<bool> {
        Ok(self.try_n("select exists(select 1 from watcher_inbox where repo=? and num=? and state='received')",crate::pa![repo.to_string(),number])?==1)
    }

    /// Reserve a retry window before any provider call. A process crash consumes
    /// an attempt instead of causing an immediate repeat. New snapshots reset the
    /// counter; repeated failures back off from ten minutes to one hour.
    #[cfg(test)]
    pub fn claim_review_attempt(
        &self,
        repo: &str,
        number: i64,
        updated: &str,
        head: &str,
        at: i64,
    ) -> rusqlite::Result<Option<ReviewAttempt>> {
        self.claim_review_attempt_inner(repo, number, updated, head, None, at)
    }

    pub(crate) fn claim_review_attempt_for_base(
        &self,
        repo: &str,
        number: i64,
        updated: &str,
        target: (&str, &str),
        at: i64,
    ) -> rusqlite::Result<Option<ReviewAttempt>> {
        self.claim_review_attempt_inner(repo, number, updated, target.0, Some(target.1), at)
    }

    fn review_base_matches(
        tx: &rusqlite::Transaction<'_>,
        repo: &str,
        number: i64,
        base: &str,
    ) -> rusqlite::Result<bool> {
        if !valid_git_sha(base) {
            return Err(rusqlite::Error::InvalidQuery);
        }
        tx.query_row(
            "select exists(select 1 from prs where repo=? and num=? and json_extract(d,'$.watcher_base_sha')=?)",
            rusqlite::params![repo, number, base],
            |row| row.get(0),
        )
    }

    fn claim_review_attempt_inner(
        &self,
        repo: &str,
        number: i64,
        updated: &str,
        head: &str,
        base: Option<&str>,
        at: i64,
    ) -> rusqlite::Result<Option<ReviewAttempt>> {
        let mut c = self.0.lock().unwrap();
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if !Self::review_snapshot_matches(&tx, repo, number, updated, head)? {
            return Err(rusqlite::Error::InvalidQuery);
        }
        if let Some(base) = base {
            if !Self::review_base_matches(&tx, repo, number, base)? {
                return Err(rusqlite::Error::InvalidQuery);
            }
        }
        let blocked = || -> rusqlite::Result<bool> {
            let active: bool = tx.query_row(
                "select exists(select 1 from jobs where repo=? and pr=?
                 and kind in ('review','rebase','mergecheck') and st not in ('done','drop'))",
                rusqlite::params![repo, number],
                |row| row.get(0),
            )?;
            Ok(active || Self::remote_pr_operation_pending(&tx, repo, number)?)
        };
        if blocked()? {
            return Ok(None);
        }
        let changed=tx.execute("insert into watcher_retry(repo,num,head,snapshot,attempts,next_attempt_at)
            values(?,?,?,?,1,?+600000)
            on conflict(repo,num) do update set
              head=excluded.head,snapshot=excluded.snapshot,
              attempts=case when watcher_retry.head<>excluded.head or watcher_retry.snapshot<>excluded.snapshot then 1 else min(watcher_retry.attempts+1,4) end,
              next_attempt_at=excluded.next_attempt_at-600000+case when watcher_retry.head<>excluded.head or watcher_retry.snapshot<>excluded.snapshot then 600000 else min(3600000,600000*(1 << min(watcher_retry.attempts,3))) end
            where watcher_retry.analysis_ticket is null and (watcher_retry.head<>excluded.head or watcher_retry.snapshot<>excluded.snapshot or watcher_retry.next_attempt_at<=excluded.next_attempt_at-600000)",
            rusqlite::params![repo,number,head,updated,at])?;
        if changed != 1 {
            return Ok(None);
        }
        let ticket = hex::encode(rand::random::<[u8; 16]>());
        if tx.execute(
            "update watcher_retry set analysis_ticket=? where repo=? and num=? and analysis_ticket is null",
            rusqlite::params![ticket, repo, number],
        )? != 1
        {
            return Err(rusqlite::Error::InvalidQuery);
        }
        // A successful UPDATE alone does not prove ownership. Do not return
        // a live reservation to the provider caller before checking its value.
        let persisted: bool = tx.query_row(
            "select exists(select 1 from watcher_retry where repo=? and num=? and head=? and snapshot=? and analysis_ticket=?)",
            rusqlite::params![repo, number, head, updated, ticket],
            |row| row.get(0),
        )?;
        if !persisted || !Self::review_snapshot_matches(&tx, repo, number, updated, head)? {
            return Err(rusqlite::Error::InvalidQuery);
        }
        if let Some(base) = base {
            if !Self::review_base_matches(&tx, repo, number, base)? {
                return Err(rusqlite::Error::InvalidQuery);
            }
        }
        if blocked()? {
            return Err(rusqlite::Error::InvalidQuery);
        }
        tx.commit()?;
        Ok(Some(ReviewAttempt {
            db: self.clone(),
            repo: repo.to_string(),
            number,
            ticket,
            base_sha: base.map(String::from),
        }))
    }

    // Cleanup may legitimately be a no-op while receipts are pending.
    // If none remain, the matching retry row must actually be removed.
    fn clear_review_retry_if_complete(
        tx: &rusqlite::Transaction<'_>,
        repo: &str,
        number: i64,
        head: &str,
    ) -> rusqlite::Result<()> {
        let pending: bool = tx.query_row(
            "select exists(select 1 from watcher_inbox where repo=? and num=? and head=? and state='received')",
            rusqlite::params![repo, number, head],
            |row| row.get(0),
        )?;
        if pending {
            return Ok(());
        }
        tx.execute(
            "delete from watcher_retry where repo=? and num=? and head=?",
            rusqlite::params![repo, number, head],
        )?;
        let retained: bool = tx.query_row(
            "select exists(select 1 from watcher_retry where repo=? and num=? and head=?)",
            rusqlite::params![repo, number, head],
            |row| row.get(0),
        )?;
        if retained {
            return Err(rusqlite::Error::InvalidQuery);
        }
        Ok(())
    }

    fn finish_review_inbox(
        tx: &rusqlite::Transaction<'_>,
        repo: &str,
        number: i64,
        head: &str,
        ids: &[String],
    ) -> rusqlite::Result<()> {
        for id in ids {
            tx.execute("update watcher_inbox set state='done',updated_at=? where repo=? and num=? and head=? and comment_id=? and state='received'",rusqlite::params![now(),repo,number,head,id])?;
            // Legacy callers may have no receipt. An existing pending
            // receipt, however, must not survive a successful acknowledgement.
            let pending: bool = tx.query_row(
                "select exists(select 1 from watcher_inbox where repo=? and num=? and head=? and comment_id=? and state='received')",
                rusqlite::params![repo, number, head, id],
                |row| row.get(0),
            )?;
            if pending {
                return Err(rusqlite::Error::InvalidQuery);
            }
        }
        Self::clear_review_retry_if_complete(tx, repo, number, head)?;
        Ok(())
    }

    #[cfg(test)]
    pub fn ack_pr_comments_with_reply(
        &self,
        repo: &str,
        number: i64,
        updated: &str,
        head: &str,
        ids: &[String],
        reply: &Value,
    ) -> rusqlite::Result<()> {
        self.ack_review_inner(repo, number, updated, (head, None), (ids, None), reply)
    }

    #[cfg(test)]
    pub(crate) fn ack_review_with_attempt(
        &self,
        repo: &str,
        number: i64,
        updated: &str,
        head: &str,
        batch: (&[String], Option<&ReviewAttempt>),
        reply: &Value,
    ) -> rusqlite::Result<()> {
        if batch.1.is_none() && (!batch.0.is_empty() || !reply.is_null()) {
            return Err(rusqlite::Error::InvalidQuery);
        }
        self.ack_review_inner(repo, number, updated, (head, None), batch, reply)
    }

    pub(crate) fn ack_review_for_base(
        &self,
        repo: &str,
        number: i64,
        updated: &str,
        target: (&str, &str),
        batch: (&[String], Option<&ReviewAttempt>),
        reply: &Value,
    ) -> rusqlite::Result<()> {
        if batch.1.is_none() && (!batch.0.is_empty() || !reply.is_null()) {
            return Err(rusqlite::Error::InvalidQuery);
        }
        self.ack_review_inner(
            repo,
            number,
            updated,
            (target.0, Some(target.1)),
            batch,
            reply,
        )
    }

    fn ack_review_inner(
        &self,
        repo: &str,
        number: i64,
        updated: &str,
        (head, base): (&str, Option<&str>),
        (ids, attempt): (&[String], Option<&ReviewAttempt>),
        reply: &Value,
    ) -> rusqlite::Result<()> {
        let mut c = self.0.lock().unwrap();
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if !Self::review_snapshot_matches(&tx, repo, number, updated, head)? {
            return Err(rusqlite::Error::InvalidQuery);
        }
        if let Some(base) = base {
            if !Self::review_base_matches(&tx, repo, number, base)? {
                return Err(rusqlite::Error::InvalidQuery);
            }
        }
        let unique = ids.iter().collect::<std::collections::HashSet<_>>();
        if unique.len() != ids.len() || ids.iter().any(|id| id.trim().is_empty() || id.len() > 128)
        {
            return Err(rusqlite::Error::InvalidQuery);
        }
        if let Some(attempt) = attempt {
            if !attempt.matches(&tx, self, repo, number, updated, head)? {
                return Err(rusqlite::Error::InvalidQuery);
            }
        } else if ids.is_empty() {
            // Empty observations must not consume a concurrent analysis or
            // advance the cursor past receipts admitted since the observation.
            let busy: bool = tx.query_row(
                "select exists(select 1 from watcher_retry where repo=? and num=? and analysis_ticket is not null) or exists(select 1 from watcher_inbox where repo=? and num=? and state='received')",
                rusqlite::params![repo, number, repo, number],
                |row| row.get(0),
            )?;
            if busy {
                return Err(rusqlite::Error::InvalidQuery);
            }
        }
        // Do not create an outbound action for a replayed or partially consumed batch.
        let mut consumed = false;
        for id in ids {
            let seen: bool = tx.query_row(
                "select exists(select 1 from cm where id=? or id=?)",
                rusqlite::params![format!("{repo}:{id}"), id],
                |r| r.get(0),
            )?;
            consumed |= seen;
        }
        if consumed && !reply.is_null() {
            return Err(rusqlite::Error::InvalidQuery);
        }
        Self::queue_watcher_reply(&tx, repo, number, head, ids, reply)?;
        Self::ack_comments_in_tx(&tx, repo, number, updated, ids)?;
        Self::finish_review_inbox(&tx, repo, number, head, ids)?;
        tx.commit()?;
        crate::app::chg();
        Ok(())
    }

    /// Public diagnostics expose only aggregate states, never reply content.
    pub fn watcher_outbox_counts(&self) -> rusqlite::Result<Value> {
        let rows = self.try_all(
            "select state,count(*) n from watcher_outbox group by state",
            vec![],
        )?;
        let mut result = json!({"pending":0,"uncertain":0,"sent":0,"cancelled":0});
        for row in rows {
            let state = row["state"].as_str().ok_or(rusqlite::Error::InvalidQuery)?;
            if !matches!(state, "pending" | "uncertain" | "sent" | "cancelled") {
                return Err(rusqlite::Error::InvalidQuery);
            }
            result[state] = row["n"].clone();
        }
        Ok(result)
    }

    /// Owner-only inventory via the authenticated local API. Include unresolved
    /// entries first and cap each page, without exposing reply bodies in state().
    pub fn watcher_outbox_page(&self, offset: i64) -> rusqlite::Result<Vec<Value>> {
        if !(0..=100_000).contains(&offset) {
            return Err(rusqlite::Error::InvalidQuery);
        }
        self.try_all("select id,repo,num,author,body,state,created,updated from watcher_outbox order by case when state in ('pending','uncertain') then 0 else 1 end,created desc,id limit 51 offset ?",crate::pa![offset])
    }

    #[cfg(test)]
    fn claim_watcher_reply(&self, id: &str, author: &str) -> rusqlite::Result<bool> {
        let rows = self.try_all(
            "select * from watcher_outbox where id=?",
            crate::pa![id.to_string()],
        )?;
        match rows.as_slice() {
            [] => Ok(false),
            [row] => self.claim_watcher_reply_for_snapshot(row, author),
            _ => Err(rusqlite::Error::InvalidQuery),
        }
    }

    /// Persist the uncertain state BEFORE the external POST. A crash or
    /// ambiguous response must never automatically issue a second POST.
    /// Bind the claim to the payload observed by the delivery worker.
    pub(crate) fn claim_watcher_reply_for_snapshot(
        &self,
        expected: &Value,
        author: &str,
    ) -> rusqlite::Result<bool> {
        let (Some(id), Some(repo), Some(number), Some(body), Some(head), Some(created)) = (
            expected["id"].as_str(),
            expected["repo"].as_str(),
            expected["num"].as_i64(),
            expected["body"].as_str(),
            expected["source_head"].as_str(),
            expected["created"].as_i64(),
        ) else {
            return Err(rusqlite::Error::InvalidQuery);
        };
        if expected["author"].as_str() != Some(author) || expected["state"] != "pending" {
            return Ok(false);
        }
        let mut c = self.0.lock().unwrap();
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        // Rotation intentionally changes updated; it is not payload identity.
        let matches = |state: &str| -> rusqlite::Result<bool> {
            tx.query_row(
                "select exists(select 1 from watcher_outbox where id=? and author=? and state=? and repo=? and num=? and body=? and source_head=? and created=? and exists(select 1 from rp where full=watcher_outbox.repo and on_=1) and source_head<>'' and exists(select 1 from prs where repo=watcher_outbox.repo and num=watcher_outbox.num and st='open' and case when json_valid(d) then json_extract(d,'$.watcher_head') end=watcher_outbox.source_head))",
                rusqlite::params![id, author, state, repo, number, body, head, created],
                |row| row.get(0),
            )
        };
        if !matches("pending")? {
            return Ok(false);
        }
        let changed = tx.execute(
            "update watcher_outbox set state='uncertain',updated=? where id=? and author=? and state='pending'",
            rusqlite::params![now(), id, author],
        )?;
        if changed != 1 || !matches("uncertain")? {
            return Err(rusqlite::Error::InvalidQuery);
        }
        tx.commit()?;
        Ok(true)
    }

    // Cursor checkpoints are scheduling hints, never send authorizations.
    pub(crate) fn load_watcher_delivery_cursor(
        &self,
        author: &str,
        state: &str,
    ) -> rusqlite::Result<Option<(i64, String)>> {
        if !matches!(state, "pending" | "uncertain") || author.is_empty() {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let key = format!("watcher:delivery-cursor:{state}:{author}");
        let rows = self.try_all("select v from kv where k=?", crate::pa![key])?;
        match rows.as_slice() {
            [] => Ok(None),
            [row] => serde_json::from_str(row["v"].as_str().ok_or(rusqlite::Error::InvalidQuery)?)
                .map(Some)
                .map_err(|_| rusqlite::Error::InvalidQuery),
            _ => Err(rusqlite::Error::InvalidQuery),
        }
    }

    pub(crate) fn save_watcher_delivery_cursor(
        &self,
        author: &str,
        state: &str,
        updated: i64,
        id: &str,
    ) -> rusqlite::Result<()> {
        if !matches!(state, "pending" | "uncertain") || author.is_empty() || id.is_empty() {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let key = format!("watcher:delivery-cursor:{state}:{author}");
        let value = json!([updated, id]).to_string();
        let mut c = self.0.lock().unwrap();
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "insert into kv(k,v) values(?,?) on conflict(k) do update set v=excluded.v",
            rusqlite::params![key, value],
        )?;
        let persisted: bool = tx.query_row(
            "select exists(select 1 from kv where k=? and v=?)",
            rusqlite::params![key, value],
            |row| row.get(0),
        )?;
        if changed != 1 || !persisted {
            return Err(rusqlite::Error::InvalidQuery);
        }
        tx.commit()
    }

    // Rotate only the exact observed row. Do not resurrect a cancelled reply
    // or move a newer observation backwards.
    pub(crate) fn rotate_watcher_reply(&self, expected: &Value, at: i64) -> rusqlite::Result<bool> {
        let (
            Some(id),
            Some(repo),
            Some(number),
            Some(author),
            Some(body),
            Some(head),
            Some(created),
            Some(state),
            Some(previous),
        ) = (
            expected["id"].as_str(),
            expected["repo"].as_str(),
            expected["num"].as_i64(),
            expected["author"].as_str(),
            expected["body"].as_str(),
            expected["source_head"].as_str(),
            expected["created"].as_i64(),
            expected["state"].as_str(),
            expected["updated"].as_i64(),
        )
        else {
            return Err(rusqlite::Error::InvalidQuery);
        };
        if !matches!(state, "pending" | "uncertain") {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let mut c = self.0.lock().unwrap();
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let matches = |updated: i64| -> rusqlite::Result<bool> {
            tx.query_row(
                "select exists(select 1 from watcher_outbox where id=? and repo=? and num=? and author=? and body=? and source_head=? and created=? and state=? and updated=?)",
                rusqlite::params![id, repo, number, author, body, head, created, state, updated],
                |row| row.get(0),
            )
        };
        if !matches(previous)? {
            return Ok(false);
        }
        let at = at.max(previous);
        let changed = tx.execute(
            "update watcher_outbox set updated=? where id=? and author=? and state=? and updated=?",
            rusqlite::params![at, id, author, state, previous],
        )?;
        if changed != 1 || !matches(at)? {
            return Err(rusqlite::Error::InvalidQuery);
        }
        tx.commit()?;
        Ok(true)
    }

    #[cfg(test)]
    fn finish_watcher_reply(&self, id: &str, state: &str) -> rusqlite::Result<bool> {
        let rows = self.try_all(
            "select * from watcher_outbox where id=?",
            crate::pa![id.to_string()],
        )?;
        match rows.as_slice() {
            [] => Ok(false),
            [row] => self.finish_watcher_reply_for_snapshot(row, state),
            _ => Err(rusqlite::Error::InvalidQuery),
        }
    }

    pub(crate) fn finish_watcher_reply_for_snapshot(
        &self,
        expected: &Value,
        state: &str,
    ) -> rusqlite::Result<bool> {
        let source = match state {
            "sent" => "uncertain",
            "cancelled" => "pending",
            _ => return Err(rusqlite::Error::InvalidQuery),
        };
        let (
            Some(id),
            Some(repo),
            Some(number),
            Some(author),
            Some(body),
            Some(head),
            Some(created),
        ) = (
            expected["id"].as_str(),
            expected["repo"].as_str(),
            expected["num"].as_i64(),
            expected["author"].as_str(),
            expected["body"].as_str(),
            expected["source_head"].as_str(),
            expected["created"].as_i64(),
        )
        else {
            return Err(rusqlite::Error::InvalidQuery);
        };
        let mut c = self.0.lock().unwrap();
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        // Completion after POST uses the original pending payload. The actual
        // source state must be uncertain. Rotation may change updated.
        // Unlike claim, reconciliation must work after PR/repo retirement.
        let matches = |status: &str| -> rusqlite::Result<bool> {
            tx.query_row(
                "select exists(select 1 from watcher_outbox where id=? and state=? and repo=? and num=? and author=? and body=? and source_head=? and created=?)",
                rusqlite::params![id, status, repo, number, author, body, head, created],
                |row| row.get(0),
            )
        };
        if !matches(source)? {
            return Ok(false);
        }
        let changed = tx.execute(
            "update watcher_outbox set state=?,updated=? where id=? and state=?",
            rusqlite::params![state, now(), id, source],
        )?;
        if changed != 1 || !matches(state)? {
            return Err(rusqlite::Error::InvalidQuery);
        }
        tx.commit()?;
        crate::app::chg();
        Ok(true)
    }

    /// Atomically acknowledge a successfully processed comment batch and its PR cursor.
    // Read remote-effect fences inside the same transaction as job admission.
    // A corrupt pending branch record is an error, never permission.
    pub(crate) fn remote_pr_operation_pending(
        tx: &rusqlite::Transaction<'_>,
        repo: &str,
        number: i64,
    ) -> rusqlite::Result<bool> {
        let merge_key = format!("steward:merge_attempt:{repo}#{number}");
        let receipt_key = format!("steward:merged:{repo}#{number}");
        let merge: bool = tx.query_row(
            "select exists(select 1 from kv where k in (?1,?2))",
            rusqlite::params![merge_key, receipt_key],
            |row| row.get(0),
        )?;
        Ok(merge || crate::steward_merge::pending_branch_update(tx, repo, number)?)
    }

    // Independent job admission must also respect a live provider analysis.
    // Review admission from the owner of that analysis uses its exact ticket.
    pub(crate) fn pr_operation_blocks_job(
        tx: &rusqlite::Transaction<'_>,
        repo: &str,
        number: i64,
    ) -> rusqlite::Result<bool> {
        let analysis: bool = tx.query_row(
            "select exists(select 1 from watcher_retry where repo=? and num=?
             and analysis_ticket is not null)",
            rusqlite::params![repo, number],
            |row| row.get(0),
        )?;
        Ok(analysis || Self::remote_pr_operation_pending(tx, repo, number)?)
    }

    /// Admit a Watcher rebase only against the observed open PR, and serialize
    /// admission with review and mergecheck jobs in the same SQLite transaction.
    pub fn queue_watcher_rebase(
        &self,
        repo: &str,
        number: i64,
        updated: &str,
        head: &str,
        request: &Value,
    ) -> rusqlite::Result<bool> {
        let mut c = self.0.lock().unwrap();
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if !Self::review_snapshot_matches(&tx, repo, number, updated, head)? {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let active:bool=tx.query_row(
            "select exists(select 1 from jobs where repo=? and pr=? and ((kind in ('review','rebase','mergecheck') and st not in ('done','drop')) or (kind='rebase' and t1>?)))",
            rusqlite::params![repo,number,now()-86_400_000],|r|r.get(0))?;
        if active || Self::pr_operation_blocks_job(&tx, repo, number)? {
            return Ok(false);
        }
        let title = request["title"]
            .as_str()
            .ok_or(rusqlite::Error::InvalidQuery)?;
        let url = request["url"]
            .as_str()
            .ok_or(rusqlite::Error::InvalidQuery)?;
        let why = request["why"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .ok_or(rusqlite::Error::InvalidQuery)?;
        let mut data = request["data"]
            .as_object()
            .cloned()
            .ok_or(rusqlite::Error::InvalidQuery)?;
        for key in ["branch", "head"] {
            if !data
                .get(key)
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty())
            {
                return Err(rusqlite::Error::InvalidQuery);
            }
        }
        data.insert("watcher_observed_head".into(), json!(head));
        data.insert("watcher_observed_at".into(), json!(updated));
        // The Steward's fresh read is not authorization if repository
        // activation or the tracked default branch changed before commit.
        let token = data
            .get("steward_rebase_activation")
            .and_then(Value::as_str)
            .filter(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or(rusqlite::Error::InvalidQuery)?;
        let base = data
            .get("steward_rebase_base_ref")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or(rusqlite::Error::InvalidQuery)?;
        let base_sha = data
            .get("steward_rebase_base_sha")
            .and_then(Value::as_str)
            .filter(|sha| valid_git_sha(sha))
            .ok_or(rusqlite::Error::InvalidQuery)?;
        let current = || -> rusqlite::Result<bool> {
            tx.query_row(
                "select exists(select 1 from rp join prs on prs.repo=rp.full
                 where rp.full=?1 and rp.on_=1 and rp.steward_activation=?2
                 and prs.num=?3 and prs.st='open' and prs.upd=?5
                 and case when json_valid(prs.d) then
                     json_extract(prs.d,'$.default_branch')=?4
                     and json_extract(prs.d,'$.base')=?4
                     and json_extract(prs.d,'$.watcher_head')=?6
                     and json_extract(prs.d,'$.watcher_base_sha')=?7
                 end)",
                rusqlite::params![repo, token, number, base, updated, head, base_sha],
                |row| row.get(0),
            )
        };
        if !current()? {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let t = now();
        let encoded = json!(&data).to_string();
        if tx.execute("insert into jobs(repo,num,kind,title,url,st,why,d,pr,prio,t0,t1) values(?,?,'rebase',?,?,'ready',?,?,?,-1.0,?,?)",
            rusqlite::params![repo,number,title,url,why,encoded,number,t,t])? != 1 {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let job = tx.last_insert_rowid();
        let persisted: bool = tx.query_row(
            "select exists(select 1 from jobs where id=?1 and repo=?2 and num=?3 and pr=?3 and kind='rebase' and st='ready' and title=?4 and url=?5 and why=?6 and d=?7 and prio=-1.0 and t0=?8 and t1=?8)",
            rusqlite::params![job, repo, number, title, url, why, encoded, t],
            |row| row.get(0),
        )?;
        let pending = Self::pr_operation_blocks_job(&tx, repo, number)?;
        if !persisted || !current()? || pending {
            return Err(rusqlite::Error::InvalidQuery);
        }
        tx.commit()?;
        crate::app::chg();
        crate::app::schedule_wake();
        Ok(true)
    }

    /// Queue a review and acknowledge its source comments in the same transaction.
    /// If another review is active, do not acknowledge the batch: retry it later.
    #[cfg(test)]
    pub fn queue_review_and_ack(
        &self,
        repo: &str,
        number: i64,
        updated: &str,
        ids: &[String],
        request: &Value,
    ) -> rusqlite::Result<bool> {
        self.queue_review_inner(repo, number, updated, ids, request, None)
    }

    pub(crate) fn queue_review_with_attempt(
        &self,
        repo: &str,
        number: i64,
        updated: &str,
        ids: &[String],
        request: &Value,
        attempt: &ReviewAttempt,
    ) -> rusqlite::Result<bool> {
        self.queue_review_inner(repo, number, updated, ids, request, Some(attempt))
    }

    fn queue_review_inner(
        &self,
        repo: &str,
        number: i64,
        updated: &str,
        ids: &[String],
        request: &Value,
        attempt: Option<&ReviewAttempt>,
    ) -> rusqlite::Result<bool> {
        let mut c = self.0.lock().unwrap();
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let head = request["data"]["source_head"]
            .as_str()
            .ok_or(rusqlite::Error::InvalidQuery)?;
        let open = Self::review_snapshot_matches(&tx, repo, number, updated, head)?;
        if let Some(attempt) = attempt {
            if !attempt.matches(&tx, self, repo, number, updated, head)? {
                return Err(rusqlite::Error::InvalidQuery);
            }
        }
        let unique = ids.iter().collect::<std::collections::HashSet<_>>();
        if !open
            || ids.is_empty()
            || unique.len() != ids.len()
            || ids.iter().any(|id| id.trim().is_empty() || id.len() > 128)
        {
            return Err(rusqlite::Error::InvalidQuery);
        }
        for id in ids {
            let acknowledged: bool = tx.query_row(
                "select exists(select 1 from cm where id=? or id=?)",
                rusqlite::params![format!("{repo}:{id}"), id],
                |row| row.get(0),
            )?;
            if acknowledged {
                return Ok(false);
            }
        }
        let active: i64 = tx.query_row(
            "select count(*) from jobs where repo=? and pr=? and kind in ('review','rebase','mergecheck') and st not in ('done','drop')",
            rusqlite::params![repo, number], |row| row.get(0),
        )?;
        if active != 0 || Self::remote_pr_operation_pending(&tx, repo, number)? {
            return Ok(false);
        }
        let title = request["title"]
            .as_str()
            .ok_or(rusqlite::Error::InvalidQuery)?;
        let url = request["url"]
            .as_str()
            .ok_or(rusqlite::Error::InvalidQuery)?;
        let change = request["change"]
            .as_str()
            .filter(|v| !v.trim().is_empty())
            .ok_or(rusqlite::Error::InvalidQuery)?;
        let mut data = request["data"]
            .as_object()
            .cloned()
            .ok_or(rusqlite::Error::InvalidQuery)?;
        data.insert("source_comments".into(), json!(ids));
        data.insert("source_updated_at".into(), json!(updated));
        let t = now();
        let encoded = json!(data).to_string();
        if tx.execute("insert into jobs(repo,num,kind,title,url,st,why,d,pr,prio,t0,t1) values(?,?,'review',?,?,'ready',?,?,?,-1.0,?,?)",
            rusqlite::params![repo, number, title, url, change, encoded, number, t, t])? != 1 {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let job = tx.last_insert_rowid();
        Self::queue_watcher_reply(&tx, repo, number, head, ids, &request["reply"])?;
        Self::ack_comments_in_tx(&tx, repo, number, updated, ids)?;
        Self::finish_review_inbox(&tx, repo, number, head, ids)?;
        let persisted: bool = tx.query_row(
            "select exists(select 1 from jobs where id=?1 and repo=?2 and num=?3 and pr=?3 and kind='review' and st='ready' and title=?4 and url=?5 and why=?6 and d=?7 and prio=-1.0 and t0=?8 and t1=?8)",
            rusqlite::params![job, repo, number, title, url, change, encoded, t],
            |row| row.get(0),
        )?;
        if !persisted || Self::remote_pr_operation_pending(&tx, repo, number)? {
            return Err(rusqlite::Error::InvalidQuery);
        }
        tx.commit()?;
        crate::app::chg();
        crate::app::schedule_wake();
        Ok(true)
    }

    /// Atomic follow-up admission and acknowledgement. A replay cannot create a
    /// second follow-up, and an already active follow-up leaves new input pending.
    // Late follow-ups must use the exact observed merged PR timestamp.
    const MERGED_SNAPSHOT: &'static str =
        "select exists(select 1 from prs where repo=? and num=? and st='merged' and upd=? and exists(select 1 from rp where full=prs.repo and on_=1))";

    fn ack_merged_in_tx(
        tx: &rusqlite::Transaction<'_>,
        repo: &str,
        number: i64,
        updated: &str,
        ids: &[String],
        complete: bool,
    ) -> rusqlite::Result<()> {
        let matched: bool = tx.query_row(
            Self::MERGED_SNAPSHOT,
            rusqlite::params![repo, number, updated],
            |row| row.get(0),
        )?;
        let unique = ids.iter().collect::<std::collections::HashSet<_>>();
        if !matched || unique.len() != ids.len() || ids.iter().any(|id| id.trim().is_empty()) {
            return Err(rusqlite::Error::InvalidQuery);
        }
        if complete {
            Self::ack_comments_in_tx(tx, repo, number, updated, ids)?;
        } else {
            // Keep the old cursor so deferred input is observed again.
            for id in ids {
                Self::persist_comment_ack(tx, repo, id)?;
            }
        }
        Ok(())
    }

    pub fn ack_merged_comments(
        &self,
        repo: &str,
        number: i64,
        updated: &str,
        ids: &[String],
        complete: bool,
    ) -> rusqlite::Result<()> {
        let mut c = self.0.lock().unwrap();
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        Self::ack_merged_in_tx(&tx, repo, number, updated, ids, complete)?;
        tx.commit()?;
        crate::app::chg();
        Ok(())
    }

    pub fn queue_followup_and_ack(
        &self,
        repo: &str,
        number: i64,
        updated: &str,
        ids: &[String],
        request: &Value,
        complete: bool,
    ) -> rusqlite::Result<bool> {
        let mut c = self.0.lock().unwrap();
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let merged: bool = tx.query_row(
            Self::MERGED_SNAPSHOT,
            rusqlite::params![repo, number, updated],
            |r| r.get(0),
        )?;
        if !merged
            || ids.is_empty()
            || ids.iter().any(|id| id.trim().is_empty())
            || ids.iter().collect::<std::collections::HashSet<_>>().len() != ids.len()
        {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let mut seen = 0;
        for id in ids {
            let acknowledged: bool = tx.query_row(
                "select exists(select 1 from cm where id=? or id=?)",
                rusqlite::params![format!("{repo}:{id}"), id],
                |r| r.get(0),
            )?;
            if acknowledged {
                seen += 1;
            }
        }
        if seen == ids.len() {
            Self::ack_merged_in_tx(&tx, repo, number, updated, ids, complete)?;
            tx.commit()?;
            return Ok(true);
        }
        // The caller must re-read a partially processed batch instead of
        // associating an already-consumed comment with a new action.
        if seen != 0 {
            return Ok(false);
        }
        let active:bool=tx.query_row(
            "select exists(select 1 from jobs where repo=? and kind='fix' and json_extract(d,'$.after')=? and st not in ('done','drop'))",
            rusqlite::params![repo,number],|r|r.get(0))?;
        if active {
            return Ok(false);
        }
        let title = request["title"]
            .as_str()
            .filter(|v| !v.trim().is_empty())
            .ok_or(rusqlite::Error::InvalidQuery)?;
        let url = request["url"]
            .as_str()
            .ok_or(rusqlite::Error::InvalidQuery)?;
        let why = request["why"]
            .as_str()
            .ok_or(rusqlite::Error::InvalidQuery)?;
        let body = request["body"]
            .as_str()
            .filter(|v| !v.trim().is_empty())
            .ok_or(rusqlite::Error::InvalidQuery)?;
        let t = now();
        let encoded = json!({
            "title": title,
            "body": body,
            "after": number,
            "source_comments": ids,
            "ext": {"src": format!("merged PR {repo} comments")}
        })
        .to_string();
        if tx.execute("insert into jobs(repo,num,kind,title,url,st,why,d,prio,t0,t1) values(?,0,'fix',?,?,'vet',?,?,-1.0,?,?)",
            rusqlite::params![repo,title,url,why,encoded,t,t])? != 1 {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let job = tx.last_insert_rowid();
        Self::ack_merged_in_tx(&tx, repo, number, updated, ids, complete)?;
        let persisted: bool = tx.query_row(
            "select exists(select 1 from jobs where id=?1 and repo=?2 and num=0 and pr is null and kind='fix' and st='vet' and title=?3 and url=?4 and why=?5 and d=?6 and prio=-1.0 and t0=?7 and t1=?7)",
            rusqlite::params![job, repo, title, url, why, encoded, t],
            |row| row.get(0),
        )?;
        if !persisted {
            return Err(rusqlite::Error::InvalidQuery);
        }
        tx.commit()?;
        crate::app::chg();
        Ok(true)
    }

    pub fn comment_acknowledged(&self, repo: &str, id: &str) -> rusqlite::Result<bool> {
        let c = self.0.lock().unwrap();
        let count: i64 = c.query_row(
            "select count(*) from cm where id=? or id=?",
            rusqlite::params![format!("{repo}:{id}"), id],
            |row| row.get(0),
        )?;
        Ok(count != 0)
    }

    /// Admit an exact internal Hunter duplicate at most once while the prior
    /// candidate is active. Different locations and subsequent regressions
    /// after a completed/dropped candidate remain eligible for human triage.
    /// The originating hunt must still be active and authorized. A revoked
    /// policy has its own outcome, distinct from duplicates and database errors.
    #[cfg(test)]
    pub fn queue_hunter_find(
        &self,
        repo: &str,
        hunt_id: i64,
        data: &Value,
    ) -> rusqlite::Result<HunterFinding> {
        let mut c = self.0.lock().unwrap();
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let result = Self::queue_hunter_find_on(&tx, repo, hunt_id, data)?;
        tx.commit()?;
        if result == HunterFinding::Queued {
            crate::app::chg();
        }
        Ok(result)
    }

    /// The caller owns an IMMEDIATE transaction, including any result receipt.
    pub(crate) fn queue_hunter_find_on(
        tx: &rusqlite::Transaction<'_>,
        repo: &str,
        hunt_id: i64,
        data: &Value,
    ) -> rusqlite::Result<HunterFinding> {
        let title = data["title"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or(rusqlite::Error::InvalidQuery)?;
        let location = data["hunt"]["where"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or(rusqlite::Error::InvalidQuery)?;
        if !data["body"].as_str().is_some_and(|s| !s.trim().is_empty())
            || !data["hunt"]["proof"]
                .as_str()
                .is_some_and(|s| !s.trim().is_empty())
        {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let display = title.chars().take(200).collect::<String>();
        let t = now();
        let authorized = |connection: &Connection| -> rusqlite::Result<bool> {
            connection.query_row(
                "select exists(select 1 from rp join jobs j on j.repo=rp.full
                 where rp.full=? and rp.on_=1 and rp.hunt=1 and trim(rp.ci)<>''
                 and j.id=? and j.kind='hunt' and j.st='hunt')",
                rusqlite::params![repo, hunt_id],
                |row| row.get(0),
            )
        };
        if !authorized(tx)? {
            return Ok(HunterFinding::Revoked);
        }
        let duplicates = |connection: &Connection| -> rusqlite::Result<i64> {
            connection.query_row(
                "select count(*) from jobs where repo=? and num=0 and kind='fix'
                 and st not in ('done','drop')
                 and lower(trim(json_extract(d,'$.title')))=lower(?)
                 and trim(json_extract(d,'$.hunt.where'))=?",
                rusqlite::params![repo, title, location],
                |row| row.get(0),
            )
        };
        if duplicates(tx)? > 0 {
            return Ok(HunterFinding::Duplicate);
        }
        let url = format!("https://github.com/{repo}");
        let raw = data.to_string();
        if tx.execute(
            "insert into jobs(repo,num,kind,title,url,st,why,d,prio,t0,t1)
             values(?1,0,'fix',?2,?3,'vet','found by Hunter',?4,0,?5,?5)",
            rusqlite::params![repo, display, url, raw, t],
        )? != 1
        {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let id = tx.last_insert_rowid();
        let retained: bool = tx.query_row(
            "select exists(select 1 from jobs where id=?1 and repo=?2 and num=0 and kind='fix'
             and title=?3 and url=?4 and st='vet' and why='found by Hunter' and d=?5
             and pr is null and prio=0 and t0=?6 and t1=?6)",
            rusqlite::params![id, repo, display, url, raw, t],
            |row| row.get(0),
        )?;
        if id <= 0 || !retained || !authorized(tx)? || duplicates(tx)? != 1 {
            return Err(rusqlite::Error::InvalidQuery);
        }
        Ok(HunterFinding::Queued)
    }

    /// Queue a Hunter only after the repository policy and unique live job
    /// have been checked under a write transaction. Confirm the exact row
    /// before advertising work to the scheduler.
    pub(crate) fn queue_hunter(&self, repo: &str) -> rusqlite::Result<Option<i64>> {
        let title = format!("Hunt for bugs in {repo}");
        let url = format!("https://github.com/{repo}");
        let t = now();
        let mut c = self.0.lock().unwrap();
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let eligible = |connection: &Connection| -> rusqlite::Result<bool> {
            connection.query_row(
                "select count(*)=1 from rp where full=? and on_=1 and hunt=1 and trim(ci)<>''",
                [repo],
                |row| row.get(0),
            )
        };
        let live = |connection: &Connection| -> rusqlite::Result<i64> {
            connection.query_row(
                "select count(*) from jobs where repo=? and kind='hunt' and st not in ('done','drop','park')",
                [repo],
                |row| row.get(0),
            )
        };
        if !eligible(&tx)? || live(&tx)? != 0 {
            return Ok(None);
        }
        if tx.execute(
            "insert into jobs(repo,num,kind,title,url,st,why,d,pr,prio,t0,t1)
             values(?1,0,'hunt',?2,?3,'ready','hunter slot','{}',null,99,?4,?4)",
            rusqlite::params![repo, title, url, t],
        )? != 1
        {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let id = tx.last_insert_rowid();
        let retained: bool = tx.query_row(
            "select exists(select 1 from jobs where id=?1 and repo=?2 and num=0 and kind='hunt'
             and title=?3 and url=?4 and st='ready' and why='hunter slot' and d='{}'
             and pr is null and prio=99 and t0=?5 and t1=?5)",
            rusqlite::params![id, repo, title, url, t],
            |row| row.get(0),
        )?;
        if id <= 0 || !retained || !eligible(&tx)? || live(&tx)? != 1 {
            return Err(rusqlite::Error::InvalidQuery);
        }
        tx.commit()?;
        drop(c);
        crate::app::chg();
        crate::app::schedule_wake();
        Ok(Some(id))
    }

    // Test fixture insert; production callers use typed transactional operations.
    #[cfg(test)]
    #[expect(
        clippy::too_many_arguments,
        reason = "Typed insert mirrors the existing jobs schema"
    )]
    pub fn jnew(
        &self,
        repo: &str,
        num: i64,
        kind: &str,
        title: &str,
        url: &str,
        st: &str,
        why: &str,
        d: Value,
        pr: Option<i64>,
        prio: f64,
    ) -> i64 {
        let t = now();
        let id = self.run("insert into jobs(repo,num,kind,title,url,st,why,d,pr,prio,t0,t1) values(?,?,?,?,?,?,?,?,?,?,?,?)", crate::pa![repo.to_string(), num, kind.to_string(), title.to_string(), url.to_string(), st.to_string(), why.to_string(), d.to_string(), pr, prio, t, t]);
        if id > 0 && matches!(st, "ready" | "submit") {
            crate::app::schedule_wake();
        }
        id
    }
}

#[derive(Clone, Debug)]
pub struct Job {
    pub id: i64,
    pub repo: String,
    pub num: i64,
    pub kind: String,
    pub title: String,
    #[allow(dead_code)]
    pub url: String,
    pub st: String,
    pub why: String,
    pub d: Value,
    pub pr: Option<i64>,
    pub t0: i64,
}

impl Job {
    pub fn of(v: Value) -> Job {
        Job {
            id: v["id"].as_i64().unwrap_or(0),
            repo: v["repo"].as_str().unwrap_or("").into(),
            num: v["num"].as_i64().unwrap_or(0),
            kind: v["kind"].as_str().unwrap_or("fix").into(),
            title: v["title"].as_str().unwrap_or("").into(),
            url: v["url"].as_str().unwrap_or("").into(),
            st: v["st"].as_str().unwrap_or("").into(),
            why: v["why"].as_str().unwrap_or("").into(),
            d: if v["d"].is_object() {
                v["d"].clone()
            } else {
                json!({})
            },
            pr: v["pr"].as_i64(),
            t0: v["t0"].as_i64().unwrap_or(0),
        }
    }
    pub fn s(&self, k: &str) -> String {
        self.d[k].as_str().unwrap_or("").to_string()
    }
    pub fn h(&self) -> String {
        self.s("h")
    }
    pub fn hunt(&self) -> bool {
        self.d["hunt"].is_object()
    }
    pub fn ext(&self) -> bool {
        self.d["ext"].is_object() || self.legacy_merged_report()
    }
    pub fn ext_source(&self) -> String {
        self.d["ext"]["src"]
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                self.legacy_merged_report()
                    .then(|| format!("merged PR {} comments", self.repo))
            })
            .unwrap_or_else(|| "an external tool".into())
    }
    pub fn valid_external_report(&self) -> bool {
        if self.num != 0 || self.pr.is_some() || self.repo.trim().is_empty() {
            return false;
        }
        let Some(data) = self.d.as_object() else {
            return false;
        };
        if data.contains_key("hunt") {
            return false;
        }
        let has_merged_markers = data.contains_key("after") || data.contains_key("source_comments");
        let merged_source = format!("merged PR {} comments", self.repo);
        if data.contains_key("ext") {
            self.d["ext"].is_object()
                && self.d["title"]
                    .as_str()
                    .is_some_and(|value| !value.trim().is_empty())
                && self.d["body"]
                    .as_str()
                    .is_some_and(|value| !value.trim().is_empty())
                && self.d["ext"]["src"]
                    .as_str()
                    .is_some_and(|value| !value.trim().is_empty())
                && (!has_merged_markers
                    || (self.legacy_merged_report()
                        && self.d["ext"]["src"].as_str() == Some(merged_source.as_str())))
        } else {
            has_merged_markers && self.legacy_merged_report()
        }
    }
    pub fn legacy_merged_report(&self) -> bool {
        self.num == 0
            && self.d["after"].as_i64().is_some_and(|number| number > 0)
            && self.d["source_comments"].as_array().is_some_and(|ids| {
                !ids.is_empty()
                    && ids.iter().all(|id| {
                        id.as_str()
                            .is_some_and(|value| !value.trim().is_empty() && value.len() <= 128)
                    })
            })
            && self.d["title"]
                .as_str()
                .is_some_and(|value| !value.trim().is_empty())
            && self.d["body"]
                .as_str()
                .is_some_and(|value| !value.trim().is_empty())
    }
    pub fn feat(&self) -> bool {
        self.d["feat"].as_bool().unwrap_or(false)
    }
    pub fn opt(&self) -> bool {
        self.d["opt"].as_bool().unwrap_or(false)
    }
    pub fn own(&self) -> bool {
        self.hunt() || self.ext()
    }
    pub fn wh(&self) -> String {
        self.d["hunt"]["where"]
            .as_str()
            .or(self.d["ext"]["where"].as_str())
            .unwrap_or("")
            .to_string()
    }
    pub fn orig(&self) -> String {
        if self.hunt() {
            "Bug found by our own testing (there is no GitHub issue; do not reference one)".into()
        } else if self.ext() {
            format!("Bug report sent to us directly from {} (there is no GitHub issue; do not reference one)", self.ext_source())
        } else if self.opt() {
            format!(
                "Behaviour-preserving optimization request, issue #{}",
                self.num
            )
        } else if self.feat() {
            format!("Feature request, issue #{}", self.num)
        } else if self.opt() {
            format!(
                "Behaviour-preserving optimization request, issue #{}",
                self.num
            )
        } else {
            format!("Issue #{}", self.num)
        }
    }
    pub fn tag(&self) -> String {
        if self.ext() {
            format!("{} report {}", self.repo, self.id)
        } else if self.hunt() || self.num == 0 {
            format!("{} find {}", self.repo, self.id)
        } else {
            format!("{}#{}", self.repo, self.num)
        }
    }
}

pub fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

pub fn day() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

pub fn day0() -> i64 {
    let n = chrono::Local::now();
    n.date_naive()
        .and_hms_opt(0, 0, 0)
        .and_then(|d| d.and_local_timezone(chrono::Local).single())
        .map(|d| d.timestamp_millis())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watcher_metadata_requires_exact_readback_and_preserves_concurrent_fields() {
        let db = Db::mem();
        let head = "a".repeat(40);
        let base = "b".repeat(40);
        let next = "c".repeat(40);
        db.run("insert into rp(full,on_) values('o/r',1)", pa![]);
        db.run(
            "insert into prs(repo,num,st,title,upd,d) values('o/r',1,'open','old','t',?)",
            pa![
                json!({"watcher_head":head,"watcher_base_sha":base,"comment_seen_at":"t"})
                    .to_string()
            ],
        );
        let snapshot = || db.try_all("select * from prs", pa![]).unwrap().remove(0);
        let prior = snapshot();
        let remote = json!({"number":1,"title":"new","headRefOid":next,"baseRefOid":base});
        let persist =
            || db.persist_watcher_pr_metadata(&prior, &remote, ("open", "t", "main"), "main");
        db.run("update prs set d=json_set(d,'$.extra','keep')", pa![]);
        let before = snapshot();
        for sql in [
            "create trigger fault before update on prs begin select raise(ignore); end",
            "create trigger fault after update of d on prs begin update prs set d=old.d where repo=new.repo and num=new.num; end",
            "create trigger fault after update of d on prs begin update prs set title='wrong' where repo=new.repo and num=new.num; end",
        ] {
            db.0.lock().unwrap().execute_batch(sql).unwrap();
            assert!(persist().is_err(), "{sql}");
            assert_eq!(snapshot(), before);
            db.0.lock().unwrap().execute_batch("drop trigger fault").unwrap();
        }
        persist().unwrap();
        let saved = snapshot();
        assert_eq!(saved["d"]["watcher_head"], next);
        assert!(saved["d"]["comment_seen_at"].is_null());
        assert_eq!(saved["d"]["extra"], "keep");
        assert!(persist().is_err(), "stale target at identical timestamp");
        assert_eq!(snapshot(), saved);
    }

    #[test]
    fn watcher_merge_diagnosis_requires_current_snapshot_and_exact_readback() {
        let db = Db::mem();
        let head = "a".repeat(40);
        let base = "b".repeat(40);
        db.run("insert into rp(full,on_) values('o/r',1)", pa![]);
        db.run(
            "insert into prs(repo,num,st,title,upd,d) values('o/r',1,'open','old','t',?)",
            pa![json!({"watcher_head":head,"watcher_base_sha":base,"comment_seen_at":"t","extra":"keep"}).to_string()],
        );
        let remote =
            json!({"number":1,"state":"OPEN","headRefOid":head,"baseRefOid":base,"updatedAt":"t"});
        let snapshot = || db.try_all("select * from prs", pa![]).unwrap().remove(0);
        let before = snapshot();
        let persist =
            || db.persist_watcher_merge_diagnosis("o/r", 1, &remote, ("waiting", "fixture"));
        for sql in [
            "create trigger fault before update on prs begin select raise(ignore); end",
            "create trigger fault after update of d on prs begin update prs set d=old.d where repo=new.repo and num=new.num; end",
            "create trigger fault after update of d on prs begin update prs set title='wrong' where repo=new.repo and num=new.num; end",
        ] {
            db.0.lock().unwrap().execute_batch(sql).unwrap();
            assert!(persist().is_err(), "{sql}");
            assert_eq!(snapshot(), before);
            db.run("drop trigger fault", pa![]);
        }
        persist().unwrap();
        let saved = snapshot();
        assert_eq!(saved["d"]["merge_status"], "waiting");
        assert_eq!(saved["d"]["merge_state_head"], head);
        assert_eq!(saved["d"]["comment_seen_at"], "t");
        assert_eq!(saved["d"]["extra"], "keep");
        db.run("update prs set upd='new'", pa![]);
        let changed = snapshot();
        assert!(persist().is_err());
        assert_eq!(snapshot(), changed);
    }

    #[test]
    fn merged_watcher_metadata_rolls_back_silent_timestamp_restore() {
        let db = Db::mem();
        db.run("insert into prs(repo,num,st,title,upd,merged,d) values('o/r',1,'merged','old','t','m','{}')", pa![]);
        let snapshot = || db.try_all("select * from prs", pa![]).unwrap().remove(0);
        let prior = snapshot();
        let remote = json!({"number":1});
        let persist =
            || db.persist_watcher_pr_metadata(&prior, &remote, ("merged", "new", "main"), "main");
        db.0.lock().unwrap().execute_batch(
            "create trigger fault after update of d on prs begin update prs set upd=old.upd where repo=new.repo and num=new.num; end",
        ).unwrap();
        assert!(persist().is_err());
        assert_eq!(snapshot(), prior);
        db.0.lock()
            .unwrap()
            .execute_batch("drop trigger fault")
            .unwrap();
        persist().unwrap();
        let saved = snapshot();
        assert_eq!(saved["upd"], "new");
        assert_eq!(saved["merged"], "m");
        assert_eq!(saved["title"], "old");
        assert_eq!(saved["d"]["base"], "main");
    }

    #[test]
    fn optimization_jobs_remain_distinct_from_feature_requests() {
        let optimization = Job::of(json!({
            "id": 1, "repo": "o/r", "num": 14, "kind": "fix",
            "d": {"opt": true, "feat": false}
        }));
        assert!(optimization.opt());
        assert!(!optimization.feat());
        assert!(optimization
            .orig()
            .contains("Behaviour-preserving optimization"));

        let feature = Job::of(json!({
            "id": 2, "repo": "o/r", "num": 15, "kind": "fix",
            "d": {"opt": false, "feat": true}
        }));
        assert!(!feature.opt());
        assert!(feature.feat());
        assert!(feature.orig().contains("Feature request"));
    }

    #[test]
    fn pull_request_language_persists_with_english_as_default() {
        let db = Db::mem();
        db.run(
            "insert into rp(full) values(?)",
            crate::pa!["o/r".to_string()],
        );
        assert_eq!(
            db.one(
                "select lang from rp where full=?",
                crate::pa!["o/r".to_string()]
            )
            .unwrap()["lang"],
            "en"
        );
        db.run(
            "update rp set lang=? where full=?",
            crate::pa!["pt-PT".to_string(), "o/r".to_string()],
        );
        assert_eq!(
            db.one(
                "select lang from rp where full=?",
                crate::pa!["o/r".to_string()]
            )
            .unwrap()["lang"],
            "pt-PT"
        );
    }
}

#[cfg(test)]
mod comment_cursor_tests {
    use super::*;

    #[test]
    fn comment_ack_is_atomic_and_preserves_other_metadata() {
        let db = Db::mem();
        db.run("insert into rp(full) values('a/b')", vec![]);
        let ids = vec!["review-1".to_string()];
        assert!(db.ack_merged_comments("a/b", 1, "new", &ids, true).is_err());
        assert_eq!(db.n("select count(*) from cm", vec![]), 0);
        db.run(
            "insert into prs(repo,num,st,upd,d) values(?,?,'merged','new',?)",
            crate::pa![
                "a/b".to_string(),
                1_i64,
                r#"{"auto_merge":true}"#.to_string()
            ],
        );
        db.ack_merged_comments("a/b", 1, "new", &ids, true).unwrap();
        db.ack_merged_comments("a/b", 1, "new", &ids, true).unwrap();
        assert_eq!(db.n("select count(*) from cm", vec![]), 1);
        let row = db
            .one("select d from prs where repo='a/b' and num=1", vec![])
            .unwrap();
        assert_eq!(row["d"]["comment_seen_at"], "new");
        assert_eq!(row["d"]["seen"], true);
        assert_eq!(row["d"]["auto_merge"], true);
    }
    #[test]
    fn review_admission_and_ack_share_one_transaction_and_defer_active_work() {
        let db = Db::mem();
        db.run("insert into rp(full) values('a/b')", vec![]);
        let ids = vec!["review-1".to_string()];
        let request = json!({"title":"Fix","url":"https://github.com/a/b/pull/1","change":"Correct bug","data":{"source_head":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}});
        assert!(db
            .queue_review_and_ack("a/b", 1, "new", &ids, &request)
            .is_err());
        assert_eq!(db.n("select count(*) from jobs", vec![]), 0);
        db.run(
            "insert into prs(repo,num,st,upd,d) values(?,?,'open','new',?)",
            crate::pa![
                "a/b".to_string(),
                1_i64,
                json!({"watcher_head":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}).to_string()
            ],
        );
        assert!(db
            .queue_review_and_ack("a/b", 1, "new", &ids, &request)
            .unwrap());
        assert!(db.comment_acknowledged("a/b", "review-1").unwrap());
        let next = vec!["review-2".to_string()];
        db.run("update prs set upd='later'", vec![]);
        assert!(!db
            .queue_review_and_ack("a/b", 1, "later", &next, &request)
            .unwrap());
        assert!(!db.comment_acknowledged("a/b", "review-2").unwrap());
        assert_eq!(db.n("select count(*) from jobs", vec![]), 1);
        db.run("update jobs set st='done'", vec![]);
        assert!(db
            .queue_review_and_ack("a/b", 1, "later", &next, &request)
            .unwrap());
        assert!(db.comment_acknowledged("a/b", "review-2").unwrap());
        db.run("update jobs set st='done'", vec![]);
        assert!(!db
            .queue_review_and_ack("a/b", 1, "later", &next, &request)
            .unwrap());
        assert_eq!(db.n("select count(*) from jobs", vec![]), 2);
    }

    #[test]
    fn review_rejects_partial_replay_and_other_active_pr_operations() {
        let db = Db::mem();
        db.run("insert into rp(full) values('a/b')", vec![]);
        db.run(
            "insert into prs(repo,num,st,upd,d) values('a/b',1,'open','next',?)",
            crate::pa![
                json!({"watcher_head":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}).to_string()
            ],
        );
        let request = json!({"title":"Fix","url":"https://github.com/a/b/pull/1","change":"Correct bug","data":{"source_head":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}});
        db.ack_pr_comments_with_reply(
            "a/b",
            1,
            "next",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            &["r1".into()],
            &Value::Null,
        )
        .unwrap();
        assert!(!db
            .queue_review_and_ack("a/b", 1, "next", &["r1".into(), "r2".into()], &request)
            .unwrap());
        assert!(!db.comment_acknowledged("a/b", "r2").unwrap());
        db.run(
            "insert into jobs(repo,num,pr,kind,st,d) values('a/b',1,1,'rebase','ready','{}')",
            vec![],
        );
        assert!(!db
            .queue_review_and_ack("a/b", 1, "next", &["r2".into()], &request)
            .unwrap());
        db.run("update jobs set st='done'", vec![]);
        assert!(db
            .queue_review_and_ack("a/b", 1, "next", &["r2".into()], &request)
            .unwrap());
        let job = db
            .one("select d from jobs where kind='review'", vec![])
            .unwrap();
        assert_eq!(job["d"]["source_comments"], json!(["r2"]));
        db.run("update prs set st='closed'", vec![]);
        assert!(db
            .queue_review_and_ack("a/b", 1, "last", &["r3".into()], &request)
            .is_err());
        assert!(!db.comment_acknowledged("a/b", "r3").unwrap());
    }
}

#[cfg(test)]
mod issue_snapshot_tests {
    use super::*;

    fn issue(number: i64) -> Value {
        json!({"number":number,"title":"Bug","url":"https://github.com/o/r/issues/1",
            "updatedAt":"2026-01-01T00:00:00Z","labels":[],"assignees":[]})
    }

    fn delta(number: i64, state: &str, updated: &str, title: &str) -> Value {
        json!({"number":number,"state":state,"title":title,"url":format!("https://github.com/o/r/issues/{number}"),
            "body":null,"author":{"login":"reporter"},"updatedAt":updated,"labels":[],"assignees":[]})
    }

    #[test]
    fn issue_delta_is_atomic_ticketed_and_keeps_full_reconciliation_deadline() {
        let db = Db::mem();
        db.run("insert into rp(full,ci) values('o/r','test')", vec![]);
        let full_ticket = db.begin_issue_scan("o/r").unwrap();
        db.replace_issue_snapshot_with_ticket("o/r", &[issue(1), issue(2)], 10, Some(&full_ticket))
            .unwrap();
        let baseline = db.kg("iscan:o/r");
        assert_eq!(baseline["full_at"], 10);
        assert_eq!(baseline["fingerprint"].as_str().unwrap().len(), 64);
        db.run(
            "update github_issues set skip_reason='preserve' where repo='o/r' and num=1",
            vec![],
        );

        let (ticket, captured, at) = db.begin_issue_delta_scan("o/r", 20).unwrap().unwrap();
        assert_eq!(captured, baseline);
        let updates = [
            delta(1, "open", "2026-01-02T00:00:00Z", "Updated"),
            delta(2, "closed", "2026-01-02T00:00:00Z", "Closed"),
            delta(3, "open", "2026-01-02T00:00:00Z", "New"),
        ];
        db.run(
            "create trigger delta_fault before insert on github_issues when new.num=3 begin select raise(ignore); end",
            vec![],
        );
        assert!(db
            .apply_issue_delta_with_ticket("o/r", &captured, &updates, at, &ticket)
            .is_err());
        assert_eq!(db.kg("iscan:o/r"), baseline);
        assert_eq!(
            db.all(
                "select num,title,is_open from github_issues order by num",
                vec![]
            ),
            vec![
                json!({"num":1,"title":"Bug","is_open":1}),
                json!({"num":2,"title":"Bug","is_open":1})
            ]
        );
        db.run("drop trigger delta_fault", vec![]);
        db.run(
            "create trigger delta_corrupts_unaffected after insert on github_issues when new.num=3 begin
             update github_issues set title='trigger drift' where repo='o/r' and num=1;
             end",
            vec![],
        );
        assert!(db
            .apply_issue_delta_with_ticket("o/r", &captured, &updates, at, &ticket)
            .is_err());
        assert_eq!(db.kg("iscan:o/r"), baseline);
        assert_eq!(
            db.all(
                "select num,title,is_open from github_issues order by num",
                vec![]
            ),
            vec![
                json!({"num":1,"title":"Bug","is_open":1}),
                json!({"num":2,"title":"Bug","is_open":1})
            ]
        );
        db.run("drop trigger delta_corrupts_unaffected", vec![]);

        db.apply_issue_delta_with_ticket("o/r", &captured, &updates, at, &ticket)
            .unwrap();
        let receipt = db.kg("iscan:o/r");
        assert_eq!(receipt["at"], 20);
        assert_eq!(receipt["full_at"], 10);
        assert_eq!(receipt["count"], 2);
        assert_eq!(receipt["ticket"], ticket);
        assert_eq!(
            db.all(
                "select num,title,is_open from github_issues order by num",
                vec![]
            ),
            vec![
                json!({"num":1,"title":"Updated","is_open":1}),
                json!({"num":2,"title":"Closed","is_open":0}),
                json!({"num":3,"title":"New","is_open":1})
            ]
        );
        assert_eq!(
            db.one("select skip_reason from github_issues where num=1", vec![])
                .unwrap()["skip_reason"],
            ""
        );
        assert!(db.begin_issue_delta_scan("o/r", 900_010).unwrap().is_none());
        assert_eq!(db.kg("iscan:o/r"), receipt);
        let prior_attempt = db.kg("iscan_attempt:o/r");
        let mut malformed = receipt.clone();
        malformed["full_at"] = json!("10");
        db.ks("iscan:o/r", &malformed);
        assert!(db.begin_issue_delta_scan("o/r", 30).unwrap().is_none());
        assert_eq!(db.kg("iscan_attempt:o/r"), prior_attempt);
    }

    #[test]
    fn issue_delta_fences_local_drift_and_survives_database_reopen() {
        let directory =
            std::env::temp_dir().join(format!("apollo-issue-delta-{}", rand::random::<u64>()));
        std::fs::create_dir(&directory).unwrap();
        let file = directory.join("state.db");
        let open = || Db::open(&file).unwrap();
        {
            let db = open();
            db.run("insert into rp(full,ci) values('o/r','test')", vec![]);
            let ticket = db.begin_issue_scan("o/r").unwrap();
            db.replace_issue_snapshot_with_ticket("o/r", &[issue(1)], 10, Some(&ticket))
                .unwrap();
            let baseline = db.kg("iscan:o/r");
            let (delta_ticket, captured, at) =
                db.begin_issue_delta_scan("o/r", 20).unwrap().unwrap();
            assert_eq!(captured, baseline);
            db.apply_issue_delta_with_ticket(
                "o/r",
                &captured,
                &[delta(1, "open", "2026-01-02T00:00:00Z", "Updated")],
                at,
                &delta_ticket,
            )
            .unwrap();
        }
        {
            let db = open();
            let receipt = db.kg("iscan:o/r");
            assert_eq!(receipt["at"], 20);
            assert_eq!(receipt["full_at"], 10);
            let next = db.begin_issue_delta_scan("o/r", 30).unwrap().unwrap();
            assert_eq!(next.1, receipt);
            assert_eq!(next.2, 30);
        }
        let _ = std::fs::remove_dir_all(directory);

        let db = Db::mem();
        db.run("insert into rp(full,ci) values('o/r','test')", vec![]);
        let ticket = db.begin_issue_scan("o/r").unwrap();
        db.replace_issue_snapshot_with_ticket("o/r", &[issue(1)], 10, Some(&ticket))
            .unwrap();
        let baseline = db.kg("iscan:o/r");
        let (delta_ticket, captured, at) = db.begin_issue_delta_scan("o/r", 20).unwrap().unwrap();
        db.run(
            "update github_issues set title='local drift' where repo='o/r' and num=1",
            vec![],
        );
        assert!(db
            .apply_issue_delta_with_ticket(
                "o/r",
                &captured,
                &[delta(2, "open", "2026-01-02T00:00:00Z", "New")],
                at,
                &delta_ticket,
            )
            .is_err());
        assert_eq!(db.kg("iscan:o/r"), baseline);
        assert_eq!(
            db.n("select count(*) from github_issues where num=2", vec![]),
            0
        );
        assert!(db.begin_issue_delta_scan("o/r", 30).unwrap().is_none());
        let repair = db.begin_issue_scan("o/r").unwrap();
        db.replace_issue_snapshot_with_ticket("o/r", &[issue(1)], 40, Some(&repair))
            .unwrap();
        assert_eq!(
            db.one("select title from github_issues where num=1", vec![])
                .unwrap()["title"],
            "Bug"
        );
        assert_eq!(db.kg("iscan:o/r")["full_at"], 40);
    }

    #[test]
    fn issue_scan_failure_preserves_success_and_reports_database_errors() {
        let db = Db::mem();
        assert!(db.record_issue_scan_failure("o/r", "network", 10).is_err());
        db.run("insert into rp(full,ci) values('o/r','test')", vec![]);
        db.record_issue_scan_failure("o/r", "network", 10).unwrap();
        assert!(db.kg("iscan:o/r")["at"].is_null());
        db.replace_issue_snapshot("o/r", &[issue(1)], 20).unwrap();
        let rows = db.all("select * from github_issues", vec![]);
        db.record_issue_scan_failure("o/r", "page failed", 30)
            .unwrap();
        let receipt = db.kg("iscan:o/r");
        assert_eq!(receipt["at"], 20);
        assert_eq!(receipt["count"], 1);
        assert_eq!(receipt["error_at"], 30);
        assert_eq!(receipt["error"], "page failed");
        assert_eq!(db.all("select * from github_issues", vec![]), rows);
        assert!(db.record_issue_scan_failure("o/r", "old", 29).is_err());
        db.run(
            "create trigger scan_fault after update on kv when new.k='iscan:o/r' begin update kv set v='{}' where k=new.k; end",
            vec![],
        );
        assert!(db
            .record_issue_scan_failure("o/r", "write fault", 40)
            .is_err());
        assert_eq!(db.kg("iscan:o/r"), receipt);
        assert_eq!(db.all("select * from github_issues", vec![]), rows);
        db.run("drop trigger scan_fault", vec![]);
        db.run("update rp set on_=0 where full='o/r'", vec![]);
        assert!(db.record_issue_scan_failure("o/r", "disabled", 50).is_err());
        assert_eq!(db.kg("iscan:o/r"), receipt);
    }

    #[test]
    fn issue_scan_ticket_is_revoked_by_repository_lifecycle() {
        let db = Db::mem();
        db.run("insert into rp(full,ci) values('o/r','test')", vec![]);
        let first = db.begin_issue_scan("o/r").unwrap();
        db.replace_issue_snapshot_with_ticket("o/r", &[issue(1)], 10, Some(&first))
            .unwrap();
        let receipt = db.kg("iscan:o/r");
        db.run("update rp set iss=0 where full='o/r'", vec![]);
        db.run("update rp set iss=1 where full='o/r'", vec![]);
        assert!(db
            .replace_issue_snapshot_with_ticket("o/r", &[], 20, Some(&first))
            .is_err());
        let second = db.begin_issue_scan("o/r").unwrap();
        db.run("delete from rp where full='o/r'", vec![]);
        db.run("insert into rp(full,ci) values('o/r','test')", vec![]);
        assert!(db
            .record_issue_scan_failure_with_ticket("o/r", "late", 30, Some(&second))
            .is_err());
        assert_eq!(db.kg("iscan:o/r"), receipt);
        let third = db.begin_issue_scan("o/r").unwrap();
        let fourth = db.begin_issue_scan("o/r").unwrap();
        assert!(db
            .replace_issue_snapshot_with_ticket("o/r", &[], 40, Some(&third))
            .is_err());
        db.replace_issue_snapshot_with_ticket("o/r", &[issue(2)], 50, Some(&fourth))
            .unwrap();
        assert_eq!(db.kg("iscan:o/r")["ticket"], fourth);
        assert_eq!(
            db.n("select num from github_issues where is_open=1", vec![]),
            2
        );
    }

    #[test]
    fn issue_scan_rejects_stale_or_ambiguous_success_and_failure() {
        let db = Db::mem();
        db.run("insert into rp(full,ci) values('o/r','test')", vec![]);
        db.replace_issue_snapshot("o/r", &[issue(1)], 10).unwrap();
        db.record_issue_scan_failure("o/r", "newer failure", 30)
            .unwrap();
        let receipt = db.kg("iscan:o/r");
        let rows = db.all("select * from github_issues", vec![]);
        for at in [20, 30] {
            assert!(db.replace_issue_snapshot("o/r", &[], at).is_err());
            assert!(db.record_issue_scan_failure("o/r", "stale", at).is_err());
            assert_eq!(db.kg("iscan:o/r"), receipt);
            assert_eq!(db.all("select * from github_issues", vec![]), rows);
        }
        let mut malformed = receipt.clone();
        malformed["error_at"] = json!("30");
        db.ks("iscan:o/r", &malformed);
        assert!(db.replace_issue_snapshot("o/r", &[], 40).is_err());
        assert!(db.record_issue_scan_failure("o/r", "later", 40).is_err());
        assert_eq!(db.kg("iscan:o/r"), malformed);
        assert_eq!(db.all("select * from github_issues", vec![]), rows);
        db.ks("iscan:o/r", &receipt);
        db.replace_issue_snapshot("o/r", &[issue(2)], 40).unwrap();
        assert_eq!(db.kg("iscan:o/r")["at"], 40);
        assert!(db.kg("iscan:o/r")["error_at"].is_null());
        assert!(db
            .record_issue_scan_failure("o/r", "late failure", 40)
            .is_err());
        assert_eq!(
            db.n("select num from github_issues where is_open=1", vec![]),
            2
        );
    }

    #[test]
    fn issue_snapshot_rejects_removed_or_disabled_repository() {
        let db = Db::mem();
        assert!(db.replace_issue_snapshot("o/r", &[issue(1)], 10).is_err());
        db.run("insert into rp(full,ci) values('o/r','test')", vec![]);
        db.replace_issue_snapshot("o/r", &[issue(1)], 20).unwrap();
        db.run("update rp set on_=0 where full='o/r'", vec![]);
        assert!(db.replace_issue_snapshot("o/r", &[issue(2)], 30).is_err());
        db.run("delete from rp where full='o/r'", vec![]);
        assert!(db.replace_issue_snapshot("o/r", &[issue(2)], 40).is_err());
        assert_eq!(
            db.n("select num from github_issues where is_open=1", vec![]),
            1
        );
        assert_eq!(db.kg("iscan:o/r")["at"], 20);
    }

    #[test]
    fn issue_snapshot_requires_exact_membership_metadata_and_receipt() {
        let db = Db::mem();
        db.run("insert into rp(full,ci) values('o/r','test')", vec![]);
        db.replace_issue_snapshot("o/r", &[issue(1), issue(2)], 10)
            .unwrap();
        db.run(
            "update github_issues set skip_reason='preserve' where num=1",
            vec![],
        );
        db.run("update github_issues set seen_at=999 where num=2", vec![]);
        let before = db.all("select * from github_issues order by num", vec![]);
        let receipt = db.kg("iscan:o/r");
        let rows = (1..=502).filter(|n| *n != 2).map(issue).collect::<Vec<_>>();
        for fault in [
            "create trigger snapshot_fault before insert on github_issues when new.num=502 begin select raise(ignore); end",
            "create trigger snapshot_fault after insert on github_issues when new.num=502 begin update github_issues set title='corrupt' where num=1; end",
            "create trigger snapshot_fault before update on github_issues when old.num=2 and new.is_open=0 begin select raise(ignore); end",
            "create trigger snapshot_fault after update on kv when new.k='iscan:o/r' begin delete from github_issues where num=502; end",
            "create trigger snapshot_fault after update on kv when new.k='iscan:o/r' begin update kv set v='{}' where k=new.k; end",
            "create trigger snapshot_fault after update on kv when new.k='iscan:o/r' begin update rp set on_=0; end",
        ] {
            db.0.lock().unwrap().execute_batch(fault).unwrap();
            assert!(db.replace_issue_snapshot("o/r", &rows, 20).is_err(), "{fault}");
            assert_eq!(db.all("select * from github_issues order by num", vec![]), before);
            assert_eq!(db.kg("iscan:o/r"), receipt);
            assert_eq!(db.n("select on_ from rp", vec![]), 1);
            db.run("drop trigger snapshot_fault", vec![]);
        }
        assert!(db
            .replace_issue_snapshot("o/r", &[issue(1), issue(1)], 20)
            .is_err());
        assert!(db.replace_issue_snapshot("o/r", &[], 10).is_err());
        assert!(db.replace_issue_snapshot("o/r", &[], 9).is_err());
        assert_eq!(
            db.all("select * from github_issues order by num", vec![]),
            before
        );
        db.replace_issue_snapshot("o/r", &rows, 20).unwrap();
        assert_eq!(
            db.n("select count(*) from github_issues where is_open=1", vec![]),
            501
        );
        assert_eq!(
            db.n("select is_open from github_issues where num=2", vec![]),
            0
        );
        assert_eq!(
            db.n("select is_open from github_issues where num=502", vec![]),
            1
        );
        assert_eq!(
            db.one("select skip_reason from github_issues where num=1", vec![])
                .unwrap()["skip_reason"],
            "preserve"
        );
        assert_eq!(db.kg("iscan:o/r")["count"], 501);
        let mut edited = issue(1);
        edited["updatedAt"] = json!("2026-01-02T00:00:00Z");
        db.replace_issue_snapshot("o/r", &[edited], 30).unwrap();
        assert_eq!(
            db.one("select skip_reason from github_issues where num=1", vec![])
                .unwrap()["skip_reason"],
            ""
        );
        db.replace_issue_snapshot("o/r", &[], 40).unwrap();
        assert_eq!(
            db.n("select count(*) from github_issues where is_open=1", vec![]),
            0
        );
        assert_eq!(db.kg("iscan:o/r")["count"], 0);
    }

    #[test]
    fn failed_snapshot_rolls_back_rows_closures_and_scan_metadata() {
        let db = Db::mem();
        db.run("insert into rp(full,ci) values('o/r','test')", vec![]);
        db.replace_issue_snapshot("o/r", &[issue(1)], 10).unwrap();
        assert!(db
            .replace_issue_snapshot("o/r", &[issue(2), json!({"number":3})], 20)
            .is_err());
        assert_eq!(
            db.n("select count(*) from github_issues where is_open=1", vec![]),
            1
        );
        assert_eq!(
            db.n("select num from github_issues where is_open=1", vec![]),
            1
        );
        assert_eq!(db.kg("iscan:o/r")["at"], 10);
        db.replace_issue_snapshot("o/r", &[issue(2)], 30).unwrap();
        assert_eq!(
            db.n("select num from github_issues where is_open=1", vec![]),
            2
        );
        assert_eq!(db.kg("iscan:o/r")["at"], 30);
    }
}

#[cfg(test)]
mod schedule_tests {
    use super::*;
    fn job(db: &Db, n: i64) -> i64 {
        db.jnew(
            "o/r",
            n,
            "fix",
            "fixture",
            "",
            "ready",
            "",
            json!({}),
            None,
            0.0,
        )
    }
    #[test]
    fn prerequisites_require_merged_pr_and_cycles_roll_back() {
        let db = Db::mem();
        let first = job(&db, 1);
        let second = job(&db, 2);
        db.set_job_schedule(second, Some(0), &[first]).unwrap();
        assert!(!db.schedule_eligible(second, "o/r", now()).unwrap());
        assert!(db.set_job_schedule(first, None, &[second]).is_err());
        assert!(db.schedule_eligible(first, "o/r", now()).unwrap());
        db.jset(first, &[("st", json!("done")), ("pr", json!(10))]);
        assert!(!db.schedule_eligible(second, "o/r", now()).unwrap());
        db.run(
            "insert into prs(repo,num,st) values('o/r',10,'merged')",
            vec![],
        );
        assert!(db.schedule_eligible(second, "o/r", now()).unwrap());
        assert!(!db.schedule_eligible(second, "other/r", now()).unwrap());
        assert!(db.set_job_schedule(second, Some(7), &[]).is_err());
        assert_eq!(db.n("select count(*) from job_dependencies", vec![]), 1);
    }
    #[test]
    fn schedule_changes_require_exact_dependencies_and_preserve_retry() {
        let db = Db::mem();
        let first = job(&db, 1);
        let second = job(&db, 2);
        let target = job(&db, 3);
        db.set_job_schedule(target, Some(1), &[first]).unwrap();
        db.run(
            "update job_schedule set retry_after=12345,retry_reason='offline',admitted_at=42 where job=?",
            crate::pa![target],
        );
        let original = db.one("select * from job_schedule where job=?", crate::pa![target]);
        let edges = || {
            db.all(
                "select prerequisite from job_dependencies where job=? order by prerequisite",
                crate::pa![target],
            )
        };
        let old_edges = edges();
        for fault in [
            "create trigger schedule_fault before delete on job_dependencies begin select raise(ignore); end;",
            "create trigger schedule_fault before insert on job_dependencies begin select raise(ignore); end;",
            "create trigger schedule_fault after update on job_schedule begin delete from job_dependencies where job=new.job; end;",
            "create trigger schedule_fault after update on job_schedule begin update job_schedule set retry_after=0 where job=new.job; end;",
            "create trigger schedule_fault after update on job_schedule begin update jobs set st='drop' where id in (select prerequisite from job_dependencies where job=new.job); end;",
            "create trigger schedule_fault after update on job_schedule begin insert into job_dependencies(job,prerequisite) select prerequisite,new.job from job_dependencies where job=new.job; end;",
        ] {
            db.0.lock().unwrap().execute_batch(fault).unwrap();
            assert!(db.set_job_schedule(target, Some(2), &[second]).is_err());
            assert_eq!(edges(), old_edges);
            assert_eq!(
                db.one("select * from job_schedule where job=?", crate::pa![target]),
                original
            );
            assert_eq!(db.jg(second).unwrap().st, "ready");
            assert_eq!(db.n("select count(*) from job_dependencies", vec![]), 1);
            db.run("drop trigger schedule_fault", vec![]);
        }
        db.set_job_schedule(target, Some(2), &[second, first])
            .unwrap();
        assert_eq!(edges().len(), 2);
        let row = db
            .one("select * from job_schedule where job=?", crate::pa![target])
            .unwrap();
        assert_eq!(row["manual_priority"], 2);
        assert_eq!(row["retry_after"], 12345);
        assert_eq!(row["retry_reason"], "offline");
        assert_eq!(row["admitted_at"], 42);
        db.set_job_schedule(target, None, &[]).unwrap();
        assert!(edges().is_empty());
        assert!(!db.schedule_eligible(target, "o/r", 12344).unwrap());
        assert!(db.schedule_eligible(target, "o/r", 12345).unwrap());
    }

    #[test]
    fn host_retry_persists_deadline_without_changing_approval_or_dependencies() {
        let db = Db::mem();
        let id = job(&db, 1);
        db.set_job_schedule(id, Some(1), &[]).unwrap();
        db.jset(
            id,
            &[
                ("st", json!("submit")),
                ("d", json!({"ap":true,"h":"local","ir":1})),
            ],
        );
        let observed = db.observe_retry(id).unwrap();
        db.defer_host_retry(&observed, &observed.job, 1000, "host unavailable")
            .unwrap();
        assert!(!db.schedule_eligible(id, "o/r", 999).unwrap());
        assert!(db.schedule_eligible(id, "o/r", 1000).unwrap());
        assert_eq!(db.jg(id).unwrap().st, "submit");
        assert_eq!(db.jg(id).unwrap().d["ap"], true);
        assert_eq!(db.n("select manual_priority from job_schedule", vec![]), 1);
        db.jset(id, &[("st", json!("drop"))]);
        assert!(db
            .defer_host_retry(&observed, &observed.job, 2000, "late retry")
            .is_err());
        assert!(!db.schedule_eligible(id, "o/r", 3000).unwrap());
    }
    #[test]
    fn retry_rejects_stale_budget_and_rolls_back_incomplete_writes() {
        let db = Db::mem();
        let id = job(&db, 1);
        db.jset(
            id,
            &[("st", json!("ci")), ("d", json!({"ci_infra_attempts":1}))],
        );
        let stale = db.observe_retry(id).unwrap();
        let mut proposed = stale.job.clone();
        proposed.d["deferred_count"] = json!(1);
        db.jset(id, &[("d", json!({"ci_infra_attempts":2}))]);
        assert!(db
            .defer_host_retry(&stale, &proposed, 1000, "stale")
            .is_err());
        assert_eq!(db.jg(id).unwrap().d["ci_infra_attempts"], 2);
        assert_eq!(db.n("select count(*) from job_schedule", vec![]), 0);

        let current = db.observe_retry(id).unwrap();
        let mut proposed = current.job.clone();
        proposed.d["deferred_count"] = json!(1);
        for fault in [
            "create trigger retry_fault after update on jobs begin update jobs set d=old.d where id=new.id; end;",
            "create trigger retry_fault before insert on job_schedule begin select raise(ignore); end;",
            "create trigger retry_fault after insert on job_schedule begin update job_schedule set retry_after=0 where job=new.job; end;",
        ] {
            db.0.lock().unwrap().execute_batch(fault).unwrap();
            assert!(db
                .defer_host_retry(&current, &proposed, 1000, "retry")
                .is_err());
            assert_eq!(db.jg(id).unwrap().st, "ci");
            assert_eq!(db.jg(id).unwrap().d, current.job.d);
            assert_eq!(db.n("select count(*) from job_schedule", vec![]), 0);
            db.run("drop trigger retry_fault", vec![]);
        }
        db.defer_host_retry(&current, &proposed, 1000, "retry")
            .unwrap();
        assert_eq!(db.jg(id).unwrap().st, "ready");
        assert_eq!(db.jg(id).unwrap().d, proposed.d);
        assert!(!db.schedule_eligible(id, "o/r", 999).unwrap());
        assert!(db.schedule_eligible(id, "o/r", 1000).unwrap());
    }
    #[test]
    fn ci_entry_rejects_terminal_cancelled_or_changed_job() {
        let db = Db::mem();
        let id = job(&db, 1);
        let original = json!({"ci_infra_attempts":1,"ap":true});
        db.jset(id, &[("st", json!("fix")), ("d", original.clone())]);
        let stale = db.jg(id).unwrap();
        db.jset(id, &[("d", json!({"ci_infra_attempts":1,"ap":false}))]);
        assert!(db.begin_ci_state(&stale).is_err());
        assert_eq!(db.jg(id).unwrap().d["ap"], false);
        db.jset(id, &[("d", original.clone())]);
        for state in ["done", "drop", "approve", "park", "ready"] {
            db.jset(id, &[("st", json!(state))]);
            assert!(db.begin_ci_state(&stale).is_err());
            assert_eq!(db.jg(id).unwrap().st, state);
        }
        db.jset(id, &[("st", json!("fix"))]);
        let key = format!("kill:{id}");
        db.ks(&key, &json!(true));
        assert!(db.begin_ci_state(&stale).is_err());
        assert_eq!(db.jg(id).unwrap().st, "fix");
        db.run("delete from kv where k=?", crate::pa![key.clone()]);
        for trigger in [
            "create trigger ci_fault before update on jobs begin select raise(ignore); end;",
            "create trigger ci_fault after update on jobs begin update jobs set d='{}' where id=new.id; end;",
            "create trigger ci_fault after update on jobs begin insert into kv(k,v) values('kill:'||new.id,'true'); end;",
        ] {
            db.0.lock().unwrap().execute_batch(trigger).unwrap();
            assert!(db.begin_ci_state(&stale).is_err());
            let saved = db.jg(id).unwrap();
            assert_eq!(saved.st, "fix");
            assert_eq!(saved.d, original);
            assert!(db.kg(&key).is_null());
            db.run("drop trigger ci_fault", vec![]);
        }
        db.begin_ci_state(&stale).unwrap();
        let saved = db.jg(id).unwrap();
        assert_eq!(saved.st, "ci");
        assert_eq!(saved.d, original);
    }

    #[test]
    fn ci_resume_requires_explicit_current_checkpoint() {
        let db = Db::mem();
        let id = job(&db, 1);
        let original = json!({"rs":true,"h":"local","br":"fix",
            "ci_infra_attempts":2,"deferred_checkpoint":"verified"});
        db.jset(id, &[("st", json!("ready")), ("d", original.clone())]);
        let ready = db.jg(id).unwrap();
        assert!(db.begin_ci_state(&ready).is_err());
        for state in ["done", "drop", "approve", "park", "submit", "ci"] {
            db.jset(id, &[("st", json!(state))]);
            assert!(db.resume_ci_state(&ready).is_err());
            assert_eq!(db.jg(id).unwrap().st, state);
        }
        db.jset(id, &[("st", json!("ready"))]);
        for key in ["rs", "h", "br"] {
            let mut missing = original.clone();
            missing.as_object_mut().unwrap().remove(key);
            db.jset(id, &[("d", missing)]);
            assert!(db.resume_ci_state(&db.jg(id).unwrap()).is_err());
        }
        db.jset(id, &[("d", original.clone())]);
        let mut changed = original.clone();
        changed["ci_infra_attempts"] = json!(3);
        db.jset(id, &[("d", changed)]);
        assert!(db.resume_ci_state(&ready).is_err());
        db.jset(id, &[("d", original.clone())]);
        let key = format!("kill:{id}");
        db.ks(&key, &json!(true));
        assert!(db.resume_ci_state(&ready).is_err());
        db.run("delete from kv where k=?", crate::pa![key]);
        db.resume_ci_state(&ready).unwrap();
        let saved = db.jg(id).unwrap();
        assert_eq!(saved.st, "ci");
        assert_eq!(saved.d, original);
        assert!(db.resume_ci_state(&ready).is_err());
    }

    #[test]
    fn gate_rebase_commits_base_and_invalidation_only_for_current_job() {
        let db = Db::mem();
        let id = job(&db, 1);
        let old = "a".repeat(40);
        let next = "b".repeat(40);
        let original = json!({"base":old,"ci_tree":"c".repeat(40),"ci_verified_at":100,
            "ci_evidence":{"exit":0},"known":["old"],"ci_infra_attempts":2,"ap":true});
        db.jset(id, &[("st", json!("gate")), ("d", original.clone())]);
        let stale = db.observe_retry(id).unwrap();
        db.run(
            "update jobs set d=json_set(d,'$.concurrent',1) where id=?",
            crate::pa![id],
        );
        assert!(db.persist_gate_rebase(&stale, &next).is_err());
        assert_eq!(db.jg(id).unwrap().d["concurrent"], 1);
        db.jset(id, &[("d", original.clone())]);
        let current = db.observe_retry(id).unwrap();
        assert!(db.persist_gate_rebase(&current, "invalid").is_err());
        assert!(db.persist_gate_rebase(&current, &old).is_err());
        for fault in [
            "create trigger gate_fault before update on jobs begin select raise(ignore); end;",
            "create trigger gate_fault after update on jobs begin update jobs set d=old.d where id=new.id; end;",
            "create trigger gate_fault after update on jobs begin insert into kv(k,v) values('kill:'||new.id,'true'); end;",
        ] {
            db.0.lock().unwrap().execute_batch(fault).unwrap();
            assert!(db.persist_gate_rebase(&current, &next).is_err());
            assert_eq!(db.jg(id).unwrap().d, original);
            assert!(db.kg(&format!("kill:{id}")).is_null());
            db.run("drop trigger gate_fault", vec![]);
        }
        db.run(
            "insert into kv(k,v) values(?,'true')",
            crate::pa![format!("kill:{id}")],
        );
        assert!(db.persist_gate_rebase(&current, &next).is_err());
        db.run("delete from kv where k=?", crate::pa![format!("kill:{id}")]);
        let updated = db.persist_gate_rebase(&current, &next).unwrap();
        assert_eq!(updated["base"], next);
        for key in ["ci_tree", "ci_verified_at", "ci_evidence"] {
            assert!(updated[key].is_null());
        }
        assert_eq!(updated["known"], json!([]));
        assert_eq!(updated["ci_infra_attempts"], 2);
        assert_eq!(updated["ap"], true);
        assert_eq!(db.jg(id).unwrap().d, updated);
        assert!(db.persist_gate_rebase(&current, &next).is_err());
    }
}

#[cfg(test)]
mod strict_db_tests {
    use super::*;

    #[test]
    fn daily_budget_settings_are_strict_and_reject_duplicate_keys() {
        assert_eq!(
            parse_daily_budget_limits(None).unwrap(),
            DailyBudgetLimits {
                token_limit: 0,
                usd_limit: 0.0,
            }
        );
        assert_eq!(
            parse_daily_budget_limits(Some(r#"{"tokday":12,"budday":2.5}"#)).unwrap(),
            DailyBudgetLimits {
                token_limit: 12,
                usd_limit: 2.5,
            }
        );
        assert_eq!(
            parse_daily_budget_limits(Some(r#"{"tokday":0,"budday":0}"#)).unwrap(),
            DailyBudgetLimits {
                token_limit: 0,
                usd_limit: 0.0,
            }
        );

        for raw in [
            "",
            "[]",
            r#"{"tokday":"1"}"#,
            r#"{"tokday":1.0}"#,
            r#"{"tokday":-1}"#,
            r#"{"budday":"1.0"}"#,
            r#"{"budday":-0.1}"#,
            r#"{"budday":1e999}"#,
            r#"{"tokday":1,"tokday":2}"#,
            r#"{"budday":1,"budday":2}"#,
        ] {
            assert!(parse_daily_budget_limits(Some(raw)).is_err(), "{raw}");
        }
    }

    #[test]
    fn daily_token_usage_rejects_malformed_rows_and_negative_totals() {
        let db = Db::mem();
        let today = "2026-12-04";
        db.run(
            "insert into tok(day,w,tin,tout) values(?,?,2,3)",
            pa![today, "guard"],
        );
        assert_eq!(daily_token_usage(&db.0.lock().unwrap(), today).unwrap(), 5);

        for (worker, input, output) in [
            (
                "null-input",
                rusqlite::types::Value::Null,
                rusqlite::types::Value::Integer(0),
            ),
            (
                "text-output",
                rusqlite::types::Value::Integer(0),
                rusqlite::types::Value::Text("invalid".into()),
            ),
            (
                "negative-input",
                rusqlite::types::Value::Integer(-1),
                rusqlite::types::Value::Integer(0),
            ),
        ] {
            db.0.lock()
                .unwrap()
                .execute(
                    "insert into tok(day,w,tin,tout) values(?,?,?,?)",
                    rusqlite::params![today, worker, input, output],
                )
                .unwrap();
            assert!(daily_token_usage(&db.0.lock().unwrap(), today).is_err());
            db.run("delete from tok where day=? and w=?", pa![today, worker]);
            assert_eq!(daily_token_usage(&db.0.lock().unwrap(), today).unwrap(), 5);
        }

        db.0.lock()
            .unwrap()
            .execute(
                "insert into tok(day,w,tin,tout) values(?,?,?,?)",
                rusqlite::params![today, "overflow-first", i64::MAX, 0],
            )
            .unwrap();
        db.0.lock()
            .unwrap()
            .execute(
                "insert into tok(day,w,tin,tout) values(?,?,?,?)",
                rusqlite::params![today, "overflow-second", 1, 0],
            )
            .unwrap();
        assert!(daily_token_usage(&db.0.lock().unwrap(), today).is_err());
        db.run(
            "delete from tok where day=? and w in ('overflow-first','overflow-second')",
            pa![today],
        );
        assert_eq!(daily_token_usage(&db.0.lock().unwrap(), today).unwrap(), 5);
    }

    #[test]
    fn legacy_migration_preserves_permissions_and_is_idempotent() {
        let mut c = Connection::open_in_memory().unwrap();
        c.execute_batch("create table rp(id integer primary key, full text, auto_merge int default 0); insert into rp(full,auto_merge) values('o/r',1)").unwrap();
        init(&mut c).unwrap();
        init(&mut c).unwrap();
        let values: (i64, i64, i64, i64, i64, i64) = c
            .query_row(
                "select auto_merge,steward_repair,local_merge,coderabbit_review,coderabbit_repair,coderabbit_free_confirmed from rp where full='o/r'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
            )
            .unwrap();
        assert_eq!(values, (1, 0, 0, 0, 0, 0));
        let enabled: i64 = c
            .query_row("select on_ from rp where full='o/r'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(enabled, 0);
        let version: i64 = c
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
    }

    #[test]
    fn ci_pr_budget_migration_preserves_legacy_debt_once() {
        let mut c = Connection::open_in_memory().unwrap();
        c.execute_batch(SCH).unwrap();
        c.execute_batch(
            "pragma user_version=12;
             insert into jobs(id,repo,pr,d) values
                (1,'O/R',7,'{\"ci_infra_attempts\":2}'),
                (2,'o/r',7,'{\"ci_infra_attempts\":3}'),
                (3,'o/r',7,'{\"ci_infra_attempts\":null}'),
                (4,'o/r',8,'{}'),
                (5,'o/r',null,'{\"ci_infra_attempts\":3}'),
                (6,'o/r',9,null);",
        )
        .unwrap();
        init(&mut c).unwrap();
        let charged = |c: &Connection| -> i64 {
            c.query_row(
                "select sum(charged) from ci_pr_budget where repo='o/r' and number=7",
                [],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(charged(&c), 8);
        c.execute("delete from jobs where id=1", []).unwrap();
        init(&mut c).unwrap();
        assert_eq!(charged(&c), 8);
        let rows: i64 = c
            .query_row("select count(*) from ci_pr_budget", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 5);
        let null_debt: i64 = c
            .query_row(
                "select charged from ci_pr_budget where repo='o/r' and number=9",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(null_debt, 3);
    }

    #[test]
    fn job_identity_migration_preserves_rows_and_never_reuses_historical_ids() {
        let mut c = Connection::open_in_memory().unwrap();
        c.execute_batch(&SCH.replace(
            "jobs(id integer primary key autoincrement",
            "jobs(id integer primary key",
        ))
        .unwrap();
        c.execute_batch(
            "pragma user_version=4;
             insert into jobs(id,repo,st) values(7,'o/r','done');
             insert into job_schedule(job,manual_priority) values(99,0);
             insert into job_dependencies(job,prerequisite) values(7,101);",
        )
        .unwrap();
        init(&mut c).unwrap();
        init(&mut c).unwrap();
        let repo: String = c
            .query_row("select repo from jobs where id=7", [], |r| r.get(0))
            .unwrap();
        assert_eq!(repo, "o/r");
        c.execute("delete from jobs", []).unwrap();
        c.execute("insert into jobs(repo,st) values('new/r','ready')", [])
            .unwrap();
        let id = c.last_insert_rowid();
        assert!(id > 101);
        c.execute("delete from jobs", []).unwrap();
        c.execute("insert into jobs(repo,st) values('new/r','ready')", [])
            .unwrap();
        assert!(c.last_insert_rowid() > id);
    }

    #[test]
    fn startup_retirement_rolls_back_legacy_migration_on_partial_cleanup() {
        for fault in [
            "create trigger ignore_cleanup before update on watcher_inbox when new.state='superseded' begin select raise(ignore); end;",
            "create trigger ignore_cleanup before delete on watcher_retry begin select raise(ignore); end;",
            "create trigger ignore_cleanup before update on watcher_outbox when new.state='cancelled' begin select raise(ignore); end;",
        ] {
            let mut c = Connection::open_in_memory().unwrap();
            init(&mut c).unwrap();
            c.execute_batch(
                "drop trigger watcher_inbox_pr_terminal_v2;
                 drop trigger watcher_outbox_pr_terminal_v2;
                 create trigger watcher_inbox_pr_terminal after update of st on prs begin select 1; end;
                 create trigger watcher_outbox_pr_terminal after update of st on prs begin select 1; end;
                 insert into rp(full) values('o/r');
                 insert into prs(repo,num,st) values('o/r',1,'closed');
                 insert into watcher_inbox(repo,num,head,comment_id,snapshot,state,received_at,updated_at)
                    values('o/r',1,'head','r1','t','received',1,1);
                 insert into watcher_retry(repo,num,head,snapshot,attempts,next_attempt_at,analysis_ticket)
                    values('o/r',1,'head','t',2,100,'live');
                 insert into watcher_outbox(id,repo,num,author,body,state,created,updated)
                    values('a','o/r',1,'owner','reply','pending',1,1),
                          ('b','o/r',1,'owner','reply','uncertain',1,1);",
            )
            .unwrap();
            c.execute_batch(fault).unwrap();
            assert!(init(&mut c).is_err());
            fn count(c: &Connection, sql: &str) -> i64 {
                c.query_row(sql, [], |r| r.get(0)).unwrap()
            }
            assert_eq!(count(&c, "select count(*) from watcher_inbox where state='received' and updated_at=1"), 1);
            assert_eq!(count(&c, "select count(*) from watcher_retry where analysis_ticket='live' and next_attempt_at=100"), 1);
            assert_eq!(count(&c, "select count(*) from watcher_outbox where state='pending' and updated=1"), 1);
            assert_eq!(count(&c, "select count(*) from sqlite_master where type='trigger' and name in ('watcher_inbox_pr_terminal','watcher_outbox_pr_terminal')"), 2);
            assert_eq!(count(&c, "select count(*) from sqlite_master where type='trigger' and name in ('watcher_inbox_pr_terminal_v2','watcher_outbox_pr_terminal_v2')"), 0);
            c.execute_batch("drop trigger ignore_cleanup").unwrap();
            init(&mut c).unwrap();
            init(&mut c).unwrap();
            assert_eq!(count(&c, "select count(*) from watcher_inbox where state='superseded'"), 1);
            assert_eq!(count(&c, "select count(*) from watcher_retry"), 0);
            assert_eq!(count(&c, "select count(*) from watcher_outbox where state='cancelled'"), 1);
            assert_eq!(count(&c, "select count(*) from watcher_outbox where state='uncertain' and updated=1"), 1);
            assert_eq!(count(&c, "select count(*) from cm"), 0);
            assert_eq!(count(&c, "select count(*) from sqlite_master where type='trigger' and name in ('watcher_inbox_pr_terminal','watcher_outbox_pr_terminal')"), 0);
            assert_eq!(count(&c, "select count(*) from sqlite_master where type='trigger' and name in ('watcher_inbox_pr_terminal_v2','watcher_outbox_pr_terminal_v2')"), 2);
        }
    }

    #[test]
    fn migration_rolls_back_on_non_duplicate_failure_and_refuses_future_schema() {
        let mut c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "create table rp(id integer primary key, full text); create view seen as select 1 x",
        )
        .unwrap();
        assert!(init(&mut c).is_err());
        let count: i64 = c
            .query_row(
                "select count(*) from pragma_table_info('rp') where name='nm'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 0);
        let version: i64 = c
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, 0);
        c.pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .unwrap();
        assert!(init(&mut c).is_err());
    }

    #[test]
    fn steward_activation_persists_and_rotates_only_on_policy_changes() {
        let mut c = Connection::open_in_memory().unwrap();
        init(&mut c).unwrap();
        c.execute(
            "insert into rp(full,on_,steward_repair) values('o/r',1,1)",
            [],
        )
        .unwrap();
        fn token(c: &Connection) -> String {
            c.query_row("select steward_activation from rp", [], |r| r.get(0))
                .unwrap()
        }
        let first = token(&c);
        assert_eq!(first.len(), 32);
        init(&mut c).unwrap();
        assert_eq!(token(&c), first);
        c.execute("update rp set steward_repair=1,on_=1", [])
            .unwrap();
        assert_eq!(token(&c), first);
        c.execute("update rp set on_=0", []).unwrap();
        let disabled = token(&c);
        assert_ne!(disabled, first);
        c.execute("update rp set on_=1", []).unwrap();
        let enabled = token(&c);
        assert_ne!(enabled, disabled);
        assert_ne!(enabled, first);
        c.execute("update rp set full='o/renamed'", []).unwrap();
        let renamed = token(&c);
        assert_ne!(renamed, enabled);
        c.execute("delete from rp", []).unwrap();
        c.execute(
            "insert into rp(full,on_,steward_repair) values('o/r',1,1)",
            [],
        )
        .unwrap();
        assert_ne!(token(&c), first);
        assert_ne!(token(&c), renamed);
    }

    #[test]
    fn merge_activation_migrates_and_revokes_on_policy_changes() {
        let mut c = Connection::open_in_memory().unwrap();
        init(&mut c).unwrap();
        c.execute_batch(
            "drop trigger merge_activation_insert;
             drop trigger merge_activation_change;
             alter table rp drop column merge_activation;
             pragma user_version=9;
             insert into rp(full,on_,auto_merge,local_merge,ci)
             values('o/r',1,1,1,'cargo test');",
        )
        .unwrap();
        init(&mut c).unwrap();
        fn token(c: &Connection) -> String {
            c.query_row("select merge_activation from rp", [], |r| r.get(0))
                .unwrap()
        }
        let first = token(&c);
        assert_eq!(first.len(), 32);
        init(&mut c).unwrap();
        assert_eq!(token(&c), first);
        c.execute("update rp set local_merge=1,ci='cargo test'", [])
            .unwrap();
        assert_eq!(token(&c), first);
        for change in [
            "update rp set local_merge=0",
            "update rp set local_merge=1",
            "update rp set auto_merge=0",
            "update rp set auto_merge=1",
            "update rp set ci='cargo test --locked'",
            "update rp set ci='cargo test'",
            "update rp set on_=0",
            "update rp set on_=1",
            "update rp set full='o/renamed'",
        ] {
            let before = token(&c);
            c.execute(change, []).unwrap();
            assert_ne!(token(&c), before);
        }
        c.execute_batch("create trigger ignore_merge_epoch before update of merge_activation on rp begin select raise(ignore); end;").unwrap();
        let before = token(&c);
        assert!(c.execute("update rp set local_merge=0", []).is_err());
        assert_eq!(token(&c), before);
        assert_eq!(
            c.query_row("select local_merge from rp", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
        c.execute_batch(
            "drop trigger ignore_merge_epoch; delete from rp; insert into rp(full) values('o/r');",
        )
        .unwrap();
        assert_ne!(token(&c), before);
        assert_ne!(token(&c), first);
    }

    #[test]
    fn recovery_epoch_migrates_and_rotates_without_revoking_steward_receipts() {
        let mut c = Connection::open_in_memory().unwrap();
        init(&mut c).unwrap();
        c.execute_batch(
            "drop trigger recovery_activation_insert;
             drop trigger recovery_activation_change;
             alter table rp drop column recovery_activation;
             pragma user_version=7;
             insert into rp(full,on_,ci,auto_recover_drops,steward_repair)
             values('o/r',1,'cargo test',1,1);",
        )
        .unwrap();
        let steward: String = c
            .query_row("select steward_activation from rp", [], |r| r.get(0))
            .unwrap();
        init(&mut c).unwrap();
        fn recovery(c: &Connection) -> String {
            c.query_row("select recovery_activation from rp", [], |r| r.get(0))
                .unwrap()
        }
        let first = recovery(&c);
        assert_eq!(first.len(), 32);
        init(&mut c).unwrap();
        assert_eq!(recovery(&c), first);
        c.execute("update rp set ci='cargo test',auto_recover_drops=1", [])
            .unwrap();
        assert_eq!(recovery(&c), first);
        let mut last = first.clone();
        for change in [
            "update rp set ci='cargo test --locked'",
            "update rp set ci='cargo test'",
            "update rp set auto_recover_drops=0",
            "update rp set auto_recover_drops=1",
        ] {
            c.execute(change, []).unwrap();
            let token = recovery(&c);
            assert_ne!(token, last);
            assert_ne!(token, first);
            last = token;
        }
        let actual_steward: String = c
            .query_row("select steward_activation from rp", [], |r| r.get(0))
            .unwrap();
        assert_eq!(actual_steward, steward);
        c.execute("update rp set on_=0", []).unwrap();
        assert_ne!(recovery(&c), last);
        let disabled = recovery(&c);
        c.execute("update rp set on_=1", []).unwrap();
        assert_ne!(recovery(&c), disabled);
        c.execute("delete from rp", []).unwrap();
        c.execute(
            "insert into rp(full,on_,ci,auto_recover_drops) values('o/r',1,'cargo test',1)",
            [],
        )
        .unwrap();
        assert_ne!(recovery(&c), first);
    }

    #[test]
    fn ci_hold_epochs_backfill_and_rotate_even_for_identical_writes() {
        let mut c = Connection::open_in_memory().unwrap();
        init(&mut c).unwrap();
        c.execute_batch(
            "drop trigger ci_hold_epoch_insert;
             drop trigger ci_hold_epoch_update;
             drop trigger ci_hold_epoch_delete;
             drop table ci_hold_epochs;
             pragma user_version=8;
             insert into kv(k,v) values('cired:o/r','{}'),('unrelated','{}');",
        )
        .unwrap();
        init(&mut c).unwrap();
        fn token(c: &Connection) -> String {
            c.query_row(
                "select token from ci_hold_epochs where k='cired:o/r'",
                [],
                |r| r.get(0),
            )
            .unwrap()
        }
        let first = token(&c);
        assert_eq!(first.len(), 32);
        init(&mut c).unwrap();
        assert_eq!(token(&c), first);
        c.execute("update kv set v=v where k='unrelated'", [])
            .unwrap();
        assert_eq!(token(&c), first);
        let tx = c.transaction().unwrap();
        tx.execute("update kv set v=v where k='cired:o/r'", [])
            .unwrap();
        assert_ne!(token(&tx), first);
        tx.rollback().unwrap();
        assert_eq!(token(&c), first);
        c.execute("update kv set v=v where k='cired:o/r'", [])
            .unwrap();
        let second = token(&c);
        assert_ne!(second, first);
        c.execute("delete from kv where k='cired:o/r'", []).unwrap();
        assert_eq!(
            c.query_row("select count(*) from ci_hold_epochs", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        c.execute("insert into kv(k,v) values('cired:o/r','{}')", [])
            .unwrap();
        assert_ne!(token(&c), second);
        c.execute("update kv set k='cired:o/renamed' where k='cired:o/r'", [])
            .unwrap();
        assert!(c
            .query_row(
                "select token from ci_hold_epochs where k='cired:o/r'",
                [],
                |r| r.get::<_, String>(0)
            )
            .is_err());
        assert_eq!(
            c.query_row(
                "select length(token) from ci_hold_epochs where k='cired:o/renamed'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            32
        );
    }

    #[test]
    fn strict_reads_distinguish_zero_empty_and_failed_queries() {
        let db = Db::mem();
        assert_eq!(db.try_n("select count(*) from jobs", vec![]).unwrap(), 0);
        assert!(db.try_all("select * from jobs", vec![]).unwrap().is_empty());
        assert!(db.try_n("select count(*) from absent", vec![]).is_err());
        assert!(db.try_all("select * from absent", vec![]).is_err());
        db.run(
            "insert into jobs(repo,st,d) values('o/r','ready','not json')",
            vec![],
        );
        assert!(db.try_all("select * from jobs", vec![]).is_err());
        assert_eq!(db.try_usd(None).unwrap(), 0.0);
        db.run("drop table cost", vec![]);
        assert!(db.try_usd(None).is_err());
    }

    #[test]
    fn unknown_paid_costs_fail_closed_for_daily_budgets() {
        let db = Db::mem();
        let today = day();
        db.run(
            "insert into cost(day,repo,sub,usd) values(?, 'o/r', 0, 0.25)",
            crate::pa![today.clone()],
        );
        db.run(
            "insert into cost(day,repo,sub,usd) values(?, 'other/repo', 0, null)",
            crate::pa![today.clone()],
        );
        db.run(
            "insert into cost(day,repo,sub,usd) values(?, 'o/r', 1, null)",
            crate::pa![today.clone()],
        );

        assert_eq!(db.try_usd(Some("o/r")).unwrap(), 0.25);
        assert!(db.try_usd(None).is_err());

        db.run(
            "insert into cost(day,repo,sub,usd) values(?, 'o/r', null, null)",
            crate::pa![today],
        );
        assert!(db.try_usd(Some("o/r")).is_err());
    }

    #[test]
    fn invalid_subscription_metadata_fails_closed_for_daily_budgets() {
        let db = Db::mem();
        db.run(
            "insert into cost(day,repo,sub,usd) values(?, 'o/r', 2, 0.25)",
            crate::pa![day()],
        );

        assert!(db.try_usd(None).is_err());
        assert!(db.try_usd(Some("o/r")).is_err());
    }

    #[test]
    fn non_numeric_paid_cost_fails_closed_for_daily_budgets() {
        let db = Db::mem();
        db.run(
            "insert into cost(day,repo,sub,usd) values(?, 'o/r', 0, 'corrupt')",
            crate::pa![day()],
        );

        assert!(db.try_usd(None).is_err());
        assert!(db.try_usd(Some("o/r")).is_err());
    }

    #[test]
    fn negative_paid_cost_fails_closed_for_daily_budgets() {
        let db = Db::mem();
        db.run(
            "insert into cost(day,repo,sub,usd) values(?, 'o/r', 0, -0.25)",
            crate::pa![day()],
        );

        assert!(db.try_usd(None).is_err());
        assert!(db.try_usd(Some("o/r")).is_err());
    }

    #[test]
    fn provider_usage_migration_preserves_legacy_cost_rows_and_is_idempotent() {
        let mut c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "create table cost(id integer primary key,t int,day text,job int,repo text default '',w text,md text,sub int default 0,tin int default 0,tcw int default 0,tcr int default 0,tout int default 0,usd real);
             insert into cost(id,t,day,repo,w,md,sub,tin,tout,usd) values(7,10,'2026-12-03','o/r','guard','anthropic:model',0,2,3,0.25);
             pragma user_version=13;",
        )
        .unwrap();

        init(&mut c).unwrap();
        init(&mut c).unwrap();

        let version: i64 = c
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        let legacy: (Option<String>, String, i64, i64, i64, i64, i64, f64) = c
            .query_row(
                "select attempt,state,usage_complete,tin,tcw,tcr,tout,usd from cost where id=7",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                        row.get(7)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(legacy, (None, "settled".into(), 1, 2, 0, 0, 3, 0.25));
    }

    #[test]
    fn vet_ready_intent_migration_from_v14_is_versioned_idempotent() {
        let mut c = Connection::open_in_memory().unwrap();
        init(&mut c).unwrap();
        c.execute_batch(
            "insert into jobs(id,repo,num,kind,title,url,st,why,d,prio,t0,t1)
               values(1,'o/r',1,'fix','Issue','url','vet','','{}',0,1,1);
             drop trigger vet_ready_intent_status_cleanup;
             drop trigger vet_ready_intent_job_cleanup;
             drop index vet_ready_intent_quarantine_job;
             drop table vet_ready_intent_quarantine;
             drop table vet_ready_intents;
             pragma user_version=14;",
        )
        .unwrap();

        init(&mut c).unwrap();
        init(&mut c).unwrap();

        let version: i64 = c
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        let table_count: i64 = c
            .query_row(
                "select count(*) from sqlite_master where type='table' and name='vet_ready_intents'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(table_count, 1);
        let quarantine_table_count: i64 = c
            .query_row(
                "select count(*) from sqlite_master where type='table' and name='vet_ready_intent_quarantine'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(quarantine_table_count, 1);
        let preserved_job: String = c
            .query_row("select title from jobs where id=1", [], |row| row.get(0))
            .unwrap();
        assert_eq!(preserved_job, "Issue");
        let malformed = c.execute(
            "insert into vet_ready_intents(
               job,repo,kind,num,source_title,source_url,source_why,source_d,
               source_prio,source_t0,source_t1,title,why,data,prio,flow_target,message,created_at
             ) values(1,'o/r','fix',1,'Issue','url','','{}',0,1,1,'Issue','ok','[]',0,'o/r','approved',1)",
            [],
        );
        assert!(malformed.is_err());
        assert_eq!(
            c.query_row("select count(*) from vet_ready_intents", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        c.execute(
            "insert into vet_ready_intents(
               job,repo,kind,num,source_title,source_url,source_why,source_d,
               source_prio,source_t0,source_t1,title,why,data,prio,flow_target,message,created_at
             ) values(1,'o/r','fix',1,'Issue','url','','{}',0,1,1,'Issue','ok','{}',0,'o/r','approved',1)",
            [],
        )
        .unwrap();
        c.execute(
            "insert into vet_ready_intent_quarantine(job,reason,payload,record_key,quarantined_at)
             values(1,'fixture','{}','[]',1)",
            [],
        )
        .unwrap();
        assert_eq!(
            c.query_row("select count(*) from vet_ready_intents", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
        c.execute("delete from jobs where id=1", []).unwrap();
        assert_eq!(
            c.query_row("select count(*) from vet_ready_intents", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        assert_eq!(
            c.query_row(
                "select count(*) from vet_ready_intent_quarantine",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            0
        );
    }

    #[test]
    fn codex_classification_must_match_at_durable_reservation() {
        let db = Db::mem();
        db.run("insert into rp(full,bud) values('o/r',0)", pa![]);
        let id = db.jnew(
            "o/r",
            1,
            "fix",
            "fixture",
            "",
            "ready",
            "",
            json!({"opt":false}),
            None,
            0.0,
        );
        let reserve = |expected| {
            db.reserve_provider_usage_checked(
                Some(id),
                "o/r".into(),
                "fixer".into(),
                "codex:".into(),
                true,
                Some(expected),
            )
        };
        db.jset(id, &[("d", json!({"opt":true}))]);
        assert!(reserve(false).is_err());
        assert_eq!(db.try_n("select count(*) from cost", vec![]).unwrap(), 0);
        let receipt = reserve(true).unwrap();
        assert_eq!(receipt.job, Some(id));
        db.finish_provider_usage(&receipt, [1, 0, 0, 0], None, true)
            .unwrap();
        assert_eq!(db.try_n("select count(*) from cost", vec![]).unwrap(), 1);
    }

    #[test]
    fn provider_usage_reservation_is_durable_and_finalization_is_once_only() {
        let db = Db::mem();
        db.run("insert into rp(full,bud) values('o/r',1.0)", pa![]);
        let receipt = db
            .reserve_provider_usage(
                None,
                "o/r".into(),
                "guard".into(),
                "anthropic:model".into(),
                false,
            )
            .unwrap();

        assert_eq!(
            db.try_n(
                "select count(*) from cost where attempt=? and state='reserved' and usage_complete=0",
                pa![receipt.attempt.clone()],
            )
            .unwrap(),
            1
        );
        assert!(db.try_usd(Some("o/r")).is_err());
        assert!(db
            .reserve_provider_usage(
                None,
                "o/r".into(),
                "guard".into(),
                "anthropic:model".into(),
                false,
            )
            .is_err());

        db.finish_provider_usage(&receipt, [1, 2, 3, 4], Some(0.25), true)
            .unwrap();
        assert_eq!(db.try_usd(Some("o/r")).unwrap(), 0.25);
        assert_eq!(
            db.try_n(
                "select tin from tok where day=? and w='guard'",
                pa![receipt.day.clone()]
            )
            .unwrap(),
            6
        );
        assert_eq!(
            db.try_n(
                "select tout from tok where day=? and w='guard'",
                pa![receipt.day.clone()]
            )
            .unwrap(),
            4
        );
        assert!(db
            .finish_provider_usage(&receipt, [1, 2, 3, 4], Some(0.25), true)
            .is_err());
        assert_eq!(
            db.try_n(
                "select tin from tok where day=? and w='guard'",
                pa![receipt.day]
            )
            .unwrap(),
            6
        );
    }

    #[test]
    fn token_limit_serializes_reservations_and_reopens_only_below_the_boundary() {
        let db = Db::mem();
        db.ks("set", &json!({"tokday": 2, "budday": 0}));

        let first = db
            .reserve_provider_usage(
                None,
                String::new(),
                "guard".into(),
                "anthropic:model".into(),
                false,
            )
            .unwrap();
        assert!(db
            .reserve_provider_usage(
                None,
                String::new(),
                "watcher".into(),
                "codex:model".into(),
                false,
            )
            .is_err());
        assert_eq!(db.n("select count(*) from cost", pa![]), 1);

        db.finish_provider_usage(&first, [1, 0, 0, 0], Some(0.0), true)
            .unwrap();
        let second = db
            .reserve_provider_usage(
                None,
                String::new(),
                "watcher".into(),
                "codex:model".into(),
                false,
            )
            .unwrap();
        db.finish_provider_usage(&second, [1, 0, 0, 0], Some(0.0), true)
            .unwrap();

        assert!(db
            .reserve_provider_usage(
                None,
                String::new(),
                "fixer".into(),
                "opencode:model".into(),
                false,
            )
            .is_err());
        assert_eq!(
            db.n("select count(*) from cost where state='settled'", pa![]),
            2
        );
        assert_eq!(
            db.n("select count(*) from cost where state='reserved'", pa![]),
            0
        );
    }

    #[test]
    fn previous_day_usage_does_not_consume_current_token_budget() {
        let db = Db::mem();
        db.ks("set", &json!({"tokday": 1, "budday": 0}));
        let today = day();
        let yesterday = chrono::NaiveDate::parse_from_str(&today, "%Y-%m-%d")
            .unwrap()
            .pred_opt()
            .unwrap()
            .format("%Y-%m-%d")
            .to_string();
        db.0.lock()
            .unwrap()
            .execute(
                "insert into tok(day,w,tin,tout) values(?,?,100,0)",
                rusqlite::params![yesterday, "legacy"],
            )
            .unwrap();
        assert_eq!(db.try_daily_token_usage(&yesterday).unwrap(), 100);

        let receipt = db
            .reserve_provider_usage(
                None,
                String::new(),
                "guard".into(),
                "anthropic:model".into(),
                false,
            )
            .unwrap();

        assert!(receipt.day > yesterday);
        assert_eq!(db.try_daily_token_usage(&receipt.day).unwrap(), 0);
    }

    #[test]
    fn valid_legacy_cost_row_does_not_block_token_reservation() {
        let db = Db::mem();
        db.ks("set", &json!({"tokday": 10, "budday": 0}));
        let day = day();
        db.0
            .lock()
            .unwrap()
            .execute(
                "insert into cost(t,day,repo,w,md,sub,tin,tcw,tcr,tout,usd) values(?,?,?,?,?,0,1,2,3,4,0.25)",
                rusqlite::params![now(), day, "", "legacy", "anthropic:model"],
            )
            .unwrap();

        let receipt = db
            .reserve_provider_usage(
                None,
                String::new(),
                "watcher".into(),
                "codex:model".into(),
                false,
            )
            .unwrap();

        assert_eq!(
            db.n(
                "select count(*) from cost where attempt=? and state='reserved' and usage_complete=0",
                pa![receipt.attempt],
            ),
            1
        );
    }

    #[test]
    fn uncertain_token_limited_receipt_stays_blocking_and_zero_is_unlimited() {
        let db = Db::mem();
        db.ks("set", &json!({"tokday": 10, "budday": 0}));
        let uncertain = db
            .reserve_provider_usage(
                None,
                String::new(),
                "guard".into(),
                "anthropic:model".into(),
                false,
            )
            .unwrap();
        db.finish_provider_usage(&uncertain, [1, 0, 0, 0], None, false)
            .unwrap();
        assert_eq!(
            db.n(
                "select count(*) from cost where state='uncertain' and usage_complete=0 and tin=1 and usd is null",
                pa![],
            ),
            1
        );
        assert!(db
            .reserve_provider_usage(
                None,
                String::new(),
                "watcher".into(),
                "codex:model".into(),
                false,
            )
            .is_err());

        db.ks("set", &json!({"tokday": 0, "budday": 0}));
        let first = db
            .reserve_provider_usage(
                None,
                String::new(),
                "watcher".into(),
                "codex:model".into(),
                false,
            )
            .unwrap();
        let second = db
            .reserve_provider_usage(
                None,
                String::new(),
                "fixer".into(),
                "opencode:model".into(),
                false,
            )
            .unwrap();
        assert_ne!(first.attempt, second.attempt);
    }

    #[test]
    fn malformed_token_budget_rejects_reservation_without_a_receipt() {
        let db = Db::mem();
        db.ks("set", &json!({"tokday": "1", "budday": 0}));
        assert!(db
            .reserve_provider_usage(
                None,
                String::new(),
                "guard".into(),
                "anthropic:model".into(),
                false,
            )
            .is_err());
        assert_eq!(db.n("select count(*) from cost", pa![]), 0);
    }

    #[test]
    fn malformed_daily_cost_state_rejects_token_reservation() {
        for (state, usage_complete, ignore_constraints) in
            [("settled", 0, false), ("unknown", 0, true)]
        {
            let db = Db::mem();
            db.ks("set", &json!({"tokday": 10, "budday": 0}));
            let day = day();
            let connection = db.0.lock().unwrap();
            if ignore_constraints {
                connection
                    .execute_batch("pragma ignore_check_constraints=on")
                    .unwrap();
            }
            connection
                .execute(
                    "insert into cost(day,repo,w,md,sub,state,usage_complete) values(?,?,?,?,?,?,?)",
                    rusqlite::params![day, "", "legacy", "anthropic:model", 1, state, usage_complete],
                )
                .unwrap();
            if ignore_constraints {
                connection
                    .execute_batch("pragma ignore_check_constraints=off")
                    .unwrap();
            }
            drop(connection);

            assert!(db
                .reserve_provider_usage(
                    None,
                    String::new(),
                    "guard".into(),
                    "anthropic:model".into(),
                    false,
                )
                .is_err());
            assert_eq!(db.n("select count(*) from cost", pa![]), 1);
        }
    }

    #[test]
    fn malformed_daily_cost_tokens_reject_limited_reservation() {
        let day = day();
        for malformed_tokens in [
            [
                rusqlite::types::Value::Integer(-1),
                rusqlite::types::Value::Integer(0),
                rusqlite::types::Value::Integer(0),
                rusqlite::types::Value::Integer(0),
            ],
            [
                rusqlite::types::Value::Null,
                rusqlite::types::Value::Integer(0),
                rusqlite::types::Value::Integer(0),
                rusqlite::types::Value::Integer(0),
            ],
            [
                rusqlite::types::Value::Integer(0),
                rusqlite::types::Value::Text("invalid".into()),
                rusqlite::types::Value::Integer(0),
                rusqlite::types::Value::Integer(0),
            ],
        ] {
            let db = Db::mem();
            db.ks("set", &json!({"tokday": 10, "budday": 0}));
            db.0.lock()
                .unwrap()
                .execute(
                    "insert into cost(day,repo,w,md,sub,state,usage_complete,tin,tcw,tcr,tout) values(?,?,?,?,?,'settled',1,?,?,?,?)",
                    rusqlite::params![
                        day,
                        "",
                        "legacy",
                        "anthropic:model",
                        1,
                        &malformed_tokens[0],
                        &malformed_tokens[1],
                        &malformed_tokens[2],
                        &malformed_tokens[3]
                    ],
                )
                .unwrap();

            assert!(db
                .reserve_provider_usage(
                    None,
                    String::new(),
                    "guard".into(),
                    "anthropic:model".into(),
                    false,
                )
                .is_err());
            assert_eq!(db.n("select count(*) from cost", pa![]), 1);
        }
    }

    #[test]
    fn malformed_prior_cost_state_blocks_duplicate_reservation_when_unlimited() {
        for (state, usage_complete, ignore_constraints) in
            [("unknown", 0, true), ("settled", 0, false)]
        {
            let db = Db::mem();
            db.ks("set", &json!({"tokday": 0, "budday": 0}));
            let connection = db.0.lock().unwrap();
            if ignore_constraints {
                connection
                    .execute_batch("pragma ignore_check_constraints=on")
                    .unwrap();
            }
            connection
                .execute(
                    "insert into cost(day,repo,w,md,sub,state,usage_complete) values('2000-01-01',?,?,?,?,?,?)",
                    rusqlite::params![
                        "",
                        "guard",
                        "anthropic:model",
                        1,
                        state,
                        usage_complete
                    ],
                )
                .unwrap();
            if ignore_constraints {
                connection
                    .execute_batch("pragma ignore_check_constraints=off")
                    .unwrap();
            }
            drop(connection);

            assert!(db
                .reserve_provider_usage(
                    None,
                    String::new(),
                    "guard".into(),
                    "anthropic:model".into(),
                    false,
                )
                .is_err());
            assert_eq!(db.n("select count(*) from cost", pa![]), 1);
        }
    }

    #[test]
    fn malformed_prior_cost_token_count_blocks_duplicate_when_unlimited() {
        let db = Db::mem();
        db.ks("set", &json!({"tokday": 0, "budday": 0}));
        db.0
            .lock()
            .unwrap()
            .execute(
                "insert into cost(day,repo,w,md,sub,state,usage_complete,tin,tcw,tcr,tout) values('2000-01-01',?,?,?,1,'settled',1,1,null,0,0)",
                rusqlite::params!["", "guard", "anthropic:model"],
            )
            .unwrap();

        assert!(db
            .reserve_provider_usage(
                None,
                String::new(),
                "guard".into(),
                "anthropic:model".into(),
                false,
            )
            .is_err());
        assert_eq!(db.n("select count(*) from cost", pa![]), 1);
    }

    #[test]
    fn equivalent_claude_names_share_durable_receipt_scope() {
        let root = std::env::temp_dir().join(format!(
            "apollo-provider-alias-{}",
            hex::encode(rand::random::<[u8; 8]>()),
        ));
        std::fs::create_dir(&root).unwrap();
        let cleanup = crate::test_support::TempDirGuard::new(root.clone());
        let path = root.join("office.db");
        let first = Db::open(&path).unwrap();
        first.ks("set", &json!({"tokday":0,"budday":0}));
        let second = Db::open(&path).unwrap();
        let gate = Arc::new(std::sync::Barrier::new(3));
        let workers = [("sonnet", first), ("cc:sonnet", second)].map(|(model, db)| {
            let gate = gate.clone();
            std::thread::spawn(move || {
                gate.wait();
                db.reserve_provider_usage(None, String::new(), "guard".into(), model.into(), true)
            })
        });
        gate.wait();
        let results = workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        assert_eq!(
            results
                .iter()
                .filter(|result| matches!(result, Err(rusqlite::Error::InvalidQuery)))
                .count(),
            1
        );
        let receipt = results.into_iter().find_map(Result::ok).unwrap();
        let db = Db::open(&path).unwrap();
        let reserve = |model: &str| {
            db.reserve_provider_usage(
                None,
                String::new(),
                "guard".into(),
                model.into(),
                crate::prov::parse(model).0 == "cc",
            )
        };
        assert_eq!(db.try_n("select count(*) from cost", pa![]).unwrap(), 1);
        assert!(reserve("sonnet").is_err());
        assert!(reserve("cc:sonnet").is_err());
        db.finish_provider_usage(&receipt, [1, 0, 0, 0], None, false)
            .unwrap();
        assert!(reserve("sonnet").is_err());
        assert!(reserve("cc:sonnet").is_err());
        // Distinct providers and genuinely different models remain eligible.
        let other = reserve("anthropic:sonnet").unwrap();
        db.finish_provider_usage(&other, [1, 0, 0, 0], Some(0.0), true)
            .unwrap();
        let other = reserve("cc:anthropic:sonnet").unwrap();
        db.finish_provider_usage(&other, [1, 0, 0, 0], None, true)
            .unwrap();
        let other = reserve("opus").unwrap();
        db.finish_provider_usage(&other, [1, 0, 0, 0], None, true)
            .unwrap();
        let other = reserve("cc:opus").unwrap();
        db.finish_provider_usage(&other, [1, 0, 0, 0], None, true)
            .unwrap();
        assert_eq!(db.try_n("select count(*) from cost", pa![]).unwrap(), 5);
        drop(db);
        cleanup.cleanup().unwrap();
    }

    #[test]
    fn token_limit_reservation_is_serialized_across_database_connections() {
        let root = std::env::temp_dir().join(format!(
            "apollo-provider-token-budget-{}",
            hex::encode(rand::random::<[u8; 8]>()),
        ));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("office.db");
        let first = Db::open(&path).unwrap();
        first.ks("set", &json!({"tokday": 1, "budday": 0}));
        let second = Db::open(&path).unwrap();
        let gate = Arc::new(std::sync::Barrier::new(3));
        let workers = [("guard", first), ("watcher", second)].map(|(worker, db)| {
            let gate = gate.clone();
            std::thread::spawn(move || {
                gate.wait();
                db.reserve_provider_usage(
                    None,
                    String::new(),
                    worker.to_string(),
                    format!("anthropic:{worker}"),
                    false,
                )
            })
        });
        gate.wait();
        let results = workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        assert_eq!(
            results
                .iter()
                .filter(|result| matches!(result, Err(rusqlite::Error::InvalidQuery)))
                .count(),
            1
        );
        let db = Db::open(&path).unwrap();
        assert_eq!(
            db.n("select count(*) from cost where state='reserved'", pa![]),
            1
        );
        drop(db);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn durable_provider_admission_rechecks_manual_pause() {
        let db = Db::mem();
        let reserve = || {
            db.reserve_provider_usage(None, String::new(), "hunter".into(), "codex:".into(), true)
        };
        for raw in ["true", "null", "1", "{"] {
            db.run(
                "insert into kv(k,v) values('man',?) on conflict(k) do update set v=excluded.v",
                pa![raw.to_string()],
            );
            assert!(reserve().is_err());
            assert_eq!(db.try_n("select count(*) from cost", pa![]).unwrap(), 0);
        }
        db.ks("man", &json!(false));
        db.run("create trigger pause_on_reservation after insert on cost begin update kv set v='true' where k='man'; end", pa![]);
        assert!(reserve().is_err());
        assert_eq!(db.try_n("select count(*) from cost", pa![]).unwrap(), 0);
        assert_eq!(db.try_kg("man").unwrap(), Some(json!(false)));
        db.run("drop trigger pause_on_reservation", pa![]);
        let receipt = reserve().unwrap();
        db.ks("man", &json!(true));
        db.finish_provider_usage(&receipt, [0; 4], None, true)
            .unwrap();
        assert!(!db.codex_background_pending().unwrap());
    }

    #[test]
    fn codex_background_migration_preserves_unclassified_reservations() {
        let mut c = Connection::open_in_memory().unwrap();
        init(&mut c).unwrap();
        c.execute_batch(
            "drop index cost_codex_background_slot;
             alter table cost drop column codex_background;
             pragma user_version=15;",
        )
        .unwrap();
        let receipt = ProviderUsageReceipt {
            attempt: "legacy-attempt".into(),
            at: now(),
            day: day(),
            job: None,
            repo: String::new(),
            worker: "hunter".into(),
            model: "codex:legacy".into(),
            subscription: true,
            codex_background: None,
        };
        c.execute(
            "insert into cost(t,day,repo,w,md,sub,attempt,state,usage_complete)
             values(?,?,?,?,?,1,?,'reserved',0)",
            rusqlite::params![
                receipt.at,
                receipt.day,
                receipt.repo,
                receipt.worker,
                receipt.model,
                receipt.attempt
            ],
        )
        .unwrap();
        init(&mut c).unwrap();
        init(&mut c).unwrap();
        let db = Db(Arc::new(Mutex::new(c)));
        db.ks("set", &json!({"tokday":0,"budday":0}));
        assert!(db.codex_background_pending().unwrap());
        assert!(db
            .reserve_provider_usage(
                None,
                String::new(),
                "hunter".into(),
                "codex:new".into(),
                true
            )
            .is_err());
        assert!(db
            .reserve_provider_usage(
                None,
                String::new(),
                "reviewer".into(),
                "codex:new".into(),
                true
            )
            .is_ok());
        db.finish_provider_usage(&receipt, [0; 4], None, true)
            .unwrap();
        assert!(!db.codex_background_pending().unwrap());
        assert!(db
            .reserve_provider_usage(
                None,
                String::new(),
                "hunter".into(),
                "codex:new".into(),
                true
            )
            .is_ok());
    }

    #[test]
    fn provider_index_migration_rejects_weakened_constraints_and_rolls_back() {
        let mut c = Connection::open_in_memory().unwrap();
        init(&mut c).unwrap();
        c.execute_batch(
            "drop index cost_codex_background_slot;
             alter table cost drop column codex_background;
             pragma user_version=15;
             create index cost_codex_background_slot on cost(state);
             insert into cost(attempt,state,usage_complete,md)
             values('legacy','reserved',0,'codex:legacy');",
        )
        .unwrap();
        assert!(init(&mut c).is_err());
        let version: i64 = c
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, 15);
        let columns: i64 = c
            .query_row(
                "select count(*) from pragma_table_info('cost') where name='codex_background'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(columns, 0);
        let state: String = c
            .query_row("select state from cost where attempt='legacy'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(state, "reserved");

        c.execute_batch("drop index cost_codex_background_slot")
            .unwrap();
        init(&mut c).unwrap();
        init(&mut c).unwrap();
        assert_eq!(
            c.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
                .unwrap(),
            SCHEMA_VERSION
        );
        assert!(c
            .execute("insert into cost(attempt) values('legacy')", [])
            .is_err());
        c.execute(
            "insert into cost(attempt,state,codex_background) values('one','reserved',1)",
            [],
        )
        .unwrap();
        assert!(c
            .execute(
                "insert into cost(attempt,state,codex_background) values('two','reserved',1)",
                []
            )
            .is_err());
        c.execute(
            "insert into cost(attempt,state,codex_background) values('two','reserved',0)",
            [],
        )
        .unwrap();

        // A v16 database with a same-name but non-unique index must also
        // fail startup instead of silently operating without the constraint.
        c.execute_batch(
            "drop index cost_attempt_unique; create index cost_attempt_unique on cost(attempt)",
        )
        .unwrap();
        assert!(init(&mut c).is_err());
        c.execute_batch("drop index cost_attempt_unique").unwrap();
        init(&mut c).unwrap();
        assert!(c
            .execute("insert into cost(attempt) values('legacy')", [])
            .is_err());
    }

    #[test]
    fn codex_background_slot_survives_reopen_and_preserves_foreground() {
        let root = std::env::temp_dir().join(format!(
            "apollo-codex-durable-slot-{}",
            hex::encode(rand::random::<[u8; 8]>()),
        ));
        std::fs::create_dir_all(&root).unwrap();
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());
        let path = root.join("office.db");
        let first = Db::open(&path).unwrap();
        first.ks("set", &json!({"tokday":0,"budday":0}));
        let second = Db::open(&path).unwrap();
        let gate = Arc::new(std::sync::Barrier::new(3));
        let workers = [("codex:a", first), ("codex:b", second)].map(|(model, db)| {
            let gate = gate.clone();
            std::thread::spawn(move || {
                gate.wait();
                db.reserve_provider_usage(None, String::new(), "hunter".into(), model.into(), true)
            })
        });
        gate.wait();
        let results = workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        assert_eq!(results.iter().filter(|result| result.is_err()).count(), 1);
        let receipt = results.into_iter().find_map(Result::ok).unwrap();
        let db = Db::open(&path).unwrap();
        assert_eq!(receipt.codex_background, Some(true));
        assert!(db
            .reserve_provider_usage(None, String::new(), "hunter".into(), "codex:c".into(), true)
            .is_err());
        let priority = db
            .reserve_provider_usage(
                None,
                String::new(),
                "reviewer".into(),
                "codex:c".into(),
                true,
            )
            .unwrap();
        let other = db
            .reserve_provider_usage(
                None,
                String::new(),
                "hunter".into(),
                "cc:sonnet".into(),
                true,
            )
            .unwrap();
        assert_eq!(priority.codex_background, Some(false));
        assert_eq!(other.codex_background, None);
        db.finish_provider_usage(&receipt, [1, 0, 0, 1], None, true)
            .unwrap();
        let recovered = db
            .reserve_provider_usage(None, String::new(), "hunter".into(), "codex:c".into(), true)
            .unwrap();
        assert_eq!(recovered.codex_background, Some(true));
        db.finish_provider_usage(&recovered, [0; 4], None, false)
            .unwrap();
        // An uncertain terminal usage receipt is not a token estimate or an
        // active call. The same scope remains blocked by the existing ledger.
        assert!(db
            .reserve_provider_usage(None, String::new(), "hunter".into(), "codex:c".into(), true)
            .is_err());
        let next = db
            .reserve_provider_usage(None, String::new(), "hunter".into(), "codex:d".into(), true)
            .unwrap();
        db.finish_provider_usage(&next, [0; 4], None, true).unwrap();
        db.finish_provider_usage(&priority, [0; 4], None, true)
            .unwrap();
        db.finish_provider_usage(&other, [0; 4], None, true)
            .unwrap();
        drop(db);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn concurrent_provider_finalization_accepts_later_token_totals() {
        let root = std::env::temp_dir().join(format!(
            "apollo-provider-token-finalize-{}",
            hex::encode(rand::random::<[u8; 8]>()),
        ));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("office.db");
        {
            let first = Db::open(&path).unwrap();
            first.ks("set", &json!({"tokday": 0, "budday": 0}));
            let second = Db::open(&path).unwrap();
            let first_receipt = first
                .reserve_provider_usage(
                    None,
                    String::new(),
                    "guard".into(),
                    "anthropic:model-a".into(),
                    false,
                )
                .unwrap();
            let second_receipt = second
                .reserve_provider_usage(
                    None,
                    String::new(),
                    "guard".into(),
                    "anthropic:model-b".into(),
                    false,
                )
                .unwrap();

            first
                .finish_provider_usage_after_commit(
                    &first_receipt,
                    [1, 0, 0, 1],
                    None,
                    true,
                    || {
                        second
                            .finish_provider_usage(&second_receipt, [2, 0, 0, 2], None, true)
                            .unwrap();
                    },
                )
                .unwrap();

            let c = first.0.lock().unwrap();
            let totals: (i64, i64) = c
                .query_row(
                    "select tin,tout from tok where day=? and w='guard'",
                    [&first_receipt.day],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!(totals, (3, 3));
            let settled: i64 = c
                .query_row(
                    "select count(*) from cost where state='settled' and usage_complete=1",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(settled, 2);
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn provider_usage_reservation_serializes_repository_budget_checks() {
        let root = std::env::temp_dir().join(format!(
            "apollo-provider-budget-{}",
            hex::encode(rand::random::<[u8; 8]>())
        ));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("office.db");
        let first = Db::open(&path).unwrap();
        first.run("insert into rp(full,bud) values('o/r',1.0)", pa![]);
        let second = Db::open(&path).unwrap();
        let gate = Arc::new(std::sync::Barrier::new(3));
        let workers = [("guard", first), ("watcher", second)].map(|(worker, db)| {
            let gate = gate.clone();
            std::thread::spawn(move || {
                gate.wait();
                db.reserve_provider_usage(
                    None,
                    "o/r".into(),
                    worker.to_string(),
                    format!("anthropic:{worker}"),
                    false,
                )
                .is_ok()
            })
        });
        gate.wait();
        let admitted = workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .filter(|admitted| *admitted)
            .count();
        assert_eq!(admitted, 1);
        let db = Db::open(&path).unwrap();
        assert_eq!(
            db.n("select count(*) from cost where state='reserved'", pa![]),
            1
        );
        drop(db);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn provider_usage_finalization_rolls_back_ignored_and_mutated_writes() {
        let faults = [
            "create trigger fault before update of state on cost begin select raise(ignore); end;",
            "create trigger fault after update of state on cost begin update cost set usd=0.5 where attempt=new.attempt; end;",
            "create trigger fault before insert on tok begin select raise(ignore); end;",
            "create trigger fault after insert on tok begin update tok set tin=tin+1 where day=new.day and w=new.w; end;",
        ];
        for fault in faults {
            let db = Db::mem();
            let receipt = db
                .reserve_provider_usage(
                    None,
                    String::new(),
                    "guard".into(),
                    "anthropic:model".into(),
                    false,
                )
                .unwrap();
            db.0.lock().unwrap().execute_batch(fault).unwrap();
            assert!(
                db.finish_provider_usage(&receipt, [1, 0, 0, 2], Some(0.25), true)
                    .is_err(),
                "{fault}"
            );
            assert_eq!(
                db.try_n(
                    "select count(*) from cost where attempt=? and state='reserved' and usage_complete=0",
                    pa![receipt.attempt.clone()],
                )
                .unwrap(),
                1,
                "{fault}"
            );
            assert_eq!(db.n("select count(*) from tok", pa![]), 0, "{fault}");
            db.0.lock()
                .unwrap()
                .execute_batch("drop trigger fault")
                .unwrap();
            db.finish_provider_usage(&receipt, [1, 0, 0, 2], Some(0.25), true)
                .unwrap();
            assert_eq!(
                db.n("select count(*) from cost where state='settled'", pa![]),
                1
            );
            assert_eq!(db.n("select tin from tok where w='guard'", pa![]), 1);
        }
    }
}

#[cfg(test)]
mod late_followup_tests {
    use super::*;
    #[test]
    fn followup_commit_replay_and_pending_batch_are_atomic() {
        let db = Db::mem();
        db.run("insert into rp(full) values('o/r')", vec![]);
        db.run(
            "insert into prs(repo,num,st,upd,d) values('o/r',1,'merged','t1','{}')",
            vec![],
        );
        let request = json!({"title":"follow-up","body":"verified request","url":"https://example.test","why":"maintainer"});
        let first = vec!["i1".into()];
        let second = vec!["i2".into()];
        assert!(db
            .queue_followup_and_ack("o/r", 1, "t1", &first, &request, true)
            .unwrap());
        assert!(db
            .queue_followup_and_ack("o/r", 1, "t1", &first, &request, true)
            .unwrap());
        assert_eq!(db.n("select count(*) from jobs", vec![]), 1);
        db.run("update prs set upd='t2' where repo='o/r' and num=1", vec![]);
        assert!(db
            .queue_followup_and_ack("o/r", 1, "t1", &second, &request, true)
            .is_err());
        assert!(!db
            .queue_followup_and_ack("o/r", 1, "t2", &second, &request, true)
            .unwrap());
        assert!(!db.comment_acknowledged("o/r", "i2").unwrap());
        db.run("update jobs set st='done'", vec![]);
        assert!(db
            .queue_followup_and_ack("o/r", 1, "t2", &second, &request, true)
            .unwrap());
        assert_eq!(db.n("select count(*) from jobs", vec![]), 2);
        assert!(db.comment_acknowledged("o/r", "i2").unwrap());
        assert!(db
            .queue_followup_and_ack("o/r", 2, "t3", &["i3".into()], &request, true)
            .is_err());
        assert!(!db.comment_acknowledged("o/r", "i3").unwrap());
    }
    #[test]
    fn revoked_repository_cannot_consume_merged_comments() {
        let db = Db::mem();
        db.run("insert into rp(full) values('o/r')", vec![]);
        db.run(
            "insert into prs(repo,num,st,upd,d) values('o/r',1,'merged','t','{}')",
            vec![],
        );
        let request = json!({"title":"follow-up","body":"verified request","url":"https://example.test","why":"maintainer"});
        let ids = vec!["i1".into()];
        for sql in ["update rp set on_=0", "delete from rp"] {
            db.run(sql, vec![]);
            assert!(db
                .queue_followup_and_ack("o/r", 1, "t", &ids, &request, true)
                .is_err());
            for complete in [false, true] {
                assert!(db
                    .ack_merged_comments("o/r", 1, "t", &ids, complete)
                    .is_err());
            }
            assert!(!db.comment_acknowledged("o/r", "i1").unwrap());
            assert_eq!(db.n("select count(*) from jobs", vec![]), 0);
        }
    }

    #[test]
    fn ignored_merged_ack_rolls_back_followup_and_preserves_cursor() {
        for complete in [false, true] {
            let db = Db::mem();
            db.run("insert into rp(full) values('o/r')", vec![]);
            db.run(
                "insert into prs(repo,num,st,upd,d) values('o/r',1,'merged','new',?)",
                crate::pa![json!({"comment_seen_at":"old"}).to_string()],
            );
            let request = json!({"title":"follow-up","body":"verified request","url":"https://example.test","why":"maintainer"});
            let ids = vec!["i1".into(), "i2".into()];
            db.0.lock()
                .unwrap()
                .execute_batch(
                    "create trigger ignore_ack before insert on cm
                     when new.id='o/r:i2' begin select raise(ignore); end;",
                )
                .unwrap();
            assert!(db
                .queue_followup_and_ack("o/r", 1, "new", &ids, &request, complete)
                .is_err());
            assert_eq!(db.n("select count(*) from jobs", vec![]), 0);
            assert_eq!(db.n("select count(*) from cm", vec![]), 0);
            assert_eq!(
                db.one("select d from prs where repo='o/r' and num=1", vec![])
                    .unwrap()["d"]["comment_seen_at"],
                "old"
            );
            db.run("drop trigger ignore_ack", vec![]);
            assert!(db
                .queue_followup_and_ack("o/r", 1, "new", &ids, &request, complete)
                .unwrap());
            assert!(db
                .queue_followup_and_ack("o/r", 1, "new", &ids, &request, complete)
                .unwrap());
            assert_eq!(db.n("select count(*) from jobs", vec![]), 1);
            assert_eq!(db.n("select count(*) from cm", vec![]), 2);
        }
    }

    #[test]
    fn followup_job_must_survive_acknowledgement_with_exact_payload() {
        for fault in [
            "create trigger mutate_job after insert on jobs when new.kind='fix' begin update jobs set d='{}' where id=new.id; end;",
            "create trigger mutate_job after insert on cm begin delete from jobs where kind='fix'; end;",
        ] {
            let db = Db::mem();
            db.run("insert into rp(full) values('o/r')", vec![]);
            db.run(
                "insert into prs(repo,num,st,upd,d) values('o/r',1,'merged','new',?)",
                crate::pa![json!({"comment_seen_at":"old"}).to_string()],
            );
            let request = json!({"title":"follow-up","body":"verified request","url":"https://example.test","why":"maintainer"});
            let ids = vec!["i1".into()];
            db.0.lock().unwrap().execute_batch(fault).unwrap();
            assert!(db
                .queue_followup_and_ack("o/r", 1, "new", &ids, &request, true)
                .is_err());
            assert!(!db.comment_acknowledged("o/r", "i1").unwrap());
            assert_eq!(db.n("select count(*) from jobs", vec![]), 0);
            assert_eq!(
                db.one("select d from prs where repo='o/r' and num=1", vec![])
                    .unwrap()["d"]["comment_seen_at"],
                "old"
            );
            db.run("drop trigger mutate_job", vec![]);
            assert!(db
                .queue_followup_and_ack("o/r", 1, "new", &ids, &request, true)
                .unwrap());
            assert!(db.comment_acknowledged("o/r", "i1").unwrap());
            assert_eq!(db.n("select count(*) from jobs", vec![]), 1);
        }
    }

    #[test]
    fn ignored_followup_insert_preserves_comments_and_cursor() {
        for complete in [false, true] {
            let db = Db::mem();
            db.run("insert into rp(full) values('o/r')", vec![]);
            db.run(
                "insert into prs(repo,num,st,upd,d) values('o/r',1,'merged','new',?)",
                crate::pa![json!({"comment_seen_at":"old"}).to_string()],
            );
            let request = json!({"title":"follow-up","body":"verified request","url":"https://example.test","why":"maintainer"});
            let ids = vec!["i1".into()];
            db.0.lock()
                .unwrap()
                .execute_batch(
                    "create trigger ignore_followup before insert on jobs
                     when new.kind='fix' begin select raise(ignore); end;",
                )
                .unwrap();
            assert!(db
                .queue_followup_and_ack("o/r", 1, "new", &ids, &request, complete)
                .is_err());
            assert!(!db.comment_acknowledged("o/r", "i1").unwrap());
            assert_eq!(db.n("select count(*) from jobs", vec![]), 0);
            assert_eq!(
                db.one("select d from prs where repo='o/r' and num=1", vec![])
                    .unwrap()["d"]["comment_seen_at"],
                "old"
            );
            db.run("drop trigger ignore_followup", vec![]);
            assert!(db
                .queue_followup_and_ack("o/r", 1, "new", &ids, &request, complete)
                .unwrap());
            assert!(db.comment_acknowledged("o/r", "i1").unwrap());
            assert_eq!(db.n("select count(*) from jobs", vec![]), 1);
            assert_eq!(
                db.one("select d from prs where repo='o/r' and num=1", vec![])
                    .unwrap()["d"]["comment_seen_at"],
                if complete { "new" } else { "old" }
            );
            assert!(db
                .queue_followup_and_ack("o/r", 1, "new", &ids, &request, complete)
                .unwrap());
            assert_eq!(db.n("select count(*) from jobs", vec![]), 1);
        }
    }

    #[test]
    fn partial_merged_ack_preserves_cursor_until_complete() {
        let db = Db::mem();
        db.run("insert into rp(full) values('o/r')", vec![]);
        db.run(
            "insert into prs(repo,num,st,upd,d) values('o/r',1,'merged','new',?)",
            crate::pa![json!({"comment_seen_at":"old"}).to_string()],
        );
        assert!(db
            .ack_merged_comments("o/r", 1, "old", &["i1".into()], false)
            .is_err());
        assert!(!db.comment_acknowledged("o/r", "i1").unwrap());
        db.ack_merged_comments("o/r", 1, "new", &["i1".into()], false)
            .unwrap();
        assert!(db.comment_acknowledged("o/r", "i1").unwrap());
        assert_eq!(
            db.one("select d from prs where repo='o/r' and num=1", vec![])
                .unwrap()["d"]["comment_seen_at"],
            "old"
        );
        db.ack_merged_comments("o/r", 1, "new", &["i2".into()], true)
            .unwrap();
        assert_eq!(
            db.one("select d from prs where repo='o/r' and num=1", vec![])
                .unwrap()["d"]["comment_seen_at"],
            "new"
        );
    }
}

#[cfg(test)]
mod provider_cooldown_tests {
    use super::*;

    #[test]
    fn recovery_probe_requires_durable_exclusive_ticket() {
        let db = Db::mem();
        let at = 100_000;
        db.provider_failure("codex", "network", at).unwrap();
        let original = db.kg("provider:cooldown:codex");
        for fault in [
            "create trigger probe_fault before update on kv when new.k='provider:cooldown:codex' begin select raise(ignore); end;",
            "create trigger probe_fault after update on kv when new.k='provider:cooldown:codex' begin delete from kv where k=new.k; end;",
            "create trigger probe_fault after update on kv when new.k='provider:cooldown:codex' begin update kv set v=json_remove(v,'$.probe_ticket') where k=new.k; end;",
        ] {
            db.0.lock().unwrap().execute_batch(fault).unwrap();
            assert!(db.provider_admission("codex", at + 30_000, 1000).is_err());
            assert_eq!(db.kg("provider:cooldown:codex"), original);
            assert!(matches!(
                db.provider_admission("cc", at + 30_000, 1000).unwrap(),
                ProviderAdmission::Ready
            ));
            db.0.lock().unwrap().execute_batch("drop trigger probe_fault").unwrap();
        }
        let ProviderAdmission::Probe(ticket) =
            db.provider_admission("codex", at + 30_000, 1000).unwrap()
        else {
            panic!("expected recovery probe");
        };
        assert_eq!(db.kg("provider:cooldown:codex")["probe_ticket"], ticket);
        assert!(matches!(
            db.provider_admission("codex", at + 30_001, 1000).unwrap(),
            ProviderAdmission::Blocked
        ));
        assert!(db
            .finish_provider_probe("codex", &ticket, at + 30_002, true)
            .unwrap());
    }

    #[test]
    fn failure_and_probe_completion_require_exact_persistence() {
        let db = Db::mem();
        let at = 100_000;
        let key = "provider:cooldown:codex";
        for fault in [
            "create trigger cooldown_fault before insert on kv when new.k='provider:cooldown:codex' begin select raise(ignore); end;",
            "create trigger cooldown_fault after insert on kv when new.k='provider:cooldown:codex' begin delete from kv where k=new.k; end;",
            "create trigger cooldown_fault after insert on kv when new.k='provider:cooldown:codex' begin update kv set v=json_set(v,'$.until',0) where k=new.k; end;",
        ] {
            db.0.lock().unwrap().execute_batch(fault).unwrap();
            assert!(db.provider_failure("codex", "network", at).is_err());
            assert!(db.kg(key).is_null());
            db.run("drop trigger cooldown_fault", vec![]);
        }
        db.provider_failure("codex", "network", at).unwrap();
        let ready = at + 30_000;
        let ProviderAdmission::Probe(ticket) = db.provider_admission("codex", ready, 1000).unwrap()
        else {
            panic!("expected recovery probe");
        };
        let original = db.kg(key);
        for fault in [
            "create trigger cooldown_fault before update on kv when new.k='provider:cooldown:codex' begin select raise(ignore); end;",
            "create trigger cooldown_fault after update on kv when new.k='provider:cooldown:codex' begin delete from kv where k=new.k; end;",
            "create trigger cooldown_fault after update on kv when new.k='provider:cooldown:codex' begin update kv set v=json_set(v,'$.until',0) where k=new.k; end;",
        ] {
            db.0.lock().unwrap().execute_batch(fault).unwrap();
            assert!(db.provider_failure("codex", "quota", ready + 1).is_err());
            assert!(db
                .finish_provider_probe("codex", &ticket, ready + 1, false)
                .is_err());
            assert!(db
                .release_provider_probe("codex", &ticket, ready + 1)
                .is_err());
            assert_eq!(db.kg(key), original);
            db.run("drop trigger cooldown_fault", vec![]);
        }
        for fault in [
            "create trigger cooldown_fault before delete on kv when old.k='provider:cooldown:codex' begin select raise(ignore); end;",
            "create trigger cooldown_fault after delete on kv when old.k='provider:cooldown:codex' begin insert into kv(k,v) values(old.k,old.v); end;",
        ] {
            db.0.lock().unwrap().execute_batch(fault).unwrap();
            assert!(db
                .finish_provider_probe("codex", &ticket, ready + 1, true)
                .is_err());
            assert_eq!(db.kg(key), original);
            db.run("drop trigger cooldown_fault", vec![]);
        }
        assert!(db
            .finish_provider_probe("codex", &ticket, ready + 1, false)
            .unwrap());
        assert_eq!(db.kg(key)["until"], ready + 30_001);
        assert!(db.kg(key)["probe_ticket"].is_null());
        assert!(!db
            .finish_provider_probe("codex", &ticket, ready + 2, true)
            .unwrap());
        let next = ready + 30_001;
        let ProviderAdmission::Probe(ticket) = db.provider_admission("codex", next, 1000).unwrap()
        else {
            panic!("expected recovery probe");
        };
        assert!(db
            .finish_provider_probe("codex", &ticket, next + 1, true)
            .unwrap());
        assert!(db.kg(key).is_null());
    }

    #[test]
    fn release_probe_preserves_cooldown_and_allows_a_new_probe() {
        let db = Db::mem();
        let at = 100_000;
        let key = "provider:cooldown:codex";
        db.provider_failure("codex", "network", at).unwrap();
        let original = db.kg(key);
        let ready = at + 30_000;
        let ProviderAdmission::Probe(ticket) = db.provider_admission("codex", ready, 1000).unwrap()
        else {
            panic!("expected recovery probe");
        };

        assert!(db
            .release_provider_probe("codex", &ticket, ready + 1)
            .unwrap());
        let released = db.kg(key);
        for field in ["kind", "at", "count", "until"] {
            assert_eq!(released[field], original[field], "{field}");
        }
        assert!(released["probe_ticket"].is_null());
        assert!(released["probe_until"].is_null());
        assert!(!db
            .release_provider_probe("codex", &ticket, ready + 2)
            .unwrap());

        let ProviderAdmission::Probe(next_ticket) =
            db.provider_admission("codex", ready + 2, 1000).unwrap()
        else {
            panic!("released probe lease should allow a new probe");
        };
        assert!(db
            .release_provider_probe("codex", &next_ticket, ready + 3)
            .unwrap());
    }

    #[test]
    fn cooldown_is_persistent_isolated_and_expires_without_extending_on_read() {
        let db = Db::mem();
        let at = 100_000;
        db.provider_failure("codex", "quota", at).unwrap();
        assert!(db.provider_cooldown("cc", at).unwrap().is_none());
        let first = db.provider_cooldown("codex", at).unwrap().unwrap();
        assert_eq!(first["until"], at + 60_000);
        assert_eq!(
            db.provider_cooldown("codex", at + 1).unwrap().unwrap(),
            first
        );
        assert!(db
            .provider_cooldown("codex", at + 60_000)
            .unwrap()
            .is_none());
        db.provider_failure("codex", "quota", at + 60_001).unwrap();
        let second = db.provider_cooldown("codex", at + 60_001).unwrap().unwrap();
        assert_eq!(second["count"], 2);
        assert_eq!(second["until"], at + 180_001);
        db.provider_failure("codex", "network", at).unwrap();
        assert_eq!(
            db.provider_cooldown("codex", at + 60_001).unwrap().unwrap(),
            second
        );
        assert!(db.provider_failure("unknown", "quota", at).is_err());
    }
    #[test]
    fn recovery_probe_is_exclusive_and_stale_results_cannot_clear_new_failure() {
        let db = Db::mem();
        let at = 100_000;
        db.provider_failure("codex", "network", at).unwrap();
        assert!(matches!(
            db.provider_admission("codex", at, 1000).unwrap(),
            ProviderAdmission::Blocked
        ));
        let ready = at + 30_000;
        let ProviderAdmission::Probe(first) = db.provider_admission("codex", ready, 1000).unwrap()
        else {
            panic!("expected recovery probe");
        };
        assert!(matches!(
            db.provider_admission("codex", ready + 1, 1000).unwrap(),
            ProviderAdmission::Blocked
        ));
        assert!(matches!(
            db.provider_admission("cc", ready, 1000).unwrap(),
            ProviderAdmission::Ready
        ));
        let ProviderAdmission::Probe(second) =
            db.provider_admission("codex", ready + 1000, 1000).unwrap()
        else {
            panic!("expected expired lease to recover");
        };
        assert!(!db
            .finish_provider_probe("codex", &first, ready + 1001, true)
            .unwrap());
        db.provider_failure("codex", "quota", ready + 1001).unwrap();
        assert!(!db
            .finish_provider_probe("codex", &second, ready + 1002, true)
            .unwrap());
        let next = ready + 61_001;
        let ProviderAdmission::Probe(third) = db.provider_admission("codex", next, 1000).unwrap()
        else {
            panic!("expected probe after new cooldown");
        };
        assert!(db
            .finish_provider_probe("codex", &third, next + 1, true)
            .unwrap());
        assert!(matches!(
            db.provider_admission("codex", next + 2, 1000).unwrap(),
            ProviderAdmission::Ready
        ));
    }

    #[test]
    fn corrupt_cooldown_is_not_treated_as_available() {
        let db = Db::mem();
        db.ks("provider:cooldown:cc", &json!({"kind":"quota"}));
        assert!(db.provider_cooldown("cc", 1000).is_err());
    }
}

#[cfg(test)]
mod hunter_duplicate_tests {
    use super::*;

    fn seed() -> Db {
        let db = Db::mem();
        db.run(
            "insert into rp(full,hunt,ci) values('o/r',1,'true'),('o/s',1,'true')",
            vec![],
        );
        db.run(
            "insert into jobs(id,repo,kind,st) values(100,'o/r','hunt','hunt'),(101,'o/s','hunt','hunt')",
            vec![],
        );
        db
    }

    #[test]
    fn exact_hunter_duplicate_is_atomic_and_scoped_to_repo_and_location() {
        let db = seed();
        let mut data = json!({"title":"Broken parser","body":"reproduction","hunt":{"where":"src/parser.rs","proof":"test failed for expected bug"}});
        assert_eq!(
            db.queue_hunter_find("o/r", 100, &data).unwrap(),
            HunterFinding::Queued
        );
        data["title"] = json!(" broken PARSER ");
        assert_eq!(
            db.queue_hunter_find("o/r", 100, &data).unwrap(),
            HunterFinding::Duplicate
        );
        assert_eq!(
            db.queue_hunter_find("o/s", 101, &data).unwrap(),
            HunterFinding::Queued
        );
        data["hunt"]["where"] = json!("src/other.rs");
        assert_eq!(
            db.queue_hunter_find("o/r", 100, &data).unwrap(),
            HunterFinding::Queued
        );
        db.run(
            "update jobs set st='done' where repo='o/r' and kind='fix'",
            vec![],
        );
        assert_eq!(
            db.queue_hunter_find("o/r", 100, &data).unwrap(),
            HunterFinding::Queued
        );
        data["hunt"]["where"] = json!("");
        assert!(db.queue_hunter_find("o/r", 100, &data).is_err());
        assert_eq!(
            db.n("select count(*) from jobs where kind='fix'", vec![]),
            4
        );
    }

    #[test]
    fn independent_connections_order_hunter_revocation_and_finding_writes() {
        let path = std::env::temp_dir().join(format!("apollo-hunt-race-{}", rand::random::<u64>()));
        std::fs::create_dir(&path).unwrap();
        let file = path.join("state.db");
        {
            let db = Db::open(&file).unwrap();
            db.run(
                "insert into rp(full,hunt,ci) values('o/r',1,'true')",
                vec![],
            );
            db.run(
                "insert into jobs(id,repo,kind,st) values(100,'o/r','hunt','hunt')",
                vec![],
            );
            let data = json!({"title":"Bug","body":"reproduction","hunt":{"where":"src/lib.rs","proof":"failed test"}});
            db.0.lock()
                .unwrap()
                .busy_timeout(std::time::Duration::ZERO)
                .unwrap();
            let mut other = Connection::open(&file).unwrap();
            // An independent writer owns the transaction before admission.
            let tx = other
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .unwrap();
            tx.execute("update rp set hunt=0 where full='o/r'", [])
                .unwrap();
            let error = db.queue_hunter_find("o/r", 100, &data).unwrap_err();
            assert_eq!(
                error.sqlite_error_code(),
                Some(rusqlite::ErrorCode::DatabaseBusy)
            );
            tx.commit().unwrap();
            assert_eq!(
                db.queue_hunter_find("o/r", 100, &data).unwrap(),
                HunterFinding::Revoked
            );
            assert_eq!(
                db.n("select count(*) from jobs where kind='fix'", vec![]),
                0
            );

            // Rollback must not revoke the committed authorization.
            other
                .execute("update rp set hunt=1 where full='o/r'", [])
                .unwrap();
            let tx = other
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .unwrap();
            tx.execute("update jobs set st='drop' where id=100", [])
                .unwrap();
            let error = db.queue_hunter_find("o/r", 100, &data).unwrap_err();
            assert_eq!(
                error.sqlite_error_code(),
                Some(rusqlite::ErrorCode::DatabaseBusy)
            );
            tx.rollback().unwrap();
            assert_eq!(
                db.queue_hunter_find("o/r", 100, &data).unwrap(),
                HunterFinding::Queued
            );

            // The opposite committed order preserves the earlier finding.
            other
                .execute("update jobs set st='drop' where id=100", [])
                .unwrap();
            assert_eq!(
                db.queue_hunter_find("o/r", 100, &data).unwrap(),
                HunterFinding::Revoked
            );
            assert_eq!(
                db.n("select count(*) from jobs where kind='fix'", vec![]),
                1
            );
        }
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn hunter_finding_requires_exact_receipt_before_reporting_success() {
        let db = seed();
        let data = json!({"title":"Broken parser","body":"reproduction","hunt":{"where":"src/parser.rs","proof":"test failed"}});
        for trigger in [
            "create trigger corrupt_find before insert on jobs when new.kind='fix' begin select raise(ignore); end",
            "create trigger corrupt_find after insert on jobs when new.kind='fix' begin update jobs set st='drop' where id=new.id; end",
            "create trigger corrupt_find after insert on jobs when new.kind='fix' begin update jobs set d='{}' where id=new.id; end",
            "create trigger corrupt_find after insert on jobs when new.kind='fix' begin update rp set hunt=0 where full=new.repo; end",
            "create trigger corrupt_find after insert on jobs when new.kind='fix' begin update jobs set st='drop' where id=100; end",
        ] {
            db.0.lock().unwrap().execute_batch(trigger).unwrap();
            assert!(db.queue_hunter_find("o/r", 100, &data).is_err());
            assert_eq!(db.try_n("select count(*) from jobs where kind='fix'", vec![]).unwrap(), 0);
            assert_eq!(db.try_n("select hunt from rp where full='o/r'", vec![]).unwrap(), 1);
            assert_eq!(db.try_n("select count(*) from jobs where id=100 and st='hunt'", vec![]).unwrap(), 1);
            db.0.lock().unwrap().execute_batch("drop trigger corrupt_find").unwrap();
        }
        assert_eq!(
            db.queue_hunter_find("o/r", 100, &data).unwrap(),
            HunterFinding::Queued
        );
        assert_eq!(
            db.queue_hunter_find("o/r", 100, &data).unwrap(),
            HunterFinding::Duplicate
        );
        assert_eq!(
            db.try_n(
                "select count(*) from jobs where kind='fix' and st='vet'",
                vec![]
            )
            .unwrap(),
            1
        );
    }

    #[test]
    fn hunter_find_requires_active_authorized_origin() {
        let db = seed();
        let data = json!({"title":"Broken parser","body":"reproduction","hunt":{"where":"src/parser.rs","proof":"test failed for expected bug"}});
        assert_eq!(
            db.queue_hunter_find("o/r", 101, &data).unwrap(),
            HunterFinding::Revoked
        );
        assert_eq!(
            db.queue_hunter_find("o/r", 999, &data).unwrap(),
            HunterFinding::Revoked
        );
        for (revoke, restore) in [
            (
                "update rp set on_=0 where full='o/r'",
                "update rp set on_=1 where full='o/r'",
            ),
            (
                "update rp set hunt=0 where full='o/r'",
                "update rp set hunt=1 where full='o/r'",
            ),
            (
                "update rp set ci=' ' where full='o/r'",
                "update rp set ci='true' where full='o/r'",
            ),
            (
                "update jobs set st='drop' where id=100",
                "update jobs set st='hunt' where id=100",
            ),
        ] {
            db.run(revoke, vec![]);
            assert_eq!(
                db.queue_hunter_find("o/r", 100, &data).unwrap(),
                HunterFinding::Revoked
            );
            db.run(restore, vec![]);
        }
        db.run("delete from rp where full='o/r'", vec![]);
        assert_eq!(
            db.queue_hunter_find("o/r", 100, &data).unwrap(),
            HunterFinding::Revoked
        );
        assert_eq!(
            db.n("select count(*) from jobs where kind='fix'", vec![]),
            0
        );
        assert_eq!(
            db.queue_hunter_find("o/s", 101, &data).unwrap(),
            HunterFinding::Queued
        );
    }
}

#[cfg(test)]
mod watcher_outbox_tests {
    use super::*;
    #[test]
    fn reply_is_atomic_with_review_and_never_claimed_twice() {
        let db = Db::mem();
        db.run("insert into rp(full) values('o/r')", vec![]);
        db.run(
            "insert into prs(repo,num,st,upd,d) values('o/r',1,'open','t',?)",
            crate::pa![
                json!({"watcher_head":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}).to_string()
            ],
        );
        let req = json!({"title":"Fix","url":"https://example.test","change":"Correct bug","data":{"source_head":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"},"reply":{"author":"owner","body":"Acknowledged"}});
        assert!(db
            .queue_review_and_ack("o/r", 2, "t", &["r1".into()], &req)
            .is_err());
        assert_eq!(db.n("select count(*) from watcher_outbox", vec![]), 0);
        assert!(db
            .queue_review_and_ack("o/r", 1, "t", &["r1".into()], &req)
            .unwrap());
        let row = db.one("select * from watcher_outbox", vec![]).unwrap();
        let id = row["id"].as_str().unwrap();
        assert!(row["body"]
            .as_str()
            .unwrap()
            .contains("apollo-office-reply:"));
        assert!(!db.claim_watcher_reply(id, "other").unwrap());
        assert!(db.claim_watcher_reply(id, "owner").unwrap());
        assert!(!db.claim_watcher_reply(id, "owner").unwrap());
        assert!(!db.finish_watcher_reply(id, "cancelled").unwrap());
        assert!(db.finish_watcher_reply(id, "sent").unwrap());
        assert!(!db.claim_watcher_reply(id, "owner").unwrap());
        db.run("update jobs set st='done'", vec![]);
        db.run("update prs set upd='next'", vec![]);
        assert!(db
            .queue_review_and_ack("o/r", 1, "next", &["r2".into()], &req)
            .unwrap());
        assert_eq!(db.n("select count(*) from watcher_outbox", vec![]), 1);
    }

    #[test]
    fn delivery_cursor_write_failures_preserve_previous_checkpoint() {
        let db = Db::mem();
        assert!(db
            .load_watcher_delivery_cursor("owner", "pending")
            .unwrap()
            .is_none());
        db.save_watcher_delivery_cursor("owner", "pending", 1, "a")
            .unwrap();
        db.run("create trigger ignore_cursor before update on kv when new.k='watcher:delivery-cursor:pending:owner' begin select raise(ignore); end", vec![]);
        assert!(db
            .save_watcher_delivery_cursor("owner", "pending", 2, "b")
            .is_err());
        assert_eq!(
            db.load_watcher_delivery_cursor("owner", "pending").unwrap(),
            Some((1, "a".into()))
        );
        db.run("drop trigger ignore_cursor", vec![]);
        db.save_watcher_delivery_cursor("owner", "pending", 0, "c")
            .unwrap();
        assert_eq!(
            db.load_watcher_delivery_cursor("owner", "pending").unwrap(),
            Some((0, "c".into()))
        );
        assert!(db
            .load_watcher_delivery_cursor("other", "pending")
            .unwrap()
            .is_none());
        assert!(db
            .load_watcher_delivery_cursor("owner", "uncertain")
            .unwrap()
            .is_none());
    }

    #[test]
    fn outbox_rotation_checks_exact_snapshot_and_persisted_timestamp() {
        for state in ["pending", "uncertain"] {
            let db = Db::mem();
            db.0.lock().unwrap().execute(
                "insert into watcher_outbox(id,repo,num,author,body,state,created,updated,source_head) values('a','o/r',1,'owner','reply',?,1,1,'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa')",
                [state],
            ).unwrap();
            let snapshot = db.one("select * from watcher_outbox", vec![]).unwrap();
            for fault in [
                "create trigger ignore_rotation before update on watcher_outbox begin select raise(ignore); end;",
                "create trigger ignore_rotation after update on watcher_outbox when new.updated<>old.updated begin update watcher_outbox set updated=old.updated where id=new.id; end;",
                "create trigger ignore_rotation after update on watcher_outbox when new.updated<>old.updated begin update watcher_outbox set body='replacement' where id=new.id; end;",
                "create trigger ignore_rotation after update on watcher_outbox when new.updated<>old.updated begin update watcher_outbox set source_head='bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb' where id=new.id; end;",
            ] {
                db.0.lock().unwrap().execute_batch(fault).unwrap();
                assert!(db.rotate_watcher_reply(&snapshot, 20).is_err());
                assert_eq!(db.one("select * from watcher_outbox", vec![]).unwrap(), snapshot);
                db.run("drop trigger ignore_rotation", vec![]);
            }
            for (key, value) in [
                ("author", json!("other")),
                ("body", json!("replacement")),
                ("repo", json!("other/r")),
                ("num", json!(2)),
                ("source_head", json!("b".repeat(40))),
                ("created", json!(2)),
            ] {
                let mut stale = snapshot.clone();
                stale[key] = value;
                assert!(!db.rotate_watcher_reply(&stale, 20).unwrap());
            }
            assert!(db.rotate_watcher_reply(&snapshot, 20).unwrap());
            assert!(!db.rotate_watcher_reply(&snapshot, 30).unwrap());
            let current = db.one("select * from watcher_outbox", vec![]).unwrap();
            assert!(db.rotate_watcher_reply(&current, 10).unwrap());
            let row = db.one("select * from watcher_outbox", vec![]).unwrap();
            assert_eq!(row["updated"], 20);
            assert_eq!(row["state"], state);
            let target = if state == "pending" {
                "cancelled"
            } else {
                "sent"
            };
            assert!(db.finish_watcher_reply("a", target).unwrap());
            assert!(!db.rotate_watcher_reply(&row, 40).unwrap());
        }
    }

    #[test]
    fn reply_claim_requires_durable_uncertain_state_before_post() {
        let db = Db::mem();
        let head = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        db.run("insert into rp(full) values('o/r')", vec![]);
        db.run(
            "insert into prs(repo,num,st,upd,d) values('o/r',1,'open','t',?)",
            crate::pa![json!({"watcher_head":head}).to_string()],
        );
        db.0.lock().unwrap().execute(
            "insert into watcher_outbox(id,repo,num,author,body,state,created,updated,source_head) values('a','o/r',1,'owner','reply','pending',1,1,?)",
            [head],
        ).unwrap();
        for fault in [
            "create trigger fail_claim before update on watcher_outbox when new.state='uncertain' begin select raise(ignore); end;",
            "create trigger fail_claim after update on watcher_outbox when new.state='uncertain' begin update watcher_outbox set state='pending' where id=new.id; end;",
            "create trigger fail_claim after update on watcher_outbox when new.state='uncertain' begin update watcher_outbox set body='replacement' where id=new.id; end;",
            "create trigger fail_claim after update on watcher_outbox when new.state='uncertain' begin update prs set d=json_set(d,'$.watcher_head','bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb') where repo=new.repo and num=new.num; end;",
        ] {
            db.0.lock().unwrap().execute_batch(fault).unwrap();
            assert!(!db.claim_watcher_reply("missing", "owner").unwrap());
            assert!(!db.claim_watcher_reply("a", "other").unwrap());
            assert!(db.claim_watcher_reply("a", "owner").is_err());
            let row = db.one("select * from watcher_outbox", vec![]).unwrap();
            assert_eq!(row["state"], "pending");
            assert_eq!(row["updated"], 1);
            assert_eq!(row["body"], "reply");
            assert_eq!(
                db.one("select d from prs", vec![]).unwrap()["d"]["watcher_head"],
                head
            );
            db.run("drop trigger fail_claim", vec![]);
        }
        let snapshot = db.one("select * from watcher_outbox", vec![]).unwrap();
        db.run("update watcher_outbox set body='replacement'", vec![]);
        assert!(!db
            .claim_watcher_reply_for_snapshot(&snapshot, "owner")
            .unwrap());
        assert_eq!(
            db.one("select * from watcher_outbox", vec![]).unwrap()["state"],
            "pending"
        );
        db.run("update watcher_outbox set body='reply',updated=2", vec![]);
        assert!(db
            .claim_watcher_reply_for_snapshot(&snapshot, "owner")
            .unwrap());
        assert_eq!(db.watcher_outbox_counts().unwrap()["uncertain"], 1);
        assert!(!db.claim_watcher_reply("a", "owner").unwrap());
        assert!(db.finish_watcher_reply("a", "sent").unwrap());
        assert!(!db.claim_watcher_reply("a", "owner").unwrap());
    }

    #[test]
    fn ignored_reply_finish_is_an_error_and_never_requeues_uncertain_delivery() {
        for (source, target) in [("uncertain", "sent"), ("pending", "cancelled")] {
            let db = Db::mem();
            {
                let c = db.0.lock().unwrap();
                c.execute(
                    "insert into watcher_outbox(id,repo,num,author,body,state,created,updated) values('a','o/r',1,'owner','reply',?,1,1)",
                    [source],
                )
                .unwrap();
                c.execute_batch(
                    "create trigger ignore_finish before update on watcher_outbox
                     begin select raise(ignore); end;",
                )
                .unwrap();
            }
            assert!(db.finish_watcher_reply("a", target).is_err());
            assert_eq!(db.watcher_outbox_counts().unwrap()[source], 1);
            assert_eq!(db.watcher_outbox_counts().unwrap()[target], 0);
            assert!(!db.finish_watcher_reply("missing", target).unwrap());
            db.run("drop trigger ignore_finish", vec![]);
            assert!(db.finish_watcher_reply("a", target).unwrap());
            assert!(!db.finish_watcher_reply("a", target).unwrap());
            assert_eq!(db.watcher_outbox_counts().unwrap()[target], 1);
            assert!(!db.claim_watcher_reply("a", "owner").unwrap());
        }
    }

    #[test]
    fn reply_finish_rejects_stale_or_silently_mutated_payload() {
        for (source, target) in [("uncertain", "sent"), ("pending", "cancelled")] {
            let db = Db::mem();
            db.0.lock().unwrap().execute(
                "insert into watcher_outbox(id,repo,num,author,body,state,created,updated) values('a','o/r',1,'owner','reply',?,1,1)",
                [source],
            ).unwrap();
            let snapshot = db.one("select * from watcher_outbox", vec![]).unwrap();
            db.run("update watcher_outbox set body='replacement'", vec![]);
            assert!(!db
                .finish_watcher_reply_for_snapshot(&snapshot, target)
                .unwrap());
            let row = db.one("select * from watcher_outbox", vec![]).unwrap();
            assert_eq!(row["state"], source);
            assert_eq!(row["body"], "replacement");
            db.run("update watcher_outbox set body='reply',updated=2", vec![]);
            db.0.lock()
                .unwrap()
                .execute_batch(
                    "create trigger mutate_finish after update on watcher_outbox
                 when new.state in ('sent','cancelled')
                 begin update watcher_outbox set body='replacement' where id=new.id; end;",
                )
                .unwrap();
            assert!(db
                .finish_watcher_reply_for_snapshot(&snapshot, target)
                .is_err());
            let row = db.one("select * from watcher_outbox", vec![]).unwrap();
            assert_eq!(row["state"], source);
            assert_eq!(row["body"], "reply");
            assert_eq!(row["updated"], 2);
            db.run("drop trigger mutate_finish", vec![]);
            assert!(db
                .finish_watcher_reply_for_snapshot(&snapshot, target)
                .unwrap());
            assert!(!db
                .finish_watcher_reply_for_snapshot(&snapshot, target)
                .unwrap());
            assert_eq!(db.watcher_outbox_counts().unwrap()[target], 1);
        }
    }

    #[test]
    fn ignored_outbox_revocation_rolls_back_lifecycle_mutation() {
        let head = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        for mutation in [
            "update rp set on_=0 where full='o/r'",
            "update rp set full='o/other' where full='o/r'",
            "delete from rp where full='o/r'",
            "update prs set st='closed' where repo='o/r' and num=1",
            "delete from prs where repo='o/r' and num=1",
            "update prs set d='{}' where repo='o/r' and num=1",
        ] {
            let db = Db::mem();
            db.run("insert into rp(full) values('o/r')", vec![]);
            db.run(
                "insert into prs(repo,num,st,upd,d) values('o/r',1,'open','t',?)",
                crate::pa![json!({"watcher_head":head}).to_string()],
            );
            {
                let c = db.0.lock().unwrap();
                for (id, state) in [("a", "pending"), ("b", "uncertain"), ("c", "sent")] {
                    c.execute(
                        "insert into watcher_outbox(id,repo,num,author,body,state,created,updated,source_head) values(?,'o/r',1,'owner','reply',?,1,1,?)",
                        rusqlite::params![id, state, head],
                    )
                    .unwrap();
                }
                c.execute_batch(
                    "create trigger ignore_outbox_revoke before update on watcher_outbox
                     when new.state='cancelled' begin select raise(ignore); end;",
                )
                .unwrap();
                assert!(c.execute(mutation, []).is_err());
                c.execute_batch("drop trigger ignore_outbox_revoke")
                    .unwrap();
            }
            assert_eq!(
                db.n("select count(*) from rp where full='o/r' and on_=1", vec![]),
                1
            );
            assert_eq!(db.n("select count(*) from prs where st='open' and json_extract(d,'$.watcher_head') is not null", vec![]), 1);
            assert_eq!(db.watcher_outbox_counts().unwrap()["pending"], 1);
            db.0.lock().unwrap().execute(mutation, []).unwrap();
            let counts = db.watcher_outbox_counts().unwrap();
            assert_eq!(counts["cancelled"], 1);
            assert_eq!(counts["uncertain"], 1);
            assert_eq!(counts["sent"], 1);
            assert!(!db.claim_watcher_reply("a", "owner").unwrap());
        }
    }

    #[test]
    fn repository_revocation_cancels_pending_but_preserves_uncertain_replies() {
        let db = Db::mem();
        db.run("insert into rp(full) values('o/r'),('other/r')", vec![]);
        db.run("insert into watcher_outbox(id,repo,num,author,body,state,created,updated) values('a','o/r',1,'owner','reply','pending',1,1),('b','o/r',1,'owner','reply','uncertain',1,1),('c','other/r',1,'owner','reply','pending',1,1)",vec![]);
        db.run("update rp set on_=0 where full='o/r'", vec![]);
        assert!(!db.claim_watcher_reply("a", "owner").unwrap());
        assert_eq!(db.watcher_outbox_counts().unwrap()["cancelled"], 1);
        assert_eq!(db.watcher_outbox_counts().unwrap()["uncertain"], 1);
        db.run("delete from rp where full='other/r'", vec![]);
        assert!(!db.claim_watcher_reply("c", "owner").unwrap());
        db.run("insert into rp(full) values('other/r')", vec![]);
        assert!(!db.claim_watcher_reply("c", "owner").unwrap());
        assert_eq!(db.watcher_outbox_counts().unwrap()["cancelled"], 2);
        assert!(db.finish_watcher_reply("b", "sent").unwrap());
    }

    #[test]
    fn terminal_or_deleted_pr_cancels_only_pending_replies() {
        let db = Db::mem();
        db.run("insert into rp(full) values('o/r')", vec![]);
        db.run("insert into prs(repo,num,st,upd,d) values('o/r',1,'open','t','{}'),('o/r',2,'open','t','{}'),('o/r',3,'open','t','{}')",vec![]);
        db.run(
            "update prs set d=json_object('watcher_head',?)",
            crate::pa!["a".repeat(40)],
        );
        db.run("insert into watcher_outbox(id,repo,num,author,body,state,created,updated) values('a','o/r',1,'owner','reply','pending',1,1),('b','o/r',1,'owner','reply','uncertain',1,1),('c','o/r',2,'owner','reply','pending',1,1),('d','o/r',3,'owner','reply','pending',1,1),('e','o/r',99,'owner','reply','pending',1,1)",vec![]);
        db.run(
            "update watcher_outbox set source_head=?",
            crate::pa!["a".repeat(40)],
        );
        db.run("update prs set st='merged' where num=1", vec![]);
        assert!(!db.claim_watcher_reply("a", "owner").unwrap());
        db.run("update prs set st='open' where num=1", vec![]);
        assert!(!db.claim_watcher_reply("a", "owner").unwrap());
        db.run("delete from prs where num=2", vec![]);
        assert!(!db.claim_watcher_reply("c", "owner").unwrap());
        assert!(!db.claim_watcher_reply("e", "owner").unwrap());
        assert!(db.claim_watcher_reply("d", "owner").unwrap());
        assert_eq!(db.watcher_outbox_counts().unwrap()["cancelled"], 2);
        assert_eq!(db.watcher_outbox_counts().unwrap()["uncertain"], 2);
        assert!(db.finish_watcher_reply("b", "sent").unwrap());
    }

    #[test]
    fn changed_head_revokes_pending_reply_without_revival() {
        let db = Db::mem();
        let head = "a".repeat(40);
        let next = "b".repeat(40);
        db.run("insert into rp(full) values('o/r')", vec![]);
        db.run(
            "insert into prs(repo,num,st,upd,d) values('o/r',1,'open','t',?)",
            crate::pa![json!({"watcher_head":head}).to_string()],
        );
        let reply = json!({"author":"owner","body":"Thanks"});
        db.ack_pr_comments_with_reply("o/r", 1, "t", &head, &["r1".into()], &reply)
            .unwrap();
        let row = db.one("select * from watcher_outbox", vec![]).unwrap();
        let id = row["id"].as_str().unwrap();
        db.run("update prs set d=json_set(d,'$.seen',json('true'))", vec![]);
        assert_eq!(db.watcher_outbox_counts().unwrap()["pending"], 1);
        db.run(
            "update prs set d=?",
            crate::pa![json!({"watcher_head":next}).to_string()],
        );
        assert_eq!(db.watcher_outbox_counts().unwrap()["cancelled"], 1);
        db.run(
            "update prs set d=?",
            crate::pa![json!({"watcher_head":head}).to_string()],
        );
        assert!(!db.claim_watcher_reply(id, "owner").unwrap());
    }

    #[test]
    fn startup_cancels_legacy_unbound_pending_but_keeps_history() {
        let db = Db::mem();
        db.run("insert into rp(full) values('o/r')", vec![]);
        db.run(
            "insert into prs(repo,num,st,upd,d) values('o/r',1,'open','t',?)",
            crate::pa![json!({"watcher_head":"a".repeat(40)}).to_string()],
        );
        db.run("insert into watcher_outbox(id,repo,num,author,body,state,created,updated) values('a','o/r',1,'owner','reply','pending',1,1),('b','o/r',1,'owner','reply','uncertain',1,1),('c','o/r',1,'owner','reply','sent',1,1)",vec![]);
        {
            let mut c = db.0.lock().unwrap();
            init(&mut c).unwrap();
        }
        let counts = db.watcher_outbox_counts().unwrap();
        assert_eq!(counts["cancelled"], 1);
        assert_eq!(counts["uncertain"], 1);
        assert_eq!(counts["sent"], 1);
    }

    #[test]
    fn revoked_repository_cannot_admit_or_acknowledge_review() {
        let db = Db::mem();
        let head = "a".repeat(40);
        let ids = vec!["r1".into()];
        db.run("insert into rp(full) values('o/r')", vec![]);
        db.run(
            "insert into prs(repo,num,st,upd,d) values('o/r',1,'open','t',?)",
            crate::pa![json!({"watcher_head":head}).to_string()],
        );
        db.receive_review_batch("o/r", 1, "t", &head, &ids).unwrap();
        let request = json!({"title":"Fix","url":"https://example.test","change":"Correct bug","data":{"source_head":head}});
        for sql in ["update rp set on_=0", "delete from rp"] {
            db.run(sql, vec![]);
            assert!(db
                .queue_review_and_ack("o/r", 1, "t", &ids, &request)
                .is_err());
            assert!(db
                .ack_pr_comments_with_reply("o/r", 1, "t", &head, &ids, &Value::Null)
                .is_err());
            assert!(!db.comment_acknowledged("o/r", "r1").unwrap());
            assert_eq!(db.n("select count(*) from jobs", vec![]), 0);
        }
    }

    #[test]
    fn stale_snapshot_cannot_acknowledge_or_enqueue_review() {
        let db = Db::mem();
        db.run("insert into rp(full) values('o/r')", vec![]);
        let head = "a".repeat(40);
        let newer = "b".repeat(40);
        db.run(
            "insert into prs(repo,num,st,upd,d) values('o/r',1,'open','new',?)",
            crate::pa![json!({"watcher_head":newer}).to_string()],
        );
        let request = json!({"title":"Fix","url":"https://example.test","change":"Correct bug","data":{"source_head":head},"reply":{"author":"owner","body":"Acknowledged"}});
        let ids = vec!["r1".into()];
        assert!(db
            .queue_review_and_ack("o/r", 1, "new", &ids, &request)
            .is_err());
        assert!(db
            .ack_pr_comments_with_reply("o/r", 1, "new", &head, &ids, &request["reply"])
            .is_err());
        assert!(!db.comment_acknowledged("o/r", "r1").unwrap());
        assert_eq!(db.n("select count(*) from jobs", vec![]), 0);
        assert_eq!(db.n("select count(*) from watcher_outbox", vec![]), 0);
    }

    #[test]
    fn owner_inventory_prioritizes_unresolved_and_cancel_cannot_race_claim() {
        let db = Db::mem();
        db.run("insert into rp(full) values('o/r')", vec![]);
        db.run(
            "insert into prs(repo,num,st,upd,d) values('o/r',1,'open','t','{}')",
            vec![],
        );
        db.run(
            "update prs set d=json_object('watcher_head',?)",
            crate::pa!["a".repeat(40)],
        );
        for (id, state, at) in [("a", "sent", 3), ("b", "pending", 1), ("c", "uncertain", 2)] {
            db.run("insert into watcher_outbox(id,repo,num,author,body,state,created,updated) values(?,'o/r',1,'owner','reply',?,?,?)",crate::pa![id.to_string(),state.to_string(),at,at]);
        }
        db.run(
            "update watcher_outbox set source_head=?",
            crate::pa!["a".repeat(40)],
        );
        let rows = db.watcher_outbox_page(0).unwrap();
        assert_eq!(
            rows.iter()
                .map(|r| r["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["c", "b", "a"]
        );
        assert!(db.watcher_outbox_page(-1).is_err());
        assert!(db.claim_watcher_reply("b", "owner").unwrap());
        assert!(!db.finish_watcher_reply("b", "cancelled").unwrap());
        assert_eq!(db.watcher_outbox_counts().unwrap()["uncertain"], 2);
    }

    #[test]
    fn failed_ack_rolls_back_reply_and_replay_does_not_queue() {
        let db = Db::mem();
        db.run("insert into rp(full) values('o/r')", vec![]);
        db.run(
            "insert into prs(repo,num,st,upd,d) values('o/r',1,'open','t','bad json')",
            vec![],
        );
        let reply = json!({"author":"owner","body":"Thanks"});
        assert!(db
            .ack_pr_comments_with_reply(
                "o/r",
                1,
                "t",
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                &["r1".into()],
                &reply
            )
            .is_err());
        assert_eq!(db.n("select count(*) from watcher_outbox", vec![]), 0);
        assert!(!db.comment_acknowledged("o/r", "r1").unwrap());
        db.run(
            "update prs set d=?",
            crate::pa![
                json!({"watcher_head":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}).to_string()
            ],
        );
        db.ack_pr_comments_with_reply(
            "o/r",
            1,
            "t",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            &["r1".into()],
            &reply,
        )
        .unwrap();
        assert!(db
            .ack_pr_comments_with_reply(
                "o/r",
                1,
                "t",
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                &["r1".into()],
                &reply
            )
            .is_err());
        assert_eq!(db.n("select count(*) from watcher_outbox", vec![]), 1);
    }
}

#[cfg(test)]
mod watcher_inbox_tests {
    use super::*;
    const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    #[test]
    fn receipt_survives_failed_ack_and_replay_is_idempotent() {
        let db = Db::mem();
        db.run("insert into rp(full) values('o/r')", vec![]);
        db.run(
            "insert into prs(repo,num,st,upd,d) values('o/r',1,'open','t',?)",
            crate::pa![json!({"watcher_head":HEAD}).to_string()],
        );
        let ids = vec!["r1".to_string()];
        db.receive_review_batch("o/r", 1, "t", HEAD, &ids).unwrap();
        db.receive_review_batch("o/r", 1, "t", HEAD, &ids).unwrap();
        assert_eq!(
            db.n(
                "select count(*) from watcher_inbox where state='received'",
                vec![]
            ),
            1
        );
        assert!(db
            .ack_pr_comments_with_reply("o/r", 1, "wrong", HEAD, &ids, &Value::Null)
            .is_err());
        assert_eq!(
            db.n(
                "select count(*) from watcher_inbox where state='received'",
                vec![]
            ),
            1
        );
        db.ack_pr_comments_with_reply("o/r", 1, "t", HEAD, &ids, &Value::Null)
            .unwrap();
        assert_eq!(
            db.n(
                "select count(*) from watcher_inbox where state='done'",
                vec![]
            ),
            1
        );
        db.receive_review_batch("o/r", 1, "t", HEAD, &ids).unwrap();
        assert_eq!(
            db.n(
                "select count(*) from watcher_inbox where state='done'",
                vec![]
            ),
            1
        );
    }
    #[test]
    fn new_head_supersedes_only_unfinished_old_receipts() {
        let db = Db::mem();
        db.run("insert into rp(full) values('o/r')", vec![]);
        let next = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        db.run(
            "insert into prs(repo,num,st,upd,d) values('o/r',1,'open','t',?)",
            crate::pa![json!({"watcher_head":HEAD}).to_string()],
        );
        let ids = vec!["r2".to_string()];
        db.receive_review_batch("o/r", 1, "t", HEAD, &ids).unwrap();
        db.run(
            "update prs set upd='t2',d=? where repo='o/r' and num=1",
            crate::pa![json!({"watcher_head":next}).to_string()],
        );
        db.receive_review_batch("o/r", 1, "t2", next, &ids).unwrap();
        assert_eq!(
            db.n(
                "select count(*) from watcher_inbox where state='superseded'",
                vec![]
            ),
            1
        );
        assert_eq!(
            db.n(
                "select count(*) from watcher_inbox where state='received'",
                vec![]
            ),
            1
        );
        assert!(db
            .ack_pr_comments_with_reply("o/r", 1, "t", HEAD, &ids, &Value::Null)
            .is_err());
        db.ack_pr_comments_with_reply("o/r", 1, "t2", next, &ids, &Value::Null)
            .unwrap();
        assert_eq!(
            db.n(
                "select count(*) from watcher_inbox where state='done'",
                vec![]
            ),
            1
        );
    }
}

#[cfg(test)]
mod watcher_retry_tests {
    use super::*;

    #[test]
    fn active_pr_jobs_defer_analysis_without_consuming_retry_window() {
        let db = Db::mem();
        let head = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        db.run("insert into rp(full) values('o/r')", vec![]);
        db.run(
            "insert into prs(repo,num,st,upd,d) values('o/r',1,'open','t',?)",
            crate::pa![json!({"watcher_head":head}).to_string()],
        );
        let claim = || db.claim_review_attempt("o/r", 1, "t", head, 100);
        for kind in ["review", "rebase", "mergecheck"] {
            db.run(
                "insert into jobs(repo,pr,kind,st) values('o/r',1,?,'ready')",
                crate::pa![kind.to_string()],
            );
            assert!(claim().unwrap().is_none());
            assert_eq!(db.n("select count(*) from watcher_retry", vec![]), 0);
            db.run("update jobs set st='done'", vec![]);
        }
        db.0.lock()
            .unwrap()
            .execute_batch(
                "create trigger analysis_conflict after insert on watcher_retry
             begin insert into jobs(repo,pr,kind,st) values('o/r',1,'rebase','ready'); end;",
            )
            .unwrap();
        assert!(claim().is_err());
        assert_eq!(db.n("select count(*) from watcher_retry", vec![]), 0);
        assert_eq!(
            db.n("select count(*) from jobs where st='ready'", vec![]),
            0
        );
        db.run("drop trigger analysis_conflict", vec![]);
        db.run(
            "insert into jobs(repo,pr,kind,st) values('o/r',2,'review','ready')",
            vec![],
        );
        let ticket = claim().unwrap().unwrap();
        let row = db.one("select attempts,next_attempt_at from watcher_retry", vec![]);
        let row = row.unwrap();
        assert_eq!(row["attempts"], 1);
        assert_eq!(row["next_attempt_at"], 600100);
        drop(ticket);
    }

    #[test]
    fn analysis_ticket_is_exclusive_and_stale_release_cannot_clear_replacement() {
        let db = Db::mem();
        let head = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        db.run("insert into rp(full) values('o/r')", vec![]);
        db.run(
            "insert into prs(repo,num,st,upd,d) values('o/r',1,'open','t',?)",
            crate::pa![json!({"watcher_head":head}).to_string()],
        );
        let first = db
            .claim_review_attempt("o/r", 1, "t", head, 0)
            .unwrap()
            .unwrap();
        assert!(db
            .claim_review_attempt("o/r", 1, "t", head, 600000)
            .unwrap()
            .is_none());
        let original = db.try_all("select * from watcher_retry", vec![]).unwrap();
        assert_eq!(original[0]["analysis_ticket"], first.ticket);
        assert_eq!(original[0]["next_attempt_at"], 600000);
        // Use production startup recovery, not a simulated ticket update.
        let app = std::sync::Arc::new(crate::app::App::new(
            db.clone(),
            std::env::temp_dir(),
            1,
            "apollo-office".into(),
        ));
        crate::pipe::recover(&app).unwrap();
        let recovered = db.try_all("select * from watcher_retry", vec![]).unwrap();
        assert!(recovered[0]["analysis_ticket"].is_null());
        assert_eq!(recovered[0]["next_attempt_at"], 600000);
        assert!(db
            .claim_review_attempt("o/r", 1, "t", head, 599999)
            .unwrap()
            .is_none());
        let second = db
            .claim_review_attempt("o/r", 1, "t", head, 600000)
            .unwrap()
            .unwrap();
        assert_ne!(first.ticket, second.ticket);
        drop(first);
        let active = db.try_all("select * from watcher_retry", vec![]).unwrap();
        assert_eq!(active[0]["analysis_ticket"], second.ticket);
        drop(second);
        let waiting = db.try_all("select * from watcher_retry", vec![]).unwrap();
        assert!(waiting[0]["analysis_ticket"].is_null());
        assert_eq!(waiting[0]["next_attempt_at"], 1800000);
    }

    #[test]
    fn ignored_analysis_release_is_reported_and_keeps_retry_deadline() {
        let db = Db::mem();
        let head = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        db.run("insert into rp(full) values('o/r')", vec![]);
        db.run(
            "insert into prs(repo,num,st,upd,d) values('o/r',1,'open','t',?)",
            crate::pa![json!({"watcher_head":head}).to_string()],
        );
        let attempt = db
            .claim_review_attempt("o/r", 1, "t", head, 0)
            .unwrap()
            .unwrap();
        let before = db.try_all("select * from watcher_retry", vec![]).unwrap();
        db.0.lock()
            .unwrap()
            .execute_batch(
                "create trigger ignore_release before update on watcher_retry
                 when new.analysis_ticket is null begin select raise(ignore); end;",
            )
            .unwrap();
        assert!(attempt.release().is_err());
        assert_eq!(
            db.try_all("select * from watcher_retry", vec![]).unwrap(),
            before
        );
        assert!(db
            .claim_review_attempt("o/r", 1, "t", head, 600000)
            .unwrap()
            .is_none());
        db.run("drop trigger ignore_release", vec![]);
        let app = std::sync::Arc::new(crate::app::App::new(
            db.clone(),
            std::env::temp_dir(),
            1,
            "apollo-office".into(),
        ));
        crate::pipe::recover(&app).unwrap();
        assert!(db
            .claim_review_attempt("o/r", 1, "t", head, 599999)
            .unwrap()
            .is_none());
        let next = db
            .claim_review_attempt("o/r", 1, "t", head, 600000)
            .unwrap()
            .unwrap();
        next.release().unwrap();
        let rows = db.try_all("select * from watcher_retry", vec![]).unwrap();
        assert!(rows[0]["analysis_ticket"].is_null());
        assert_eq!(rows[0]["next_attempt_at"], 1800000);
    }

    #[test]
    fn legacy_retry_migration_preserves_deadline_and_does_not_clear_live_ticket() {
        let mut c = Connection::open_in_memory().unwrap();
        c.execute_batch(&SCH.replace("analysis_ticket text,", ""))
            .unwrap();
        c.execute_batch(
            "pragma user_version=6;
             insert into prs(repo,num,st) values('o/r',1,'open');
             insert into watcher_retry values('o/r',1,'head','snapshot',3,1234567);",
        )
        .unwrap();
        init(&mut c).unwrap();
        let row: (i64, i64, Option<String>) = c
            .query_row(
                "select attempts,next_attempt_at,analysis_ticket from watcher_retry",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(row, (3, 1234567, None));
        c.execute("update watcher_retry set analysis_ticket='live'", [])
            .unwrap();
        init(&mut c).unwrap();
        let ticket: String = c
            .query_row("select analysis_ticket from watcher_retry", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(ticket, "live");
    }

    #[test]
    fn retry_window_is_persistent_and_snapshot_scoped() {
        let db = Db::mem();
        db.run("insert into rp(full) values('o/r')", vec![]);
        let head = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        db.run(
            "insert into prs(repo,num,st,upd,d) values('o/r',1,'open','t',?)",
            crate::pa![json!({"watcher_head":head}).to_string()],
        );
        let ids = vec!["r1".to_string()];
        db.receive_review_batch("o/r", 1, "t", head, &ids).unwrap();
        assert!(db.has_pending_review("o/r", 1).unwrap());
        assert!(db
            .claim_review_attempt("o/r", 1, "t", head, 0)
            .unwrap()
            .is_some());
        assert!(!db
            .claim_review_attempt("o/r", 1, "t", head, 599999)
            .unwrap()
            .is_some());
        assert!(db
            .claim_review_attempt("o/r", 1, "t", head, 600000)
            .unwrap()
            .is_some());
        assert!(!db
            .claim_review_attempt("o/r", 1, "t", head, 1799999)
            .unwrap()
            .is_some());
        assert!(db
            .claim_review_attempt("o/r", 1, "t", head, 1800000)
            .unwrap()
            .is_some());
        db.run("update prs set upd='t2' where repo='o/r' and num=1", vec![]);
        assert!(db
            .claim_review_attempt("o/r", 1, "t2", head, 1800001)
            .unwrap()
            .is_some());
        assert!(db
            .claim_review_attempt("o/r", 1, "t", head, 1800002)
            .is_err());
        db.ack_pr_comments_with_reply("o/r", 1, "t2", head, &ids, &Value::Null)
            .unwrap();
        assert!(!db.has_pending_review("o/r", 1).unwrap());
        assert_eq!(db.n("select count(*) from watcher_retry", vec![]), 0);
    }
}

#[cfg(test)]
mod watcher_receipt_lifecycle_tests {
    use super::*;
    const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    fn setup() -> Db {
        let db = Db::mem();
        db.run("insert into rp(full) values('o/r')", vec![]);
        db.run(
            "insert into prs(repo,num,st,upd,d) values('o/r',1,'open','t',?)",
            crate::pa![json!({"watcher_head":HEAD}).to_string()],
        );
        db
    }
    #[test]
    fn terminal_pr_retires_only_pending_receipts_and_retry() {
        let db = setup();
        let done = vec!["r1".to_string()];
        db.receive_review_batch("o/r", 1, "t", HEAD, &done).unwrap();
        db.ack_pr_comments_with_reply("o/r", 1, "t", HEAD, &done, &Value::Null)
            .unwrap();
        db.receive_review_batch("o/r", 1, "t", HEAD, &["r2".into()])
            .unwrap();
        let _attempt = db.claim_review_attempt("o/r", 1, "t", HEAD, 0).unwrap();
        db.run(
            "update prs set st='closed' where repo='o/r' and num=1",
            vec![],
        );
        assert_eq!(
            db.n(
                "select count(*) from watcher_inbox where state='done'",
                vec![]
            ),
            1
        );
        assert_eq!(
            db.n(
                "select count(*) from watcher_inbox where state='superseded'",
                vec![]
            ),
            1
        );
        assert_eq!(db.n("select count(*) from watcher_retry", vec![]), 0);
        assert!(!db.comment_acknowledged("o/r", "r2").unwrap());
    }
    #[test]
    fn ignored_terminal_cleanup_rolls_back_pr_transition() {
        for mutation in [
            "update prs set st='closed' where repo='o/r' and num=1",
            "update prs set st='merged' where repo='o/r' and num=1",
            "delete from prs where repo='o/r' and num=1",
        ] {
            for fault in [
                "create trigger ignore_retirement before update on watcher_inbox when new.state='superseded' begin select raise(ignore); end;",
                "create trigger ignore_retirement before delete on watcher_retry begin select raise(ignore); end;",
            ] {
                let db = setup();
                db.receive_review_batch("o/r", 1, "t", HEAD, &["r1".into()])
                    .unwrap();
                let attempt = db
                    .claim_review_attempt("o/r", 1, "t", HEAD, 0)
                    .unwrap()
                    .unwrap();
                {
                    let c = db.0.lock().unwrap();
                    c.execute_batch(fault).unwrap();
                    assert!(c.execute(mutation, []).is_err());
                    c.execute_batch("drop trigger ignore_retirement").unwrap();
                }
                assert_eq!(db.n("select count(*) from prs where st='open'", vec![]), 1);
                assert!(db.has_pending_review("o/r", 1).unwrap());
                assert_eq!(db.n("select count(*) from watcher_retry", vec![]), 1);
                db.0.lock().unwrap().execute(mutation, []).unwrap();
                assert!(!db.has_pending_review("o/r", 1).unwrap());
                assert_eq!(db.n("select count(*) from watcher_retry", vec![]), 0);
                assert!(!db.comment_acknowledged("o/r", "r1").unwrap());
                attempt.release().unwrap();
            }
        }
    }
    #[test]
    fn absent_receipt_is_not_acknowledged_and_can_return() {
        let db = setup();
        let ids = vec!["r1".to_string(), "r2".to_string()];
        db.receive_review_batch("o/r", 1, "t", HEAD, &ids).unwrap();
        assert!(db
            .reconcile_review_receipts("o/r", 1, "wrong", HEAD, &[])
            .is_err());
        assert_eq!(
            db.reconcile_review_receipts("o/r", 1, "t", HEAD, &ids[..1])
                .unwrap(),
            1
        );
        assert!(!db.comment_acknowledged("o/r", "r2").unwrap());
        db.receive_review_batch("o/r", 1, "t", HEAD, &ids).unwrap();
        assert_eq!(
            db.n(
                "select count(*) from watcher_inbox where state='received'",
                vec![]
            ),
            2
        );
        db.run("delete from prs where repo='o/r' and num=1", vec![]);
        assert_eq!(
            db.n(
                "select count(*) from watcher_inbox where state='superseded'",
                vec![]
            ),
            2
        );
    }
}

#[cfg(test)]
mod watcher_rebase_admission_tests {
    use super::*;
    const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    #[test]
    fn rebase_admission_respects_snapshot_and_other_pr_operations() {
        let db = Db::mem();
        db.run("insert into rp(full) values('o/r')", vec![]);
        db.run(
            "insert into prs(repo,num,st,upd,d) values('o/r',1,'open','t',?)",
            crate::pa![
                json!({"watcher_head":HEAD,"watcher_base_sha":"b".repeat(40),"base":"main","default_branch":"main"}).to_string()
            ],
        );
        let token = db.one("select steward_activation from rp", vec![]).unwrap()
            ["steward_activation"]
            .clone();
        let mut request = json!({"title":"PR","url":"https://github.com/o/r/pull/1","why":"conflict","data":{"branch":"fix","head":"o/r","steward_rebase_base_ref":"main","steward_rebase_base_sha":"b".repeat(40),"steward_rebase_activation":token}});
        for keys in [
            vec!["steward_rebase_base_ref"],
            vec!["steward_rebase_base_sha"],
            vec!["steward_rebase_activation"],
            vec![
                "steward_rebase_base_ref",
                "steward_rebase_base_sha",
                "steward_rebase_activation",
            ],
        ] {
            let mut incomplete = request.clone();
            for key in keys {
                incomplete["data"].as_object_mut().unwrap().remove(key);
            }
            assert!(db
                .queue_watcher_rebase("o/r", 1, "t", HEAD, &incomplete)
                .is_err());
        }
        assert_eq!(db.n("select count(*) from jobs", vec![]), 0);
        assert!(db
            .queue_watcher_rebase("o/r", 1, "wrong", HEAD, &request)
            .is_err());
        for base in [Value::Null, json!("c".repeat(40))] {
            db.run(
                "update prs set d=json_set(d,'$.watcher_base_sha',json(?))",
                crate::pa![base.to_string()],
            );
            assert!(db
                .queue_watcher_rebase("o/r", 1, "t", HEAD, &request)
                .is_err());
            assert_eq!(db.n("select count(*) from jobs", vec![]), 0);
        }
        db.run(
            "update prs set d=json_set(d,'$.watcher_base_sha',?)",
            crate::pa!["b".repeat(40)],
        );
        db.run("update rp set on_=0", vec![]);
        assert!(db
            .queue_watcher_rebase("o/r", 1, "t", HEAD, &request)
            .is_err());
        assert_eq!(db.n("select count(*) from jobs", vec![]), 0);
        db.run("update rp set on_=1", vec![]);
        assert!(db
            .queue_watcher_rebase("o/r", 1, "t", HEAD, &request)
            .is_err());
        request["data"]["steward_rebase_activation"] =
            db.one("select steward_activation from rp", vec![]).unwrap()["steward_activation"]
                .clone();
        let job = db.jnew(
            "o/r",
            1,
            "review",
            "PR",
            "url",
            "ready",
            "review",
            json!({}),
            Some(1),
            -1.0,
        );
        assert!(!db
            .queue_watcher_rebase("o/r", 1, "t", HEAD, &request)
            .unwrap());
        db.run("update jobs set st='done' where id=?", crate::pa![job]);
        assert!(db
            .queue_watcher_rebase("o/r", 1, "t", HEAD, &request)
            .unwrap());
        assert!(!db
            .queue_watcher_rebase("o/r", 1, "t", HEAD, &request)
            .unwrap());
        let row = db
            .one("select * from jobs where kind='rebase'", vec![])
            .unwrap();
        assert_eq!(row["d"]["watcher_observed_head"], HEAD);
        db.run("update jobs set st='done' where kind='rebase'", vec![]);
        assert!(!db
            .queue_watcher_rebase("o/r", 1, "t", HEAD, &request)
            .unwrap());
    }
}

#[cfg(test)]
mod watcher_storage_failure_tests {
    use super::*;

    const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn seed(db: &Db) {
        db.run("insert into rp(full) values('o/r')", vec![]);
        db.run(
            "insert into prs(repo,num,st,upd,d) values('o/r',1,'open','t',?)",
            crate::pa![json!({"watcher_head":HEAD}).to_string()],
        );
        db.receive_review_batch("o/r", 1, "t", HEAD, &["r1".into()])
            .unwrap();
    }

    fn request() -> Value {
        json!({"title":"Fix","url":"https://github.com/o/r/pull/1","change":"Correct bug","data":{"source_head":HEAD},"reply":{"author":"maintainer","body":"Acknowledged"}})
    }

    fn assert_pending(db: &Db) {
        assert_eq!(db.n("select count(*) from jobs", vec![]), 0);
        assert_eq!(db.n("select count(*) from cm", vec![]), 0);
        assert_eq!(db.n("select count(*) from watcher_outbox", vec![]), 0);
        assert_eq!(
            db.n(
                "select count(*) from watcher_inbox where state='received'",
                vec![]
            ),
            1
        );
    }

    #[test]
    fn review_attempt_rejects_changed_local_base_before_admission() {
        let base = "b".repeat(40);
        let changed = "c".repeat(40);
        for queue in [true, false] {
            let db = Db::mem();
            seed(&db);
            let ids = vec!["r1".into()];
            let req = request();
            assert!(db
                .claim_review_attempt_for_base("o/r", 1, "t", (HEAD, &base), 0)
                .is_err());
            db.run(
                "update prs set d=json_set(d,'$.watcher_base_sha',?) where num=1",
                crate::pa![base.clone()],
            );
            let attempt = db
                .claim_review_attempt_for_base("o/r", 1, "t", (HEAD, &base), 0)
                .unwrap()
                .unwrap();
            db.run(
                "update prs set d=json_set(d,'$.watcher_base_sha',?) where num=1",
                crate::pa![changed.clone()],
            );
            assert!(db
                .queue_review_with_attempt("o/r", 1, "t", &ids, &req, &attempt)
                .is_err());
            assert!(db
                .ack_review_with_attempt("o/r", 1, "t", HEAD, (&ids, Some(&attempt)), &req["reply"])
                .is_err());
            assert_pending(&db);
            attempt.release().unwrap();
            let fresh = db
                .claim_review_attempt_for_base("o/r", 1, "t", (HEAD, &changed), 600000)
                .unwrap()
                .unwrap();
            if queue {
                assert!(db
                    .queue_review_with_attempt("o/r", 1, "t", &ids, &req, &fresh)
                    .unwrap());
            } else {
                db.ack_review_with_attempt(
                    "o/r",
                    1,
                    "t",
                    HEAD,
                    (&ids, Some(&fresh)),
                    &req["reply"],
                )
                .unwrap();
            }
            fresh.release().unwrap();
            assert!(db.comment_acknowledged("o/r", "r1").unwrap());
            assert_eq!(db.n("select count(*) from jobs", vec![]), i64::from(queue));
            assert_eq!(db.n("select count(*) from watcher_outbox", vec![]), 1);
        }
    }

    #[test]
    fn local_base_roundtrip_revokes_analysis_without_losing_receipts() {
        let db = Db::mem();
        seed(&db);
        let base = "b".repeat(40);
        let changed = "c".repeat(40);
        let sql = "update prs set d=json_set(d,'$.watcher_base_sha',?) where num=1";
        db.run(sql, crate::pa![base.clone()]);
        let ids = vec!["r1".into()];
        let req = request();
        let old = db
            .claim_review_attempt_for_base("o/r", 1, "t", (HEAD, &base), 0)
            .unwrap()
            .unwrap();
        db.run(sql, crate::pa![base.clone()]);
        let before = db.try_all("select * from watcher_retry", vec![]).unwrap();
        assert!(!before[0]["analysis_ticket"].is_null());
        {
            let c = db.0.lock().unwrap();
            c.execute_batch(
                "create trigger ignore_base_revoke before update on watcher_retry
                 when new.analysis_ticket is null begin select raise(ignore); end;",
            )
            .unwrap();
            assert!(c.execute(sql, [&changed]).is_err());
            let stored: String = c
                .query_row(
                    "select json_extract(d,'$.watcher_base_sha') from prs where num=1",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(stored, base);
            c.execute_batch("drop trigger ignore_base_revoke").unwrap();
        }
        assert_eq!(
            db.try_all("select * from watcher_retry", vec![]).unwrap(),
            before
        );
        db.run(sql, crate::pa![changed.clone()]);
        db.run(sql, crate::pa![base.clone()]);
        let after = db.try_all("select * from watcher_retry", vec![]).unwrap();
        assert!(after[0]["analysis_ticket"].is_null());
        assert_eq!(after[0]["next_attempt_at"], before[0]["next_attempt_at"]);
        assert_eq!(after[0]["attempts"], before[0]["attempts"]);
        assert!(db
            .queue_review_with_attempt("o/r", 1, "t", &ids, &req, &old)
            .is_err());
        assert!(db
            .ack_review_with_attempt("o/r", 1, "t", HEAD, (&ids, Some(&old)), &req["reply"])
            .is_err());
        assert_pending(&db);
        assert!(db
            .claim_review_attempt_for_base("o/r", 1, "t", (HEAD, &base), 599999)
            .unwrap()
            .is_none());
        let fresh = db
            .claim_review_attempt_for_base("o/r", 1, "t", (HEAD, &base), 600000)
            .unwrap()
            .unwrap();
        old.release().unwrap();
        assert!(db
            .queue_review_with_attempt("o/r", 1, "t", &ids, &req, &fresh)
            .unwrap());
        fresh.release().unwrap();
        assert!(db.comment_acknowledged("o/r", "r1").unwrap());
        assert_eq!(db.n("select count(*) from jobs", vec![]), 1);
    }

    #[test]
    fn head_and_timestamp_roundtrips_revoke_live_review_attempt() {
        for sql in [
            "update prs set d=json_set(d,'$.watcher_head',?) where num=1",
            "update prs set upd=? where num=1",
        ] {
            let db = Db::mem();
            seed(&db);
            let base = "b".repeat(40);
            db.run(
                "update prs set d=json_set(d,'$.watcher_base_sha',?) where num=1",
                crate::pa![base.clone()],
            );
            let target = (HEAD, base.as_str());
            let ids = vec!["r1".into()];
            let req = request();
            let old = db
                .claim_review_attempt_for_base("o/r", 1, "t", target, 0)
                .unwrap()
                .unwrap();
            let original = if sql.contains("watcher_head") {
                HEAD
            } else {
                "t"
            };
            let changed = if original == HEAD {
                "c".repeat(40)
            } else {
                "u".into()
            };
            db.run(sql, crate::pa![original.to_string()]);
            let before = db.try_all("select * from watcher_retry", vec![]).unwrap();
            assert!(!before[0]["analysis_ticket"].is_null());
            {
                let c = db.0.lock().unwrap();
                c.execute_batch(
                    "create trigger ignore_snapshot_revoke before update on watcher_retry
                     when new.analysis_ticket is null begin select raise(ignore); end;",
                )
                .unwrap();
                assert!(c.execute(sql, [&changed]).is_err());
                c.execute_batch("drop trigger ignore_snapshot_revoke")
                    .unwrap();
            }
            assert_eq!(
                db.try_all("select * from watcher_retry", vec![]).unwrap(),
                before
            );
            let row = db
                .one(
                    "select upd,json_extract(d,'$.watcher_head') as head from prs where num=1",
                    vec![],
                )
                .unwrap();
            assert_eq!(row["upd"], "t");
            assert_eq!(row["head"], HEAD);
            db.run(sql, crate::pa![changed]);
            db.run(sql, crate::pa![original.to_string()]);
            let after = db.try_all("select * from watcher_retry", vec![]).unwrap();
            assert!(after[0]["analysis_ticket"].is_null());
            assert_eq!(after[0]["next_attempt_at"], before[0]["next_attempt_at"]);
            assert_eq!(after[0]["attempts"], before[0]["attempts"]);
            assert!(db
                .queue_review_with_attempt("o/r", 1, "t", &ids, &req, &old)
                .is_err());
            assert!(db
                .ack_review_for_base("o/r", 1, "t", target, (&ids, Some(&old)), &req["reply"])
                .is_err());
            assert_pending(&db);
            assert!(db
                .claim_review_attempt_for_base("o/r", 1, "t", target, 599999)
                .unwrap()
                .is_none());
            let fresh = db
                .claim_review_attempt_for_base("o/r", 1, "t", target, 600000)
                .unwrap()
                .unwrap();
            old.release().unwrap();
            assert!(db
                .queue_review_with_attempt("o/r", 1, "t", &ids, &req, &fresh)
                .unwrap());
            fresh.release().unwrap();
            assert_eq!(db.n("select count(*) from jobs", vec![]), 1);
        }
    }

    #[test]
    fn altered_review_ticket_is_not_returned_to_provider_caller() {
        for replacement in ["null", "'replacement'"] {
            let db = Db::mem();
            seed(&db);
            let base = "b".repeat(40);
            db.run(
                "update prs set d=json_set(d,'$.watcher_base_sha',?) where num=1",
                crate::pa![base.clone()],
            );
            let target = (HEAD, base.as_str());
            let sql = format!(
                "create trigger alter_ticket after update of analysis_ticket on watcher_retry
                 when new.analysis_ticket is not null and new.analysis_ticket is not {replacement}
                 begin update watcher_retry set analysis_ticket={replacement}
                 where repo=new.repo and num=new.num; end;"
            );
            db.0.lock().unwrap().execute_batch(&sql).unwrap();
            assert!(db
                .claim_review_attempt_for_base("o/r", 1, "t", target, 0)
                .is_err());
            assert_eq!(db.n("select count(*) from watcher_retry", vec![]), 0);
            assert_pending(&db);
            db.run("drop trigger alter_ticket", vec![]);
            let fresh = db
                .claim_review_attempt_for_base("o/r", 1, "t", target, 0)
                .unwrap()
                .unwrap();
            let ids = vec!["r1".into()];
            assert!(db
                .queue_review_with_attempt("o/r", 1, "t", &ids, &request(), &fresh)
                .unwrap());
            fresh.release().unwrap();
            assert!(db.comment_acknowledged("o/r", "r1").unwrap());
            assert_eq!(db.n("select count(*) from jobs", vec![]), 1);
        }
    }

    #[test]
    fn corrupt_base_metadata_revokes_ticket_without_preventing_repair() {
        let db = Db::mem();
        seed(&db);
        let base = "b".repeat(40);
        let metadata = json!({"watcher_head":HEAD,"watcher_base_sha":base}).to_string();
        db.run(
            "update prs set d=? where num=1",
            crate::pa![metadata.clone()],
        );
        let attempt = db
            .claim_review_attempt_for_base("o/r", 1, "t", (HEAD, &base), 0)
            .unwrap()
            .unwrap();
        {
            let c = db.0.lock().unwrap();
            assert_eq!(
                c.execute("update prs set d='invalid' where num=1", [])
                    .unwrap(),
                1
            );
            assert_eq!(
                c.execute("update prs set d=? where num=1", [&metadata])
                    .unwrap(),
                1
            );
        }
        let rows = db.try_all("select * from watcher_retry", vec![]).unwrap();
        assert!(rows[0]["analysis_ticket"].is_null());
        assert_eq!(rows[0]["next_attempt_at"], 600000);
        let ids = vec!["r1".into()];
        assert!(db
            .queue_review_with_attempt("o/r", 1, "t", &ids, &request(), &attempt)
            .is_err());
        assert_pending(&db);
        attempt.release().unwrap();
    }

    #[test]
    fn empty_review_ack_requires_observed_local_base() {
        let db = Db::mem();
        seed(&db);
        db.run("delete from watcher_inbox", vec![]);
        let base = "b".repeat(40);
        let changed = "c".repeat(40);
        let sql = "update prs set d=json_set(d,'$.watcher_base_sha',?) where num=1";
        db.run(sql, crate::pa![changed.clone()]);
        let before = db.try_all("select d from prs where num=1", vec![]).unwrap();
        assert!(db
            .ack_review_for_base("o/r", 1, "t", (HEAD, &base), (&[], None), &Value::Null)
            .is_err());
        assert_eq!(
            db.try_all("select d from prs where num=1", vec![]).unwrap(),
            before
        );
        assert!(db
            .ack_review_for_base("o/r", 1, "t", (HEAD, ""), (&[], None), &Value::Null)
            .is_err());
        db.ack_review_for_base("o/r", 1, "t", (HEAD, &changed), (&[], None), &Value::Null)
            .unwrap();
        let cursor = db
            .one(
                "select json_extract(d,'$.comment_seen_at') as cursor from prs where num=1",
                vec![],
            )
            .unwrap();
        assert_eq!(cursor["cursor"], "t");
        assert_eq!(db.n("select count(*) from jobs", vec![]), 0);
        assert_eq!(db.n("select count(*) from cm", vec![]), 0);
        assert_eq!(db.n("select count(*) from watcher_outbox", vec![]), 0);
    }

    #[test]
    fn stale_base_cannot_receive_or_retire_review_receipts() {
        let db = Db::mem();
        seed(&db);
        let base = "b".repeat(40);
        let changed = "c".repeat(40);
        let sql = "update prs set d=json_set(d,'$.watcher_base_sha',?) where num=1";
        db.run(sql, crate::pa![changed.clone()]);
        let ids = vec!["r2".into()];
        let before = db.try_all("select * from watcher_inbox", vec![]).unwrap();
        for stale in [base.as_str(), ""] {
            let target = (HEAD, stale);
            assert!(db
                .receive_review_batch_for_base("o/r", 1, "t", target, &ids)
                .is_err());
            assert!(db
                .reconcile_review_receipts_for_base("o/r", 1, "t", target, &ids)
                .is_err());
            assert_eq!(
                db.try_all("select * from watcher_inbox", vec![]).unwrap(),
                before
            );
            assert_pending(&db);
        }
        let target = (HEAD, changed.as_str());
        assert_eq!(
            db.reconcile_review_receipts_for_base("o/r", 1, "t", target, &ids)
                .unwrap(),
            1
        );
        db.receive_review_batch_for_base("o/r", 1, "t", target, &ids)
            .unwrap();
        assert_eq!(
            db.n(
                "select count(*) from watcher_inbox where state='received' and comment_id='r2'",
                vec![]
            ),
            1
        );
        assert_pending(&db);
        assert!(!db.comment_acknowledged("o/r", "r1").unwrap());
    }

    #[test]
    fn restored_review_cursor_rolls_back_admission_and_acknowledgement() {
        for mode in ["empty", "ack", "queue"] {
            let db = Db::mem();
            seed(&db);
            let base = "b".repeat(40);
            let target = (HEAD, base.as_str());
            let sql = "update prs set d=json_set(d,'$.watcher_base_sha',?) where num=1";
            db.run(sql, crate::pa![base.clone()]);
            if mode == "empty" {
                db.run("delete from watcher_inbox", vec![]);
            }
            let ids = vec!["r1".into()];
            let req = request();
            let attempt = if mode == "empty" {
                None
            } else {
                db.claim_review_attempt_for_base("o/r", 1, "t", target, 0)
                    .unwrap()
            };
            let before = db.try_all("select d from prs where num=1", vec![]).unwrap();
            db.0.lock()
                .unwrap()
                .execute_batch(
                    "create trigger restore_cursor after update of d on prs
                     when json_extract(new.d,'$.comment_seen_at')='t'
                     begin update prs set d=old.d where repo=new.repo and num=new.num; end;",
                )
                .unwrap();
            let apply = || -> rusqlite::Result<()> {
                match mode {
                    "empty" => {
                        db.ack_review_for_base("o/r", 1, "t", target, (&[], None), &Value::Null)
                    }
                    "ack" => db.ack_review_for_base(
                        "o/r",
                        1,
                        "t",
                        target,
                        (&ids, attempt.as_ref()),
                        &req["reply"],
                    ),
                    _ => db
                        .queue_review_with_attempt(
                            "o/r",
                            1,
                            "t",
                            &ids,
                            &req,
                            attempt.as_ref().unwrap(),
                        )
                        .and_then(|queued| {
                            if queued {
                                Ok(())
                            } else {
                                Err(rusqlite::Error::InvalidQuery)
                            }
                        }),
                }
            };
            assert!(apply().is_err());
            assert_eq!(
                db.try_all("select d from prs where num=1", vec![]).unwrap(),
                before
            );
            assert_eq!(db.n("select count(*) from jobs", vec![]), 0);
            assert_eq!(db.n("select count(*) from cm", vec![]), 0);
            assert_eq!(db.n("select count(*) from watcher_outbox", vec![]), 0);
            if mode != "empty" {
                assert_pending(&db);
            }
            db.run("drop trigger restore_cursor", vec![]);
            apply().unwrap();
            assert_eq!(
                db.n("select count(*) from jobs", vec![]),
                i64::from(mode == "queue")
            );
            assert_eq!(
                db.n("select count(*) from cm", vec![]),
                i64::from(mode != "empty")
            );
            assert_eq!(
                db.n("select count(*) from watcher_outbox", vec![]),
                i64::from(mode != "empty")
            );
            if let Some(attempt) = attempt {
                attempt.release().unwrap();
            }
        }
    }

    #[test]
    fn busy_writer_leaves_receipt_pending_and_allows_retry_after_restart() {
        let path = std::env::temp_dir().join(format!("apollo-db-busy-{}", rand::random::<u64>()));
        std::fs::create_dir(&path).unwrap();
        let file = path.join("state.db");
        {
            let db = Db::open(&file).unwrap();
            seed(&db);
            db.0.lock()
                .unwrap()
                .busy_timeout(std::time::Duration::ZERO)
                .unwrap();
            let mut other = Connection::open(&file).unwrap();
            let lock = other
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .unwrap();
            let error = db
                .queue_review_and_ack("o/r", 1, "t", &["r1".into()], &request())
                .unwrap_err();
            assert_eq!(
                error.sqlite_error_code(),
                Some(rusqlite::ErrorCode::DatabaseBusy)
            );
            lock.rollback().unwrap();
            assert_pending(&db);
        }
        {
            let db = Db::open(&file).unwrap();
            assert_pending(&db);
            assert!(db
                .queue_review_and_ack("o/r", 1, "t", &["r1".into()], &request())
                .unwrap());
            assert!(db.comment_acknowledged("o/r", "r1").unwrap());
            assert_eq!(db.n("select count(*) from jobs", vec![]), 1);
        }
        std::fs::remove_dir_all(path).unwrap();
    }

    fn rebase_request(db: &Db) -> Value {
        let token = db
            .one("select steward_activation from rp where full='o/r'", vec![])
            .unwrap()["steward_activation"]
            .clone();
        json!({"title":"PR","url":"https://github.com/o/r/pull/1","why":"conflict",
            "data":{"branch":"fix","head":"o/r","steward_rebase_base_ref":"main",
            "steward_rebase_base_sha":"b".repeat(40),"steward_rebase_activation":token}})
    }

    #[test]
    fn review_job_must_survive_acknowledgement_with_exact_payload() {
        for fault in [
            "create trigger mutate_job after insert on jobs when new.kind='review' begin update jobs set d='{}' where id=new.id; end;",
            "create trigger mutate_job after insert on cm begin delete from jobs where kind='review'; end;",
        ] {
            let db = Db::mem();
            seed(&db);
            let ids = vec!["r1".into()];
            db.0.lock().unwrap().execute_batch(fault).unwrap();
            assert!(db
                .queue_review_and_ack("o/r", 1, "t", &ids, &request())
                .is_err());
            assert_pending(&db);
            db.run("drop trigger mutate_job", vec![]);
            assert!(db
                .queue_review_and_ack("o/r", 1, "t", &ids, &request())
                .unwrap());
            assert!(db.comment_acknowledged("o/r", "r1").unwrap());
            assert_eq!(db.n("select count(*) from jobs", vec![]), 1);
        }
    }

    #[test]
    fn remote_pr_reservations_defer_review_and_rebase_without_ack() {
        let db = Db::mem();
        seed(&db);
        db.run(
            "update prs set d=json_set(d,'$.base','main','$.default_branch','main','$.watcher_base_sha','bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb')",
            vec![],
        );
        let rebase = rebase_request(&db);
        let ids = vec!["r1".into()];
        let review = || db.queue_review_and_ack("o/r", 1, "t", &ids, &request());
        let update = || db.queue_watcher_rebase("o/r", 1, "t", HEAD, &rebase);
        let key = "steward:update:o/r#1";
        let pending = json!({
            "head":HEAD,"base":"b".repeat(40),"at":100,"status":"uncertain",
            "merge_activation":"a".repeat(32)
        });
        db.ks(key, &pending);
        assert!(!review().unwrap());
        assert!(!update().unwrap());
        assert_pending(&db);
        assert_eq!(db.kg(key), pending);
        db.ks(key, &json!({}));
        assert!(review().is_err());
        assert!(update().is_err());
        assert_pending(&db);
        db.run("delete from kv where k=?", pa![key.to_string()]);
        for key in ["steward:merge_attempt:o/r#1", "steward:merged:o/r#1"] {
            db.ks(key, &json!({}));
            assert!(!review().unwrap());
            assert!(!update().unwrap());
            assert_pending(&db);
            db.run("delete from kv where k=?", pa![key.to_string()]);
        }
        let mut observed = pending;
        observed["status"] = json!("observed");
        observed["observed_head"] = json!("c".repeat(40));
        observed["observed_at"] = json!(101);
        db.ks(key, &observed);
        assert!(review().unwrap());
        assert!(db.comment_acknowledged("o/r", "r1").unwrap());
        assert!(!update().unwrap());
    }

    #[test]
    fn rebase_admission_rejects_mutated_or_deleted_job_after_insert() {
        let db = Db::mem();
        seed(&db);
        db.run(
            "update prs set d=json_set(d,'$.base','main','$.default_branch','main','$.watcher_base_sha','bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb')",
            vec![],
        );
        let request = rebase_request(&db);
        let base = "b".repeat(40);
        let ticket = db
            .claim_review_attempt_for_base("o/r", 1, "t", (HEAD, &base), 100)
            .unwrap()
            .unwrap();
        assert!(!db
            .queue_watcher_rebase("o/r", 1, "t", HEAD, &request)
            .unwrap());
        drop(ticket);
        for fault in [
            "create trigger mutate_rebase after insert on jobs when new.kind='rebase' begin update watcher_retry set analysis_ticket='live'; end;",
            "create trigger mutate_rebase after insert on jobs when new.kind='rebase' begin update jobs set d='{}' where id=new.id; end;",
            "create trigger mutate_rebase after insert on jobs when new.kind='rebase' begin update jobs set st='drop' where id=new.id; end;",
            "create trigger mutate_rebase after insert on jobs when new.kind='rebase' begin delete from jobs where id=new.id; end;",
            "create trigger mutate_rebase after insert on jobs when new.kind='rebase' begin update prs set d=json_set(d,'$.watcher_base_sha','cccccccccccccccccccccccccccccccccccccccc') where repo=new.repo and num=new.pr; end;",
        ] {
            db.0.lock().unwrap().execute_batch(fault).unwrap();
            assert!(db
                .queue_watcher_rebase("o/r", 1, "t", HEAD, &request)
                .is_err());
            assert_pending(&db);
            db.0.lock().unwrap().execute_batch("drop trigger mutate_rebase").unwrap();
        }
        assert!(db
            .queue_watcher_rebase("o/r", 1, "t", HEAD, &request)
            .unwrap());
        let row = db
            .one("select * from jobs where kind='rebase'", vec![])
            .unwrap();
        assert_eq!(row["d"]["watcher_observed_head"], HEAD);
        assert_eq!(
            row["d"]["steward_rebase_activation"],
            request["data"]["steward_rebase_activation"]
        );
        assert!(!db
            .queue_watcher_rebase("o/r", 1, "t", HEAD, &request)
            .unwrap());
    }

    #[test]
    fn ignored_job_insert_never_acknowledges_review_or_reports_rebase_success() {
        let db = Db::mem();
        seed(&db);
        db.run(
            "update prs set d=json_set(d,'$.base','main','$.default_branch','main','$.watcher_base_sha','bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb')",
            vec![],
        );
        let rebase = rebase_request(&db);
        db.0.lock()
            .unwrap()
            .execute_batch(
                "create trigger ignore_pr_job before insert on jobs
             when new.kind in ('review','rebase') begin select raise(ignore); end;",
            )
            .unwrap();
        assert!(db
            .queue_review_and_ack("o/r", 1, "t", &["r1".into()], &request())
            .is_err());
        assert!(db
            .queue_watcher_rebase("o/r", 1, "t", HEAD, &rebase)
            .is_err());
        assert_pending(&db);
        db.run("drop trigger ignore_pr_job", vec![]);
        assert!(db
            .queue_review_and_ack("o/r", 1, "t", &["r1".into()], &request())
            .unwrap());
        assert!(db.comment_acknowledged("o/r", "r1").unwrap());
        assert_eq!(db.n("select count(*) from jobs", vec![]), 1);
    }

    #[test]
    fn concurrent_steward_rebase_and_watcher_review_admit_only_one_operation() {
        let path = std::env::temp_dir().join(format!(
            "apollo-pr-operation-race-{}",
            rand::random::<u64>()
        ));
        std::fs::create_dir(&path).unwrap();
        let file = path.join("state.db");
        {
            let db = Db::open(&file).unwrap();
            seed(&db);
            db.run(
                "update prs set d=json_set(d,'$.base','main','$.default_branch','main','$.watcher_base_sha','bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb')",
                vec![],
            );
            let other = Db::open(&file).unwrap();
            let rebase = rebase_request(&db);
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
            let other_barrier = barrier.clone();
            let contender = std::thread::spawn(move || {
                other_barrier.wait();
                other
                    .queue_watcher_rebase("o/r", 1, "t", HEAD, &rebase)
                    .unwrap()
            });
            barrier.wait();
            let review_won = db
                .queue_review_and_ack("o/r", 1, "t", &["r1".into()], &request())
                .unwrap();
            let rebase_won = contender.join().unwrap();
            assert_ne!(review_won, rebase_won);
            assert_eq!(db.n("select count(*) from jobs", vec![]), 1);
            assert_eq!(db.comment_acknowledged("o/r", "r1").unwrap(), review_won);
            assert_eq!(
                db.n("select count(*) from watcher_outbox", vec![]),
                i64::from(review_won)
            );
            assert_eq!(
                db.n(
                    "select count(*) from watcher_inbox where state='received'",
                    vec![]
                ),
                i64::from(rebase_won)
            );
            if rebase_won {
                db.run("update jobs set st='done' where kind='rebase'", vec![]);
                assert!(db
                    .queue_review_and_ack("o/r", 1, "t", &["r1".into()], &request())
                    .unwrap());
            }
            assert!(db.comment_acknowledged("o/r", "r1").unwrap());
            assert_eq!(
                db.n("select count(*) from jobs where st='ready'", vec![]),
                1
            );
            assert!(!db
                .queue_review_and_ack("o/r", 1, "t", &["r1".into()], &request())
                .unwrap());
        }
        {
            let db = Db::open(&file).unwrap();
            assert!(db.comment_acknowledged("o/r", "r1").unwrap());
            assert_eq!(
                db.n("select count(*) from jobs where kind='review'", vec![]),
                1
            );
            assert_eq!(db.n("select count(*) from watcher_outbox", vec![]), 1);
            assert_eq!(
                db.n(
                    "select count(*) from watcher_inbox where state='received'",
                    vec![]
                ),
                0
            );
        }
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn concurrent_connections_admit_exactly_one_review() {
        let path = std::env::temp_dir().join(format!("apollo-db-race-{}", rand::random::<u64>()));
        std::fs::create_dir(&path).unwrap();
        let file = path.join("state.db");
        {
            let db = Db::open(&file).unwrap();
            seed(&db);
            let other = Db::open(&file).unwrap();
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
            let results = std::thread::scope(|scope| {
                let gate = barrier.clone();
                let first_db = &db;
                let first = scope.spawn(move || {
                    gate.wait();
                    first_db.queue_review_and_ack("o/r", 1, "t", &["r1".into()], &request())
                });
                let second = scope.spawn(|| {
                    barrier.wait();
                    other.queue_review_and_ack("o/r", 1, "t", &["r1".into()], &request())
                });
                [
                    first.join().unwrap().unwrap(),
                    second.join().unwrap().unwrap(),
                ]
            });
            assert_eq!(results.into_iter().filter(|value| *value).count(), 1);
            assert_eq!(db.n("select count(*) from jobs", vec![]), 1);
            assert_eq!(db.n("select count(*) from cm", vec![]), 1);
            assert_eq!(db.n("select count(*) from watcher_outbox", vec![]), 1);
            assert_eq!(
                db.n(
                    "select count(*) from watcher_inbox where state='done'",
                    vec![]
                ),
                1
            );
        }
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn full_database_does_not_consume_review_receipt() {
        let db = Db::mem();
        seed(&db);
        let pages: i64 =
            db.0.lock()
                .unwrap()
                .pragma_query_value(None, "page_count", |r| r.get(0))
                .unwrap();
        db.0.lock()
            .unwrap()
            .pragma_update(None, "max_page_count", pages)
            .unwrap();
        let mut req = request();
        req["change"] = json!("x".repeat(1_048_576));
        let error = db
            .queue_review_and_ack("o/r", 1, "t", &["r1".into()], &req)
            .unwrap_err();
        assert_eq!(
            error.sqlite_error_code(),
            Some(rusqlite::ErrorCode::DiskFull)
        );
        assert_pending(&db);
    }

    #[test]
    fn full_file_database_preserves_live_review_and_allows_recovery() {
        let path =
            std::env::temp_dir().join(format!("apollo-review-full-{}", rand::random::<u64>()));
        std::fs::create_dir(&path).unwrap();
        let file = path.join("state.db");
        let base = "b".repeat(40);
        let target = (HEAD, base.as_str());
        let ids = vec!["r1".into()];
        {
            let db = Db::open(&file).unwrap();
            seed(&db);
            db.run(
                "update prs set d=json_set(d,'$.watcher_base_sha',?) where num=1",
                crate::pa![base.clone()],
            );
            let attempt = db
                .claim_review_attempt_for_base("o/r", 1, "t", target, 0)
                .unwrap()
                .unwrap();
            let before = db.try_all("select * from watcher_retry", vec![]).unwrap();
            let snapshot = db.try_all("select d from prs", vec![]).unwrap();
            {
                let c = db.0.lock().unwrap();
                let pages: i64 = c
                    .pragma_query_value(None, "page_count", |r| r.get(0))
                    .unwrap();
                c.pragma_update(None, "max_page_count", pages).unwrap();
            }
            let mut req = request();
            req["change"] = json!("x".repeat(1_048_576));
            let error = db
                .queue_review_with_attempt("o/r", 1, "t", &ids, &req, &attempt)
                .unwrap_err();
            assert_eq!(
                error.sqlite_error_code(),
                Some(rusqlite::ErrorCode::DiskFull)
            );
            assert_pending(&db);
            assert_eq!(
                db.try_all("select * from watcher_retry", vec![]).unwrap(),
                before
            );
            assert_eq!(db.try_all("select d from prs", vec![]).unwrap(), snapshot);
            attempt.release().unwrap();
        }
        {
            let db = Db::open(&file).unwrap();
            assert_pending(&db);
            let retry = db.try_all("select * from watcher_retry", vec![]).unwrap();
            assert!(retry[0]["analysis_ticket"].is_null());
            assert_eq!(retry[0]["next_attempt_at"], 600000);
            assert!(db
                .claim_review_attempt_for_base("o/r", 1, "t", target, 599999)
                .unwrap()
                .is_none());
            let attempt = db
                .claim_review_attempt_for_base("o/r", 1, "t", target, 600000)
                .unwrap()
                .unwrap();
            assert!(db
                .queue_review_with_attempt("o/r", 1, "t", &ids, &request(), &attempt)
                .unwrap());
            attempt.release().unwrap();
            assert!(db.comment_acknowledged("o/r", "r1").unwrap());
            assert_eq!(db.n("select count(*) from jobs", vec![]), 1);
            assert_eq!(db.n("select count(*) from watcher_outbox", vec![]), 1);
            assert!(!db.has_pending_review("o/r", 1).unwrap());
        }
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn ignored_watcher_effects_roll_back_job_and_ack() {
        for sql in [
            "create trigger ignore_effect before insert on watcher_outbox begin select raise(ignore); end;",
            "create trigger ignore_effect before update on watcher_inbox begin select raise(ignore); end;",
        ] {
            let db = Db::mem();
            seed(&db);
            db.0.lock().unwrap().execute_batch(sql).unwrap();
            assert!(db
                .queue_review_and_ack("o/r", 1, "t", &["r1".into()], &request())
                .is_err());
            assert_pending(&db);
            db.run("drop trigger ignore_effect", vec![]);
            assert!(db
                .queue_review_and_ack("o/r", 1, "t", &["r1".into()], &request())
                .unwrap());
            assert_eq!(db.n("select count(*) from jobs", vec![]), 1);
            assert_eq!(db.n("select count(*) from watcher_outbox", vec![]), 1);
            assert!(db.comment_acknowledged("o/r", "r1").unwrap());
            assert!(!db.has_pending_review("o/r", 1).unwrap());
        }
    }

    #[test]
    fn ignored_retry_cleanup_rolls_back_receipt_transitions() {
        for reconcile in [false, true] {
            let db = Db::mem();
            seed(&db);
            assert!(db
                .claim_review_attempt("o/r", 1, "t", HEAD, 0)
                .unwrap()
                .is_some());
            db.0.lock()
                .unwrap()
                .execute_batch(
                    "create trigger ignore_retry before delete on watcher_retry
                     begin select raise(ignore); end;",
                )
                .unwrap();
            if reconcile {
                assert!(db
                    .reconcile_review_receipts("o/r", 1, "t", HEAD, &[])
                    .is_err());
            } else {
                assert!(db
                    .queue_review_and_ack("o/r", 1, "t", &["r1".into()], &request())
                    .is_err());
            }
            assert_pending(&db);
            assert_eq!(db.n("select count(*) from watcher_retry", vec![]), 1);
            db.run("drop trigger ignore_retry", vec![]);
            if reconcile {
                assert_eq!(
                    db.reconcile_review_receipts("o/r", 1, "t", HEAD, &[])
                        .unwrap(),
                    1
                );
                assert!(!db.comment_acknowledged("o/r", "r1").unwrap());
            } else {
                assert!(db
                    .queue_review_and_ack("o/r", 1, "t", &["r1".into()], &request())
                    .unwrap());
                assert!(db.comment_acknowledged("o/r", "r1").unwrap());
            }
            assert!(!db.has_pending_review("o/r", 1).unwrap());
            assert_eq!(db.n("select count(*) from watcher_retry", vec![]), 0);
        }
    }

    #[test]
    fn ignored_retirement_blocks_new_head_receipt() {
        let db = Db::mem();
        seed(&db);
        let next = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        db.run(
            "update prs set upd='t2',d=? where repo='o/r' and num=1",
            crate::pa![json!({"watcher_head":next}).to_string()],
        );
        db.0.lock()
            .unwrap()
            .execute_batch(
                "create trigger ignore_retire before update on watcher_inbox
                 when new.state='superseded' begin select raise(ignore); end;",
            )
            .unwrap();
        let ids = vec!["r2".into()];
        assert!(db.receive_review_batch("o/r", 1, "t2", next, &ids).is_err());
        assert_pending(&db);
        assert_eq!(db.n("select count(*) from watcher_inbox", vec![]), 1);
        db.run("drop trigger ignore_retire", vec![]);
        db.receive_review_batch("o/r", 1, "t2", next, &ids).unwrap();
        assert_eq!(
            db.n(
                "select count(*) from watcher_inbox where state='superseded'",
                vec![]
            ),
            1
        );
        assert_pending(&db);
        assert!(!db.comment_acknowledged("o/r", "r1").unwrap());
    }

    #[test]
    fn ignored_absence_retirement_rolls_back_other_retirements() {
        let db = Db::mem();
        seed(&db);
        db.receive_review_batch("o/r", 1, "t", HEAD, &["r2".into()])
            .unwrap();
        db.0.lock()
            .unwrap()
            .execute_batch(
                "create trigger ignore_retire before update on watcher_inbox
                 when new.state='superseded' and old.comment_id='r2'
                 begin select raise(ignore); end;",
            )
            .unwrap();
        assert!(db
            .reconcile_review_receipts("o/r", 1, "t", HEAD, &[])
            .is_err());
        assert_eq!(
            db.n(
                "select count(*) from watcher_inbox where state='received'",
                vec![]
            ),
            2
        );
        db.run("drop trigger ignore_retire", vec![]);
        assert_eq!(
            db.reconcile_review_receipts("o/r", 1, "t", HEAD, &[])
                .unwrap(),
            2
        );
        assert!(!db.has_pending_review("o/r", 1).unwrap());
        assert_eq!(db.n("select count(*) from cm", vec![]), 0);
        assert_eq!(
            db.reconcile_review_receipts("o/r", 1, "t", HEAD, &[])
                .unwrap(),
            0
        );
    }

    #[test]
    fn ignored_receipt_insert_rolls_back_entire_batch() {
        let db = Db::mem();
        seed(&db);
        db.0.lock()
            .unwrap()
            .execute_batch(
                "create trigger ignore_receipt before insert on watcher_inbox
                 when new.comment_id='r3' begin select raise(ignore); end;",
            )
            .unwrap();
        let ids = vec!["r2".into(), "r3".into()];
        assert!(db.receive_review_batch("o/r", 1, "t", HEAD, &ids).is_err());
        assert_pending(&db);
        assert_eq!(db.n("select count(*) from watcher_inbox", vec![]), 1);
        db.run("drop trigger ignore_receipt", vec![]);
        db.receive_review_batch("o/r", 1, "t", HEAD, &ids).unwrap();
        db.receive_review_batch("o/r", 1, "t", HEAD, &ids).unwrap();
        assert_eq!(db.n("select count(*) from watcher_inbox", vec![]), 3);
    }

    #[test]
    fn repository_lifecycle_revokes_attempt_without_resetting_retry() {
        for change in [
            "update rp set on_=0 where full='o/r'; update rp set on_=1 where full='o/r';",
            "delete from rp where full='o/r'; insert into rp(full) values('o/r');",
            "update rp set full='o/other' where full='o/r'; update rp set full='o/r' where full='o/other';",
        ] {
            let db = Db::mem();
            seed(&db);
            let ids = vec!["r1".into()];
            let old = db
                .claim_review_attempt("o/r", 1, "t", HEAD, 0)
                .unwrap()
                .unwrap();
            db.0.lock().unwrap().execute_batch(change).unwrap();
            let rows = db.try_all("select * from watcher_retry", vec![]).unwrap();
            assert!(rows[0]["analysis_ticket"].is_null());
            assert_eq!(rows[0]["next_attempt_at"], 600000);
            assert!(db
                .queue_review_with_attempt("o/r", 1, "t", &ids, &request(), &old)
                .is_err());
            assert_pending(&db);
            assert!(db
                .claim_review_attempt("o/r", 1, "t", HEAD, 599999)
                .unwrap()
                .is_none());
            let current = db
                .claim_review_attempt("o/r", 1, "t", HEAD, 600000)
                .unwrap()
                .unwrap();
            old.release().unwrap();
            db.run("update rp set on_=on_ where full='o/r'", vec![]);
            assert!(db
                .queue_review_with_attempt("o/r", 1, "t", &ids, &request(), &current)
                .unwrap());
            current.release().unwrap();
        }
    }

    #[test]
    fn ignored_repository_revocation_aborts_state_change() {
        let db = Db::mem();
        seed(&db);
        let attempt = db
            .claim_review_attempt("o/r", 1, "t", HEAD, 0)
            .unwrap()
            .unwrap();
        let c = db.0.lock().unwrap();
        c.execute_batch(
            "create trigger ignore_revoke before update on watcher_retry
             when new.analysis_ticket is null begin select raise(ignore); end;",
        )
        .unwrap();
        assert!(c
            .execute("update rp set on_=0 where full='o/r'", [])
            .is_err());
        let on: i64 = c
            .query_row("select on_ from rp where full='o/r'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(on, 1);
        c.execute_batch("drop trigger ignore_revoke").unwrap();
        drop(c);
        attempt.release().unwrap();
    }

    #[test]
    fn reopened_pr_rejects_old_analysis_even_with_same_snapshot() {
        for queue in [false, true] {
            let db = Db::mem();
            seed(&db);
            let ids = vec!["r1".into()];
            let old = db
                .claim_review_attempt("o/r", 1, "t", HEAD, 0)
                .unwrap()
                .unwrap();
            db.run("update prs set st='closed' where num=1", vec![]);
            db.run("update prs set st='open' where num=1", vec![]);
            db.receive_review_batch("o/r", 1, "t", HEAD, &ids).unwrap();
            let current = db
                .claim_review_attempt("o/r", 1, "t", HEAD, 0)
                .unwrap()
                .unwrap();
            let req = request();
            assert!(db
                .queue_review_with_attempt("o/r", 1, "t", &ids, &req, &old)
                .is_err());
            assert!(db
                .ack_review_with_attempt("o/r", 1, "t", HEAD, (&ids, Some(&old)), &req["reply"],)
                .is_err());
            assert_pending(&db);
            assert!(db
                .ack_review_with_attempt("o/r", 1, "t", HEAD, (&ids, None), &Value::Null)
                .is_err());
            assert!(db
                .ack_review_with_attempt("o/r", 1, "t", HEAD, (&[], None), &Value::Null)
                .is_err());
            old.release().unwrap();
            if queue {
                assert!(db
                    .queue_review_with_attempt("o/r", 1, "t", &ids, &req, &current)
                    .unwrap());
            } else {
                db.ack_review_with_attempt(
                    "o/r",
                    1,
                    "t",
                    HEAD,
                    (&ids, Some(&current)),
                    &req["reply"],
                )
                .unwrap();
            }
            assert!(db.comment_acknowledged("o/r", "r1").unwrap());
            assert_eq!(db.n("select count(*) from watcher_outbox", vec![]), 1);
            assert_eq!(db.n("select count(*) from jobs", vec![]), i64::from(queue));
            current.release().unwrap();
        }
    }

    #[test]
    fn ignored_review_ack_rolls_back_job_reply_and_receipt() {
        let db = Db::mem();
        seed(&db);
        db.0.lock()
            .unwrap()
            .execute_batch(
                "create trigger ignore_ack before insert on cm begin select raise(ignore); end;",
            )
            .unwrap();
        assert!(db
            .queue_review_and_ack("o/r", 1, "t", &["r1".into()], &request())
            .is_err());
        assert_pending(&db);
        db.run("drop trigger ignore_ack", vec![]);
        assert!(db
            .queue_review_and_ack("o/r", 1, "t", &["r1".into()], &request())
            .unwrap());
        assert!(db.comment_acknowledged("o/r", "r1").unwrap());
        assert_eq!(db.n("select count(*) from jobs", vec![]), 1);
        assert_eq!(db.n("select count(*) from watcher_outbox", vec![]), 1);
    }

    #[test]
    fn failure_after_job_insert_rolls_back_job_reply_and_ack() {
        let db = Db::mem();
        seed(&db);
        db.0.lock().unwrap().execute_batch(
            "create trigger fail_ack before insert on cm begin select raise(abort,'injected ack failure'); end;"
        ).unwrap();
        assert!(db
            .queue_review_and_ack("o/r", 1, "t", &["r1".into()], &request())
            .is_err());
        assert_pending(&db);
        db.0.lock()
            .unwrap()
            .execute_batch("drop trigger fail_ack")
            .unwrap();
        assert!(db
            .queue_review_and_ack("o/r", 1, "t", &["r1".into()], &request())
            .unwrap());
        assert_eq!(db.n("select count(*) from watcher_outbox", vec![]), 1);
        assert_eq!(db.n("select count(*) from jobs", vec![]), 1);
    }
}
