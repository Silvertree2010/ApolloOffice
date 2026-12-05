//! Projeção indicativa de esgotamento da quota semanal Codex.
//! Apenas observações de consumo e timestamps; nunca tokens ou credenciais.
use crate::db::Db;
use rusqlite::OptionalExtension;
use serde_json::{json, Value};

const KEY: &str = "codex_weekly_usage_history_v1";
const HOUR_MS: i64 = 3_600_000;
const WEEK_MS: i64 = 7 * 24 * HOUR_MS;
const TREND_MS: i64 = 24 * HOUR_MS;
const MIN_TREND_MS: i64 = 2 * HOUR_MS;
const SAVE_INTERVAL_MS: i64 = 15 * 60_000;
const MAX_SAMPLES: usize = 672;

#[derive(Clone, Copy, Debug, PartialEq)]
struct Sample {
    at: i64,
    used: f64,
}

fn valid_sample(v: &Value, now_ms: i64) -> Option<Sample> {
    let a = v.as_array()?;
    if a.len() != 2 {
        return None;
    }
    let at = a.first()?.as_i64()?;
    let used = a.get(1)?.as_f64()?;
    if at > now_ms
        || at <= now_ms.saturating_sub(WEEK_MS)
        || !used.is_finite()
        || !(0.0..=100.0).contains(&used)
    {
        return None;
    }
    Some(Sample { at, used })
}

fn note(status: &str, observed_hours: f64, exhaustion: Option<i64>) -> Value {
    json!({
        "status": status,
        "observed_hours": (observed_hours * 10.0).round() / 10.0,
        "projected_exhaust_at": exhaustion,
        "method": "recent_24h",
        "estimated": true,
    })
}

/// Calcula uma previsão apenas com amostras comparáveis do mesmo período.
/// Exige >= 2 horas e 3 observações. Evita apresentar falsa precisão.
fn forecast(samples: &[Sample], remaining: f64, reset_ms: i64, now_ms: i64) -> Value {
    if remaining <= 0.0 {
        return note("exhausted", 0.0, None);
    }
    if reset_ms <= now_ms {
        return note("expired", 0.0, None);
    }
    let recent: Vec<Sample> = samples
        .iter()
        .copied()
        .filter(|x| x.at >= now_ms.saturating_sub(TREND_MS) && x.at <= now_ms)
        .collect();
    let Some(first) = recent.first() else {
        return note("insufficient", 0.0, None);
    };
    let Some(last) = recent.last() else {
        return note("insufficient", 0.0, None);
    };
    let elapsed = last.at - first.at;
    let hours = (elapsed.max(0) as f64) / (HOUR_MS as f64);
    if recent.len() < 3 || elapsed < MIN_TREND_MS {
        return note("insufficient", hours, None);
    }
    let consumed = last.used - first.used;
    if consumed < -0.25 {
        return note("insufficient", hours, None);
    }
    if consumed < 0.2 {
        return note("low_use", hours, None);
    }
    let rate_per_hour = consumed / hours;
    if !rate_per_hour.is_finite() || rate_per_hour <= 0.0 {
        return note("insufficient", hours, None);
    }
    let until_exhaust_ms = remaining / rate_per_hour * (HOUR_MS as f64);
    let until_reset_ms = (reset_ms - now_ms) as f64;
    if !until_exhaust_ms.is_finite() || until_exhaust_ms <= 0.0 {
        return note("insufficient", hours, None);
    }
    // Perto do ponto de reposição, não sugerir certeza artificial.
    let ratio = until_exhaust_ms / until_reset_ms;
    let status = if ratio < 0.9 {
        "at_risk"
    } else if ratio <= 1.1 {
        "near_limit"
    } else {
        "on_track"
    };
    let projected = if until_exhaust_ms <= (4 * WEEK_MS) as f64 {
        Some(now_ms.saturating_add(until_exhaust_ms.round() as i64) / 1000)
    } else {
        None
    };
    note(status, hours, projected)
}

/// Guarda até sete dias de leituras, com intervalo mínimo de 15 minutos.
/// Se o reset mudar ou o consumo regredir, o histórico deixa de ser comparável.
pub fn update(db: &Db, snapshot: &mut Value) {
    if snapshot["status"] != "ok" {
        return;
    }
    let Some(now_ms) = snapshot["updated_at"].as_i64().filter(|t| *t > 0) else {
        snapshot["weekly_forecast"] = note("insufficient", 0.0, None);
        return;
    };
    let Some(rem) = snapshot["weekly"]["remaining"]
        .as_f64()
        .filter(|x| x.is_finite() && (0.0..=100.0).contains(x))
    else {
        snapshot["weekly_forecast"] = note("unavailable", 0.0, None);
        return;
    };
    let Some(reset_sec) = snapshot["weekly"]["resets_at"].as_i64() else {
        snapshot["weekly_forecast"] = note("insufficient", 0.0, None);
        return;
    };
    let Some(reset_ms) = reset_sec.checked_mul(1000) else {
        snapshot["weekly_forecast"] = note("insufficient", 0.0, None);
        return;
    };
    if reset_ms <= now_ms || reset_ms - now_ms > WEEK_MS {
        snapshot["weekly_forecast"] = note("insufficient", 0.0, None);
        return;
    }

    let result = update_history(db, now_ms, rem, reset_sec, reset_ms);
    snapshot["weekly_forecast"] = result.unwrap_or_else(|_| note("unavailable", 0.0, None));
}

fn update_history(
    db: &Db,
    now_ms: i64,
    rem: f64,
    reset_sec: i64,
    reset_ms: i64,
) -> rusqlite::Result<Value> {
    let mut connection = db.0.lock().unwrap();
    let tx = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let raw: Option<String> = tx
        .query_row("select v from kv where k=?", [KEY], |row| row.get(0))
        .optional()?;
    let stored = match raw {
        Some(raw) => {
            let value =
                crate::codex_usage::unique_json(&raw).map_err(|_| rusqlite::Error::InvalidQuery)?;
            if !value.is_object()
                || !value["reset_at"].as_i64().is_some_and(|at| at > 0)
                || !value["samples"].is_array()
                || value
                    .get("observed_at")
                    .is_some_and(|at| !at.as_i64().is_some_and(|at| at > 0))
                || value.get("observed_used").is_some_and(|used| {
                    !used
                        .as_f64()
                        .is_some_and(|n| n.is_finite() && (0.0..=100.0).contains(&n))
                })
            {
                return Err(rusqlite::Error::InvalidQuery);
            }
            value
        }
        None => Value::Null,
    };
    // Legacy history has only sample timestamps. Preserve their latest
    // observation as the initial watermark, even across quota windows.
    let latest_sample = stored["samples"]
        .as_array()
        .and_then(|rows| rows.iter().filter_map(|row| row[0].as_i64()).max());
    let watermark = stored["observed_at"].as_i64().max(latest_sample);
    if watermark.is_some_and(|at| now_ms <= at) {
        return Ok(note("insufficient", 0.0, None));
    }
    let mut samples: Vec<Sample> = if stored["reset_at"] == reset_sec {
        stored["samples"]
            .as_array()
            .map(|rows| {
                // Reject malformed rows as a group: silently removing a
                // broken observation could hide a quota discontinuity.
                rows.iter()
                    .filter(|row| !row[0].as_i64().is_some_and(|at| at < reset_ms - WEEK_MS))
                    .map(|row| valid_sample(row, now_ms))
                    .collect::<Option<Vec<_>>>()
                    .unwrap_or_default()
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    samples.sort_by_key(|s| s.at);
    // Duplicate timestamps are not independent observations. Discard
    // ambiguous history, as with a quota regression or account change.
    if samples
        .windows(2)
        .any(|pair| pair[0].at == pair[1].at || pair[1].used + 0.25 < pair[0].used)
    {
        samples.clear();
    }
    let used = 100.0 - rem;
    let previous_used = if stored["reset_at"] == reset_sec {
        stored["observed_used"]
            .as_f64()
            .filter(|value| value.is_finite() && (0.0..=100.0).contains(value))
    } else {
        None
    };
    if previous_used.is_some_and(|prev| used + 0.25 < prev)
        || samples.last().is_some_and(|prev| used + 0.25 < prev.used)
    {
        samples.clear();
    }

    let current = Sample { at: now_ms, used };
    let save = samples.last().is_none_or(|last| {
        now_ms.saturating_sub(last.at) >= SAVE_INTERVAL_MS || used - last.used >= 1.0
    });
    if save {
        samples.push(current);
        if samples.len() > MAX_SAMPLES {
            let excess = samples.len() - MAX_SAMPLES;
            samples.drain(..excess);
        }
    }
    // Persist ordering even when the sampling interval has not elapsed.
    let saved: Vec<Value> = samples.iter().map(|s| json!([s.at, s.used])).collect();
    let state = json!({
        "reset_at":reset_sec,"samples":saved,"observed_at":now_ms,"observed_used":used
    });
    let encoded = state.to_string();
    let changed = tx.execute(
        "insert into kv(k,v) values(?,?) on conflict(k) do update set v=excluded.v",
        rusqlite::params![KEY, encoded],
    )?;
    if changed != 1 {
        return Err(rusqlite::Error::InvalidQuery);
    }
    // A successful statement does not prove that the observation survived
    // triggers or other mutations within the same transaction.
    let retained: bool = tx.query_row(
        "select exists(select 1 from kv where k=?1 and v=?2)",
        rusqlite::params![KEY, encoded],
        |row| row.get(0),
    )?;
    if !retained {
        return Err(rusqlite::Error::InvalidQuery);
    }
    tx.commit()?;

    // Usa o valor mais recente na previsão, mesmo quando a captura
    // persistente ainda não atingiu os 15 minutos.
    let mut observed = samples;
    if observed.last().is_none_or(|last| last.at < now_ms) {
        observed.push(current);
    }
    Ok(forecast(&observed, rem, reset_ms, now_ms))
}

#[cfg(test)]
mod tests {
    use super::*;
    const H: i64 = HOUR_MS;
    const NOW: i64 = 1_800_000_000_000;

    fn sample(hours_ago: i64, used: f64) -> Sample {
        Sample {
            at: NOW - hours_ago * H,
            used,
        }
    }

    #[test]
    fn predicts_depletion_before_reset_and_near_limit() {
        let history = [sample(4, 50.0), sample(2, 58.0), sample(0, 66.0)];
        let a = forecast(&history, 34.0, NOW + 20 * H, NOW);
        assert_eq!(a["status"], "at_risk"); // 8,5 h até esgotar; 20 h até reset
        let b = forecast(&history, 34.0, NOW + 9 * H, NOW);
        assert_eq!(b["status"], "near_limit");
    }

    #[test]
    fn reports_sustainable_and_low_use_without_promising_a_guarantee() {
        let history = [sample(6, 15.0), sample(3, 16.0), sample(0, 17.0)];
        assert_eq!(
            forecast(&history, 83.0, NOW + 24 * H, NOW)["status"],
            "on_track"
        );
        let little = [sample(5, 20.00), sample(3, 20.01), sample(0, 20.05)];
        assert_eq!(
            forecast(&little, 79.95, NOW + 24 * H, NOW)["status"],
            "low_use"
        );
    }

    #[test]
    fn refuses_scarce_or_decreasing_history() {
        let scarce = [sample(1, 20.0), sample(0, 21.0)];
        assert_eq!(
            forecast(&scarce, 79.0, NOW + 24 * H, NOW)["status"],
            "insufficient"
        );
        let descending = [sample(3, 45.0), sample(2, 43.0), sample(0, 41.0)];
        assert_eq!(
            forecast(&descending, 59.0, NOW + 24 * H, NOW)["status"],
            "insufficient"
        );
    }

    fn state(at: i64, used: f64, reset: i64) -> Value {
        json!({
            "status":"ok","updated_at":at,
            "weekly":{"remaining":100.0-used, "resets_at":reset / 1000}
        })
    }

    #[test]
    fn history_persists_but_resets_on_new_window_or_decreased_consumption() {
        let db = Db::mem();
        let reset = NOW + 48 * H;
        for (hours_ago, used) in [(5, 40.0), (3, 48.0), (0, 60.0)] {
            let mut s = state(NOW - hours_ago * H, used, reset);
            update(&db, &mut s);
        }
        let previous = db.kg(KEY);
        assert_eq!(previous["samples"].as_array().unwrap().len(), 3);
        let mut next = state(NOW + H, 65.0, reset);
        update(&db, &mut next);
        assert_eq!(next["weekly_forecast"]["status"], "at_risk");

        let mut lower = state(NOW + 2 * H, 12.0, reset);
        update(&db, &mut lower);
        assert_eq!(lower["weekly_forecast"]["status"], "insufficient");
        assert_eq!(db.kg(KEY)["samples"].as_array().unwrap().len(), 1);

        let mut new_window = state(NOW + 3 * H, 2.0, reset + 3 * H);
        update(&db, &mut new_window);
        assert_eq!(new_window["weekly_forecast"]["status"], "insufficient");
        assert_eq!(db.kg(KEY)["samples"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn delayed_or_duplicate_observation_cannot_replace_history() {
        let db = Db::mem();
        let reset = NOW + 24 * H;
        let mut first = state(NOW, 20.0, reset);
        update(&db, &mut first);
        let mut recent = state(NOW + 60_000, 20.1, reset);
        update(&db, &mut recent);
        let saved = db.kg(KEY);
        assert_eq!(saved["samples"].as_array().unwrap().len(), 1);
        assert_eq!(saved["observed_at"], NOW + 60_000);
        for (at, window) in [(NOW + 30_000, reset), (NOW + 60_000, reset + H)] {
            let mut late = state(at, 90.0, window);
            update(&db, &mut late);
            assert_eq!(late["weekly_forecast"]["status"], "insufficient");
            assert_eq!(db.kg(KEY), saved);
        }
        let mut next = state(NOW + H, 25.0, reset);
        update(&db, &mut next);
        assert_eq!(db.kg(KEY)["samples"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn unsampled_observation_still_detects_consumption_regression() {
        let db = Db::mem();
        let reset = NOW + 24 * H;
        for (at, used) in [(NOW - 2 * H, 20.0), (NOW - H, 30.0), (NOW, 40.0)] {
            update(&db, &mut state(at, used, reset));
        }
        update(&db, &mut state(NOW + 60_000, 40.8, reset));
        assert_eq!(db.kg(KEY)["samples"].as_array().unwrap().len(), 3);
        let mut next = state(NOW + 120_000, 40.4, reset);
        update(&db, &mut next);
        assert_eq!(next["weekly_forecast"]["status"], "insufficient");
        assert_eq!(db.kg(KEY)["samples"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn duplicate_persisted_timestamps_cannot_inflate_forecast_confidence() {
        let db = Db::mem();
        let reset = NOW + 24 * H;
        db.ks(
            KEY,
            &json!({
                "reset_at":reset / 1000,
                "samples":[[NOW - 4 * H,20.0],[NOW - 4 * H,20.0]],
                "observed_at":NOW - 4 * H
            }),
        );
        let mut current = state(NOW, 40.0, reset);
        update(&db, &mut current);
        assert_eq!(current["weekly_forecast"]["status"], "insufficient");
        assert_eq!(db.kg(KEY)["samples"], json!([[NOW, 40.0]]));

        let mut second = state(NOW + H, 45.0, reset);
        update(&db, &mut second);
        assert_eq!(second["weekly_forecast"]["status"], "insufficient");
        let mut third = state(NOW + 2 * H, 50.0, reset);
        update(&db, &mut third);
        assert_eq!(third["weekly_forecast"]["status"], "at_risk");
    }

    #[test]
    fn samples_before_weekly_window_do_not_contribute_to_forecast() {
        let db = Db::mem();
        let reset = NOW + WEEK_MS - 3 * H;
        db.ks(
            KEY,
            &json!({
                "reset_at":reset / 1000,
                "samples":[[NOW - 5 * H,10.0],[NOW - 4 * H,20.0]],
                "observed_at":NOW - 4 * H
            }),
        );
        let mut current = state(NOW, 40.0, reset);
        update(&db, &mut current);
        assert_eq!(current["weekly_forecast"]["status"], "insufficient");
        assert_eq!(db.kg(KEY)["samples"], json!([[NOW, 40.0]]));
    }

    #[test]
    fn malformed_persisted_row_invalidates_otherwise_usable_history() {
        let db = Db::mem();
        let reset = NOW + 24 * H;
        for malformed in [
            json!([NOW - 3 * H, "invalid"]),
            json!([NOW - 3 * H, 25.0, "extra"]),
            json!([NOW - 3 * H, 101.0]),
        ] {
            db.ks(
                KEY,
                &json!({
                    "reset_at":reset / 1000,
                    "samples":[[NOW - 4 * H,20.0],malformed,[NOW - 2 * H,30.0]],
                    "observed_at":NOW - 2 * H
                }),
            );
            let mut current = state(NOW, 40.0, reset);
            update(&db, &mut current);
            assert_eq!(current["weekly_forecast"]["status"], "insufficient");
            assert_eq!(db.kg(KEY)["samples"], json!([[NOW, 40.0]]));
        }
    }

    #[test]
    fn ambiguous_history_envelope_is_preserved_without_forecast() {
        let db = Db::mem();
        let reset = NOW + 24 * H;
        for (at, used) in [(NOW - 2 * H, 20.0), (NOW - H, 30.0), (NOW, 40.0)] {
            update(&db, &mut state(at, used, reset));
        }
        let saved = db.kg(KEY);
        let reset_sec = reset / 1000;
        for raw in [
            "null".to_string(),
            "[]".to_string(),
            "{}".to_string(),
            format!(r#"{{"reset_at":{reset_sec},"samples":[],"observed_at":"invalid"}}"#),
            format!(r#"{{"reset_at":{reset_sec},"samples":[],"observed_used":101}}"#),
            format!(
                r#"{{"reset_at":{reset_sec},"samples":[],"samples":[[{},40]]}}"#,
                NOW
            ),
            format!(
                r#"{{"reset_at":{reset_sec},"samples":[],"observed_at":{},"observed_at":{}}}"#,
                NOW + 2 * H,
                NOW
            ),
        ] {
            db.run(
                "update kv set v=? where k=?",
                crate::pa![raw.clone(), KEY.to_string()],
            );
            let mut next = state(NOW + H, 50.0, reset);
            update(&db, &mut next);
            assert_eq!(next["weekly_forecast"]["status"], "unavailable");
            assert!(next["weekly_forecast"]["projected_exhaust_at"].is_null());
            let retained: String =
                db.0.lock()
                    .unwrap()
                    .query_row("select v from kv where k=?", [KEY], |row| row.get(0))
                    .unwrap();
            assert_eq!(retained, raw);
        }
        db.try_ks(KEY, &saved).unwrap();
        let mut recovered = state(NOW + H, 50.0, reset);
        update(&db, &mut recovered);
        assert_eq!(recovered["weekly_forecast"]["status"], "at_risk");
        assert_eq!(db.kg(KEY)["observed_at"], NOW + H);
    }

    #[test]
    fn failed_history_write_does_not_publish_a_forecast() {
        let db = Db::mem();
        let reset = NOW + 24 * H;
        let mut initial = state(NOW, 20.0, reset);
        update(&db, &mut initial);
        let saved = db.kg(KEY);
        db.0.lock().unwrap().execute_batch(
            "create trigger reject_forecast before update on kv begin select raise(abort,'fixture failure'); end;"
        ).unwrap();
        let mut next = state(NOW + H, 30.0, reset);
        update(&db, &mut next);
        assert_eq!(next["weekly_forecast"]["status"], "unavailable");
        assert_eq!(db.kg(KEY), saved);
    }

    #[test]
    fn silently_corrupted_history_cannot_publish_a_forecast() {
        let db = Db::mem();
        let reset = NOW + 24 * H;
        for (at, used) in [(NOW - 2 * H, 20.0), (NOW - H, 30.0), (NOW, 40.0)] {
            update(&db, &mut state(at, used, reset));
        }
        let saved = db.kg(KEY);
        for fault in [
            "create trigger corrupt_forecast after update on kv begin delete from kv where k=new.k; end;",
            "create trigger corrupt_forecast after update on kv begin update kv set v='{}' where k=new.k; end;",
        ] {
            db.0.lock().unwrap().execute_batch(fault).unwrap();
            let mut next = state(NOW + H, 50.0, reset);
            update(&db, &mut next);
            assert_eq!(next["weekly_forecast"]["status"], "unavailable");
            assert!(next["weekly_forecast"]["projected_exhaust_at"].is_null());
            assert_eq!(db.kg(KEY), saved);
            db.0.lock()
                .unwrap()
                .execute_batch("drop trigger corrupt_forecast")
                .unwrap();
        }
        let mut next = state(NOW + H, 50.0, reset);
        update(&db, &mut next);
        assert_eq!(next["weekly_forecast"]["status"], "at_risk");
        assert_eq!(db.kg(KEY)["observed_at"], NOW + H);
    }

    #[test]
    fn stale_or_missing_weekly_never_contributes_to_trend() {
        let db = Db::mem();
        let mut stale = state(NOW, 20.0, NOW + 24 * H);
        stale["status"] = json!("stale");
        update(&db, &mut stale);
        assert!(db.kg(KEY).is_null());
        let mut no_reset = state(NOW, 20.0, NOW + 24 * H);
        no_reset["weekly"]["resets_at"] = Value::Null;
        update(&db, &mut no_reset);
        assert_eq!(no_reset["weekly_forecast"]["status"], "insufficient");
        assert!(db.kg(KEY).is_null());
    }

    #[test]
    fn caps_persisted_samples_and_rejects_expired_reset() {
        let db = Db::mem();
        let reset = NOW + 24 * H;
        let mut expired = state(NOW, 5.0, NOW - H);
        update(&db, &mut expired);
        assert_eq!(expired["weekly_forecast"]["status"], "insufficient");
        assert!(db.kg(KEY).is_null());
        for n in 0..900_i64 {
            let at = NOW - 6 * 24 * H + n * 10 * 60_000;
            let mut s = state(at, 10.0 + (n as f64) / 1000.0, reset);
            update(&db, &mut s);
        }
        let stored = db.kg(KEY);
        assert!(stored["samples"].as_array().unwrap().len() <= MAX_SAMPLES);
    }
}
