/* Painel de limites reais Codex, sem scraping nem leitura de credenciais. */
(() => {
  "use strict";
  const A = window.AO;
  if (!A || typeof A.subscribeState !== "function") return;
  const modern = !!document.getElementById("aoControlRoom");
  const target = modern ? document.querySelector(".ao-bottom-grid") : document.querySelector(".side");
  if (!target || document.getElementById("codexQuota")) return;

  const panel = document.createElement(modern ? "article" : "section");
  panel.id = "codexQuota";
  panel.className = modern ? "ao-panel codex-quota-card" : "card codex-quota-card";
  panel.setAttribute("aria-label", "Limites de utilização do Codex");
  panel.innerHTML = [
    '<div class="codex-quota-head"><h2>Utilização Codex</h2>',
    '<span class="codex-quota-source" id="codexQuotaStatus" role="status">A consultar…</span></div>',
    '<div class="codex-quota-window" data-codex-window="five_hour">',
    '  <div class="codex-quota-line"><strong>Limite de 5 horas</strong><span data-remaining>—</span></div>',
    '  <div class="codex-quota-bar" role="progressbar" aria-label="Quota disponível em 5 horas" aria-valuemin="0" aria-valuemax="100"><i></i></div>',
    '  <div class="codex-quota-reset" data-reset>Reposição: —</div>',
    '</div>',
    '<div class="codex-quota-window" data-codex-window="weekly">',
    '  <div class="codex-quota-line"><strong>Limite semanal</strong><span data-remaining>—</span></div>',
    '  <div class="codex-quota-bar" role="progressbar" aria-label="Quota semanal disponível" aria-valuemin="0" aria-valuemax="100"><i></i></div>',
    '  <div class="codex-quota-reset" data-reset>Reposição: —</div>',
    '  <div class="codex-quota-prediction" id="codexWeeklyForecast" role="status" aria-live="polite">A recolher histórico para estimar o risco semanal…</div>',
    '</div>',
    '<div class="codex-quota-prediction" id="codexBackgroundPolicy" role="status">A consultar política preventiva…</div>',
    '<div class="codex-quota-footer" id="codexQuotaUpdated">A aguardar leitura do Codex CLI</div>'
  ].join("");
  if (!modern) {
    const log = target.querySelector("#log")?.closest(".card");
    if (log) target.insertBefore(panel, log);
    else target.append(panel);
  } else target.append(panel);

  const status = panel.querySelector("#codexQuotaStatus");
  const footer = panel.querySelector("#codexQuotaUpdated");
  const prediction = panel.querySelector("#codexWeeklyForecast");
  const policy = panel.querySelector("#codexBackgroundPolicy");
  const nodes = {
    five_hour: panel.querySelector('[data-codex-window="five_hour"]'),
    weekly: panel.querySelector('[data-codex-window="weekly"]')
  };
  let usage = null;
  let serverTime = NaN;
  let receivedAt = 0;
  // A base temporal é a hora do servidor, atualizada pelo relógio monotónico.
  // Evita contagens incorretas quando os relógios locais divergem.
  const validTime = (at) => Number.isSafeInteger(at) && at > 0
    && Number.isFinite(new Date(at).getTime());
  const nowMs = () => validTime(serverTime)
    ? serverTime + Math.max(0, performance.now() - receivedAt) : Date.now();
  const formatter = new Intl.DateTimeFormat("pt-PT", {
    day: "2-digit", month: "short", hour: "2-digit", minute: "2-digit"
  });
  const clock = new Intl.DateTimeFormat("pt-PT", {
    hour: "2-digit", minute: "2-digit", second: "2-digit"
  });
  const duration = (seconds) => {
    if (seconds <= 0) return "Reposição prevista; aguarda nova leitura";
    const days = Math.floor(seconds / 86400);
    const hours = Math.floor((seconds % 86400) / 3600);
    const minutes = Math.floor((seconds % 3600) / 60);
    if (days) return days + " d " + hours + " h " + minutes + " min";
    if (hours) return hours + " h " + minutes + " min";
    return minutes + " min " + (seconds % 60) + " s";
  };
  const validReset = (w) => Number.isSafeInteger(w?.resets_at)
    && validTime(w.resets_at * 1000);
  const currentWindow = (w) => validReset(w) && w.resets_at * 1000 > nowMs()
    && typeof w.remaining === "number" && Number.isFinite(w.remaining)
    && w.remaining >= 0 && w.remaining <= 100;
  const renderWindow = (name, live) => {
    const node = nodes[name], w = usage?.[name];
    const amount = node.querySelector("[data-remaining]");
    const bar = node.querySelector('[role="progressbar"]');
    const fill = bar.querySelector("i");
    const reset = node.querySelector("[data-reset]");
    const remaining = typeof w?.remaining === "number" && Number.isFinite(w.remaining)
      && w.remaining >= 0 && w.remaining <= 100 ? w.remaining : null;
    const current = live && currentWindow(w);
    node.classList.toggle("codex-quota-missing", !current);
    node.classList.toggle("codex-quota-low", current && remaining <= 20);
    if (!current) {
      amount.textContent = remaining === null ? "Indisponível"
        : Math.round(remaining * 10) / 10 + "% (última leitura)";
      bar.removeAttribute("aria-valuenow");
      fill.style.width = "0%";
      reset.textContent = remaining === null ? "Sem dados para esta janela"
        : !validReset(w) ? "Hora de reposição indisponível; valor histórico"
        : w.resets_at * 1000 <= nowMs() ? "Período terminado; aguarda nova leitura"
        : "Dados anteriores; aguarda nova leitura";
      return;
    }
    const pct = Math.round(remaining * 10) / 10;
    amount.textContent = pct.toLocaleString("pt-PT", { maximumFractionDigits: 1 }) + "% restante";
    fill.style.width = pct + "%";
    bar.setAttribute("aria-valuenow", String(pct));
    const remainingSec = Math.ceil(w.resets_at - nowMs() / 1000);
    reset.textContent = duration(remainingSec) + " · " + formatter.format(new Date(w.resets_at * 1000));
  };
  const renderForecast = (live) => {
    const f = usage?.weekly_forecast;
    let level = "unknown";
    let message = "A recolher histórico para estimar o risco semanal (mínimo 2 h).";
    if (!live) {
      message = "Previsão suspensa: é necessária uma leitura Codex atualizada.";
    } else if (!currentWindow(usage?.weekly)) {
      message = "A aguardar uma leitura válida do período semanal atual.";
    } else if (usage?.weekly?.remaining === 0) {
      level = "exhausted";
      message = "Quota semanal esgotada. Aguarde a próxima reposição.";
    } else if (f?.status === "expired") {
      message = "A aguardar os limites do novo período semanal.";
    } else if (f?.status === "unavailable") {
      message = "Sem dados suficientes da quota semanal para prever o consumo.";
    } else if (f?.status === "low_use") {
      level = "low";
      message = "Consumo pouco significativo no período observado; sem esgotamento projetado neste ritmo.";
    } else if (["at_risk", "near_limit", "on_track"].includes(f?.status)) {
      const hrs = f.observed_hours;
      const at = f.projected_exhaust_at;
      const validProjection = Number.isSafeInteger(at) && validTime(at * 1000);
      if (f.estimated !== true || !Number.isFinite(hrs) || hrs < 2 || hrs > 24
        || (f.status !== "on_track" && !validProjection)) {
        prediction.textContent = "Previsão indisponível: dados de estimativa inválidos.";
        prediction.dataset.risk = "unknown";
        return;
      }
      const period = " (últimas " + hrs.toLocaleString("pt-PT", { maximumFractionDigits: 1 }) + " h)";
      const date = validProjection
        ? formatter.format(new Date(at * 1000)) : "hora não disponível";
      if (f.status === "at_risk") {
        level = "risk";
        message = "Risco de esgotamento antes da reposição" + period + ". Previsão: " + date + ".";
      } else if (f.status === "near_limit") {
        level = "near";
        message = "Previsão próxima da reposição" + period + ". Esgotamento estimado: " + date + ".";
      } else {
        level = "ok";
        message = "Ao ritmo observado, não deverá esgotar antes da reposição" + period + ".";
      }
      message += " Estimativa, não garantia.";
    }
    if (prediction.textContent !== message) prediction.textContent = message;
    prediction.dataset.risk = level;
  };
  const renderPolicy = (live) => {
    const p = usage?.background_policy;
    const age = validTime(p?.observed_at) ? nowMs() - p.observed_at : Infinity;
    // The policy is a historical server decision. Do not retain it across
    // a quota-window boundary while waiting for the next server snapshot.
    const windowChanged = ["five_hour", "weekly"].some(name => {
      const w = usage?.[name];
      return validReset(w) && w.resets_at * 1000 > p?.observed_at
        && w.resets_at * 1000 <= nowMs();
    });
    let message = "Política preventiva: a aguardar avaliação do servidor.";
    if (p?.scope === "codex_background" && Number.isFinite(age) && age >= 0 && age <= 360000) {
      if (!live || p.fresh !== true || windowChanged
        || !["five_hour", "weekly"].some(name => currentWindow(usage?.[name]))) {
        message = "Política preventiva: quota atual desconhecida; aguarda nova leitura.";
      } else if (p.slot_occupied === true) {
        message = "Última avaliação: vaga Codex de baixa prioridade ocupada; novas chamadas aguardam. Não é uma reserva de tokens.";
      } else if (p.reason === "measured_reserve") {
        message = "Última decisão: reserva de quota medida atingida; novas tarefas Codex de baixa prioridade adiadas.";
      } else if (p.reason === "forecast_risk") {
        message = "Última decisão: novas tarefas Codex de baixa prioridade adiadas por risco estimado, não por quota esgotada.";
      } else if (p.reason === null) {
        message = p.forecast_enabled === true
          ? "Política preventiva ativa; sem adiamento por quota na última avaliação."
          : "Previsão preventiva desativada; reserva medida mantém-se ativa.";
      }
    }
    policy.textContent = message;
  };
  const refresh = () => {
    if (!panel.isConnected) return;
    const at = usage?.updated_at;
    const age = validTime(at) ? nowMs() - at : Infinity;
    const live = validTime(serverTime) && usage?.status === "ok" && age >= 0 && age <= 360000
      && ["five_hour", "weekly"].some(name => currentWindow(usage?.[name]));
    const historical = age < Infinity;
    status.textContent = live ? "Atualizado" : usage?.status === "loading"
      ? "A consultar…" : historical ? "Dados anteriores" : "Sem ligação";
    status.classList.toggle("codex-quota-status-ok", live);
    if (historical) {
      footer.textContent = "Leitura às " + clock.format(new Date(at)) +
        (live ? " · consulta automática a cada 3 min" : " · dados desatualizados");
    } else {
      footer.textContent = usage?.status === "loading"
        ? "A consultar o Codex CLI…" : "Sem dados: confirme a autenticação do Codex CLI";
    }
    renderWindow("five_hour", live);
    renderWindow("weekly", live);
    renderForecast(live);
    renderPolicy(live);
  };
  const receiveState = (s) => {
    serverTime = s?.t;
    receivedAt = performance.now();
    usage = s?.codex_usage || null;
    refresh();
  };
  A.subscribeState(receiveState);
  // O primeiro /api/state pode chegar antes de este script ser carregado.
  // Reutilizar o snapshot existente evita deixar a previsão por inicializar
  // até ao próximo polling/WebSocket.
  if (A.S) receiveState(A.S);
  const timer = setInterval(() => {
    if (!panel.isConnected) { clearInterval(timer); return; }
    refresh();
  }, 1000);
})();
