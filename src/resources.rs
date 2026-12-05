//! Opt-in limits on new work, never termination of existing jobs.
use crate::app::App;
use serde_json::{json, Value};

pub const PROFILES: [&str; 5] = ["manual", "economic", "balanced", "performance", "night"];

fn profile(settings: &Value) -> &str {
    settings["resource_profile"]
        .as_str()
        .filter(|p| PROFILES.contains(p))
        .unwrap_or("manual")
}

fn telemetry_fresh(telemetry: &Value, at: i64) -> bool {
    telemetry["t"]
        .as_i64()
        .is_some_and(|t| t > 0 && t <= at && at.saturating_sub(t) <= 180_000)
}

fn capacity(profile: &str, configured: i64, telemetry: &Value, at: i64) -> (i64, &'static str) {
    let configured = configured.max(0);
    let nominal = match profile {
        "economic" => configured / 2 + configured % 2,
        "night" => configured.min(1),
        _ => configured,
    };
    if profile == "manual" {
        return (nominal, "manual");
    }
    if !telemetry_fresh(telemetry, at) {
        return (nominal.min(1), "telemetry_unavailable");
    }
    let memory = telemetry["mem"].as_array().and_then(|values| {
        if values.len() != 2 {
            return None;
        }
        let total = values[0].as_f64()?;
        let free = values[1].as_f64()?;
        (total.is_finite() && free.is_finite() && total > 0.0 && free >= 0.0 && free <= total)
            .then_some((total, free))
    });
    let temp = telemetry["temp"]
        .as_f64()
        .filter(|v| (0.0..=130.0).contains(v));
    // Worker probes report filesystem capacity in whole GiB. A zero free
    // sample means less than 1 GiB remains, not necessarily exactly zero.
    let disk = telemetry["disk"].as_array().and_then(|values| {
        if values.len() != 2 {
            return None;
        }
        let total = values[0].as_f64()?;
        let free = values[1].as_f64()?;
        (total.is_finite() && free.is_finite() && total > 0.0 && free >= 0.0 && free <= total)
            .then_some(free)
    });
    if temp.is_some_and(|v| v >= 95.0) || memory.is_some_and(|(t, f)| f < (t * 0.05).max(256.0)) {
        return (0, "critical_pressure");
    }
    if disk.is_some_and(|free| free < 1.0) {
        return (0, "disk_critical");
    }
    if disk.is_some_and(|free| free < 5.0) {
        return (nominal.min(1), "disk_pressure");
    }
    if temp.is_some_and(|v| v >= 85.0) || memory.is_some_and(|(t, f)| f < (t * 0.15).max(768.0)) {
        return (nominal.min(1), "memory_or_temperature");
    }
    let cpu = telemetry["cpu"]
        .as_f64()
        .filter(|v| v.is_finite() && *v > 0.0);
    let load = telemetry["load"]
        .as_f64()
        .filter(|v| v.is_finite() && *v >= 0.0);
    if cpu.zip(load).is_some_and(|(c, l)| l >= c * 1.25) {
        return (nominal.min(1), "cpu_load");
    }
    if memory.is_none() || cpu.is_none() || load.is_none() {
        return (nominal.min(1), "telemetry_incomplete");
    }
    // Optional sensors may be absent on supported hosts. An explicitly
    // malformed observation is different: do not infer full headroom from it.
    if (!telemetry["disk"].is_null() && disk.is_none())
        || (!telemetry["temp"].is_null() && temp.is_none())
    {
        return (nominal.min(1), "telemetry_invalid");
    }
    // Balanced leaves headroom for interactive work before hard pressure.
    // Performance may use the configured ceiling until the shared hard limits.
    if profile == "balanced"
        && (cpu.zip(load).is_some_and(|(c, l)| l >= c * 0.8)
            || memory.is_some_and(|(t, f)| f < t * 0.25)
            || temp.is_some_and(|v| v >= 78.0))
    {
        return (nominal / 2 + nominal % 2, "balanced_headroom");
    }
    (nominal, "profile")
}

pub fn host_capacity(a: &App, host: &str, configured: i64) -> (i64, &'static str) {
    let settings = a.set();
    let p = profile(&settings);
    let telemetry =
        a.lv.lock()
            .unwrap()
            .hst
            .get(host)
            .cloned()
            .unwrap_or(Value::Null);
    capacity(p, configured, &telemetry, crate::db::now())
}

/// Restartable CI may defer under critical pressure. Existing non-restartable
/// work must retain one slot to finish safely without deadlocking its lane.
pub fn ci_capacity(a: &App, host: &str, configured: i64, restartable: bool) -> i64 {
    let configured = configured.clamp(1, 8);
    let (cap, _) = host_capacity(a, host, configured);
    if restartable {
        cap
    } else {
        cap.max(1)
    }
}

pub fn hunter_cap(a: &App, configured: i64) -> i64 {
    hunter_cap_for_profile(profile(&a.set()), configured)
}

fn hunter_cap_for_profile(profile: &str, configured: i64) -> i64 {
    match profile {
        "night" => 0,
        "economic" => configured.min(1),
        _ => configured,
    }
}

/// Reports observed capacity, not a promise that a task will pass every gate.
pub fn status(a: &App) -> Value {
    let settings = a.set();
    let p = profile(&settings);
    let active = a.act.lock().unwrap().clone();
    let ci_active = a.sem.lock().unwrap().clone();
    let telemetry_by_host = a.lv.lock().unwrap().hst.clone();
    let at = crate::db::now();
    let hosts = crate::sh::hosts(a)
        .into_iter()
        .map(|h| {
            let telemetry = telemetry_by_host.get(&h.id).unwrap_or(&Value::Null);
            let (cap, reason) = capacity(p, h.ln, telemetry, at);
            let (ci_cap, _) = capacity(p, h.ci.clamp(1, 8), telemetry, at);
            let running = active
                .iter()
                .filter(|s| s.split_once(' ').is_some_and(|(_, host)| host == h.id))
                .count();
            let fresh = telemetry_fresh(telemetry, at);
            json!({"id":h.id,"enabled":h.on,"configured_lanes":h.ln,
            "effective_lanes":if h.on {cap} else {0},"active":running,"reason":reason,
            "configured_ci":h.ci,"effective_ci":if h.on {ci_cap} else {0},
            "completion_ci_floor":if h.on {ci_cap.max(1)} else {0},
            "active_ci":ci_active.get(&h.id).copied().unwrap_or(0),
            "gpu":if fresh {telemetry["gpu"].clone()} else {Value::Null},
            "telemetry_fresh":fresh})
        })
        .collect::<Vec<_>>();
    json!({"profile":p,"hosts":hosts,"hunter_cap":hunter_cap_for_profile(p,settings["hunters"].as_i64().unwrap_or(2).clamp(0,12))})
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn night_and_pressure_limit_only_new_admissions() {
        let db = crate::db::Db::mem();
        db.run(
            "insert into rp(full,ci) values('o/a','true'),('o/b','true'),('o/c','true')",
            vec![],
        );
        db.run("insert into hs(id,ln,on_) values('local',4,1)", vec![]);
        let a = std::sync::Arc::new(App::new(
            db,
            std::env::temp_dir(),
            1,
            "apollo-office".into(),
        ));
        let first = a.db.jnew(
            "o/a",
            1,
            "fix",
            "one",
            "",
            "ready",
            "",
            json!({}),
            None,
            0.0,
        );
        let second = a.db.jnew(
            "o/b",
            2,
            "fix",
            "two",
            "",
            "ready",
            "",
            json!({}),
            None,
            0.0,
        );
        a.db.ks("set", &json!({"resource_profile":"night","hunters":5}));
        a.lv.lock().unwrap().hst.insert(
            "local".into(),
            json!({"t":crate::db::now(),"cpu":8,"load":0,"mem":[16000,8000],"temp":60}),
        );
        assert_eq!(hunter_cap(&a, 5), 0);
        assert!(crate::pipe::admit(&a, "o/a", "local", first));
        assert!(!crate::pipe::admit(&a, "o/b", "local", second));
        a.db.ks("set", &json!({"resource_profile":"performance"}));
        assert!(crate::pipe::admit(&a, "o/b", "local", second));
        a.lv.lock().unwrap().hst.get_mut("local").unwrap()["temp"] = json!(96);
        let third = a.db.jnew(
            "o/c",
            3,
            "fix",
            "three",
            "",
            "ready",
            "",
            json!({}),
            None,
            0.0,
        );
        assert!(!crate::pipe::admit(&a, "o/c", "local", third));
        assert_eq!(a.act.lock().unwrap().len(), 2);
        let pressure = status(&a);
        assert_eq!(pressure["hosts"][0]["effective_lanes"], 0);
        assert_eq!(pressure["hosts"][0]["effective_ci"], 0);
        assert_eq!(pressure["hosts"][0]["completion_ci_floor"], 1);

        // A stale sample cannot restore full capacity or evict active work.
        a.lv.lock().unwrap().hst.get_mut("local").unwrap()["t"] = json!(1);
        assert!(!crate::pipe::admit(&a, "o/c", "local", third));
        assert_eq!(a.act.lock().unwrap().len(), 2);
        let stale = status(&a);
        assert_eq!(stale["hosts"][0]["effective_lanes"], 1);
        assert_eq!(stale["hosts"][0]["reason"], "telemetry_unavailable");
        assert_eq!(stale["hosts"][0]["telemetry_fresh"], false);

        // Missing telemetry also restricts new work without dropping a lane.
        a.lv.lock().unwrap().hst.remove("local");
        assert!(!crate::pipe::admit(&a, "o/c", "local", third));
        assert_eq!(a.act.lock().unwrap().len(), 2);

        // Malformed or pressured samples cannot increase admitted work.
        let running = a.act.lock().unwrap().clone();
        let locked = a.lk.lock().unwrap().clone();
        for (field, value, reason) in [
            ("mem", json!([16000, 8000, 0]), "telemetry_incomplete"),
            ("mem", json!([16000, 100]), "critical_pressure"),
            ("load", json!(12), "cpu_load"),
            ("disk", json!([100, 0]), "disk_critical"),
            ("disk", json!([100, -1]), "telemetry_invalid"),
            ("temp", json!(131), "telemetry_invalid"),
        ] {
            let mut sample =
                json!({"t":crate::db::now(),"cpu":8,"load":0,"mem":[16000,8000],"temp":60});
            sample[field] = value;
            a.lv.lock().unwrap().hst.insert("local".into(), sample);
            assert!(!crate::pipe::admit(&a, "o/c", "local", third), "{field}");
            assert_eq!(*a.act.lock().unwrap(), running);
            assert_eq!(*a.lk.lock().unwrap(), locked);
            assert_eq!(a.db.jg(third).unwrap().st, "ready");
            assert_eq!(
                a.db.n(
                    "select count(*) from job_schedule where job=? and admitted_at>0",
                    crate::pa![third]
                ),
                0
            );
            assert_eq!(status(&a)["hosts"][0]["reason"], reason);
        }

        // Recovery uses the same scheduler admission path, without restart.
        a.lv.lock().unwrap().hst.insert(
            "local".into(),
            json!({"t":crate::db::now(),"cpu":8,"load":0,"mem":[16000,8000],"temp":60}),
        );
        assert!(crate::pipe::admit(&a, "o/c", "local", third));
        assert_eq!(a.act.lock().unwrap().len(), 3);
        let recovered = status(&a);
        assert_eq!(recovered["hosts"][0]["effective_lanes"], 4);
        assert_eq!(recovered["hosts"][0]["active"], 3);
        assert_eq!(recovered["hosts"][0]["telemetry_fresh"], true);
    }

    #[test]
    fn ci_slots_follow_profile_without_blocking_nonrestartable_completion() {
        let db = crate::db::Db::mem();
        db.run("insert into hs(id,ln,ci,on_) values('local',4,4,1)", vec![]);
        let a = App::new(db, std::env::temp_dir(), 1, "apollo-office".into());
        a.db.ks("set", &json!({"resource_profile":"night"}));
        assert_eq!(ci_capacity(&a, "local", 4, true), 1);
        a.db.ks("set", &json!({"resource_profile":"performance"}));
        assert_eq!(ci_capacity(&a, "local", 4, true), 1);
        a.lv.lock().unwrap().hst.insert("local".into(),json!({"t":crate::db::now(),"cpu":8,"load":1,"mem":[16000,8000],"temp":96,"gpu":[{"index":0}]}));
        assert_eq!(ci_capacity(&a, "local", 4, true), 0);
        assert_eq!(ci_capacity(&a, "local", 4, false), 1);
        assert_eq!(status(&a)["hosts"][0]["effective_ci"], 0);
        a.db.ks("set", &json!({"resource_profile":"manual"}));
        assert_eq!(ci_capacity(&a, "local", 4, true), 4);
        a.lv.lock().unwrap().hst.get_mut("local").unwrap()["t"] = json!(1);
        assert!(status(&a)["hosts"][0]["gpu"].is_null());
    }

    #[test]
    fn profiles_respect_limits_and_unknown_telemetry() {
        let at = 1_000_000;
        let mut hw = json!({"t":at,"cpu":8,"load":2.0,"mem":[16000,8000],"temp":60});
        assert_eq!(capacity("manual", 8, &Value::Null, at).0, 8);
        assert_eq!(capacity("economic", 5, &hw, at).0, 3);
        assert_eq!(capacity("balanced", 5, &hw, at).0, 5);
        assert_eq!(capacity("performance", 5, &hw, at).0, 5);
        assert_eq!(capacity("night", 5, &hw, at).0, 1);
        assert_eq!(capacity("balanced", 5, &hw, at + 180_001).0, 1);
        hw["mem"][1] = json!(300);
        assert_eq!(capacity("balanced", 5, &hw, at).0, 0);
        hw["mem"][1] = json!(8000);
        hw["temp"] = json!(90);
        assert_eq!(capacity("performance", 5, &hw, at).0, 1);
        hw["temp"] = json!(96);
        assert_eq!(capacity("performance", 5, &hw, at).0, 0);
        assert_eq!(capacity("manual", 5, &hw, at).0, 5);
    }

    #[test]
    fn disk_pressure_limits_new_work_but_not_manual_or_completion() {
        let db = crate::db::Db::mem();
        let a = App::new(db, std::env::temp_dir(), 1, "apollo-office".into());
        a.db.ks("set", &json!({"resource_profile":"performance"}));
        a.lv.lock().unwrap().hst.insert(
            "local".into(),
            json!({"t":crate::db::now(),"cpu":8,"load":1,"mem":[16000,8000],"disk":[100,0]}),
        );
        assert_eq!(host_capacity(&a, "local", 4), (0, "disk_critical"));
        assert_eq!(ci_capacity(&a, "local", 4, true), 0);
        assert_eq!(ci_capacity(&a, "local", 4, false), 1);
        a.lv.lock().unwrap().hst.get_mut("local").unwrap()["disk"] = json!([100, 4]);
        assert_eq!(host_capacity(&a, "local", 4), (1, "disk_pressure"));
        a.lv.lock().unwrap().hst.get_mut("local").unwrap()["disk"] = json!([100, 5]);
        assert_eq!(host_capacity(&a, "local", 4), (4, "profile"));
        a.lv.lock().unwrap().hst.get_mut("local").unwrap()["disk"] = json!([100, 0]);
        a.db.ks("set", &json!({"resource_profile":"manual"}));
        assert_eq!(host_capacity(&a, "local", 4), (4, "manual"));
    }

    #[test]
    fn disk_limits_require_fresh_valid_telemetry() {
        let at = 1_000_000;
        let mut hw = json!({"t":at,"cpu":8,"load":1,"mem":[16000,8000],"disk":[100,0]});
        assert_eq!(capacity("performance", 4, &hw, at), (0, "disk_critical"));
        assert_eq!(
            capacity("performance", 4, &hw, at + 180_000),
            (0, "disk_critical")
        );
        assert_eq!(
            capacity("performance", 4, &hw, at + 180_001),
            (1, "telemetry_unavailable")
        );
        assert_eq!(
            capacity("performance", 4, &hw, at - 1),
            (1, "telemetry_unavailable")
        );
        hw["disk"] = Value::Null;
        assert_eq!(capacity("performance", 4, &hw, at), (4, "profile"));
        for invalid in [
            json!([100]),
            json!([100, 0, 0]),
            json!([0, 0]),
            json!([100, -1]),
            json!([100, 101]),
            json!([100, "0"]),
        ] {
            hw["disk"] = invalid;
            assert_eq!(
                capacity("performance", 4, &hw, at),
                (1, "telemetry_invalid")
            );
        }
        hw["disk"] = json!([100, 0]);
        hw["mem"][1] = json!(100);
        assert_eq!(
            capacity("performance", 4, &hw, at),
            (0, "critical_pressure")
        );
    }

    #[test]
    fn balanced_preserves_headroom_without_relaxing_hard_limits() {
        let at = 1_000_000;
        let mut hw = json!({"t":at,"cpu":8,"load":7,"mem":[16000,8000],"temp":60});
        assert_eq!(capacity("balanced", 5, &hw, at), (3, "balanced_headroom"));
        assert_eq!(capacity("performance", 5, &hw, at).0, 5);
        hw["load"] = json!(2);
        hw["mem"][1] = json!(3500);
        assert_eq!(capacity("balanced", 5, &hw, at).0, 3);
        hw["mem"][1] = json!(8000);
        hw["temp"] = json!(79);
        assert_eq!(capacity("balanced", 5, &hw, at).0, 3);
        assert_eq!(capacity("performance", 5, &hw, at).0, 5);
        hw["temp"] = json!(96);
        assert_eq!(capacity("balanced", 5, &hw, at).0, 0);
        assert_eq!(capacity("performance", 5, &hw, at).0, 0);
        assert_eq!(capacity("economic", i64::MAX, &hw, at).0, 0);
    }
}
