//! Leitura isolada dos limites Codex através do protocolo oficial app-server.
//! Não consulta nem exporta tokens, histórico de sessões ou credenciais.
use crate::app::Ax;
use crate::db::now;
use serde_json::{json, Value};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

const POLL_INTERVAL: Duration = Duration::from_secs(180);
const RPC_TIMEOUT: Duration = Duration::from_secs(15);
const FIVE_HOURS: u64 = 300;
const WEEK: u64 = 10_080;

/// Valida uma janela Codex pela duração e percentagem de utilização.
fn window(w: &Value, mins: u64) -> Option<Value> {
    if w["windowDurationMins"].as_u64()? != mins {
        return None;
    }
    let used = w["usedPercent"].as_f64()?;
    if !used.is_finite() || !(0.0..=100.0).contains(&used) {
        return None;
    }
    let resets_at = w["resetsAt"].as_i64().filter(|v| *v > 0);
    Some(json!({
        "remaining": (100.0 - used),
        "resets_at": resets_at,
    }))
}

/// Extrai apenas a quota principal Codex, sem confundir outros buckets.
fn parse_limits(response: &Value, at: i64) -> Result<Value, &'static str> {
    // Os outros limit_ids podem representar modelos ou funcionalidades
    // diferentes. Nunca apresentar esses limites como quota Codex geral.
    let buckets = &response["rateLimitsByLimitId"];
    if !buckets.is_null() && !buckets.is_object() {
        return Err("Mapa de limites Codex inválido");
    }
    let limits = buckets.get("codex").unwrap_or(&response["rateLimits"]);
    if !limits.is_object()
        || limits
            .get("limitId")
            .is_some_and(|id| !id.is_null() && id.as_str() != Some("codex"))
    {
        return Err("Resposta Codex sem o limite principal");
    }
    let mut five_hour = None;
    let mut weekly = None;
    for key in ["primary", "secondary"] {
        let value = &limits[key];
        // Reject repeated recognised durations even when one entry is malformed:
        // neither ordering nor a valid sibling resolves conflicting telemetry.
        let (slot, duration) = match value["windowDurationMins"].as_u64() {
            Some(FIVE_HOURS) => (&mut five_hour, FIVE_HOURS),
            Some(WEEK) => (&mut weekly, WEEK),
            _ => continue,
        };
        if slot.is_some() {
            return Err("Resposta Codex com janelas duplicadas");
        }
        *slot = Some(window(value, duration).ok_or("Janela Codex inválida")?);
    }
    if five_hour.is_none() && weekly.is_none() {
        return Err("A conta não disponibilizou janelas reconhecidas");
    }
    Ok(json!({
        "status": "ok",
        "updated_at": at,
        "five_hour": five_hour,
        "weekly": weekly,
    }))
}

fn fresh_usage(snapshot: &Value, at_ms: i64) -> bool {
    snapshot["status"] == "ok"
        && snapshot["updated_at"].as_i64().is_some_and(|t| {
            t > 0 && t <= at_ms && at_ms.saturating_sub(t) <= 2 * POLL_INTERVAL.as_millis() as i64
        })
}

/// Validate a reset against both the observation and the current time.
/// A fresh observation alone cannot make an impossible window current.
fn current_window_reset(snapshot: &Value, key: &str, duration_ms: i64, at_ms: i64) -> Option<i64> {
    let observed = snapshot["updated_at"].as_i64()?;
    let reset = snapshot[key]["resets_at"].as_i64()?.checked_mul(1000)?;
    let latest = observed.checked_add(duration_ms)?;
    (reset > at_ms && reset <= latest).then_some(reset)
}

/// Only fresh observations from an unexpired window can reserve capacity.
pub fn hunt_reserve_reached(snapshot: &Value, at_ms: i64, reserve: f64) -> bool {
    if !fresh_usage(snapshot, at_ms) {
        return false;
    }
    [("five_hour", FIVE_HOURS), ("weekly", WEEK)]
        .iter()
        .any(|(key, minutes)| {
            let window = &snapshot[*key];
            current_window_reset(snapshot, key, *minutes as i64 * 60_000, at_ms).is_some()
                && window["remaining"].as_f64().is_some_and(|left| {
                    left.is_finite() && (0.0..=100.0).contains(&left) && left <= reserve
                })
        })
}

/// Optional early deferral for background work, not a measured quota limit.
/// Reject stale, expired, malformed or unsupported estimates.
pub fn forecast_at_risk(snapshot: &Value, at_ms: i64) -> bool {
    if !fresh_usage(snapshot, at_ms) {
        return false;
    }
    let weekly = &snapshot["weekly"];
    let estimate = &snapshot["weekly_forecast"];
    let reset = current_window_reset(snapshot, "weekly", WEEK as i64 * 60_000, at_ms);
    let projected = estimate["projected_exhaust_at"]
        .as_i64()
        .and_then(|t| t.checked_mul(1000));
    let observed = snapshot["updated_at"].as_i64().unwrap_or(0);
    estimate["status"] == "at_risk"
        && estimate["estimated"] == true
        && estimate["method"] == "recent_24h"
        && estimate["observed_hours"]
            .as_f64()
            .is_some_and(|v| (2.0..=24.0).contains(&v))
        && weekly["remaining"]
            .as_f64()
            .is_some_and(|v| v > 0.0 && v <= 100.0)
        && reset.zip(projected).is_some_and(|(reset, projected)| {
            reset > at_ms && projected > observed && projected < reset
        })
}

/// The dashboard and admission gate use the same policy decision.
pub fn background_reason(snapshot: &Value, at: i64, settings: &Value) -> Option<&'static str> {
    let reserve = settings["codex_hunt_reserve_percent"]
        .as_f64()
        .unwrap_or(15.0)
        .clamp(0.0, 100.0);
    if hunt_reserve_reached(snapshot, at, reserve) {
        Some("measured_reserve")
    } else if settings["codex_forecast_deferral"] == true && forecast_at_risk(snapshot, at) {
        Some("forecast_risk")
    } else {
        None
    }
}

/// A policy observation is not a guarantee of dispatch or a token reservation.
pub fn background_status(snapshot: &Value, at: i64, settings: &Value) -> Value {
    json!({
        "reason": background_reason(snapshot, at, settings),
        "forecast_enabled": settings["codex_forecast_deferral"] == true,
        "fresh": fresh_usage(snapshot, at),
        "observed_at": at,
        "scope": "codex_background"
    })
}

/// Escreve um pedido JSON-RPC e confirma que foi enviado.
async fn write_rpc(input: &mut tokio::process::ChildStdin, v: Value) -> Result<(), String> {
    input
        .write_all(v.to_string().as_bytes())
        .await
        .map_err(|_| "Não foi possível contactar Codex")?;
    input
        .write_all(b"\n")
        .await
        .map_err(|_| "Não foi possível contactar Codex")?;
    input
        .flush()
        .await
        .map_err(|_| "Não foi possível contactar Codex")?;
    Ok(())
}

// Validate before Value normalizes duplicate object keys. Keep the same
// JSON value domain and recursion limits as serde_json's normal parser.
struct UniqueJson(Value);

impl<'de> serde::Deserialize<'de> for UniqueJson {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct UniqueVisitor;

        impl<'de> serde::de::Visitor<'de> for UniqueVisitor {
            type Value = UniqueJson;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("JSON without duplicate object keys")
            }

            fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<Self::Value, E> {
                Ok(UniqueJson(json!(v)))
            }

            fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
                Ok(UniqueJson(json!(v)))
            }

            fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
                Ok(UniqueJson(json!(v)))
            }

            fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Self::Value, E> {
                Ok(UniqueJson(json!(v)))
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(UniqueJson(json!(v)))
            }

            fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(UniqueJson(Value::Null))
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                let mut values = Vec::new();
                while let Some(UniqueJson(value)) = seq.next_element()? {
                    values.push(value);
                }
                Ok(UniqueJson(Value::Array(values)))
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                let mut values = serde_json::Map::new();
                while let Some((key, UniqueJson(value))) = map.next_entry::<String, UniqueJson>()? {
                    if values.insert(key, value).is_some() {
                        return Err(serde::de::Error::custom("duplicate JSON object key"));
                    }
                }
                Ok(UniqueJson(Value::Object(values)))
            }
        }

        deserializer.deserialize_any(UniqueVisitor)
    }
}

/// Parse quota transport data without silently accepting duplicate keys.
pub(crate) fn unique_json(raw: &str) -> serde_json::Result<Value> {
    serde_json::from_str::<UniqueJson>(raw).map(|value| value.0)
}

/// Aguarda pelo ID RPC solicitado e ignora notificações intercalares.
async fn answer(
    output: &mut BufReader<tokio::process::ChildStdout>,
    id: i64,
) -> Result<Value, String> {
    // Notificações assíncronas podem chegar antes da resposta solicitada.
    // Limitar linhas recebidas para não consumir memória indefinidamente.
    for _ in 0..256 {
        // Limitar bytes ANTES de os acumular, mesmo num stream sem newline.
        let mut raw = Vec::new();
        let read = (&mut *output)
            .take(131_074)
            .read_until(b'\n', &mut raw)
            .await
            .map_err(|_| "Falha de leitura do Codex")?;
        if read == 0 {
            return Err("O Codex terminou a comunicação".into());
        }
        if raw.last() == Some(&b'\n') {
            raw.pop();
            if raw.last() == Some(&b'\r') {
                raw.pop();
            }
        }
        if raw.len() > 131_072 {
            return Err("Resposta Codex demasiado extensa".into());
        }
        let line =
            std::str::from_utf8(&raw).map_err(|_| "Resposta Codex não contém UTF-8 válido")?;
        let value = match unique_json(line) {
            Ok(value) => value,
            // Preserve compatibility with non-JSON diagnostic lines, but
            // never skip an ambiguous JSON message and accept a later reply.
            Err(_) if serde_json::from_str::<Value>(line).is_err() => continue,
            Err(_) => return Err("Resposta Codex com chaves JSON ambíguas".into()),
        };
        if value["id"] == id {
            if !value["error"].is_null() {
                return Err("Codex recusou a consulta de limites".into());
            }
            return value["result"]
                .as_object()
                .map(|_| value["result"].clone())
                .ok_or_else(|| "Resposta Codex inválida".to_string());
        }
    }
    Err("Demasiadas mensagens Codex antes da resposta".into())
}

/// Consulta a quota através de um subprocesso Codex de curta duração.
async fn request(bin: &str) -> Result<Value, String> {
    // Execução sem shell, exclusivamente leitura da quota. Não abrir sessões,
    // não iniciar turns e nunca aceder ao ficheiro auth.json.
    let mut child = Command::new(bin)
        .arg("app-server")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| "Codex CLI não encontrado")?;
    let mut input = child.stdin.take().ok_or("Codex sem entrada standard")?;
    let output = child.stdout.take().ok_or("Codex sem saída standard")?;
    let mut output = BufReader::new(output);

    write_rpc(
        &mut input,
        json!({
            "id": 1,
            "method": "initialize",
            "params": {"clientInfo": {
                "name": "apollo_office",
                "title": "Apollo Office",
                "version": env!("CARGO_PKG_VERSION")
            }}
        }),
    )
    .await?;
    answer(&mut output, 1).await?;
    write_rpc(&mut input, json!({"method": "initialized", "params": {}})).await?;
    write_rpc(
        &mut input,
        json!({"id": 2, "method": "account/rateLimits/read"}),
    )
    .await?;
    let result = answer(&mut output, 2).await?;
    drop(input);
    // Encerrar e recolher o subprocesso após a leitura. O kill_on_drop
    // continua a proteger os caminhos de erro ou timeout.
    let _ = child.kill().await;
    Ok(result)
}

/// Executa a consulta oficial com timeout e validação da resposta.
async fn fetch() -> Result<Value, String> {
    let bin = crate::sh::tool("codex");
    let response = tokio::time::timeout(RPC_TIMEOUT, request(&bin))
        .await
        .map_err(|_| "Consulta Codex excedeu 15 segundos")??;
    parse_limits(&response, now()).map_err(str::to_string)
}

/// Atualiza a quota em segundo plano, sem bloquear o servidor HTTP.
pub async fn watch(a: Ax) {
    loop {
        let next = match fetch().await {
            Ok(mut value) => {
                crate::codex_forecast::update(&a.db, &mut value);
                value
            }
            Err(message) => {
                let previous = a
                    .codex_usage
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                if previous["updated_at"].as_i64().is_some() {
                    let mut stale = previous;
                    stale["status"] = json!("stale");
                    stale["message"] = json!(message);
                    stale
                } else {
                    json!({"status":"unavailable","message":message})
                }
            }
        };
        *a.codex_usage.lock().unwrap_or_else(|e| e.into_inner()) = next;
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_codex_windows_by_duration_and_remaining() {
        let raw = json!({
            "rateLimits": {
                "limitId":"codex",
                "primary":{"usedPercent":12,"windowDurationMins":300,"resetsAt":1780000000},
                "secondary":{"usedPercent":41,"windowDurationMins":10080,"resetsAt":1780500000}
            }
        });
        let v = parse_limits(&raw, 111).unwrap();
        assert_eq!(v["five_hour"]["remaining"], 88.0);
        assert_eq!(v["weekly"]["remaining"], 59.0);
        assert_eq!(v["five_hour"]["resets_at"], 1780000000);
        assert_eq!(v["updated_at"], 111);
    }

    #[test]
    fn accepts_weekly_only_or_reversed_windows() {
        let weekly = json!({"rateLimits":{
            "limitId":"codex",
            "primary":{"usedPercent":19.5,"windowDurationMins":10080,"resetsAt":1780000000},
            "secondary":null
        }});
        let v = parse_limits(&weekly, 100).unwrap();
        assert!(v["five_hour"].is_null());
        assert_eq!(v["weekly"]["remaining"], 80.5);
        let reverse = json!({"rateLimits":{"limitId":"codex",
            "primary":{"usedPercent":60,"windowDurationMins":10080,"resetsAt":1780000000},
            "secondary":{"usedPercent":1,"windowDurationMins":300,"resetsAt":1780000200}
        }});
        let v = parse_limits(&reverse, 100).unwrap();
        assert_eq!(v["weekly"]["remaining"], 40.0);
        assert_eq!(v["five_hour"]["remaining"], 99.0);
    }

    #[test]
    fn prefers_explicit_codex_bucket_and_ignores_other_quota_types() {
        let raw = json!({
            "rateLimits":{"limitId":"codex_other",
                "primary":{"usedPercent":99,"windowDurationMins":300,"resetsAt":1780000000}},
            "rateLimitsByLimitId":{"codex":{"limitId":"codex",
                "primary":{"usedPercent":7,"windowDurationMins":300,"resetsAt":1780000000}}}
        });
        assert_eq!(
            parse_limits(&raw, 100).unwrap()["five_hour"]["remaining"],
            93.0
        );
        assert!(parse_limits(
            &json!({"rateLimits":{"limitId":"codex_other","primary":{
                "usedPercent":99,"windowDurationMins":300,"resetsAt":1780000000
            }}}),
            100
        )
        .is_err());
    }

    #[test]
    fn rejects_ambiguous_windows_in_either_order() {
        for duration in [FIVE_HOURS, WEEK] {
            let exhausted =
                json!({"usedPercent":99,"windowDurationMins":duration,"resetsAt":1780000000});
            let available =
                json!({"usedPercent":1,"windowDurationMins":duration,"resetsAt":1780000000});
            let invalid =
                json!({"usedPercent":"1","windowDurationMins":duration,"resetsAt":1780000000});
            for (primary, secondary) in [
                (exhausted.clone(), available.clone()),
                (available.clone(), exhausted.clone()),
                (exhausted.clone(), exhausted),
                (available.clone(), invalid.clone()),
                (invalid, available),
            ] {
                let raw = json!({"rateLimits":{"limitId":"codex","primary":primary,"secondary":secondary}});
                assert!(parse_limits(&raw, 100).is_err());
            }
        }
        let raw = json!({"rateLimits":{"limitId":"codex",
            "primary":{"usedPercent":20,"windowDurationMins":300},
            "secondary":{"usedPercent":"20","windowDurationMins":10080}
        }});
        assert!(parse_limits(&raw, 100).is_err());
    }

    #[test]
    fn malformed_explicit_codex_bucket_cannot_fall_back_to_legacy_quota() {
        let legacy = json!({"primary":{"usedPercent":10,"windowDurationMins":300}});
        for invalid in [Value::Null, json!([]), json!("invalid"), json!(42)] {
            let raw = json!({"rateLimits":legacy,"rateLimitsByLimitId":{"codex":invalid}});
            assert!(parse_limits(&raw, 100).is_err());
        }
        let raw = json!({"rateLimits":legacy,"rateLimitsByLimitId":{"other":{}}});
        assert_eq!(
            parse_limits(&raw, 100).unwrap()["five_hour"]["remaining"],
            90.0
        );
        let mut malformed_id = legacy;
        malformed_id["limitId"] = json!(42);
        assert!(parse_limits(&json!({"rateLimits":malformed_id}), 100).is_err());
    }

    #[test]
    fn malformed_bucket_map_cannot_authorize_legacy_quota() {
        let legacy = json!({"limitId":"codex",
            "primary":{"usedPercent":10,"windowDurationMins":300}});
        for invalid in [json!([]), json!("invalid"), json!(42), json!(false)] {
            let raw = json!({"rateLimits":legacy,"rateLimitsByLimitId":invalid});
            assert!(parse_limits(&raw, 100).is_err());
        }
        for valid in [Value::Null, json!({}), json!({"other":{}})] {
            let raw = json!({"rateLimits":legacy,"rateLimitsByLimitId":valid});
            assert_eq!(
                parse_limits(&raw, 100).unwrap()["five_hour"]["remaining"],
                90.0
            );
        }
        assert_eq!(
            parse_limits(&json!({"rateLimits":legacy}), 100).unwrap()["five_hour"]["remaining"],
            90.0
        );
    }

    #[test]
    fn rejects_invalid_or_absent_values_without_inventing_remaining() {
        for used in [json!(-1), json!(101), json!("50"), Value::Null] {
            let v = json!({"rateLimits":{"limitId":"codex","primary":{
                "usedPercent":used,"windowDurationMins":300,"resetsAt":1780000000
            }}});
            assert!(parse_limits(&v, 100).is_err());
        }
        assert!(parse_limits(&json!({}), 100).is_err());
        assert!(parse_limits(
            &json!({"rateLimits":{"limitId":"codex",
                "primary":{"usedPercent":10,"windowDurationMins":60,"resetsAt":1780000000}
            }}),
            100
        )
        .is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rpc_handshake_is_read_only_and_returns_real_quota_fields() {
        use std::os::unix::fs::PermissionsExt;
        let path = std::env::temp_dir().join(format!(
            "apollo-codex-usage-mock-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let script = r#"#!/bin/sh
[ "$1" = "app-server" ] || exit 4
IFS= read -r hello || exit 5
case "$hello" in *'"method":"initialize"'*) ;; *) exit 6;; esac
printf '%s\n' '{"id":1,"result":{}}'
IFS= read -r ready || exit 7
case "$ready" in *'"method":"initialized"'*) ;; *) exit 8;; esac
IFS= read -r query || exit 9
case "$query" in *'"method":"account/rateLimits/read"'*) ;; *) exit 10;; esac
printf '%s\n' '{"id":2,"result":{"rateLimits":{"limitId":"codex","primary":{"usedPercent":12,"windowDurationMins":300,"resetsAt":1780000000},"secondary":{"usedPercent":41,"windowDurationMins":10080,"resetsAt":1781000000}}}}'
"#;
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        let result = tokio::time::timeout(Duration::from_secs(4), request(path.to_str().unwrap()))
            .await
            .unwrap()
            .unwrap();
        let _ = std::fs::remove_file(&path);
        let parsed = parse_limits(&result, 123).unwrap();
        assert_eq!(parsed["five_hour"]["remaining"], 88.0);
        assert_eq!(parsed["weekly"]["remaining"], 59.0);
        assert_eq!(parsed["five_hour"]["resets_at"], 1780000000);
    }

    #[test]
    fn quota_json_rejects_duplicate_keys_before_normalization() {
        for raw in [
            r#"{"id":2,"id":1}"#,
            r#"{"id":1,"id":2}"#,
            r#"{"result":{"usedPercent":99,"usedPercent":1}}"#,
            r#"{"result":{"usedPercent":1,"usedPercent":99}}"#,
            r#"{"result":[{"opt":true,"\u006fpt":false}]}"#,
        ] {
            assert!(unique_json(raw).is_err());
        }
        let raw = r#"{"id":2,"result":{"a":[null,true,-1,1,1.5,"ok"],"b":{}}}"#;
        assert_eq!(
            unique_json(raw).unwrap(),
            serde_json::from_str::<Value>(raw).unwrap()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rpc_rejects_ambiguous_quota_even_before_valid_reply() {
        use std::os::unix::fs::PermissionsExt;
        let path = std::env::temp_dir().join(format!(
            "apollo-codex-usage-duplicate-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let script = r#"#!/bin/sh
IFS= read -r hello || exit 5
printf '%s\n' '{"id":1,"result":{}}'
IFS= read -r ready || exit 7
IFS= read -r query || exit 9
printf '%s\n' '{"id":2,"result":{"rateLimits":{"primary":{"usedPercent":99,"usedPercent":1,"windowDurationMins":300}}}}'
printf '%s\n' '{"id":2,"result":{"rateLimits":{"primary":{"usedPercent":1,"windowDurationMins":300}}}}'
"#;
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        let result = tokio::time::timeout(Duration::from_secs(4), request(path.to_str().unwrap()))
            .await
            .unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(
            result.unwrap_err(),
            "Resposta Codex com chaves JSON ambíguas"
        );
    }

    #[test]
    fn missing_reset_timestamp_does_not_create_a_fake_countdown() {
        let raw = json!({"rateLimits":{"limitId":"codex",
            "primary":{"usedPercent":25,"windowDurationMins":300}
        }});
        let v = parse_limits(&raw, 100).unwrap();
        assert_eq!(v["five_hour"]["remaining"], 75.0);
        assert!(v["five_hour"]["resets_at"].is_null());
    }
}

#[cfg(test)]
mod reserve_tests {
    use super::*;

    #[test]
    fn forecast_deferral_requires_fresh_valid_estimate_and_live_window() {
        let at = 1_800_000_000_000_i64;
        let baseline = json!({
            "status":"ok","updated_at":at,
            "weekly":{"remaining":60.0,"resets_at":at/1000+86400},
            "weekly_forecast":{"status":"at_risk","estimated":true,
                "method":"recent_24h","observed_hours":4.0,
                "projected_exhaust_at":at/1000+7200}
        });
        assert!(forecast_at_risk(&baseline, at));
        assert!(!hunt_reserve_reached(&baseline, at, 15.0));
        assert!(!forecast_at_risk(&baseline, at + 360_001));
        assert!(!forecast_at_risk(&baseline, at - 1));
        for (field, invalid) in [
            ("status", json!("near_limit")),
            ("estimated", json!(false)),
            ("method", json!("unknown")),
            ("observed_hours", json!(1.0)),
            ("projected_exhaust_at", json!(at / 1000 + 86400)),
            ("projected_exhaust_at", Value::Null),
        ] {
            let mut candidate = baseline.clone();
            candidate["weekly_forecast"][field] = invalid;
            assert!(!forecast_at_risk(&candidate, at), "{field}");
        }
        let mut expired = baseline.clone();
        expired["weekly"]["resets_at"] = json!(at / 1000);
        assert!(!forecast_at_risk(&expired, at));
        let mut stale = baseline;
        stale["status"] = json!("stale");
        assert!(!forecast_at_risk(&stale, at));
    }

    #[test]
    fn impossible_reset_cannot_block_work_or_extend_a_forecast_window() {
        let at = 1_800_000_000_000_i64;
        for (key, duration) in [("five_hour", FIVE_HOURS), ("weekly", WEEK)] {
            let reset = at / 1000 + duration as i64 * 60;
            let mut snapshot = json!({"status":"ok","updated_at":at});
            snapshot[key] = json!({"remaining":0.0,"resets_at":reset});
            assert!(hunt_reserve_reached(&snapshot, at, 0.0));
            snapshot[key]["resets_at"] = json!(reset + 1);
            assert!(!hunt_reserve_reached(&snapshot, at, 15.0));
            // Advancing the clock must not make an invalid observation valid.
            assert!(!hunt_reserve_reached(&snapshot, at + 1000, 15.0));
            snapshot[key]["resets_at"] = json!(i64::MAX);
            assert!(!hunt_reserve_reached(&snapshot, at, 0.0));
        }

        let mut snapshot = json!({
            "status":"ok","updated_at":at,
            "five_hour":{"remaining":0.0,"resets_at":at/1000+3600},
            "weekly":{"remaining":60.0,"resets_at":at/1000+WEEK as i64*60+1},
            "weekly_forecast":{"status":"at_risk","estimated":true,
                "method":"recent_24h","observed_hours":4.0,
                "projected_exhaust_at":at/1000+7200}
        });
        assert!(!forecast_at_risk(&snapshot, at));
        assert!(hunt_reserve_reached(&snapshot, at, 0.0));
        snapshot["weekly"]["resets_at"] = json!(at / 1000 + WEEK as i64 * 60);
        assert!(forecast_at_risk(&snapshot, at));
    }

    #[test]
    fn reserve_uses_fresh_unexpired_windows_only() {
        let at = 1_800_000_000_000_i64;
        let mut snapshot = json!({"status":"ok","updated_at":at-1000,
            "five_hour":{"remaining":70.0,"resets_at":at/1000+3600},
            "weekly":{"remaining":12.0,"resets_at":at/1000+86400}});
        assert!(hunt_reserve_reached(&snapshot, at, 15.0));
        assert!(!hunt_reserve_reached(&snapshot, at, 10.0));
        snapshot["status"] = json!("stale");
        assert!(!hunt_reserve_reached(&snapshot, at, 15.0));
        snapshot["status"] = json!("ok");
        snapshot["updated_at"] = json!(at - 400_000);
        assert!(!hunt_reserve_reached(&snapshot, at, 15.0));
        snapshot["updated_at"] = json!(at - 1000);
        snapshot["weekly"]["resets_at"] = json!(at / 1000 - 1);
        assert!(!hunt_reserve_reached(&snapshot, at, 15.0));
    }
}
