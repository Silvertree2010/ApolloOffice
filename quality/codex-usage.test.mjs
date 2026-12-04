// Regression: a Codex snapshot can arrive before the quota script is loaded.
// Run with: node --test quality/codex-usage.test.mjs
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { Script } from "node:vm";

const script = readFileSync(new URL("../ui/codex-usage.js", import.meta.url), "utf8");

function element() {
  return {
    textContent: "",
    style: {},
    dataset: {},
    attributes: {},
    isConnected: true,
    classList: { toggle() {} },
    setAttribute(key, value) { this.attributes[key] = value; },
    removeAttribute(key) { delete this.attributes[key]; },
    querySelector() { return null; }
  };
}

function quotaWindow() {
  const node = element();
  const amount = element();
  const bar = element();
  const fill = element();
  const reset = element();
  bar.querySelector = (selector) => selector === "i" ? fill : null;
  node.querySelector = (selector) => ({
    "[data-remaining]": amount,
    '[role="progressbar"]': bar,
    "[data-reset]": reset
  })[selector] || null;
  return node;
}

function createHarness(initial) {
  const status = element();
  const footer = element();
  const forecast = element();
  const policy = element();
  const windows = { five_hour: quotaWindow(), weekly: quotaWindow() };
  const panel = element();
  panel.querySelector = (selector) => ({
    "#codexQuotaStatus": status,
    "#codexQuotaUpdated": footer,
    "#codexWeeklyForecast": forecast,
    "#codexBackgroundPolicy": policy,
    '[data-codex-window="five_hour"]': windows.five_hour,
    '[data-codex-window="weekly"]': windows.weekly
  })[selector] || null;
  const side = {
    querySelector() { return null; },
    append(child) { this.child = child; }
  };
  let listener, tick;
  let monotonic = 1000;
  const AO = {
    S: initial,
    subscribeState(fn) { listener = fn; return () => {}; }
  };
  const document = {
    getElementById() { return null; },
    querySelector(selector) { return selector === ".side" ? side : null; },
    createElement() { return panel; }
  };
  const context = {
    window: { AO }, document, Intl, Date,
    performance: { now: () => monotonic },
    setInterval: (fn) => { tick = fn; return 1; }, clearInterval() {}
  };
  new Script(script, { filename: "codex-usage.js" }).runInNewContext(context);
  return { status, forecast, policy, windows, send: (next) => listener(next), side,
    advance: (ms) => { monotonic += ms; tick(); } };
}

function snapshot(status) {
  const now = Date.UTC(2026, 10, 11, 9, 0, 0);
  return {
    t: now,
    codex_usage: {
      status: "ok",
      updated_at: now,
      five_hour: { remaining: 88, resets_at: now / 1000 + 1800 },
      weekly: { remaining: 59, resets_at: now / 1000 + 400000 },
      weekly_forecast: {
        status,
        observed_hours: 12,
        projected_exhaust_at: now / 1000 + 72000,
        estimated: true
      }
    }
  };
}

test("late quota subscriber replays the initial near-limit snapshot", () => {
  const h = createHarness(snapshot("near_limit"));
  assert.equal(h.status.textContent, "Atualizado");
  assert.match(h.forecast.textContent, /Previsão próxima da reposição/);
  assert.match(h.forecast.textContent, /Estimativa, não garantia/);
  assert.equal(h.forecast.dataset.risk, "near");
});

test("future server snapshots replace the replayed forecast", () => {
  const h = createHarness(snapshot("near_limit"));
  h.send(snapshot("at_risk"));
  assert.match(h.forecast.textContent, /Risco de esgotamento/);
  assert.equal(h.forecast.dataset.risk, "risk");
  const stale = snapshot("near_limit");
  stale.codex_usage.status = "stale";
  stale.codex_usage.updated_at -= 30 * 60_000;
  h.send(stale);
  assert.match(h.forecast.textContent, /Previsão suspensa/);
  assert.equal(h.forecast.dataset.risk, "unknown");
});

test("background policy distinguishes measured reserve, estimate and stale telemetry", () => {
  const initial = snapshot("at_risk");
  initial.codex_usage.background_policy = {
    scope: "codex_background", observed_at: initial.t, fresh: true,
    reason: "forecast_risk", forecast_enabled: true
  };
  const h = createHarness(initial);
  assert.match(h.policy.textContent, /risco estimado, não por quota esgotada/);
  const measured = structuredClone(initial);
  measured.codex_usage.background_policy.reason = "measured_reserve";
  h.send(measured);
  assert.match(h.policy.textContent, /reserva de quota medida/);
  const stale = structuredClone(initial);
  stale.codex_usage.updated_at -= 360001;
  h.send(stale);
  assert.equal(h.status.textContent, "Dados anteriores");
  assert.match(h.policy.textContent, /quota atual desconhecida/);
  assert.match(h.forecast.textContent, /Previsão suspensa/);
  const disabled = structuredClone(initial);
  disabled.codex_usage.background_policy.reason = null;
  disabled.codex_usage.background_policy.forecast_enabled = false;
  h.send(disabled);
  assert.match(h.policy.textContent, /Previsão preventiva desativada/);
  const future = structuredClone(initial);
  future.codex_usage.updated_at += 1;
  h.send(future);
  assert.equal(h.status.textContent, "Dados anteriores");
});

test("expired quota window loses current percentage and forecast even without new server data", () => {
  const initial = snapshot("at_risk");
  initial.codex_usage.weekly.resets_at = initial.t / 1000 + 1;
  initial.codex_usage.weekly.remaining = 0;
  initial.codex_usage.background_policy = {
    scope: "codex_background", observed_at: initial.t, fresh: true,
    reason: "measured_reserve", forecast_enabled: true
  };
  const h = createHarness(initial);
  const weekly = h.windows.weekly;
  const amount = weekly.querySelector("[data-remaining]");
  const bar = weekly.querySelector('[role="progressbar"]');
  assert.equal(bar.attributes["aria-valuenow"], "0");
  assert.match(h.forecast.textContent, /Quota semanal esgotada/);
  h.advance(1000);
  assert.match(amount.textContent, /última leitura/);
  assert.equal(bar.attributes["aria-valuenow"], undefined);
  assert.equal(bar.querySelector("i").style.width, "0%");
  assert.match(h.forecast.textContent, /período semanal atual/);
  assert.match(h.policy.textContent, /quota atual desconhecida/);
  assert.equal(h.status.textContent, "Atualizado"); // five-hour window still live
  h.send(snapshot("on_track"));
  assert.equal(bar.attributes["aria-valuenow"], "59");
  assert.match(h.forecast.textContent, /Ao ritmo observado/);
});

test("stale, invalid-reset and future quota never appear as current measurements", () => {
  const initial = snapshot("at_risk");
  const h = createHarness(initial);
  const weekly = h.windows.weekly;
  const bar = weekly.querySelector('[role="progressbar"]');
  h.advance(360001);
  assert.equal(h.status.textContent, "Dados anteriores");
  assert.equal(bar.attributes["aria-valuenow"], undefined);
  assert.match(weekly.querySelector("[data-remaining]").textContent, /última leitura/);
  for (const reset of [null, "99999999999", Number.MAX_SAFE_INTEGER]) {
    const next = snapshot("at_risk");
    next.codex_usage.weekly.resets_at = reset;
    h.send(next);
    assert.equal(bar.attributes["aria-valuenow"], undefined);
    assert.match(h.forecast.textContent, /período semanal atual/);
  }
  const future = snapshot("at_risk");
  future.codex_usage.updated_at += 1;
  h.send(future);
  assert.equal(bar.attributes["aria-valuenow"], undefined);
});

test("occupied background slot is reported separately from quota exhaustion", () => {
  const initial = snapshot("on_track");
  initial.codex_usage.background_policy = {
    scope: "codex_background", observed_at: initial.t, fresh: true,
    reason: null, forecast_enabled: false, slot_occupied: true
  };
  const h = createHarness(initial);
  assert.match(h.policy.textContent, /vaga Codex de baixa prioridade ocupada/);
  assert.match(h.policy.textContent, /Não é uma reserva de tokens/);
  const released = structuredClone(initial);
  released.codex_usage.background_policy.slot_occupied = false;
  h.send(released);
  assert.match(h.policy.textContent, /Previsão preventiva desativada/);
  const stale = structuredClone(initial);
  stale.codex_usage.updated_at -= 360001;
  h.send(stale);
  assert.match(h.policy.textContent, /quota atual desconhecida/);
});


test("malformed quota timestamps and forecasts cannot interrupt rendering", () => {
  const h = createHarness(snapshot("at_risk"));
  const bar = h.windows.weekly.querySelector('[role="progressbar"]');
  for (const invalid of [Number.MAX_SAFE_INTEGER, "1780000000", null, -1, 1.5]) {
    const next = snapshot("at_risk");
    next.codex_usage.weekly_forecast.projected_exhaust_at = invalid;
    assert.doesNotThrow(() => h.send(next));
    assert.equal(h.forecast.dataset.risk, "unknown");
    assert.match(h.forecast.textContent, /dados de estimativa inválidos/);
    assert.equal(bar.attributes["aria-valuenow"], "59");
  }
  for (const invalid of [Number.MAX_SAFE_INTEGER, String(snapshot("at_risk").t), null]) {
    const next = snapshot("at_risk");
    next.codex_usage.updated_at = invalid;
    assert.doesNotThrow(() => h.send(next));
    assert.equal(bar.attributes["aria-valuenow"], undefined);
    assert.equal(h.status.textContent, "Sem ligação");
  }
  const invalidServerTime = snapshot("at_risk");
  invalidServerTime.t = String(invalidServerTime.t);
  h.send(invalidServerTime);
  assert.equal(bar.attributes["aria-valuenow"], undefined);
  const mismatch = snapshot("exhausted");
  h.send(mismatch);
  assert.notEqual(h.forecast.dataset.risk, "exhausted");
  const valid = snapshot("on_track");
  valid.codex_usage.weekly_forecast.projected_exhaust_at = null;
  h.send(valid);
  assert.equal(h.forecast.dataset.risk, "ok");
  assert.equal(bar.attributes["aria-valuenow"], "59");
  h.send(snapshot("at_risk"));
  assert.equal(h.forecast.dataset.risk, "risk");
});
