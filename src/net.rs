use crate::app::{sl, Ax, R, X};
use crate::db::now;
use crate::sh::{gh, ho, hosts, hraw};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

const HW: &str = r#"o=$(uname -s); echo "os $o"
if [ "$o" = Darwin ]; then echo "cpu $(sysctl -n hw.ncpu)"; echo "load $(sysctl -n vm.loadavg | awk '{print $2}')"; p=$(pagesize); echo "mem $(($(sysctl -n hw.memsize)/1048576)) $(vm_stat | awk -v p=$p '/Pages (free|inactive|speculative)/{gsub(/[.]/,"",$NF);s+=$NF} END{print int(s*p/1048576)}')"
else echo "cpu $(nproc)"; echo "load $(cut -d' ' -f1 /proc/loadavg)"; echo "mem $(awk '/MemTotal/{t=$2}/MemAvailable/{a=$2}END{print int(t/1024), int(a/1024)}' /proc/meminfo)"; t=$(cat /sys/class/thermal/thermal_zone*/temp | sort -n | tail -1); [ -n "$t" ] && echo "temp $((t/1000))"; fi
echo "disk $(df -Pk "$HOME" | awk 'NR==2{print int($2/1048576), int($4/1048576)}')"
echo "up $(uptime | sed 's/.*up *//; s/, *[0-9]* user.*//')"
# Optional, read-only NVIDIA telemetry. Never install a driver or require a GPU.
if command -v nvidia-smi >/dev/null 2>&1 && command -v timeout >/dev/null 2>&1; then
    timeout 5s nvidia-smi --query-gpu=index,memory.total,memory.used,temperature.gpu,utilization.gpu --format=csv,noheader,nounits 2>/dev/null | awk 'NR<=16 {print "gpu " $0}'
fi"#;

fn hw(o: &str) -> serde_json::Value {
    let mut v = serde_json::json!({"t": now()});
    let mut gpus = Vec::new();
    let mut gpu_ids = std::collections::HashSet::new();
    let mut numeric_keys = std::collections::HashSet::new();
    for l in o.lines() {
        let (k, x) = l.split_once(' ').unwrap_or((l, ""));
        if k == "gpu" {
            if let Some(gpu) = gpu_sample(x) {
                if gpu_ids.insert(gpu["index"].as_u64().unwrap_or(u64::MAX)) {
                    gpus.push(gpu);
                }
            }
            continue;
        }
        if matches!(k, "os" | "up") {
            v[k] = serde_json::json!(x.trim());
            continue;
        }
        if matches!(k, "cpu" | "load" | "temp" | "mem" | "disk") && !numeric_keys.insert(k) {
            return serde_json::json!({"t":null});
        }
        let Ok(ns) = x
            .split_whitespace()
            .map(str::parse::<f64>)
            .collect::<Result<Vec<_>, _>>()
        else {
            continue;
        };
        if !ns.iter().all(|n| n.is_finite()) {
            continue;
        }
        match k {
            "cpu" | "load" | "temp" if ns.len() == 1 => v[k] = serde_json::json!(ns[0]),
            "mem" | "disk" if ns.len() == 2 => v[k] = serde_json::json!(ns),
            _ => {}
        }
    }
    if !gpus.is_empty() {
        v["gpu"] = serde_json::json!(gpus);
    }
    v
}

fn gpu_sample(line: &str) -> Option<serde_json::Value> {
    let fields = line.split(',').map(str::trim).collect::<Vec<_>>();
    if fields.len() != 5 {
        return None;
    }
    let index = fields[0].parse::<u64>().ok()?;
    if index > 255 {
        return None;
    }
    let total = fields[1].parse::<u64>().ok().filter(|v| *v > 0);
    let used = fields[2].parse::<u64>().ok();
    let memory = total.zip(used).filter(|(t, u)| u <= t);
    let temp = fields[3]
        .parse::<f64>()
        .ok()
        .filter(|v| (0.0..=130.0).contains(v));
    let util = fields[4]
        .parse::<f64>()
        .ok()
        .filter(|v| (0.0..=100.0).contains(v));
    if memory.is_none() && temp.is_none() && util.is_none() {
        return None;
    }
    Some(
        serde_json::json!({"index":index,"vram_total_mib":memory.map(|(t,_)|t),
        "vram_used_mib":memory.map(|(_,u)|u),"temperature_c":temp,"utilization_percent":util}),
    )
}

static FAIL: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<String, u32>>> =
    std::sync::LazyLock::new(Default::default);

const FRESH_MS: i64 = 20_000;

static NEXT_PROBE: AtomicU64 = AtomicU64::new(1);
#[derive(Default)]
struct ProbeBook {
    pending: HashMap<String, u64>,
    checked: HashMap<String, i64>,
}

impl ProbeBook {
    fn begin(&mut self, key: &str, ticket: u64) {
        self.pending.insert(key.to_string(), ticket);
    }

    fn publish(&mut self, key: &str, ticket: u64, at: i64) -> bool {
        if self.pending.get(key) != Some(&ticket) {
            return false;
        }
        self.pending.remove(key);
        self.checked.insert(key.to_string(), at);
        true
    }

    fn invalidate(&mut self, key: &str) {
        self.pending.remove(key);
        self.checked.remove(key);
    }

    fn fresh(&self, key: &str, at: i64) -> bool {
        !self.pending.contains_key(key)
            && self
                .checked
                .get(key)
                .and_then(|last| at.checked_sub(*last))
                .is_some_and(|age| (0..=FRESH_MS).contains(&age))
    }
}

static PROBES: std::sync::LazyLock<std::sync::Mutex<ProbeBook>> =
    std::sync::LazyLock::new(Default::default);

// An in-flight check owns its key until publication, cancellation or down.
// Dropping a cancelled future must not leave the key permanently pending.
struct ProbeLease {
    key: String,
    ticket: u64,
}

impl Drop for ProbeLease {
    fn drop(&mut self) {
        let mut probes = PROBES.lock().unwrap();
        if probes.pending.get(&self.key) == Some(&self.ticket) {
            probes.invalidate(&self.key);
        }
    }
}

fn try_begin_probe(key: &str) -> Option<ProbeLease> {
    let mut probes = PROBES.lock().unwrap();
    if probes.pending.contains_key(key) {
        return None;
    }
    let ticket = NEXT_PROBE.fetch_add(1, Ordering::Relaxed);
    probes.begin(key, ticket);
    Some(ProbeLease {
        key: key.to_string(),
        ticket,
    })
}

#[cfg(test)]
fn begin_probe(key: &str) -> u64 {
    let mut probes = PROBES.lock().unwrap();
    let ticket = NEXT_PROBE.fetch_add(1, Ordering::Relaxed);
    probes.begin(key, ticket);
    ticket
}

#[cfg(test)]
fn fresh(key: &str) -> bool {
    PROBES.lock().unwrap().fresh(key, now())
}

async fn ck(a: &Ax, k: &str) -> (bool, Option<serde_json::Value>) {
    match k {
        "gh" => (
            gh(&["api", "rate_limit", "--jq", ".rate.remaining"], 30)
                .await
                .is_ok(),
            None,
        ),
        "an" if crate::routing::enabled(a) => (true, None),
        "an" => (
            a.hc.get("https://api.anthropic.com/")
                .timeout(std::time::Duration::from_secs(15))
                .send()
                .await
                .is_ok(),
            None,
        ),
        h => match ho(a, h) {
            Some(x) => {
                let dkcheck = format!(
                    "docker inspect -f '{{{{.State.Status}}}}' {} | grep -qx running",
                    crate::sh::ct()
                );
                let o = hraw(
                    &x,
                    &format!(
                        "{{ {HW}; }} 2>/dev/null; {}",
                        if x.dk { dkcheck.as_str() } else { "true" }
                    ),
                    45,
                )
                .await;
                (o.c == 0, (o.c == 0).then(|| hw(&o.o)))
            }
            None => (false, None),
        },
    }
}

pub async fn probe(a: &Ax, ks: &[String]) {
    probe_with(a, ks, |key| async move { ck(a, &key).await }).await;
}

async fn probe_with<F, Fut>(a: &Ax, ks: &[String], check: F)
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = (bool, Option<serde_json::Value>)>,
{
    // Do not supersede an already running check. Independent keys still
    // proceed, and cancelled leases release only their own generation.
    futures::future::join_all(ks.iter().filter_map(|key| {
        let lease = try_begin_probe(key)?;
        let check = check(key.clone());
        Some(async move {
            let result = check.await;
            publish_probe_results(
                a,
                std::slice::from_ref(key),
                vec![lease.ticket],
                vec![result],
            );
            drop(lease);
        })
    }))
    .await;
}

fn publish_probe_results(
    a: &Ax,
    ks: &[String],
    tickets: Vec<u64>,
    v: Vec<(bool, Option<serde_json::Value>)>,
) -> bool {
    let mut recovered = false;
    let mut l = a.lv.lock().unwrap();
    let mut probes = PROBES.lock().unwrap();
    let mut f = FAIL.lock().unwrap();
    for ((k, ticket), (ok, sample)) in ks.iter().zip(tickets).zip(v) {
        if !probes.publish(k, ticket, now()) {
            continue;
        }
        // A failed check may be debounced for the UI, but must never
        // provide fresh positive evidence to the admission gates.
        if !ok {
            probes.checked.remove(k);
        }
        if let Some(sample) = sample {
            l.hst.insert(k.clone(), sample);
        }
        let n = if ok {
            0
        } else {
            f.get(k).copied().unwrap_or(0).saturating_add(1)
        };
        f.insert(k.clone(), n);
        if !ok {
            l.hst.remove(k);
        }
        if l.o.net.insert(k.clone(), n < 2) == Some(false) && n == 0 {
            recovered = true;
            if k != "gh" && k != "an" {
                let (a2, id) = (a.clone(), k.clone());
                tokio::spawn(async move { crate::sh::orph(&a2, &id).await });
            }
        }
    }
    l.o.off = !*l.o.net.get("gh").unwrap_or(&true) || !*l.o.net.get("an").unwrap_or(&true);
    drop(f);
    drop(probes);
    drop(l);
    // A verified recovery is a scheduling hint, not an admission grant.
    // Never wake on stale results or ordinary healthy telemetry refreshes.
    if recovered {
        crate::app::schedule_wake();
    }
    recovered
}

pub fn down(a: &Ax, k: &str) {
    let mut l = a.lv.lock().unwrap();
    PROBES.lock().unwrap().invalidate(k);
    FAIL.lock().unwrap().insert(k.to_string(), 2);
    l.hst.remove(k);
    l.o.net.insert(k.to_string(), false);
}

fn all_keys(a: &Ax) -> Vec<String> {
    let mut ks: Vec<String> = vec!["gh".into(), "an".into()];
    ks.extend(hosts(a).into_iter().filter(|h| h.on).map(|h| h.id));
    ks
}

fn missing_snapshot(a: &Ax, keys: &[String]) -> (Vec<String>, bool) {
    // Match the publication/down lock order. Read availability and its
    // freshness together, rather than combining two different generations.
    let live = a.lv.lock().unwrap();
    let probes = PROBES.lock().unwrap();
    let at = now();
    let missing: Vec<String> = keys
        .iter()
        .filter(|key| !probes.fresh(key, at) || live.o.net.get(*key) != Some(&true))
        .cloned()
        .collect();
    // Only retry immediately when every missing key has an expired success.
    // Failed, pending, unknown and future-dated observations still defer.
    let expired_only = !missing.is_empty()
        && missing.iter().all(|key| {
            live.o.net.get(key) == Some(&true)
                && !probes.pending.contains_key(key)
                && probes
                    .checked
                    .get(key)
                    .and_then(|last| at.checked_sub(*last))
                    .is_some_and(|age| age > FRESH_MS)
        });
    (missing, expired_only)
}

fn missing_keys(a: &Ax, keys: &[String]) -> Vec<String> {
    missing_snapshot(a, keys).0
}

async fn refresh_missing_with<F, Fut>(a: &Ax, keys: &[String], probe_keys: F) -> Vec<String>
where
    F: Fn(Vec<String>) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let mut missing = missing_keys(a, keys);
    // A slow check may outlive the freshness of a faster one. Allow two
    // immediate selective refreshes before applying ordinary backoff.
    // The bound prevents an endless loop when no fresh overlap is possible.
    for _ in 0..3 {
        if missing.is_empty() {
            break;
        }
        probe_keys(missing).await;
        let (remaining, expired_only) = missing_snapshot(a, keys);
        missing = remaining;
        if !expired_only {
            break;
        }
    }
    missing
}

/// Single availability check for an explicitly restartable phase boundary.
/// Unlike need(), this never occupies a lane through exponential sleep.
pub async fn need_once(a: &Ax, ks: &[&str]) -> R<()> {
    need_once_with(a, ks, |keys| async move { probe(a, &keys).await }).await
}

// A restartable job still needs authorization after an in-flight probe.
// Cancellation or revocation takes precedence over its availability result.
pub async fn need_once_checked<C>(a: &Ax, ks: &[&str], check: C) -> R<()>
where
    C: Fn() -> R<()>,
{
    checked_probe(check, need_once(a, ks)).await
}

async fn checked_probe<C, Fut>(check: C, probe: Fut) -> R<()>
where
    C: Fn() -> R<()>,
    Fut: std::future::Future<Output = R<()>>,
{
    check()?;
    let result = probe.await;
    check()?;
    result
}

#[cfg(test)]
async fn need_once_checked_with<F, Fut, C>(a: &Ax, ks: &[&str], probe_keys: F, check: C) -> R<()>
where
    F: Fn(Vec<String>) -> Fut,
    Fut: std::future::Future<Output = ()>,
    C: Fn() -> R<()>,
{
    checked_probe(check, need_once_with(a, ks, probe_keys)).await
}

async fn need_once_with<F, Fut>(a: &Ax, ks: &[&str], probe_keys: F) -> R<()>
where
    F: Fn(Vec<String>) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let keys = ks
        .iter()
        .filter(|k| !k.is_empty())
        .map(|k| k.to_string())
        .collect::<Vec<_>>();
    // An overlapping newer probe owns the decision. Defer conservatively
    // rather than authorizing work with a rejected older result.
    let missing = refresh_missing_with(a, &keys, probe_keys).await;
    if missing.is_empty() {
        return Ok(());
    }
    for k in &missing {
        if k != "gh" && k != "an" && crate::sh::ho(a, k).map(|h| !h.on).unwrap_or(true) {
            return Err(X::Back(format!("{k} left the office")));
        }
    }
    Err(X::Defer(format!(
        "network unavailable: {}",
        missing.join(", ")
    )))
}

pub async fn need(a: &Ax, w: &str, ks: &[&str]) -> R<()> {
    need_with(a, w, ks, |keys| async move { probe(a, &keys).await }, sl).await
}

async fn need_with<F, Fut, W, Wait>(a: &Ax, w: &str, ks: &[&str], probe_keys: F, wait: W) -> R<()>
where
    F: Fn(Vec<String>) -> Fut,
    Fut: std::future::Future<Output = ()>,
    W: Fn(u64) -> Wait,
    Wait: std::future::Future<Output = ()>,
{
    need_checked_with(
        a,
        w,
        ks,
        probe_keys,
        || Ok(()),
        |ms| {
            let pending = wait(ms);
            async move {
                pending.await;
                Ok(())
            }
        },
    )
    .await
}

async fn need_checked_with<F, Fut, C, W, Wait>(
    a: &Ax,
    w: &str,
    ks: &[&str],
    probe_keys: F,
    check: C,
    wait: W,
) -> R<()>
where
    F: Fn(Vec<String>) -> Fut,
    Fut: std::future::Future<Output = ()>,
    C: Fn() -> R<()>,
    W: Fn(u64) -> Wait,
    Wait: std::future::Future<Output = R<()>>,
{
    let mut b = 30_000u64;
    let ks: Vec<String> = ks
        .iter()
        .filter(|k| !k.is_empty())
        .map(|k| k.to_string())
        .collect();
    loop {
        check()?;
        let miss = refresh_missing_with(a, &ks, &probe_keys).await;
        check()?;
        if miss.is_empty() {
            return Ok(());
        }
        for k in &miss {
            if k != "gh" && k != "an" && crate::sh::ho(a, k).map(|h| !h.on).unwrap_or(true) {
                return Err(X::Back(format!("{k} left the office")));
            }
        }
        a.say(
            w,
            &format!(
                "offline: {} unreachable, retry in {} s",
                miss.join(", "),
                b / 1000
            ),
            None,
        );
        wait(b).await?;
        b = (b * 2).min(300_000);
    }
}

pub async fn watch(a: Ax) {
    loop {
        // Periodic refresh must not invalidate still-fresh evidence merely
        // because another key needs attention or the polling cadence is fast.
        let missing = missing_keys(&a, &all_keys(&a));
        if !missing.is_empty() {
            probe(&a, &missing).await;
        }
        sl(60_000).await;
    }
}

#[cfg(test)]
mod gpu_telemetry_tests {
    use super::*;

    #[test]
    fn worker_down_invalidates_only_its_telemetry() {
        let a = std::sync::Arc::new(crate::app::App::new(
            crate::db::Db::mem(),
            std::env::temp_dir(),
            47300,
            "apollo-office".into(),
        ));
        let host = "fixture-telemetry-down";
        let other = "fixture-telemetry-other";
        {
            let mut live = a.lv.lock().unwrap();
            live.hst.insert(host.into(), hw("cpu 8"));
            live.hst.insert(other.into(), hw("cpu 4"));
        }
        let old = begin_probe(host);
        let latest = begin_probe(host);
        assert_ne!(old, latest);
        assert_eq!(PROBES.lock().unwrap().pending.get(host), Some(&latest));
        down(&a, host);
        assert!(!PROBES.lock().unwrap().pending.contains_key(host));
        assert!(!fresh(host));
        let live = a.lv.lock().unwrap();
        assert!(!live.hst.contains_key(host));
        assert!(live.hst.contains_key(other));
        assert_eq!(live.o.net.get(host), Some(&false));
        drop(live);
        FAIL.lock().unwrap().remove(host);
    }

    #[test]
    fn stale_probe_cannot_refresh_its_key_or_another_worker() {
        let mut book = ProbeBook::default();
        book.begin("a", 1);
        book.begin("a", 2);
        assert!(book.publish("a", 2, 1_000));
        assert!(book.fresh("a", 20_000));
        assert!(!book.publish("a", 1, 20_000));
        assert!(!book.fresh("a", 21_001));
        book.begin("b", 3);
        assert!(book.publish("b", 3, 21_001));
        assert!(book.fresh("b", 21_001));
        assert!(!book.fresh("a", 21_001));
        book.begin("a", 4);
        book.begin("a", 5);
        assert!(!book.publish("a", 4, 22_000));
        assert!(!book.fresh("a", 22_000));
        assert!(book.publish("a", 5, 22_001));
        assert!(book.fresh("a", 22_001));
        assert!(!book.fresh("a", 22_000));
        book.invalidate("a");
        assert!(!book.fresh("a", 22_001));
        assert!(book.fresh("b", 22_001));
    }

    #[test]
    fn stale_probe_cannot_publish_after_newer_result_or_down() {
        let a = std::sync::Arc::new(crate::app::App::new(
            crate::db::Db::mem(),
            std::env::temp_dir(),
            47300,
            "apollo-office".into(),
        ));
        let host = "fixture-probe-publication";
        let keys = [host.to_string()];
        let older = begin_probe(host);
        let newer = begin_probe(host);
        let sample = hw("cpu 8");
        publish_probe_results(&a, &keys, vec![newer], vec![(true, Some(sample.clone()))]);
        publish_probe_results(&a, &keys, vec![older], vec![(false, None)]);
        {
            let live = a.lv.lock().unwrap();
            assert_eq!(live.hst.get(host), Some(&sample));
            assert_eq!(live.o.net.get(host), Some(&true));
            assert_eq!(FAIL.lock().unwrap().get(host), Some(&0));
        }
        let late = begin_probe(host);
        down(&a, host);
        publish_probe_results(&a, &keys, vec![late], vec![(true, Some(hw("cpu 64")))]);
        {
            let live = a.lv.lock().unwrap();
            assert!(!live.hst.contains_key(host));
            assert_eq!(live.o.net.get(host), Some(&false));
            assert_eq!(FAIL.lock().unwrap().get(host), Some(&2));
        }
        assert!(!fresh(host));
        PROBES.lock().unwrap().invalidate(host);
        FAIL.lock().unwrap().remove(host);
    }

    #[tokio::test]
    async fn fresh_recovery_notifies_scheduler_without_rewriting_retry_deadline() {
        let db = crate::db::Db::mem();
        let a = std::sync::Arc::new(crate::app::App::new(
            db,
            std::env::temp_dir(),
            47300,
            "apollo-office".into(),
        ));
        let host = "fixture-probe-recovery-wake";
        let keys = [host.to_string()];
        let id = a.db.jnew(
            "o/r",
            1,
            "fix",
            "waiting",
            "",
            "ready",
            "",
            serde_json::json!({}),
            None,
            0.0,
        );
        let deadline = now() + 120_000;
        a.db.run(
            "insert into job_schedule(job,retry_after,retry_reason) values(?,?,'offline')",
            crate::pa![id, deadline],
        );
        down(&a, host);
        let stale = begin_probe(host);
        let current = begin_probe(host);
        assert!(!publish_probe_results(
            &a,
            &keys,
            vec![stale],
            vec![(true, None)]
        ));
        assert!(!a.net(host));
        let wake = crate::app::SCHEDULE_WAKE.notified();
        tokio::pin!(wake);
        wake.as_mut().enable();
        assert!(publish_probe_results(
            &a,
            &keys,
            vec![current],
            vec![(true, None)]
        ));
        tokio::time::timeout(std::time::Duration::from_secs(3), wake)
            .await
            .unwrap();
        assert!(a.net(host));
        let refresh = begin_probe(host);
        assert!(!publish_probe_results(
            &a,
            &keys,
            vec![refresh],
            vec![(true, None)]
        ));
        assert_eq!(
            a.db
                .try_n(
                    "select retry_after from job_schedule where job=?",
                    crate::pa![id]
                )
                .unwrap(),
            deadline
        );
        assert!(!a.db.schedule_eligible(id, "o/r", now()).unwrap());
        PROBES.lock().unwrap().invalidate(host);
        FAIL.lock().unwrap().remove(host);
    }

    #[test]
    fn overlapping_leases_do_not_supersede_or_leak_pending_keys() {
        let key = "fixture-probe-lease";
        let first = try_begin_probe(key).unwrap();
        assert!(try_begin_probe(key).is_none());
        assert!(!fresh(key));
        drop(first);
        assert!(!PROBES.lock().unwrap().pending.contains_key(key));
        assert!(!fresh(key));

        let old = try_begin_probe(key).unwrap();
        PROBES.lock().unwrap().invalidate(key);
        let new = try_begin_probe(key).unwrap();
        drop(old);
        assert_eq!(PROBES.lock().unwrap().pending.get(key), Some(&new.ticket));
        drop(new);
        assert!(!PROBES.lock().unwrap().pending.contains_key(key));
    }

    #[tokio::test]
    async fn overlapping_probe_does_not_start_a_duplicate_check() {
        let a = std::sync::Arc::new(crate::app::App::new(
            crate::db::Db::mem(),
            std::env::temp_dir(),
            47300,
            "apollo-office".into(),
        ));
        let key = "fixture-probe-single-flight";
        let keys = [key.to_string()];
        let release = tokio::sync::Notify::new();
        let work = probe_with(&a, &keys, |_| async {
            release.notified().await;
            (true, Some(hw("cpu 8")))
        });
        tokio::pin!(work);
        assert!(futures::poll!(work.as_mut()).is_pending());
        probe_with(&a, &keys, |_| async {
            panic!("duplicate check started");
        })
        .await;
        assert!(!fresh(key));
        release.notify_one();
        work.await;
        assert!(fresh(key));
        PROBES.lock().unwrap().invalidate(key);
        FAIL.lock().unwrap().remove(key);
    }

    #[tokio::test]
    async fn completed_probe_publishes_while_another_key_is_pending() {
        let a = std::sync::Arc::new(crate::app::App::new(
            crate::db::Db::mem(),
            std::env::temp_dir(),
            47300,
            "apollo-office".into(),
        ));
        let fast = "fixture-independent-fast";
        let slow = "fixture-independent-slow";
        let keys = [fast.to_string(), slow.to_string()];
        let release = tokio::sync::Notify::new();
        let release_ref = &release;
        let work = probe_with(&a, &keys, |key| async move {
            if key == slow {
                release_ref.notified().await;
            }
            (true, Some(hw("cpu 8")))
        });
        tokio::pin!(work);
        assert!(futures::poll!(work.as_mut()).is_pending());
        assert!(fresh(fast));
        assert!(!fresh(slow));
        assert_eq!(a.lv.lock().unwrap().hst[fast]["cpu"], 8.0);
        assert!(!a.lv.lock().unwrap().hst.contains_key(slow));

        // A later invalidation must still fence a pending successful check.
        down(&a, slow);
        release.notify_one();
        work.await;
        assert!(fresh(fast));
        assert!(!fresh(slow));
        assert!(!a.lv.lock().unwrap().hst.contains_key(slow));
        for key in [fast, slow] {
            PROBES.lock().unwrap().invalidate(key);
            FAIL.lock().unwrap().remove(key);
        }
    }

    #[tokio::test]
    async fn need_once_refreshes_only_missing_keys() {
        let a = std::sync::Arc::new(crate::app::App::new(
            crate::db::Db::mem(),
            std::env::temp_dir(),
            47300,
            "apollo-office".into(),
        ));
        let healthy = "fixture-selective-healthy";
        let missing = "fixture-selective-missing";
        let keys = [healthy.to_string()];
        let ticket = begin_probe(healthy);
        publish_probe_results(&a, &keys, vec![ticket], vec![(true, Some(hw("cpu 8")))]);
        let a_ref = &a;
        let result = need_once_with(&a, &[healthy, missing], |keys| async move {
            assert_eq!(keys, vec![missing.to_string()]);
            let ticket = begin_probe(missing);
            publish_probe_results(a_ref, &keys, vec![ticket], vec![(true, Some(hw("cpu 4")))]);
        })
        .await;
        assert!(result.is_ok());
        assert_eq!(a.lv.lock().unwrap().hst[healthy]["cpu"], 8.0);
        for key in [healthy, missing] {
            PROBES.lock().unwrap().invalidate(key);
            FAIL.lock().unwrap().remove(key);
        }
    }

    #[tokio::test]
    async fn need_refreshes_expired_success_before_backoff() {
        let a = std::sync::Arc::new(crate::app::App::new(
            crate::db::Db::mem(),
            std::env::temp_dir(),
            47300,
            "apollo-office".into(),
        ));
        let fast = "fixture-expiry-fast";
        let slow = "fixture-expiry-slow";
        let rounds = std::cell::Cell::new(0);
        let rounds_ref = &rounds;
        let a_ref = &a;
        let check = |keys: Vec<String>| async move {
            let round = rounds_ref.get();
            rounds_ref.set(round + 1);
            if round == 0 {
                assert_eq!(keys, vec![fast.to_string(), slow.to_string()]);
                let ticket = begin_probe(fast);
                let fast_keys = [fast.to_string()];
                publish_probe_results(a_ref, &fast_keys, vec![ticket], vec![(true, None)]);
                // Simulate completions at 1s and 25s without real sleeps.
                PROBES
                    .lock()
                    .unwrap()
                    .checked
                    .insert(fast.to_string(), now() - 24_000);
                let ticket = begin_probe(slow);
                let slow_keys = [slow.to_string()];
                publish_probe_results(a_ref, &slow_keys, vec![ticket], vec![(true, None)]);
            } else {
                assert_eq!(round, 1);
                assert_eq!(keys, vec![fast.to_string()]);
                let ticket = begin_probe(fast);
                publish_probe_results(a_ref, &keys, vec![ticket], vec![(true, None)]);
            }
        };
        let result = need_with(&a, "watcher", &[fast, slow], check, |_| async {
            panic!("expired positive evidence must be refreshed before backoff");
        })
        .await;
        assert!(result.is_ok());
        assert_eq!(rounds.get(), 2);
        for key in [fast, slow] {
            PROBES.lock().unwrap().invalidate(key);
            FAIL.lock().unwrap().remove(key);
        }
    }

    #[tokio::test]
    async fn checked_network_wait_stops_on_cancel_before_another_probe() {
        let a = std::sync::Arc::new(crate::app::App::new(
            crate::db::Db::mem(),
            std::env::temp_dir(),
            47300,
            "apollo-office".into(),
        ));
        let host = "fixture-cancel-network";
        a.db.run(
            "insert into hs(id,on_) values(?,1)",
            crate::pa![host.to_string()],
        );
        let checks = std::cell::Cell::new(0);
        let cancelled = std::cell::Cell::new(false);
        let result = need_checked_with(
            &a,
            "repro",
            &[host],
            |_| {
                checks.set(checks.get() + 1);
                std::future::ready(())
            },
            || {
                if cancelled.get() {
                    Err(X::Drop("cancelled".into()))
                } else {
                    Ok(())
                }
            },
            |ms| {
                assert_eq!(ms, 30_000);
                cancelled.set(true);
                std::future::ready(Ok(()))
            },
        )
        .await;
        assert!(matches!(result, Err(X::Drop(_))));
        assert_eq!(checks.get(), 1);
    }

    #[tokio::test]
    async fn need_waits_for_pending_generation_before_authorizing() {
        let a = std::sync::Arc::new(crate::app::App::new(
            crate::db::Db::mem(),
            std::env::temp_dir(),
            47300,
            "apollo-office".into(),
        ));
        let host = "fixture-need-pending";
        a.db.run(
            "insert into hs(id,on_) values(?,1)",
            crate::pa![host.to_string()],
        );
        let lease = try_begin_probe(host).unwrap();
        let waits = std::cell::Cell::new(0);
        let a_ref = &a;
        let check = |keys: Vec<String>| async move {
            assert_eq!(keys, vec![host.to_string()]);
            probe_with(a_ref, &keys, |_| async {
                panic!("pending generation must not be superseded");
            })
            .await;
        };
        let wait = |ms| {
            assert_eq!(ms, 30_000);
            assert_eq!(waits.get(), 0);
            assert!(!fresh(host));
            waits.set(1);
            let keys = [host.to_string()];
            publish_probe_results(&a, &keys, vec![lease.ticket], vec![(true, None)]);
            std::future::ready(())
        };
        let result = need_with(&a, "watcher", &[host], check, wait).await;
        assert!(result.is_ok());
        assert_eq!(waits.get(), 1);
        assert!(fresh(host));
        drop(lease);
        PROBES.lock().unwrap().invalidate(host);
        FAIL.lock().unwrap().remove(host);
    }

    #[tokio::test]
    async fn immediate_refresh_is_bounded_when_success_never_stays_fresh() {
        let a = std::sync::Arc::new(crate::app::App::new(
            crate::db::Db::mem(),
            std::env::temp_dir(),
            47300,
            "apollo-office".into(),
        ));
        let host = "fixture-expiry-bounded";
        a.db.run(
            "insert into hs(id,on_) values(?,1)",
            crate::pa![host.to_string()],
        );
        let rounds = std::cell::Cell::new(0);
        let rounds_ref = &rounds;
        let a_ref = &a;
        let result = need_once_with(&a, &[host], |keys| async move {
            rounds_ref.set(rounds_ref.get() + 1);
            assert_eq!(keys, vec![host.to_string()]);
            let ticket = begin_probe(host);
            publish_probe_results(a_ref, &keys, vec![ticket], vec![(true, None)]);
            PROBES
                .lock()
                .unwrap()
                .checked
                .insert(host.to_string(), now() - FRESH_MS - 1);
        })
        .await;
        assert!(matches!(result, Err(X::Defer(_))));
        assert_eq!(rounds.get(), 3);
        PROBES.lock().unwrap().invalidate(host);
        FAIL.lock().unwrap().remove(host);
    }

    #[test]
    fn freshness_requires_explicit_positive_availability() {
        let a = std::sync::Arc::new(crate::app::App::new(
            crate::db::Db::mem(),
            std::env::temp_dir(),
            47300,
            "apollo-office".into(),
        ));
        let key = "fixture-probe-explicit-availability";
        let keys = [key.to_string()];
        let ticket = begin_probe(key);
        publish_probe_results(&a, &keys, vec![ticket], vec![(true, None)]);
        assert!(missing_keys(&a, &keys).is_empty());

        a.lv.lock().unwrap().o.net.remove(key);
        assert!(fresh(key));
        assert_eq!(missing_keys(&a, &keys), keys.to_vec());

        PROBES.lock().unwrap().invalidate(key);
        FAIL.lock().unwrap().remove(key);
    }

    #[tokio::test]
    async fn first_probe_failure_cannot_authorize_work() {
        let a = std::sync::Arc::new(crate::app::App::new(
            crate::db::Db::mem(),
            std::env::temp_dir(),
            47300,
            "apollo-office".into(),
        ));
        let host = "fixture-probe-first-failure";
        a.db.run(
            "insert into hs(id,on_) values(?,1)",
            crate::pa![host.to_string()],
        );
        let a_ref = &a;
        let result = need_once_with(&a, &[host], |keys| async move {
            let ticket = begin_probe(host);
            publish_probe_results(a_ref, &keys, vec![ticket], vec![(false, None)]);
        })
        .await;
        assert!(matches!(result, Err(X::Defer(_))));
        assert!(!fresh(host));
        assert_eq!(a.lv.lock().unwrap().o.net.get(host), Some(&true));

        let result = need_once_with(&a, &[host], |keys| async move {
            let ticket = begin_probe(host);
            publish_probe_results(a_ref, &keys, vec![ticket], vec![(true, None)]);
        })
        .await;
        assert!(result.is_ok());
        assert!(fresh(host));
        PROBES.lock().unwrap().invalidate(host);
        FAIL.lock().unwrap().remove(host);
    }

    #[tokio::test]
    async fn restartable_probe_rechecks_authorization_before_and_after_io() {
        let a = std::sync::Arc::new(crate::app::App::new(
            crate::db::Db::mem(),
            std::env::temp_dir(),
            47300,
            "apollo-office".into(),
        ));
        let host = "fixture-restartable-authorization";
        a.db.run(
            "insert into hs(id,on_) values(?,1)",
            crate::pa![host.to_string()],
        );
        let cancelled = std::cell::Cell::new(true);
        let calls = std::cell::Cell::new(0);
        let check = || {
            if cancelled.get() {
                Err(X::Drop("cancelled".into()))
            } else {
                Ok(())
            }
        };
        let result = need_once_checked_with(
            &a,
            &[host],
            |_| {
                calls.set(calls.get() + 1);
                std::future::ready(())
            },
            check,
        )
        .await;
        assert!(matches!(result, Err(X::Drop(_))));
        assert_eq!(calls.get(), 0);

        for available in [true, false] {
            cancelled.set(false);
            PROBES.lock().unwrap().invalidate(host);
            let result = need_once_checked_with(
                &a,
                &[host],
                |keys| {
                    let ticket = begin_probe(host);
                    publish_probe_results(&a, &keys, vec![ticket], vec![(available, None)]);
                    cancelled.set(true);
                    calls.set(calls.get() + 1);
                    std::future::ready(())
                },
                check,
            )
            .await;
            assert!(matches!(result, Err(X::Drop(_))));
        }
        assert_eq!(calls.get(), 2);

        cancelled.set(false);
        let result = need_once_checked_with(
            &a,
            &[host],
            |keys| {
                let ticket = begin_probe(host);
                publish_probe_results(&a, &keys, vec![ticket], vec![(true, None)]);
                std::future::ready(())
            },
            check,
        )
        .await;
        assert!(result.is_ok());
        PROBES.lock().unwrap().invalidate(host);
        FAIL.lock().unwrap().remove(host);
    }

    #[tokio::test]
    async fn need_once_defers_until_newer_probe_publishes() {
        let a = std::sync::Arc::new(crate::app::App::new(
            crate::db::Db::mem(),
            std::env::temp_dir(),
            47300,
            "apollo-office".into(),
        ));
        let host = "fixture-overlapping-probe";
        a.db.run(
            "insert into hs(id,on_) values(?,1)",
            crate::pa![host.to_string()],
        );
        let newer = std::cell::Cell::new(0);
        let a_ref = &a;
        let newer_ref = &newer;
        let result = need_once_with(&a, &[host], |keys| async move {
            let older = begin_probe(host);
            newer_ref.set(begin_probe(host));
            publish_probe_results(a_ref, &keys, vec![older], vec![(true, Some(hw("cpu 8")))]);
        })
        .await;
        assert!(matches!(result, Err(X::Defer(_))));
        assert_eq!(PROBES.lock().unwrap().pending.get(host), Some(&newer.get()));
        assert!(!fresh(host));
        let keys = [host.to_string()];
        publish_probe_results(
            &a,
            &keys,
            vec![newer.get()],
            vec![(true, Some(hw("cpu 16")))],
        );
        assert!(need_once(&a, &[host]).await.is_ok());
        assert_eq!(a.lv.lock().unwrap().hst[host]["cpu"], 16.0);
        PROBES.lock().unwrap().invalidate(host);
        FAIL.lock().unwrap().remove(host);
    }

    #[test]
    fn duplicate_numeric_samples_are_unavailable() {
        for sample in [
            "cpu 8\ncpu 64",
            "mem 16000 100\nmem 16000 8000",
            "temp invalid\ntemp 50",
            "temp 50\ntemp invalid",
            "load 1\nload 2",
            "disk 100 20\ndisk 100 90",
        ] {
            assert!(hw(sample)["t"].is_null());
        }
        assert!(hw("cpu 8\nload 1\nmem 16000 8000")["t"].is_i64());
    }

    #[test]
    fn malformed_numeric_samples_are_not_reinterpreted() {
        let v = hw("cpu 8 bad\nload NaN\ntemp 50 90\nmem 16000 invalid 8000\ndisk inf 100");
        for key in ["cpu", "load", "temp", "mem", "disk"] {
            assert!(v[key].is_null());
        }
        let valid = hw("cpu 8\nload 1.5\nmem 16000 8000");
        assert_eq!(valid["cpu"], 8.0);
        assert_eq!(valid["load"], 1.5);
        assert_eq!(valid["mem"][1], 8000.0);
    }

    #[test]
    fn gpu_metrics_are_optional_bounded_and_per_device() {
        let v = hw("cpu 8\ngpu 0,8192,1024,55,23\ngpu 1,16384,8192,N/A,99\ngpu 0,8192,4096,70,100");
        let gpu = v["gpu"].as_array().unwrap();
        assert_eq!(gpu.len(), 2);
        assert_eq!(gpu[0]["vram_used_mib"], 1024);
        assert_eq!(gpu[1]["temperature_c"], serde_json::Value::Null);
        assert_eq!(gpu[1]["vram_total_mib"], 16384);
        assert!(hw("cpu 8\ngpu 0,N/A,N/A,N/A,N/A")["gpu"].is_null());
        let invalid = gpu_sample("0,1024,2048,999,101");
        assert!(invalid.is_none());
        assert!(gpu_sample("no GPU").is_none());
    }
}
