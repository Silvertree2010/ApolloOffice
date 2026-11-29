// Dependency-free static checks for the opt-in Control Room frontend.
// Run with: node --test quality/control-room.test.mjs
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { Script } from "node:vm";

const read = (file) => readFileSync(new URL("../" + file, import.meta.url), "utf8");
const html = read("ui/index.html");
const css = read("ui/control-room.css");
const pixelCss = read("ui/pixel-dashboard.css");
const modern = read("ui/control-room.js");
const panels = read("ui/p.js");
const original = read("ui/o.js");
const handoffs = read("ui/office-motion.js");

test("frontend scripts parse without extra dependencies", () => {
  assert.doesNotThrow(() => new Script(modern, { filename: "control-room.js" }));
  assert.doesNotThrow(() => new Script(original, { filename: "o.js" }));
  assert.doesNotThrow(() => new Script(handoffs, { filename: "office-motion.js" }));
});

test("pixel skin and operational modules load after the original application", () => {
  assert.match(html, /href="control-room\.css"/);
  assert.match(html, /href="pixel-dashboard\.css"/);
  const iO = html.indexOf('src="o.js"');
  const iP = html.indexOf('src="p.js"');
  const iModern = html.indexOf('src="control-room.js"');
  assert.ok(iO >= 0 && iP > iO && iModern > iP);
  assert.doesNotMatch(html, /src="(?:office-motion|office-v2)\.js"/);
  assert.match(modern, /aoProductivityChart/);
  assert.match(modern, /aoMachines/);
  assert.match(modern, /aoStagedPanel/);
  assert.match(modern, /aoTaskFilter/);
});

test("integrated fixes count merged PRs on the tracked default branch", () => {
  assert.match(modern, /Correções integradas/);
  assert.match(modern, /s\.delivery\?\.merged_fixes/);
  assert.doesNotMatch(modern, /byId\("aoMetricDone"\)\.textContent = formatNum\(totals\.done\)/);
  const backend = read("src/web.rs");
  const watcher = read("src/wk.rs");
  assert.match(backend, /"merged_fixes": a\.db\.n/);
  assert.match(backend, /json_extract\(p\.d,'\$\.base'\)=json_extract\(p\.d,'\$\.default_branch'\)/);
  assert.match(watcher, /repo_default_branch/);
  assert.match(watcher, /crate::gh::meta/);
});

test("GitHub issues are shown separately from admitted Apollo jobs", () => {
  assert.match(html, /id="queue-card"/);
  assert.match(html, /id="issueBacklog"/);
  assert.match(html, /id="issueFilter"/);
  assert.match(original, /const renderIssueBacklog = \(\) =>/);
  assert.match(original, /showing up to 80 cached issues/);
  assert.match(original, /scan errors for/);
  assert.match(modern, /id="aoIssues"/);
  assert.match(modern, /Fila de revisão de PRs/);
  assert.match(modern, /Abrir fila completa do steward/);
  assert.match(modern, /s\.pr_steward\?\.total/);
  assert.match(modern, /s\.pr_steward\?\.blocked/);
  assert.match(panels, /summary\?\.states/);
  assert.match(panels, /f\.command/);
  assert.match(panels, /f\.candidate/);
  const steward = read("src/steward.rs");
  const persist = steward.slice(steward.indexOf("fn persist_scan_report("), steward.indexOf("pub async fn scan("));
  assert.match(persist, /transaction_with_behavior\(rusqlite::TransactionBehavior::Immediate\)/);
  assert.match(persist, /let error_key = format!\("steward:error:\{repo\}"\)/);
  assert.match(persist, /tx\.execute\("delete from kv where k=\?1", \[&error_key\]\)\?/);
  assert.match(persist, /if !exact \{\s*return Err/);
  assert.ok(persist.indexOf("delete from kv") < persist.indexOf("tx.commit()?"));
  const scan = steward.slice(steward.indexOf("pub async fn scan("), steward.indexOf("async fn wait_for_next_scan("));
  assert.match(scan, /persist_scan_report\([\s\S]*?\.map_err\([^;\n]*\)\?/);
  assert.ok(scan.indexOf("persist_scan_report(") < scan.indexOf("crate::drop_recovery::scan("));
  assert.ok(scan.indexOf("persist_scan_report(") < scan.indexOf("route_tracked_rebases("));
});

test("all ten original agents have distinct live stations", () => {
  for (const role of ["scout","guard","vet","watcher","hunter","repro","fixer","ci","reviewer","submit"]) {
    assert.match(modern, new RegExp("\\b" + role + "\\b"));
  }
  assert.match(modern, /const stationNodes =/);
  assert.match(modern, /s\.w\?\.\[role\]/);
  assert.match(original, /window\.AO\.subscribeState/);
  assert.match(modern, /A\.subscribeState\(\(s\)/);
  assert.match(handoffs, /A\.subscribeState\(\(s\)/);
});

test("the pilot model assignments have readable provider and model names", () => {
  const start = original.indexOf("  const mdn = (md) =>");
  const end = original.indexOf("  window.AO.mdn = mdn;", start);
  assert.ok(start >= 0 && end > start, "model formatter must be present");
  const mdn = new Script(`(() => {${original.slice(start, end)}; return mdn;})()`)
    .runInNewContext();
  assert.equal(mdn("ollama:qwen3:8b"), "Qwen3 8B · local");
  assert.equal(mdn("codex:gpt-6-luna"), "GPT-6 Luna · ChatGPT");
  assert.equal(mdn("cc:opus"), "Claude Opus");
});

test("motion can be disabled and stays accessible", () => {
  assert.match(css, /prefers-reduced-motion:\s*reduce/);
  assert.match(css, /\.ao-motion-disabled/);
  assert.match(modern, /aoMotion/);
  assert.match(modern, /aoAgentOverlay/);
  assert.match(modern, /aria-modal="true"/);
});

test("no fictional GPU data or percentages of task completion", () => {
  assert.doesNotMatch(modern, /GPU:\s*\d+|Efici[eê]ncia\s*\d+%|successRate/i);
  assert.match(modern, /s\.hst/);
  assert.match(modern, /s\.mg/);
  assert.doesNotMatch(modern, /Ações Rápidas|Nova tarefa|Executar testes/);
});

test("the pixel canvas is the active office inside the live dashboard", () => {
  assert.match(original, /window\.AO\?\.disablePixelArt \|\| \(window\.AO\?\.modernRoom && !window\.AO\?\.pixelDashboard\)/);
  assert.match(original, /cv\.parentElement \|\| \$\("stage"\)/);
  assert.match(modern, /pixelCanvas && pixelOffice/);
  assert.match(modern, /A\.pixelDashboard = true/);
  assert.match(modern, /A\.modernRoom = false/);
  assert.match(modern, /A\.disablePixelArt = false/);
  assert.match(pixelCss, /\.ao-office > #cv/);
  assert.match(pixelCss, /image-rendering:pixelated/);
  assert.match(modern, /legacy\.replaceWith/);
});


test("live lists are not rebuilt on identical status updates", () => {
  assert.match(modern, /lastListSignature/);
  assert.match(modern, /signature === lastListSignature/);
  assert.match(modern, /lastDetailSignature/);
});

test("handoffs are grounded and safely cancelled", () => {
  assert.match(handoffs, /prior\.stage === next\.stage/);
  assert.match(handoffs, /previous\.get\(id\)/);
  assert.match(handoffs, /stateAllowed\(s\)/);
  assert.match(handoffs, /animation\.oncancel = finish/);
  assert.match(handoffs, /finish\(\);\s*console\.warn/);
});


test("live events use an isolated subscription channel", () => {
  assert.match(original, /const stateListeners = new Set\(\)/);
  assert.match(original, /const notifyState = \(state\)/);
  assert.match(original, /try \{ listener\(state\); \} catch \(error\)/);
  assert.match(original, /finally \{\s*notifyState\(s\)/);
  assert.match(modern, /unsubscribe = A\.subscribeState/);
  assert.match(handoffs, /const unsubscribe = A\.subscribeState/);
});

test("actual command and mood telemetry drive visual reactions", () => {
  assert.match(modern, /worker\.cmds/);
  assert.match(modern, /lastCommands\(w\)/);
  assert.match(modern, /el\.dataset\.lastCommand !== commandKey/);
  assert.match(modern, /Object\.hasOwn\(resultText, w\.mood\)/);
  assert.match(modern, /label\.textContent = cmd\.slice\(0, 160\)/);
  assert.match(css, /ao-command-sweep/);
  assert.match(css, /ao-result-mark/);
});

test("metrics and host connectivity never imply unavailable totals", () => {
  assert.match(modern, /Total registado no sistema/);
  assert.match(modern, /PRs abertos/);
  assert.match(modern, /Relatório do steward/);
  assert.match(modern, /countTotals\(s\)/);
  assert.match(modern, /key !== "done" && key !== "drop"/);
  assert.match(modern, /age < 120_000/);
  assert.match(modern, /Dados recentes/);
  assert.match(modern, /Por confirmar/);
  assert.match(modern, /Serviços externos indisponíveis/);
});

test("buttons do not offer unavailable PR links", () => {
  assert.match(modern, /attr === "data-pr-url" && !val/);
  assert.match(modern, /disabled title="Ligação indisponível"/);
  assert.match(modern, /aria-expanded/);
});


test("initial loading and fallback do not leave zombie status timers", () => {
  assert.match(modern, /const startedAt = Date\.now\(\)/);
  assert.match(modern, /lastStateAt \|\| startedAt/);
  assert.match(modern, /if \(staleTimer !== null\) clearInterval\(staleTimer\)/);
  assert.match(modern, /!healthy \|\| !app\.isConnected/);
});


test("initial agent states are unknown rather than fictitious idle activity", () => {
  assert.match(modern, /data-mode="unknown"/);
  assert.match(modern, /A ligar…/);
  assert.match(css, /data-mode="unknown"/);
});

test("all pipeline values derive from the server's untruncated status counts", () => {
  assert.match(modern, /const pipelineSteps = \[/);
  assert.match(modern, /const renderPipeline = \(s\)/);
  assert.match(modern, /const counts = s\.n && typeof s\.n === "object" \? s\.n : \{\}/);
  assert.match(modern, /renderPipeline\(s\)/);
  assert.match(modern, /lastPipelineSignature/);
  assert.match(css, /\.ao-pipeline-stage\.is-busy/);
});

test("celebrations require a recently observed finished job and reduced-motion permission", () => {
  assert.match(modern, /const activeJob = w\.job;/);
  assert.match(modern, /String\(job\.id\) === priorJob/);
  assert.match(modern, /age >= 0 && age <= 60_000/);
  assert.match(modern, /prefers-reduced-motion: reduce/);
});


test("authoritative worker status wins over unassigned queued jobs", () => {
  assert.match(modern, /if \(w\.st === "work"\) return "work"/);
  assert.doesNotMatch(modern, /safeArray\(s\?\.q\)\.some/);
  assert.doesNotMatch(modern, /workerStages\[role\]/);
  assert.match(modern, /if \(!s\?\.w \|\| !Object\.hasOwn\(s\.w, role\)\) return "unknown"/);
  assert.match(modern, /const activeJob = w\.job;/);
});


test("fallback releases global keyboard and visibility listeners", () => {
  assert.match(modern, /document\.removeEventListener\("keydown", onModalKeydown\)/);
  assert.match(modern, /document\.removeEventListener\("visibilitychange", onVisibilityChange\)/);
  assert.match(modern, /A\.stopOfficeMotion\?\.\(\)/);
  assert.match(modern, /if \(!healthy\) return;\s*\/\/ Keep the connection/);
});

test("handoff engine supports explicit unmount disposal", () => {
  assert.match(handoffs, /const dispose = \(\) => \{/);
  assert.match(handoffs, /motionControl\?\.removeEventListener\?\./);
  assert.match(handoffs, /document\.removeEventListener\?\.\("visibilitychange"/);
  assert.match(handoffs, /A\.stopOfficeMotion = dispose/);
});


test("the pixel office leads the detailed workflow modules", () => {
  const iMetrics = modern.indexOf('<section class="ao-metrics"');
  const iPipeline = modern.indexOf('<section class="ao-panel ao-pipeline-panel"');
  const iOperations = modern.indexOf('<section class="ao-operations-grid"');
  const iOffice = modern.indexOf('<section class="ao-primary-grid"');
  assert.ok(iMetrics >= 0 && iOffice > iMetrics && iPipeline > iOffice && iOperations > iPipeline);
});

test("approval is not conflated with automated gate and submission", () => {
  assert.match(modern, /label: "Validação", statuses: \["gate"\]/);
  assert.match(modern, /label: "Aprovação", statuses: \["approve"\]/);
  assert.match(modern, /label: "Submissão", statuses: \["submit"\]/);
  assert.doesNotMatch(modern, /label: "Aprovação", statuses: \["gate", "approve", "submit"\]/);
});


test("agent detail never fabricates per-worker token usage absent from Rust state", () => {
  assert.doesNotMatch(modern, /Tokens hoje/);
  assert.doesNotMatch(modern, /\bw\.tk\b/);
  assert.match(modern, /"Comandos recentes"/);
});


test("stale agent detail does not advertise historical work as current", () => {
  assert.match(modern, /const stale = app\.classList\.contains\("ao-data-stale"\)/);
  assert.match(modern, /const stage = stale \? "unknown" : mode\(snapshot, role\)/);
  assert.match(modern, /"Por confirmar — dados desatualizados"/);
  assert.match(modern, /"Último registo: " \+ current/);
  assert.match(modern, /"Último registo: " \+ current/);
});
