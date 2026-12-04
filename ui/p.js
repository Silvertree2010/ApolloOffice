(() => {
  const A = window.AO, { get, post, esc, $ } = A;
  const dr = $("dr"), T = $("drT"), B = $("drB");
  let cur = "", cfg = null, ck = null, jid = 0;

  const show = (t, k) => { cur = k; T.textContent = t; dr.hidden = false; };
  const hide = () => { dr.hidden = true; cur = ""; jid = 0; };
  $("drX").onclick = hide;
  dr.onclick = (e) => { if (e.target === dr) hide(); };
  document.addEventListener("keydown", (e) => { if (e.key === "Escape" && !dr.hidden) hide(); });

  const yes = (v) => v === 1 || v === true;
  const tg = (n, v, l) => `<label class="ck"><input type="checkbox" name="${n}" ${yes(v) ? "checked" : ""}> ${l}</label>`;
  const fv = (f) => {
    const o = {};
    for (const e of f.querySelectorAll("[name]")) o[e.name] = e.type === "checkbox" ? e.checked : e.type === "number" ? Number(e.value) : e.value;
    return o;
  };
  const usd = (v) => v == null ? "–" : "$" + (v > 0 && v < 0.01 ? v.toFixed(4) : v.toFixed(2));
  A.usd = usd;
  const busy = (b, on, t) => { b.disabled = on; if (t) b.textContent = t; };


  const tok = (s) => s.match(/\s+|\w+|[^\w\s]/g) || [];
  const wd = (a, b) => {
    const x = tok(a), y = tok(b), n = x.length, m = y.length;
    if (n * m > 40000 || !n || !m) return [esc(a), esc(b)];
    const L = Array.from({ length: n + 1 }, () => new Uint16Array(m + 1));
    for (let i = n - 1; i >= 0; i--) for (let j = m - 1; j >= 0; j--) L[i][j] = x[i] === y[j] ? L[i + 1][j + 1] + 1 : Math.max(L[i + 1][j], L[i][j + 1]);
    if (L[0][0] * 2 < Math.max(n, m)) return [esc(a), esc(b)];
    let i = 0, j = 0, A = "", B = "";
    while (i < n || j < m) {
      if (i < n && j < m && x[i] === y[j]) { A += esc(x[i]); B += esc(y[j]); i++; j++; }
      else if (j < m && (i >= n || L[i][j + 1] >= L[i + 1][j])) { B += `<mark>${esc(y[j])}</mark>`; j++; }
      else { A += `<mark>${esc(x[i])}</mark>`; i++; }
    }
    return [A.replace(/<\/mark><mark>/g, ""), B.replace(/<\/mark><mark>/g, "")];
  };
  const pf = (d) => {
    const fs = [];
    let f = null, o = 0, n = 0, D = [], P = [];
    const fl = () => {
      const k = Math.min(D.length, P.length);
      for (let i = 0; i < Math.max(D.length, P.length); i++) {
        if (i < k) { const [a, b] = wd(D[i][1], P[i][1]); f.r.push({ t: "p", o: D[i][0], n: P[i][0], a, b }); }
        else if (i < D.length) f.r.push({ t: "d", o: D[i][0], a: esc(D[i][1]) });
        else f.r.push({ t: "a", n: P[i][0], b: esc(P[i][1]) });
      }
      D = []; P = [];
    };
    const ls = (d || "").split("\n");
    if (ls.length && ls[ls.length - 1] === "") ls.pop();
    for (const l of ls) {
      if (l.startsWith("diff --git")) { if (f) fl(); f = { nm: l.replace(/^diff --git a\/(.*) b\/.*$/, "$1"), r: [], ad: 0, rm: 0 }; fs.push(f); continue; }
      if (!f) { f = { nm: "", r: [], ad: 0, rm: 0 }; fs.push(f); }
      if (l.startsWith("@@")) { fl(); const m = l.match(/^@@ -(\d+)(?:,\d+)? \+(\d+)/); o = m ? +m[1] : 0; n = m ? +m[2] : 0; f.r.push({ t: "h", s: esc(l) }); continue; }
      if (/^(index |--- |\+\+\+ |new file|deleted file|similarity|rename |old mode|new mode|Binary)/.test(l) && !f.r.length) { if (l.startsWith("+++ ") && !f.nm) f.nm = l.slice(6); continue; }
      if (l.startsWith("-")) { D.push([o++, l.slice(1)]); f.rm++; continue; }
      if (l.startsWith("+")) { P.push([n++, l.slice(1)]); f.ad++; continue; }
      fl();
      if (l.startsWith("\\")) continue;
      if (!f.r.length && !l) continue;
      f.r.push({ t: "c", o: o++, n: n++, s: esc(l.slice(1)) });
    }
    if (f) fl();
    return fs.filter((x) => x.r.length || x.nm);
  };
  let dm = "u";
  try { dm = localStorage.getItem("ao.dm") || "u"; } catch {}
  let ldf = "";
  const dview = (d) => {
    ldf = d || "";
    const fs = pf(d);
    if (!fs.length) return `<div class="dv"><div class="empty">no diff</div></div>`;
    const ln = (x) => `<td class="ln">${x ?? ""}</td>`;
    const U = (r) => r.t === "h" ? `<tr class="hh"><td colspan="3">${r.s}</td></tr>` : r.t === "c" ? `<tr>${ln(r.o)}${ln(r.n)}<td class="cd"> ${r.s}</td></tr>` : (r.t === "p" || r.t === "d" ? `<tr class="rm">${ln(r.o)}${ln()}<td class="cd">-${r.a}</td></tr>` : "") + (r.t === "p" || r.t === "a" ? `<tr class="ad">${ln()}${ln(r.n)}<td class="cd">+${r.b}</td></tr>` : "");
    const Sp = (r) => r.t === "h" ? `<tr class="hh"><td colspan="4">${r.s}</td></tr>` : r.t === "c" ? `<tr>${ln(r.o)}<td class="cd">${r.s}</td>${ln(r.n)}<td class="cd">${r.s}</td></tr>` : `<tr>${r.t === "a" ? `${ln()}<td class="cd e"></td>` : `${ln(r.o)}<td class="cd rm">${r.a}</td>`}${r.t === "d" ? `${ln()}<td class="cd e"></td>` : `${ln(r.n)}<td class="cd ad">${r.b}</td>`}</tr>`;
    return `<div class="dv"><div class="dvh"><span>${fs.length} ${fs.length === 1 ? "file" : "files"} · <span class="ok2">+${fs.reduce((s, f) => s + f.ad, 0)}</span> <span class="bad2">−${fs.reduce((s, f) => s + f.rm, 0)}</span></span><span class="sp"></span><div class="tabs"><button type="button" data-dm="u" class="${dm === "u" ? "on" : ""}">unified</button><button type="button" data-dm="s" class="${dm === "s" ? "on" : ""}">split</button></div></div>
      ${fs.map((f) => `<details open><summary><span class="fn">${esc(f.nm)}</span><span class="ok2">+${f.ad}</span> <span class="bad2">−${f.rm}</span></summary><div class="tw"><table class="dt${dm === "s" ? " sp2" : ""}">${f.r.map(dm === "s" ? Sp : U).join("")}</table></div></details>`).join("")}</div>`;
  };
  B.addEventListener("click", (e) => {
    const b = e.target.closest("[data-dm]");
    if (!b) return;
    dm = b.dataset.dm;
    try { localStorage.setItem("ao.dm", dm); } catch {}
    const v = B.querySelector(".dv");
    if (v) v.outerHTML = dview(ldf);
  });

  const repos = async () => {
    cfg = await get("/api/cfg");
    const diagnostics = await get("/api/failures").catch(() => null);
    show("Repos", "repos");
    const rs = cfg.repos;
    let op = new Set();
    try { op = new Set(JSON.parse(sessionStorage.getItem("ao.ro") || "[]")); } catch {}
    const chip = (c, t, ti) => `<span class="chip ${c}" title="${esc(ti || "")}">${t}</span>`;
    const st = (r) => {
      const x = r.st || {}, c = [];
      if (!yes(r.on_)) c.push(chip("", "paused", "Not active"));
      if (!r.ci) c.push(chip("bad", "no tests", "No test command"));
      if (x.red) c.push(chip("bad", "main red", "CI is red on the default branch, jobs wait"));
      if (x.hunt_health?.blocked) c.push(chip("bad", "HUNT suspenso", "Falhas repetidas de preparação; consulte o diagnóstico"));
      if (yes(r.iss)) c.push(chip(x.iv > 0 ? "" : "info", x.iv > 0 ? `issues · every ${x.iv >= 60 ? x.iv / 60 + " h" : x.iv + " min"}` : "issues", x.iv > 0 ? "Issues here rarely become PRs, so the Scout checks less often" : "Works on open issues"));
      if (yes(r.hunt)) c.push(chip("info", "hunt", "Hunts for bugs itself"));
      if (yes(r.feat)) c.push(chip("info", "features", "Builds requested features"));
      c.push(chip(r.mode === "auto" ? "ok" : "", r.mode === "auto" ? "auto PR" : "approve", r.mode === "auto" ? "Submits pull requests automatically" : "Waits for your approval"));
      return c.join("");
    };
    const nums = (r) => {
      const x = r.st || {};
      const it = (v, l, c, ti) => `<span title="${esc(ti)}"><b class="${c || ""}">${v ?? 0}</b> ${l}</span>`;
      return [it(x.m14, "merged", "ok2", "Merged in the last 14 days"), it(x.op, "open", "", "Open pull requests"), x.old ? it(x.old, "open > 7 d", "bad2", "Open longer than 7 days without merge") : "", yes(r.iss) ? it(`${x.ik || 0}/${x.is || 0}`, "issues → PR", x.is >= 30 && !x.ik ? "bad2" : "", "Issues taken in the last 14 days that became a pull request") : "", it(x.q, "queued", "", "Jobs waiting in Vet or ready"), it(usd(x.usd || 0), "14 d", "", "API cost in the last 14 days")].filter(Boolean).join("");
    };
    B.innerHTML = `<div class="sec"><div class="box"><form id="fa" class="acts" style="margin:0"><input type="text" name="full" placeholder="Add a repository: owner/name or GitHub link" style="flex:1;min-width:200px"><button class="pri">Add</button></form><div class="msg" id="am"></div></div></div>
    <div class="sec"><div class="rh"><h4>${rs.length} ${rs.length === 1 ? "repository" : "repositories"}</h4>${rs.length > 4 ? `<input type="text" id="rq" placeholder="Filter" autocomplete="off">` : ""}</div>${rs.map((r) => `<form class="box rr" data-r="${esc(r.full)}"><details ${op.has(r.full) ? "open" : ""}><summary><span class="rn">${esc(r.full)}</span><span class="rc">${st(r)}</span><span class="rs">${nums(r)}</span></summary>
      ${r.ci ? "" : `<div class="warn">No test command found. Enter the command that runs this repository's tests, otherwise nothing happens here.</div>`}
      <div class="fm">
        <label>Status</label>${tg("on_", r.on_, "active")}
        <label>Work on</label><div class="acts" style="margin:0">${tg("iss", r.iss, "open issues")}${tg("hunt", r.hunt, "hunt for bugs itself")}${tg("feat", r.feat, "build requested features")}</div>
        <label>Skip labels</label><input type="text" name="skl" value="${esc(r.skl || "")}" placeholder="e.g. area:kernel, needs-design">
        <div class="hint">Issues with one of these labels are never picked up. Labels like paused, blocked, on hold, epic or tracking are always skipped.</div>
        <label>Test command</label><input type="text" name="ci" value="${esc(r.ci)}" placeholder="e.g. cargo test, npm test, pytest">
        <div class="hint">Runs from the repository root. A fix is only submitted when this passes.</div>
        <label>Automatic merge</label>${tg("merge", r.merge ?? 1, "merge bug-fix PRs when GitHub checks pass")}
        <div class="hint">Only new Apollo Office bug-fix PRs qualify. Features and existing PRs stay untouched. Missing, pending or failed checks leave the PR open; GitHub branch rules and merge queues still apply.</div>
        <label>Setup command</label><input type="text" name="setup" value="${esc(r.setup)}" placeholder="optional, e.g. npm ci">
        <div class="hint">Runs before every job, after checkout.</div>
        <label>PR language</label><select name="lang" aria-label="Idioma das Pull Requests"><option value="en" ${r.lang !== "pt-PT" ? "selected" : ""}>English</option><option value="pt-PT" ${r.lang === "pt-PT" ? "selected" : ""}>Português de Portugal (PT-PT)</option></select>
        <label>Pull requests</label><select name="mode"><option value="ask" ${r.mode !== "auto" ? "selected" : ""}>wait for my approval</option><option value="auto" ${r.mode === "auto" ? "selected" : ""}>submit automatically</option></select>
        <label>Encaminhar revisões para correção</label>${tg("steward_repair", r.steward_repair, "Criar trabalhos de revisão apenas para PRs próprias com pedidos humanos validados")}
        <div class="hint">Desligado por defeito. Requer pedido CHANGES_REQUESTED no HEAD atual, autor com permissões, Guard aprovado, ausência de duplicações e de trabalho de revisão pendente. Encaminha para o Fixer e os gates habituais; não faz merge.</div>
        <label>Elegibilidade CodeRabbit OSS gratuita confirmada</label>${tg("coderabbit_free_confirmed", r.coderabbit_free_confirmed, "confirmar o plano Free OSS e pay-as-you-go desligado")}
        <div class="hint">Desligado por defeito. É uma confirmação explícita do proprietário; o Apollo Office não verifica a faturação nem a quota global da conta CodeRabbit. Ative apenas quando a conta mostrar elegibilidade Free OSS e os produtos pagos estiverem desligados.</div>
        <label>Pedidos de revisão CodeRabbit OSS</label>${tg("coderabbit_review", r.coderabbit_review, "pedir revisão CodeRabbit OSS em PRs públicas elegíveis")}
        <div class="hint">Desligado por defeito e bloqueado até a confirmação Free OSS acima estar ativa. Usa apenas o comando GitHub @coderabbitai review em PRs públicas, com limite local Apollo Office de 3 pedidos por hora e 2 por PR. Outros pedidos CodeRabbit ficam fora deste limite local. Nunca chama Agent, scans on-demand pagos ou autofix.</div>
        <label>Encaminhar findings CodeRabbit para o Fixer</label>${tg("coderabbit_repair", r.coderabbit_repair, "enviar findings atuais e validados do CodeRabbit para o Fixer")}
        <div class="hint">Desligado por defeito. Exige identidade exata do bot, comentário inline no HEAD atual e aprovação do Guard; mantém Fixer, testes/CI e Reviewer independente. Limita a dois ciclos por PR e nunca faz merge. O Fixer pode consumir a quota/custo do modelo configurado.</div>
        <label>Fechar PRs substituídas</label>${tg("steward_close", r.steward_close, "Fechar automaticamente PRs próprias já substituídas")}
        <div class="hint">Desligado por defeito. Só fecha uma PR sua quando outra PR sua, para a branch principal, já foi integrada e fechou a mesma issue. Confirma o estado atual no GitHub e deixa um comentário com a PR que a substituiu.</div>
        <label>Integração automática (restrita)</label>${tg("auto_merge", r.auto_merge, "Integrar PRs elegíveis após verificar os requisitos")}
        <div class="hint">Quando a branch é protegida, exige checks GitHub obrigatórios e aprovação humana independente.</div>
        <label>Modo local sem plano GitHub pago</label>${tg("local_merge", r.local_merge, "Permitir integrações com provas de CI e revisão independente guardadas no ApolloOffice")}
        <div class="warn">Exige também Integração automática ativada. Só considera PRs criadas e acompanhadas pelo ApolloOffice, no HEAD e base verificados, com testes bem-sucedidos e parecer independente no mesmo conteúdo, sem comentários pendentes, conflitos, sobreposições ou ficheiros sensíveis. A proteção local NÃO impede pushes diretos nem substitui a proteção GitHub. Desligado por defeito.</div>
        <label>Recuperação segura de drops</label>${tg("auto_recover_drops", r.auto_recover_drops, "Repetir apenas falhas temporárias anteriores à publicação")}
        <div class="hint">Desligado por defeito. No máximo duas tentativas nas 48 horas após o drop, com intervalo mínimo de cinco minutos. Nunca retenta drops deliberados, revisões rejeitadas, trabalhos publicados ou com aprovação anterior. Cada tentativa volta aos gates normais.</div>
        <label>Limits</label><div class="lm"><span>open</span><input type="number" name="maxo" min="0" max="10000" value="${r.maxo}"><span>new per day</span><input type="number" name="maxd" min="0" max="10000" value="${r.maxd}"><span>USD per day</span><input type="number" name="bud" min="0" step="0.01" value="${r.bud || 0}"></div>
        <div class="hint">Most open PRs at once and new PRs per day; set either to 0 for no limit. The daily budget counts API keys only; 0 = no limit.</div>
        <label>PR footer</label>${tg("nm", r.nm ?? 1, "mention ApolloOffice with a link")}
        <div class="hint">The AI note and the Co-Authored-By trailers are always added.</div>
        <label>Your rules</label><textarea name="rules" placeholder="optional, e.g. never touch the plugin API">${esc(r.rules)}</textarea>
      </div>
      <div class="acts"><button class="pri" data-op="set" disabled>Saved</button><button type="button" data-op="detect">Detect test command</button><span class="sp"></span><button type="button" class="dng" data-op="del">Remove</button></div><div class="msg"></div></details></form>`).join("") || `<div class="empty">No repository yet.</div>`}</div>`;
    if (!diagnostics || diagnostics.jobs?.length || diagnostics.blocked?.length) {
      const section = document.createElement("section");
      section.className = "sec";
      const blocked = (diagnostics?.blocked || []).map(({ repo, health }) => {
        const when = new Date(health.until).toLocaleString("pt-PT");
        return `<div class="box"><b>${esc(repo)}</b><div class="warn">Hunter suspenso após ${Number(health.failures) || 0} falhas de ${esc(health.stage || "preparação")} · até ${esc(when)}</div><div class="acts"><button type="button" data-reset-hunt="${esc(repo)}">Repor após corrigir o ambiente</button></div></div>`;
      }).join("");
      const drops = (diagnostics?.jobs || []).map((j) =>
        `<div class="ck"><span class="pill bad">DROP #${Number(j.id)}</span><div><a href="#" data-j="${Number(j.id)}">${esc(j.repo)} · ${esc(j.stage || "erro")}</a><div class="hint">${esc(j.why || "")}</div></div></div>`
      ).join("");
      section.innerHTML = `<h4>Diagnóstico de execução</h4><div class="hint">Falhas recentes e suspensões do Hunter. Os detalhes de cada trabalho incluem a fase, o código de saída e a mensagem sanitizada.</div>${blocked}<div class="box">${drops || '<div class="empty">Sem falhas recentes.</div>'}</div>`;
      if (!diagnostics) {
        section.innerHTML = '<h4>Diagnóstico de execução</h4><div class="box"><div class="warn">Não foi possível carregar os diagnósticos. O estado das suspensões é desconhecido.</div><div class="acts"><button type="button" data-retry-failures>Tentar novamente</button></div></div>';
      }
      B.prepend(section);
      section.querySelector("[data-retry-failures]")?.addEventListener("click", () => {
        repos().catch(() => {});
      });
      for (const button of section.querySelectorAll("[data-reset-hunt]")) {
        button.onclick = async () => {
          button.disabled = true;
          const previousLabel = button.textContent;
          try {
            const result = await post({ a: "reset-hunt", repo: button.dataset.resetHunt });
            if (result.error) throw new Error(result.error);
            await repos();
          } catch (error) {
            button.textContent = error?.message || "Erro de ligação; tentar novamente";
            button.title = previousLabel;
            button.disabled = false;
          }
        };
      }
    }
    if ($("rq")) $("rq").oninput = (e) => { const q = e.target.value.trim().toLowerCase(); for (const f of B.querySelectorAll("form.rr")) f.hidden = q && !f.dataset.r.toLowerCase().includes(q); };
    for (const d of B.querySelectorAll("form.rr details")) d.ontoggle = () => {
      const k = d.closest("form").dataset.r;
      d.open ? op.add(k) : op.delete(k);
      try { sessionStorage.setItem("ao.ro", JSON.stringify([...op])); } catch {}
    };
    for (const f of B.querySelectorAll("form.rr")) {
      const sb = f.querySelector('[data-op="set"]');
      const dirty = () => { sb.disabled = false; sb.textContent = "Save changes"; f.querySelector(".msg").textContent = ""; };
      f.addEventListener("input", dirty);
      f.addEventListener("change", dirty);
    }
    $("fa").onsubmit = async (e) => {
      e.preventDefault();
      const b = e.target.querySelector("button"), m = $("am");
      busy(b, true, "Adding…");
      const r = await post({ op: "add", full: e.target.full.value }, "/api/repo");
      busy(b, false, "Add");
      if (r.error) { m.className = "msg bad2"; m.textContent = r.error; return; }
      await repos();
      const n = $("am");
      n.className = "msg";
      n.textContent = r.ci ? `Added ${r.full}. Test command detected: ${r.ci}${r.setup ? " (setup: " + r.setup + ")" : ""}. Check it below.` : `Added ${r.full}. No test command detected, please enter one below.`;
    };
    for (const f of B.querySelectorAll("form[data-r]")) {
      f.onsubmit = (e) => e.preventDefault();
      f.onclick = async (e) => {
        const b = e.target.closest("button[data-op]");
        if (!b) return;
        e.preventDefault();
        const m = f.querySelector(".msg"), op = b.dataset.op, full = f.dataset.r;
        if (op === "del") {
          if (b.dataset.sure !== "1") { b.dataset.sure = "1"; b.textContent = "Click again to remove"; return; }
          await post({ op: "del", full }, "/api/repo");
          return repos();
        }
        if (op === "detect") {
          busy(b, true, "Detecting…");
          const r = await post({ op: "detect", full }, "/api/repo");
          busy(b, false, "Detect test command");
          if (r.ci) { f.ci.value = r.ci; if (r.setup && !f.setup.value) f.setup.value = r.setup; f.dispatchEvent(new Event("change")); m.textContent = "Detected. Save to keep it."; }
          else m.textContent = "Nothing detected.";
          return;
        }
        busy(b, true, "Saving…");
        const r = await post({ op: "set", full, ...fv(f) }, "/api/repo");
        if (r.error) { busy(b, false, "Save changes"); m.className = "msg bad2"; m.textContent = r.error; return; }
        busy(b, true, "Saved");
        m.className = "msg"; m.textContent = "";
      };
    }
  };

  const hosts = async () => {
    cfg = await get("/api/cfg");
    show("Machines", "hosts");
    const hs = cfg.hosts;
    const hl = hs.some((h) => h.id === "local");
    const form = (h, nw) => `<form class="box" data-h="${esc(h.id || "")}" data-new="${nw ? 1 : ""}"><div class="hd2"><b>${nw ? (h.id === "local" ? "This computer" : "SSH machine") : esc(h.id) + (h.ssh ? " · ssh " + esc(h.ssh) : " · this computer")}</b>${nw ? "" : tg("on", h.on_, "active")}</div>
      <div class="fm">
        ${nw && h.id !== "local" ? `<label>SSH host</label><input type="text" name="ssh" placeholder="alias from ~/.ssh/config or user@host"><div class="hint">Key login must work without a password prompt.</div>` : ""}
        <label>Isolation</label><select name="dk"><option value="1" ${h.dk !== 0 ? "selected" : ""}>Docker container (recommended)</option><option value="0" ${h.dk === 0 ? "selected" : ""}>directly on the machine</option></select>
        <div class="hint raw" ${h.dk === 0 ? "" : "hidden"}><span style="color:var(--bad)">Workers build and run code from the repositories you add, directly with your user account, which can reach your GitHub, Claude and SSH logins on this machine. Only do this for repositories you trust.</span><br>${tg("raw", h.dk === 0 && !nw, "I understand")}</div>
        <label>Parallel jobs</label><input type="number" name="ln" min="1" max="8" value="${h.ln || 1}">
        <label>Parallel test runs</label><input type="number" name="ci" min="1" max="8" value="${h.ci || 1}">
        <label>CPU limit</label><input type="number" name="cpu" min="0" value="${h.cpu || 0}"><div class="hint">Cores for the Docker container. 0 = all but one.</div>
        <label>Skip repos</label><input type="text" name="no" value="${esc(h.no || "")}" placeholder="optional, e.g. owner/big-repo, other-repo"><div class="hint">Repositories this machine never builds, for example because they are too large for it.</div>
        <label>Disk limit (GB)</label><input type="number" name="gb" min="5" value="${h.gb || 50}">
        <div class="hint">Old clones and build folders are deleted above this, or when less than 20 GB are free.</div>
      </div>
      <div class="acts"><button class="pri" data-op="set">${nw ? "Add" : "Save"}</button>${nw ? "" : `<span class="sp"></span><button type="button" class="dng" data-op="del">Remove</button>`}</div><div class="msg ${h.setup_pending || h.setup_uncertain ? "bad2" : ""}" role="status">${h.setup_uncertain ? "Storage confirmation failed. Restart Apollo Office before retrying or removing this machine." : h.setup_pending ? "Setup was interrupted. Click Save to retry, or Remove to cancel it." : ""}</div></form>`;
    B.innerHTML = `<div class="sec"><h4>Machines that build and test</h4>${hs.map((h) => form(h, false)).join("") || `<div class="empty">No machine yet. Add this computer below.</div>`}</div>
    <div class="sec"><h4>Add</h4>${hl ? "" : form({ id: "local", dk: 1 }, true)}${form({ id: "", dk: 1 }, true)}</div>`;
    for (const f of B.querySelectorAll("form[data-h]")) {
      f.dk.onchange = () => { f.querySelector(".raw").hidden = f.dk.value === "1"; };
      f.onsubmit = (e) => e.preventDefault();
      f.onclick = async (e) => {
        const b = e.target.closest("button[data-op]");
        if (!b) return;
        e.preventDefault();
        const m = f.querySelector(".msg"), v = fv(f);
        let id = f.dataset.h;
        if (!id) id = (v.ssh || "").replace(/^.*@/, "").replace(/[^A-Za-z0-9._-]/g, "-").slice(0, 40);
        if (b.dataset.op === "del") {
          if (b.dataset.sure !== "1") { b.dataset.sure = "1"; b.textContent = "Click again to remove"; return; }
          await post({ op: "del", id }, "/api/host");
          return hosts();
        }
        const ex = hs.find((x) => x.id === id);
        const body = { op: "set", id, ssh: v.ssh ?? ex?.ssh ?? "", dk: v.dk === "1", raw: !!v.raw, ln: v.ln, ci: v.ci, gb: v.gb, cpu: v.cpu, no: v.no, on: v.on ?? true };
        busy(b, true, body.dk ? "Setting up Docker (first time takes several minutes)…" : "Checking…");
        m.className = "msg"; m.textContent = "";
        const r = await post(body, "/api/host");
        busy(b, false, f.dataset.new ? "Add" : "Save");
        if (r.error) { m.className = "msg bad2"; m.textContent = r.error; return; }
        if (!r.ok) { m.className = "msg bad2"; m.textContent = "Saved, but the machine is not ready: " + (r.m || ""); return; }
        hosts();
      };
    }
  };

  const RK = { scout: [["scout", "Model"]], guard: [["guard", "Model"]], vet: [["vet", "Model"]], watcher: [["watcher", "Model"]], hunter: [["hunter", "Model"]], reviewer: [["reviewer", "Model"]], repro: [["repro", "First try"], ["repro2", "Second try"]], fixer: [["fixer", "Model"], ["big", "Complex bugs + fallback"]] };
  const TOOLS = ["hunter", "repro", "fixer"];
  const split = (v) => { const i = (v || "").indexOf(":"), p = i > 0 ? v.slice(0, i) : ""; return cfg.prov.some((x) => x.id === p) ? [p, v.slice(i + 1)] : ["cc", v || ""]; };
  const join = (p, m) => (p === "cc" ? m : p + ":" + m);

  const role = async (w) => {
    cfg = await get("/api/cfg");
    show((window.AO.NM?.[w] || w) + " · model", "role");
    const s = cfg.set, ks = RK[w];
    const popt = (sel) => cfg.prov.map((p) => `<option value="${p.id}" ${p.id === sel ? "selected" : ""}>${esc(p.nm)}${p.has ? "" : " (no key yet)"}</option>`).join("");
    B.innerHTML = `<form id="fr">${ks.map(([k, l]) => { const [p, m] = split(s.md[k]); return `<div class="sec"><h4>${esc(l)}</h4><div class="box" data-k="${k}"><div class="fm" style="margin:0">
        <label>Provider</label><select data-p>${popt(p)}</select>
        <label>Model</label><input type="text" data-m list="dl-${k}" value="${esc(m)}" placeholder="model id"><datalist id="dl-${k}"></datalist>
        <div class="hint" data-h></div>
      </div><div class="acts"><button type="button" data-t>Test</button></div><div class="msg" data-r></div></div></div>`; }).join("")}
      ${w === "fixer" ? `<div class="sec"><div class="box">${tg("big", s.big, "Use this model for complex jobs. If Fixer uses Ollama, it falls back here after a model or output error, give-up, or failed verification, CI, or review. This fallback requires a Codex destination; free-first routing follows its separate plan.")}</div></div>` : ""}
      ${TOOLS.includes(w) ? `<div class="msg">This worker reads and edits code with tools. Small local models often fail here; a strong model saves time and tokens.</div>` : ""}
      <div class="acts"><button class="pri">Save</button></div><div class="msg" id="rm"></div></form>`;
    for (const bx of B.querySelectorAll(".box[data-k]")) {
      const ps = bx.querySelector("[data-p]"), mi = bx.querySelector("[data-m]"), dl = bx.querySelector("datalist"), h = bx.querySelector("[data-h]");
      const fill = async (reset) => {
        const pv = cfg.prov.find((x) => x.id === ps.value);
        h.textContent = !pv.has ? "Add the API key for this provider in Settings first." : pv.id === "ollama" ? "Runs on " + pv.base : pv.cli ? "Uses the CLI login on this computer." : "";
        dl.innerHTML = pv.ms.map((m) => `<option value="${esc(m)}">`).join("");
        if (reset) mi.value = pv.ms[0] || "";
        if (!pv.has) return;
        const r = await get("/api/models?p=" + pv.id);
        if (r.ms?.length) { dl.innerHTML = r.ms.map((m) => `<option value="${esc(m)}">`).join(""); if (reset && !mi.value) mi.value = r.ms[0]; }
        else if (r.error) h.textContent = "Could not list models: " + r.error;
      };
      ps.onchange = () => fill(true);
      fill(false);
      bx.querySelector("[data-t]").onclick = async (e) => {
        const b = e.target, m = bx.querySelector("[data-r]");
        busy(b, true, "Testing…"); m.className = "msg"; m.textContent = "";
        const r = await post({ md: join(ps.value, mi.value.trim()) }, "/api/test");
        busy(b, false, "Test");
        m.className = r.ok ? "msg" : "msg bad2"; m.textContent = r.ok ? "Answer: " + r.m : r.m;
      };
    }
    $("fr").onsubmit = async (e) => {
      e.preventDefault();
      const md = {};
      for (const bx of B.querySelectorAll(".box[data-k]")) md[bx.dataset.k] = join(bx.querySelector("[data-p]").value, bx.querySelector("[data-m]").value.trim());
      const body = { md };
      const bg = $("fr").querySelector("[name=big]");
      if (bg) body.big = bg.checked;
      const r = await post(body, "/api/set");
      $("rm").className = r.error ? "msg bad2" : "msg";
      $("rm").textContent = r.error || "Saved.";
    };
  };
  A.role = role;

  let mainCheck = null;
  const settings = async () => {
    cfg = await get("/api/cfg");
    show("Settings", "set");
    const s = cfg.set, u = cfg.upd || {};
    const keys = cfg.prov.filter((p) => p.key);
    const ol = cfg.prov.find((p) => p.id === "ollama");
    const vg = (x, y) => { const a = String(x || "").replace(/^v/, "").split(".").map(Number), b = String(y || "").replace(/^v/, "").split(".").map(Number); for (let i = 0; i < 3; i++) if ((a[i] || 0) !== (b[i] || 0)) return (a[i] || 0) > (b[i] || 0); return false; };
    const nu = u.configured === true && u.ready && vg(u.ready, A.S?.v);
    const ust = !u.configured ? "Canal de versões assinadas não configurado." : nu ? `Versão assinada ${esc(u.ready)} descarregada e pronta a instalar após pausa e validações.` : u.err ? `Erro na verificação do canal assinado: ${esc(u.err)}` : u.latest ? `Última versão assinada: ${esc(u.latest)}. Este indicador não reflete o último commit da main.` : "Canal assinado ainda não verificado.";
    const mainMessage = () => {
      if (!mainCheck) return "A branch main é verificada separadamente da versão assinada instalada.";
      if (!mainCheck.ok) return `Não foi possível comparar a main: ${mainCheck.m || mainCheck.error || "erro desconhecido"}`;
      const r = mainCheck.r || {}, sha = String(r.sha || "").slice(0, 12);
      const ahead = Number(r.ahead) || 0, behind = Number(r.behind) || 0;
      if (r.status === "ahead") return `Código mais recente no GitHub: main ${sha} — ${ahead} commit(s) depois da release ${r.tag}. Este código ainda não é uma atualização assinada instalável pelo botão.`;
      if (r.status === "diverged") return `Histórias divergentes: main ${sha} tem ${ahead} commit(s) que não estão na release ${r.tag}; a release tem ${behind} commit(s) que não estão na main. Compare antes de instalar.`;
      if (r.status === "identical") return `A main coincide com a release GitHub ${r.tag} (SHA ${sha}). Isto não comprova qual o commit do executável local.`;
      return `A main está atrás da release GitHub ${r.tag} em ${behind} commit(s) (SHA ${sha}). Compare antes de instalar.`;
    };
    const refreshMainMessage = () => {
      const message = $("umain");
      if (!message) return;
      message.className = mainCheck?.ok ? "msg" : "msg bad2";
      message.textContent = mainMessage();
    };
    const TB = [["gen", "General"], ["md", "Models"], ["prov", "Providers"], ["ntf", "Notifications"], ["int", "Integrations"], ["sys", "System"]];
    let tb = "gen";
    try { tb = localStorage.getItem("ao.st") || "gen"; } catch {}
    if (!TB.some(([k]) => k === tb)) tb = "gen";
    B.innerHTML = `<div class="tabs stb" role="tablist">${TB.map(([k, l]) => `<button type="button" role="tab" data-tb="${k}">${l}</button>`).join("")}</div><form id="fs">
      <div data-tab="prov" class="sec"><h4>Providers</h4><div class="box"><div class="fm" style="margin:0">
        ${keys.map((p) => `<label>${esc(p.nm)}</label><input type="password" autocomplete="off" data-key="${p.id}" placeholder="${p.has ? "saved · type to replace, clear with a single space" : "API key"}">`).join("")}
        <label>Claude Code token</label><input type="password" autocomplete="off" data-key="cc" placeholder="${cfg.prov.find((p) => p.id === "cc").tok ? "saved · type to replace, clear with a single space" : "optional, from claude setup-token"}">
        <label>or keychain item</label><input type="text" name="cckc" value="${esc(s.prov?.cc?.kc || "")}" placeholder="optional, macOS keychain service name">
        <div class="hint">Without a token Claude Code uses its own login on this computer.</div>
        <label>Ollama address</label><input type="text" name="ollama" value="${esc(s.prov?.ollama?.base || "")}" placeholder="${esc(ol.dbase)}">
        <label>Ollama context</label><input type="number" name="octx" min="2048" step="1024" value="${s.prov?.ollama?.ctx || 32768}"><div class="hint">Tokens per request. Ollama's default of 4096 is too small for the workers.</div>
        <div class="hint">Keys are stored encrypted on this computer. Claude Code and Codex use their own CLI logins. Pick a model per worker under Models below.</div>
      </div></div></div>
      <div data-tab="md" class="sec"><h4>Models</h4><div class="box"><div class="fm" style="margin:0">
        ${["scout", "guard", "vet", "hunter", "repro", "fixer", "reviewer", "watcher"].map((w) => `<label>${esc(A.NM?.[w] || w)}</label><div class="ck"><span style="flex:1">${RK[w].map(([k, l]) => esc((RK[w].length > 1 ? l + ": " : "") + (A.mdn ? A.mdn(s.md[k]) : s.md[k]))).join(" · ")}</span><button type="button" data-role="${w}">Change</button></div>`).join("")}
        <div class="hint">Also reachable with the gear on each worker's card.</div>
      </div></div></div>
      <div data-tab="gen" class="sec"><h4>Sign in</h4><div class="box">${cfg.google ? `<div class="ck"><b class="ok2">Google</b> ${esc(cfg.google)} can sign in.</div><div class="acts"><button type="button" class="dng" id="gu">Disconnect Google</button></div>` : `<div class="ck">Sign in with a one-time link from <code>apollo-office login-link</code>, or connect a Google account.</div><div class="acts"><button type="button" id="gl">Connect Google account</button></div>`}</div></div>
      <div data-tab="gen" class="sec"><h4>Work</h4><div class="box"><div class="fm" style="margin:0">
        <label>Aprendizagem supervisionada</label>${tg("supervised_lessons", s.supervised_lessons, "Recolher e usar lições revistas pelo proprietário")}<div class="acts"><button type="button" id="reviewLessons">Rever lições</button></div><div class="hint">Só regras escritas e aprovadas por si, com evidência, âmbito de repositório e validade, entram no contexto. Nunca são promovidas automaticamente.</div>
        <label>Encaminhamento adaptativo</label>${tg("adaptive_routing", s.adaptive_routing, "Selecionar Fixer por disponibilidade e histórico")}<div class="hint">Opcional: apenas modelos de subscrição explicitamente definidos em Fixer e Big, distintos do Reviewer. Sem modelos locais nem novas rotas pagas. Mantém o modo staged e free-first.</div>
        ${tg("adaptive_support_routing", s.adaptive_support_routing, "Alternativa de subscrição para agentes de apoio")}<div class="hint">Scout, Guard, Vet, Watcher e Hunter podem escolher outro fornecedor de subscrição já definido nos agentes de apoio, Fixer ou Big ativo, apenas antes da chamada. Não altera o Reviewer, nem ativa APIs pagas ou modelos locais. O Hunter respeita a reserva Codex.</div>
        <label>Perfil de recursos</label><select name="resource_profile">${[["manual","Manual"],["economic","Económico"],["balanced","Equilibrado"],["performance","Desempenho"],["night","Noturno"]].map(([id,label])=>`<option value="${id}" ${(s.resource_profile || "manual")===id?"selected":""}>${label}</option>`).join("")}</select><div class="hint">Os perfis limitam apenas novas tarefas; nunca interrompem trabalho ativo. Manual mantém os limites existentes. Noturno limita a uma lane por máquina e desativa novas pesquisas.</div>
        <label>Reserva de quota Codex (%)</label><input type="number" name="codex_hunt_reserve_percent" min="0" max="100" step="1" value="${Number.isFinite(s.codex_hunt_reserve_percent)?s.codex_hunt_reserve_percent:15}"><div class="hint">Abaixo deste valor, novas pesquisas Codex aguardam. Não afeta tarefas em execução.</div>
        ${tg("codex_forecast_deferral", s.codex_forecast_deferral, "Adiar pesquisas Codex por previsão de esgotamento")}<div class="hint">Opcional. Uma previsão semanal recente de risco pode adiar novas pesquisas, sem bloquear reparações prioritárias nem revisões. Não é uma medição de quota restante.</div>
        <label>Hunters</label><input type="number" name="hunters" min="0" max="12" value="${s.hunters}"><div class="hint">How many bug hunts may run at once (only in repos with hunting on).</div>
        <label>Daily token limit</label><input type="number" name="tokday" min="0" value="${s.tokday}"><div class="hint">0 = no limit. The office always pauses when a provider reports a usage limit.</div>
        <label>Working hours</label><div class="acts" style="margin:0;align-items:center">${tg("whon", s.wh?.on, "only work from")}<input type="time" name="whf" value="${esc(s.wh?.from || "08:00")}" style="width:auto"> to <input type="time" name="wht" value="${esc(s.wh?.to || "22:00")}" style="width:auto"></div><div class="hint">Outside these hours the office pauses; running steps finish first. Times of this computer.</div>
      </div></div></div>
      <div data-tab="gen" class="sec"><h4>Appearance</h4><div class="box"><div class="fm" style="margin:0">
        <label>Theme</label><select id="thm"><option value="dark">Dark</option><option value="light">Light</option><option value="system">Like the system</option></select>
        <div class="hint">Saved in this browser.</div>
      </div></div></div>
      <div data-tab="ntf" class="sec"><h4>Notifications</h4><div class="box"><div class="fm" style="margin:0">
        <label>In this browser</label><label class="ck"><input type="checkbox" id="bnt"> show a desktop notification when a pull request waits for review</label>
        <div class="hint" id="bnh">Only while this tab is open somewhere.</div>
        <label>ntfy topic URL</label><input type="text" name="ntfy" value="${esc(s.ntfy)}" placeholder="https://ntfy.sh/your-secret-topic">
        <label>Discord webhook</label><input type="text" name="discord" value="${esc(s.discord)}" placeholder="https://discord.com/api/webhooks/…">
      </div><div class="acts"><button type="button" id="bt">Send test</button></div></div></div>
      <div data-tab="int" class="sec"><h4>API</h4><div class="box">
        <div class="ck">${cfg.api.on ? `<b class="ok2">On</b> token created ${new Date(cfg.api.t0).toLocaleDateString()}${cfg.api.last ? ", last used " + new Date(cfg.api.last).toLocaleString() : ", not used yet"}` : "Off. Create a token to send bug reports from your own tools (error trackers, CI, scripts)."}</div>
        <div id="atk" hidden><input type="text" readonly id="atv" style="margin-top:8px"><div class="hint" style="margin-top:6px">Copy it now, it is shown only once.</div></div>
        <pre class="df" style="margin-top:8px;white-space:pre-wrap">curl -X POST http://127.0.0.1:${cfg.api.port}/v1/report \\
  -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" \\
  -d '{"repo":"owner/name","title":"Crash on empty input","body":"Steps and what happens","logs":"stack trace","src":"Sentry"}'</pre>
        <div class="hint">Or send <code>{"repo":"owner/name","issue":42}</code> to have an existing issue picked up now. <code>GET /v1/report?id=…</code> returns the state and the PR link. Reports go through Guard and Vet like issues; only this computer can reach the API.</div>
        <div class="acts"><button type="button" id="an">${cfg.api.on ? "Replace token" : "Create token"}</button>${cfg.api.on ? `<button type="button" class="dng" id="ao">Revoke</button>` : ""}</div></div></div>
      <div data-tab="int" class="sec"><h4>Error trackers</h4><div class="box">
        <div class="ck">${cfg.hook.on ? `<b class="ok2">On</b> link created ${new Date(cfg.hook.t0).toLocaleDateString()}` : "Off. Create a link to let Sentry or GlitchTip send errors as reports."}</div>
        <div id="htk" hidden><input type="text" readonly id="htv" style="margin-top:8px"><div class="hint" style="margin-top:6px">Copy it now, the key is shown only once. Replace owner/name with the repository.</div></div>
        <div class="hint" style="margin-top:6px">Sentry: add an internal integration with this webhook URL and alert rule actions. GlitchTip: add it as a webhook alert. The office has to be reachable from the internet for this, for example through a tunnel; use that address instead of 127.0.0.1. The same error goes into one report. Senders that can set headers can pass the key as <code>X-Hook-Key</code> instead of in the URL. The key can only create reports; replace the link if it leaks.</div>
        <div class="hint">GitHub Actions: a failed run can report itself with <code>Silvertree2010/ApolloOffice/report</code>, see the README.</div>
        <div class="acts"><button type="button" id="hn">${cfg.hook.on ? "Replace link" : "Create link"}</button>${cfg.hook.on ? `<button type="button" class="dng" id="ho">Revoke</button>` : ""}</div></div></div>
      <div data-tab="sys" class="sec"><h4>Atualizações</h4><div class="box">${tg("updates", u.configured && s.updates, "instalar apenas releases assinadas deste fork quando o escritório estiver inativo")}<div class="msg" id="um">${ust}</div><div class="acts">${u.configured ? '<button type="button" id="uc">Verificar versão assinada</button>' : ""}${nu ? `<button type="button" class="pri" id="ua">Instalar versão assinada</button>` : ""}</div><div class="hint">Verificar não instala. A instalação pelo botão exige uma versão superior publicada e assinada com a chave de confiança do fork.</div><div class="msg" id="umain" aria-live="polite">${esc(mainMessage())}</div><div class="acts"><button type="button" id="umc">Comparar com a main do GitHub</button></div><div class="hint">A main pode conter correções ainda não publicadas como release assinada. Para instalar diretamente a main, utilize o atualizador local no CachyOS com o escritório em pausa: <code>python3 ~/Downloads/atualizar-apollo-fixflow.py</code>. A consulta da main não modifica o executável.</div></div></div>
      <div data-tab="sys" class="sec"><h4>Export and import</h4><div class="box"><div class="ck">Settings, repositories, machines and models as a JSON file. API keys, tokens, logins and notification addresses are not included.</div>
        <div class="acts"><button type="button" id="ex">Export</button><button type="button" id="im">Import…</button><input type="file" id="imf" accept="application/json,.json" hidden></div><div class="msg" id="xm"></div></div></div>
      <div data-tab="sys" class="sec"><h4>This installation</h4><div class="box"><div class="fm" style="margin:0">
        <label>Start at login</label>${tg("auto", cfg.auto, "start ApolloOffice when I log in")}
        <label>Data folder</label><span class="mono" style="font-size:12px;word-break:break-all">${esc(cfg.data)}</span>
        <label>Version</label><span class="mono" style="font-size:12px">${esc(A.S?.v || "")} · ${esc(cfg.asset)}</span>
      </div></div></div>
      <div class="sbar" id="sbar" hidden><span id="sm">Unsaved changes</span><span class="sp"></span><button type="button" id="sx">Discard</button><button class="pri">Save</button></div></form>
      <div data-tab="sys" class="sec dz"><h4>Danger zone</h4><div class="box">
        <div class="dzr"><div><b>Sign out everywhere</b><div class="hint">Ends every session, including this one. You need a new link from <code>apollo-office login-link</code>.</div></div><button type="button" class="dng" data-dz="logout">Sign out everywhere</button></div>
        <div class="dzr"><div><b>Clear job history</b><div class="hint">Deletes finished and dropped jobs and their log. Pull requests and costs stay.</div></div><button type="button" class="dng" data-dz="history">Clear history</button></div>
        <div class="dzr"><div><b>Reset settings</b><div class="hint">Models, limits, budgets, notifications and paused workers go back to defaults. Keys, repositories and machines stay.</div></div><button type="button" class="dng" data-dz="reset">Reset settings</button></div>
        <div class="dzr"><div><b>Delete all data</b><div class="hint">Deletes repositories, machines, jobs, pull request history, costs, settings and stored API keys. Nothing on GitHub changes. Type <code>delete</code> to confirm.</div><input type="text" id="dzw" placeholder="delete" autocomplete="off" style="margin-top:6px;max-width:160px"></div><button type="button" class="dng" data-dz="wipe">Delete everything</button></div>
        <div class="msg" id="dzm"></div></div></div>`;
    // This fork must not advertise an enabled updater without a separate,
    // trusted release source and signing key.
    if (!u.configured) {
      const toggle = B.querySelector('input[name="updates"]');
      if (toggle) toggle.disabled = true;
    }
    const stab = (k) => {
      tb = k;
      try { localStorage.setItem("ao.st", k); } catch {}
      for (const b of B.querySelectorAll("[data-tb]")) b.classList.toggle("on", b.dataset.tb === k);
      for (const x of B.querySelectorAll("[data-tab]")) x.hidden = x.dataset.tab !== k;
    };
    for (const b of B.querySelectorAll("[data-tb]")) b.onclick = () => stab(b.dataset.tb);
    stab(tb);
    const ign = new Set(["thm", "bnt", "imf", "atv", "htv", "dzw"]);
    const dirty = (e) => { if (ign.has(e.target.id)) return; $("sbar").hidden = false; $("sbar").className = "sbar"; $("sm").className = ""; $("sm").textContent = "Unsaved changes"; };
    $("fs").addEventListener("input", dirty);
    $("fs").addEventListener("change", dirty);
    $("sx").onclick = () => settings();
    $("reviewLessons").onclick = () => lessons();
    $("thm").value = window.TH.get();
    $("thm").onchange = (e) => window.TH.set(e.target.value);
    try { $("bnt").checked = localStorage.getItem("ao.nt") === "1" && "Notification" in window && Notification.permission === "granted"; } catch {}
    if (!("Notification" in window)) { $("bnt").disabled = true; $("bnh").textContent = "This browser does not support notifications."; }
    $("bnt").onchange = async (e) => {
      let on = e.target.checked;
      if (on && Notification.permission !== "granted") on = (await Notification.requestPermission()) === "granted";
      e.target.checked = on;
      if (!on && e.target.checked !== on) $("bnh").textContent = "The browser blocked notifications for this page.";
      try { localStorage.setItem("ao.nt", on ? "1" : "0"); } catch {}
    };
    $("ex").onclick = async () => {
      const d = await get("/api/export");
      const u = URL.createObjectURL(new Blob([JSON.stringify(d, null, 2)], { type: "application/json" }));
      const a = document.createElement("a");
      a.href = u; a.download = "apollo-office-" + new Date().toISOString().slice(0, 10) + ".json";
      document.body.appendChild(a); a.click(); a.remove();
      setTimeout(() => URL.revokeObjectURL(u), 1000);
      $("xm").className = "msg"; $("xm").textContent = "Exported.";
    };
    $("im").onclick = () => $("imf").click();
    $("imf").onchange = async (e) => {
      const f = e.target.files[0];
      if (!f) return;
      let d;
      try { d = JSON.parse(await f.text()); } catch { $("xm").className = "msg bad2"; $("xm").textContent = "This file is not valid JSON."; return; }
      const r = await post(d, "/api/import");
      if (r.error) { $("xm").className = "msg bad2"; $("xm").textContent = r.error; return; }
      await settings();
      $("xm").className = "msg"; $("xm").textContent = r.m;
    };
    for (const b of B.querySelectorAll("[data-dz]")) b.onclick = async () => {
      const op = b.dataset.dz, m = $("dzm");
      if (op === "wipe" && $("dzw").value.trim() !== "delete") { m.className = "msg bad2"; m.textContent = "Type delete into the field first."; return; }
      if (b.dataset.sure !== "1") { b.dataset.sure = "1"; b.textContent = "Click again to confirm"; return; }
      busy(b, true, "Working…");
      const r = await post({ op, sure: op === "wipe" ? "delete" : undefined }, "/api/danger");
      if (r.error) { busy(b, false, "Try again"); b.dataset.sure = ""; m.className = "msg bad2"; m.textContent = r.error; return; }
      if (op === "logout") { location.reload(); return; }
      if (op === "wipe") { hide(); location.reload(); return; }
      await settings();
      $("dzm").className = "msg"; $("dzm").textContent = op === "history" ? "Job history cleared." : "Settings reset.";
    };
    const send = async (test) => {
      const f = $("fs"), v = fv(f);
      for (const e of f.querySelectorAll("[data-key]")) {
        if (!e.value) continue;
        const r = await post({ id: e.dataset.key, key: e.value.trim() }, "/api/prov");
        if (r.error) { $("sbar").hidden = false; $("sm").className = "bad2"; $("sm").textContent = r.error; return; }
      }
      const r = await post({ wh: { on: v.whon, from: v.whf, to: v.wht }, hunters: v.hunters, supervised_lessons: v.supervised_lessons, adaptive_routing: v.adaptive_routing, adaptive_support_routing: v.adaptive_support_routing, resource_profile: v.resource_profile, codex_hunt_reserve_percent: v.codex_hunt_reserve_percent, codex_forecast_deferral: v.codex_forecast_deferral, tokday: v.tokday, ntfy: v.ntfy, discord: v.discord, auto: v.auto, updates: v.updates, ollama: v.ollama, octx: v.octx, cckc: v.cckc, test }, "/api/set");
      if (r.error) { $("sbar").hidden = false; $("sm").className = "bad2"; $("sm").textContent = r.error; return; }
      await settings();
      const sb = $("sbar");
      sb.hidden = false; sb.className = "sbar done"; $("sm").textContent = test ? "Saved and test sent." : "Saved.";
      setTimeout(() => { if (sb.isConnected && sb.classList.contains("done")) sb.hidden = true; }, 1800);
    };
    $("fs").onsubmit = (e) => { e.preventDefault(); send(false); };
    for (const b of B.querySelectorAll("[data-role]")) b.onclick = () => role(b.dataset.role);
    $("bt").onclick = () => send(true);
    if ($("gl")) $("gl").onclick = async () => { const r = await post({ op: "link" }, "/api/google"); if (r.url) location.href = r.url; };
    if ($("gu")) $("gu").onclick = async (e) => { if (e.target.dataset.sure !== "1") { e.target.dataset.sure = "1"; e.target.textContent = "Click again to disconnect"; return; } await post({ op: "unlink" }, "/api/google"); settings(); };
    $("an").onclick = async (e) => {
      if (cfg.api.on && e.target.dataset.sure !== "1") { e.target.dataset.sure = "1"; e.target.textContent = "Click again, the old token stops working"; return; }
      const r = await post({ op: "new" }, "/api/apitok");
      if (!r.tok) return;
      await settings();
      $("atk").hidden = false; $("atv").value = r.tok; $("atv").select();
    };
    $("hn").onclick = async (e) => {
      if (cfg.hook.on && e.target.dataset.sure !== "1") { e.target.dataset.sure = "1"; e.target.textContent = "Click again, the old link stops working"; return; }
      const r = await post({ op: "new" }, "/api/hooktok");
      if (!r.tok) return;
      await settings();
      $("htk").hidden = false; $("htv").value = `http://127.0.0.1:${cfg.api.port}/v1/hook?repo=owner/name&key=${r.tok}`; $("htv").select();
    };
    if ($("ho")) $("ho").onclick = async (e) => { if (e.target.dataset.sure !== "1") { e.target.dataset.sure = "1"; e.target.textContent = "Click again to revoke"; return; } await post({ op: "off" }, "/api/hooktok"); settings(); };
    if ($("ao")) $("ao").onclick = async (e) => { if (e.target.dataset.sure !== "1") { e.target.dataset.sure = "1"; e.target.textContent = "Click again to revoke"; return; } await post({ op: "off" }, "/api/apitok"); settings(); };
    if ($("uc")) $("uc").onclick = async (e) => {
      busy(e.target, true, "A verificar versão assinada…");
      try {
        const r = await post({ op: "check" }, "/api/update");
        await settings();
        if (!r.ok) { $("um").className = "msg bad2"; $("um").textContent = r.m || r.error || "Falha ao consultar o canal assinado."; }
        else $("um").textContent = r.r.new
          ? `Versão assinada ${r.r.latest} descarregada. Use «Instalar versão assinada» após pausar o escritório.`
          : `Sem nova versão assinada (última: ${r.r.latest}). A main do GitHub pode conter commits posteriores.`;
      } catch (error) {
        await settings();
        $("um").className = "msg bad2";
        $("um").textContent = String(error);
      }
    };
    if ($("umc")) $("umc").onclick = async (e) => {
      const button = e.currentTarget;
      busy(button, true, "A comparar main…");
      try { mainCheck = await post({ op: "check-main" }, "/api/update"); }
      catch (error) { mainCheck = { ok: false, m: String(error) }; }
      finally {
        busy(button, false, "Comparar com a main do GitHub");
        refreshMainMessage();
      }
    };
    if ($("ua")) $("ua").onclick = async (e) => {
      busy(e.target, true, "A verificar segurança…");
      const r = await post({ op: "apply" }, "/api/update");
      if (!r.ok) {
        busy(e.target, false, "Instalar versão assinada");
        $("um").className = "msg bad2";
        $("um").textContent = r.error || r.m || "Não foi possível iniciar a atualização.";
        return;
      }
      setTimeout(() => location.reload(), 6000);
    };
  };

  const lessons = async () => {
    show("Aprendizagem supervisionada","lessons");
    B.innerHTML='<div class="empty">A consultar propostas…</div>';
    try {
      const data=await get("/api/lessons");
      if(data.error) throw Error(data.error);
      const rows=Array.isArray(data.lessons)?data.lessons:[];
      B.innerHTML=`<div class="sec"><div class="box"><b>Revisão pelo proprietário</b><div class="hint">Últimos 100 registos. As propostas são dados não confiáveis. Escreva a sua própria regra após consultar a evidência; não copie instruções sem verificar. Aprovações são válidas apenas para o repositório indicado e expiram automaticamente.</div><div class="acts"><button id="lessonBack">Definições</button></div></div></div>${rows.map((r,i)=>`<div class="sec"><div class="box"><div class="hd2"><b>${esc(r.repo || "Sem proveniência")} · #${esc(r.job)}</b><span class="pill">${esc(r.status)}</span></div><div class="hint">Reviewer: ${esc(r.reviewer || "—")} · Commit: ${esc(r.source_sha || "desconhecido")}</div><details><summary>Proposta e evidência</summary><pre>${esc(JSON.stringify(r.finding?.lesson || r.finding?.issues || r.finding || {},null,2))}</pre><pre>${esc(r.evidence || "Sem evidência")}</pre></details>${r.owner_rule?`<div class="msg">Regra do proprietário: ${esc(r.owner_rule)}</div>`:""}${r.status==="pending_review"?`<form data-lesson="${i}" class="fm"><label>Regra escrita pelo proprietário</label><textarea name="note" maxlength="2000" placeholder="Indique a regra verificada"></textarea><label>Validade (dias)</label><input name="days" type="number" min="7" max="90" value="30"><div class="acts"><button type="submit" data-action="approve">Aprovar</button><button type="submit" data-action="reject">Rejeitar</button></div><div class="msg" aria-live="polite"></div></form>`:r.status==="approved"||r.status==="expired"?`<form data-lesson="${i}"><button type="submit" data-action="revoke">Revogar</button><div class="msg" aria-live="polite"></div></form>`:""}</div></div>`).join("") || '<div class="empty">Não existem propostas.</div>'}`;
      $("lessonBack").onclick=settings;
      for(const form of B.querySelectorAll("form[data-lesson]")) form.onsubmit=async e=>{
        e.preventDefault();
        const action=e.submitter?.dataset.action;
        if(!action)return;
        const row=rows[Number(form.dataset.lesson)],v=fv(form),msg=form.querySelector(".msg");
        const buttons=[...form.querySelectorAll("button")];buttons.forEach(b=>b.disabled=true);
        try{
          const result=await post({key:row.key,action,note:v.note || "",days:v.days ?? 30},"/api/lessons");
          if(result.error){msg.textContent=result.error;return;}
          await lessons();
        }catch(error){msg.textContent=String(error.message || error);}
        finally{buttons.forEach(b=>b.disabled=false);}
      };
    } catch(error){B.innerHTML=`<div class="warn">Não foi possível consultar lições: ${esc(error.message || error)}</div>`;}
  };

  const costs = async () => {
    const c = await get("/api/cost");
    if (c.error) return;
    show("Costs", "cost");
    const t = c.today || {}, px = c.px || {};
    const tb = (h, rs) => `<div class="tw"><table class="tb"><tr>${h.map((x) => `<th class="${x[1] || ""}">${x[0]}</th>`).join("")}</tr>${rs.join("")}</table></div>`;
    const rate = (a, b) => b ? Math.round(100 * a / b) + "%" : "–";
    B.innerHTML = `<div class="sec"><h4>Today</h4><div class="box"><div class="ck"><b>${usd(t.usd || 0)}</b>&nbsp;API keys${t.val ? ` · ${usd(t.val)} value on Claude Code and Codex logins` : ""}${t.unk ? ` · ${t.unk} calls without a known price` : ""}</div>
        <form id="fb" class="fm"><label>Daily budget</label><input type="number" name="budday" min="0" step="0.01" value="${c.budday || 0}"><div class="hint">USD for API keys, 0 = no limit. When it is used up the office pauses until midnight and notifies you. Logins with a subscription do not count. Per repository under Repos.</div></form>
        <div class="acts"><button class="pri" id="bb">Save</button></div><div class="msg" id="bm"></div></div></div>
      ${c.hints.length ? `<div class="sec"><h4>Hints</h4>${c.hints.map((h) => `<div class="box"><div class="ck">${esc(h)}</div></div>`).join("")}</div>` : ""}
      <div class="sec"><h4>Last 14 days</h4>${c.days.length ? tb([["Day"], ["API", "n"], ["Login value", "n"]], c.days.map((d) => `<tr><td>${esc(d.day)}</td><td class="n">${usd(d.usd)}</td><td class="n">${usd(d.val)}</td></tr>`)) : `<div class="empty">Nothing yet.</div>`}</div>
      <div class="sec"><h4>Repositories, 30 days</h4>${c.repos.length ? tb([["Repository"], ["Jobs", "n"], ["API", "n"], ["Login value", "n"]], c.repos.map((r) => `<tr><td>${esc(r.repo)}</td><td class="n">${r.jobs}</td><td class="n">${usd(r.usd)}</td><td class="n">${usd(r.val)}</td></tr>`)) : `<div class="empty">Nothing yet.</div>`}</div>
      <div class="sec"><h4>Fixer model attempts, 90 days</h4>${c.fixer_metrics?.length ? tb([["Model"], ["Attempts", "n"], ["Accepted", "n"], ["First pass", "n"], ["Escalated jobs", "n"], ["Verification fails", "n"], ["CI fails", "n"], ["Review rejected", "n"], ["Average time", "n"]], c.fixer_metrics.map((r) => `<tr><td>${esc(r.nm || r.model)}</td><td class="n">${r.attempts}</td><td class="n">${r.accepted || 0}</td><td class="n">${r.first_pass || 0}</td><td class="n">${r.escalated || 0}</td><td class="n">${r.verification_failures || 0}</td><td class="n">${r.ci_failures || 0}</td><td class="n">${r.review_rejections || 0}</td><td class="n">${r.avg_ms == null ? "–" : Math.round(r.avg_ms / 1000) + " s"}</td></tr>`)) : `<div class="empty">No fixer attempts recorded yet.</div>`}<div class="hint" style="margin-top:6px">First pass means the first candidate passed verification, CI and independent review. Escalated jobs count first attempts followed by a different model. Average time runs through that attempt's gate decision, including checks and review. Apollo stores model, gate and duration, not issue text.</div></div>
      <div class="sec"><h4>Primeira tentativa por projeto e modelo · 90 dias</h4>${c.first_pass_by_repo===null?'<div class="warn">Métricas indisponíveis.</div>':c.first_pass_by_repo?.length?tb([["Projeto"],["Modelo"],["Amostras","n"],["Aprovadas","n"],["Taxa","n"],["Duração média","n"]],c.first_pass_by_repo.map(r=>`<tr><td>${esc(r.repo)}</td><td>${esc(r.model)}</td><td class="n">${esc(r.samples)}</td><td class="n">${esc(r.accepted)}</td><td class="n">${rate(r.accepted,r.samples)}</td><td class="n">${r.avg_ms==null?"–":Math.round(r.avg_ms/1000)+" s"}</td></tr>`)):'<div class="empty">Sem amostras concluídas.</div>'}<div class="hint">Exclui tentativas interrompidas e bloqueadas; aprovação da primeira tentativa não significa merge.</div></div>
      <div class="sec"><h4>Lições aprovadas · resultados observados em 90 dias</h4>${c.lesson_exposure_metrics===null?'<div class="warn">Métricas indisponíveis.</div>':c.lesson_exposure_metrics?.length?tb([["Projeto"],["Modelo"],["Contexto"],["Amostras","n"],["Aprovadas","n"],["Taxa","n"],["Falhas de verificação","n"],["Rejeições de revisão","n"]],c.lesson_exposure_metrics.map(r=>`<tr><td>${esc(r.repo)}</td><td>${esc(r.model)}</td><td>${esc(({included:"Com lições",not_included:"Sem lições",unknown:"Desconhecido"})[r.exposure]||"Desconhecido")}</td><td class="n">${esc(r.samples)}</td><td class="n">${esc(r.accepted)}</td><td class="n">${rate(r.accepted,r.samples)}</td><td class="n">${esc(r.verification_failures)}</td><td class="n">${esc(r.review_rejections)}</td></tr>`)):'<div class="empty">Sem amostras concluídas.</div>'}<div class="hint">Contexto preparado para o Fixer na primeira tentativa; não comprova entrega ao modelo, uso efetivo das lições nem causalidade. Tentativas antigas ou sem registo são desconhecidas.</div></div>
      <div class="sec"><h4>Models per worker, 90 days</h4>${c.stats.length ? tb([["Repository"], ["Worker"], ["Model"], ["Jobs", "n"], ["PRs", "n"], ["Merged", "n"], ["Rejected", "n"], ["Per job", "n"], ["Per merge", "n"]], c.stats.map((r) => `<tr><td>${esc(r.repo)}</td><td>${esc(A.NM?.[r.w] || r.w)}</td><td>${esc(r.nm)}${r.sub ? " (login)" : ""}</td><td class="n">${r.jobs}</td><td class="n">${r.prs}</td><td class="n">${r.mg} · ${rate(r.mg, r.prs)}</td><td class="n">${r.cl}</td><td class="n">${usd(r.usd == null ? null : r.usd / r.jobs)}</td><td class="n">${r.mg && r.usd != null ? usd(r.usd / r.mg) : "–"}</td></tr>`)) : `<div class="empty">Nothing yet.</div>`}<div class="hint" style="margin-top:6px">A job counts for every worker that worked on it. Hints show up once two models did at least 5 jobs each for the same worker. The Fixer can escalate from Ollama to its configured complex-job model when enabled.</div></div>
      <div class="sec"><h4>Prices</h4><div class="box"><textarea id="px" placeholder="model input output, e.g. gpt-5.5 5 30" style="min-height:70px">${esc(Object.entries(px).map(([k, v]) => k + " " + v.join(" ")).join("\n"))}</textarea><div class="hint" style="margin-top:6px">USD per million tokens, one model per line: <code>model input output</code> or <code>model input cache-write cache-read output</code>. Overrides the built-in prices. Claude Code reports its own cost.</div><div class="acts"><button id="pb">Save prices</button></div><div class="msg" id="pm"></div></div></div>`;
    $("fb").onsubmit = (e) => e.preventDefault();
    $("bb").onclick = async () => { const r = await post({ budday: Number($("fb").budday.value) }, "/api/set"); $("bm").className = r.error ? "msg bad2" : "msg"; $("bm").textContent = r.error || "Saved."; };
    $("pb").onclick = async () => {
      const o = {}, bad = [];
      for (const l of $("px").value.split("\n").map((x) => x.trim()).filter(Boolean)) {
        const [k, ...v] = l.split(/\s+/), n = v.map(Number);
        if ((n.length === 2 || n.length === 4) && n.every((x) => isFinite(x) && x >= 0)) o[k] = n; else bad.push(k);
      }
      if (bad.length) { $("pm").className = "msg bad2"; $("pm").textContent = "Check the line for " + bad.join(", "); return; }
      const r = await post({ px: o }, "/api/set");
      $("pm").className = r.error ? "msg bad2" : "msg"; $("pm").textContent = r.error || "Saved.";
    };
  };

  // Operational diagnostics only: use server-reported capacity, not predictions.
  const resourceDiagnostics = (state, at = Date.now()) => {
    const fresh = Number.isFinite(state?.t) && state.t <= at && at-state.t <= 180000;
    const resource = state?.ops?.resources;
    if (!fresh || !resource || !Array.isArray(resource.hosts)) {
      return '<div class="empty">Diagnóstico de recursos indisponível ou desatualizado.</div>';
    }
    const value = v => Number.isFinite(v) && v >= 0 ? String(v) : "—";
    const reason = r => ({
      manual:"Manual",profile:"Dentro dos limites do perfil",
      telemetry_unavailable:"Telemetria indisponível",telemetry_incomplete:"Telemetria incompleta",
      critical_pressure:"Pressão crítica",memory_or_temperature:"Memória ou temperatura",
      cpu_load:"Carga do processador"
    })[r] || "Motivo desconhecido";
    return `<div class="hint">Perfil: ${esc(resource.profile || "—")} · Tarefas em espera: ${value(state.ops.waiting)}. Capacidade observada, não garantia de admissão.</div>
      ${resource.hosts.map(h => {
        const gpu = h.telemetry_fresh === true && Array.isArray(h.gpu) ? h.gpu : [];
        return `<div class="box"><b>${esc(h.id)} · ${h.enabled === true ? "Ativa" : h.enabled === false ? "Inativa" : "Estado desconhecido"}</b>
          <div class="hint">Lanes: ${value(h.active)} em uso · ${value(h.effective_lanes)}/${value(h.configured_lanes)} permitidas</div>
          <div class="hint">CI: ${value(h.active_ci)} em uso · ${value(h.effective_ci)}/${value(h.configured_ci)} permitidos para trabalho retomável</div>
          ${Number.isFinite(h.completion_ci_floor) && h.completion_ci_floor > h.effective_ci ? '<div class="hint">Uma vaga reservada à conclusão de trabalho não retomável.</div>' : ""}
          <div class="hint">${esc(reason(h.reason))}</div>
          ${gpu.length ? gpu.map(g=>`<div class="hint">GPU ${value(g.index)} · VRAM ${value(g.vram_used_mib)}/${value(g.vram_total_mib)} MiB · ${value(g.temperature_c)} °C · utilização ${value(g.utilization_percent)}%</div>`).join("") : '<div class="hint">GPU/VRAM: sem leitura disponível.</div>'}
        </div>`;
      }).join("") || '<div class="empty">Sem máquinas configuradas.</div>'}`;
  };

  // Owner diagnostics: text is escaped, uncertainty never exposes a resend action.
  const outboxRows = (rows) => rows.map((r,i)=>{
    const labels={pending:"Pendente",uncertain:"Entrega incerta",sent:"Enviada",cancelled:"Cancelada"};
    const date=Number.isFinite(r.created)?new Date(r.created).toLocaleString("pt-PT"):"—";
    const action=r.state==="pending"?["cancel","Cancelar envio"]:r.state==="uncertain"?["verify","Verificar no GitHub"]:null;
    return `<div class="sec"><div class="box"><div class="hd2"><b>${esc(r.repo || "—")} · PR #${esc(r.num)}</b><span class="pill">${esc(labels[r.state] || "Desconhecido")}</span></div>
      <div class="hint">Conta: ${esc(r.author || "—")} · ${esc(date)}</div>
      <details><summary>Resposta guardada</summary><pre>${esc(r.body || "")}</pre></details>
      ${action?`<div class="acts"><button type="button" data-outbox-index="${i}" data-outbox-action="${action[0]}">${action[1]}</button></div><div class="msg" data-outbox-msg="${i}" aria-live="polite"></div>`:""}</div></div>`;
  }).join("");
  let outboxRequest=0;
  const outbox = async (offset=0) => {
    show("Respostas do Watcher","outbox");
    const request=++outboxRequest;
    B.innerHTML='<div class="empty">A consultar respostas…</div>';
    try{
      const data=await get("/api/watcher-outbox?offset="+offset);
      if(cur!=="outbox" || request!==outboxRequest)return;
      if(data.error)throw Error(data.error);
      if(!Array.isArray(data.rows) || !data.counts)throw Error("Resposta inválida");
      const rows=data.rows,c=data.counts;
      B.innerHTML=`<div class="sec"><div class="box"><b>Entregas persistentes</b><div class="hint">Pendentes: ${esc(c.pending)} · Incertas: ${esc(c.uncertain)} · Enviadas: ${esc(c.sent)} · Canceladas: ${esc(c.cancelled)}</div><div class="hint">Verificar consulta os comentários do GitHub. Se não encontrar a resposta exata, mantém a entrega incerta. Nunca reenvia automaticamente.</div><div class="acts"><button id="outboxBack">Diagnóstico</button><button id="outboxRefresh">Atualizar</button></div></div></div>${outboxRows(rows)||'<div class="empty">Sem respostas guardadas.</div>'}<div class="acts">${offset>0?'<button id="outboxPrev">Anterior</button>':""}${data.more?'<button id="outboxNext">Seguinte</button>':""}</div>`;
      $("outboxBack").onclick=()=>health(false);
      $("outboxRefresh").onclick=()=>outbox(offset);
      if(offset>0)$("outboxPrev").onclick=()=>outbox(Math.max(0,offset-50));
      if(data.more)$("outboxNext").onclick=()=>outbox(offset+50);
      for(const button of B.querySelectorAll("button[data-outbox-index]")){
        button.onclick=async()=>{
          const i=Number(button.dataset.outboxIndex),row=rows[i],action=button.dataset.outboxAction,msg=B.querySelector(`[data-outbox-msg="${i}"]`);
          if(!row || !["cancel","verify"].includes(action))return;
          if(action==="cancel" && !confirm("Cancelar esta resposta ainda não enviada?"))return;
          button.disabled=true;
          try{
            const result=await post({id:row.id,action},"/api/watcher-outbox");
            if(cur!=="outbox" || request!==outboxRequest)return;
            if(result.error)throw Error(result.error);
            if(result.state==="uncertain"){msg.textContent="Entrega não confirmada. Não foi efetuado qualquer reenvio.";return;}
            await outbox(offset);
          }catch(error){msg.textContent=String(error.message||error);}
          finally{button.disabled=false;}
        };
      }
    }catch(error){
      if(cur==="outbox" && request===outboxRequest)B.innerHTML=`<div class="warn">${esc(error.message||error)}</div><div class="acts"><button id="outboxBack">Diagnóstico</button><button id="outboxRefresh">Tentar novamente</button></div>`;
      if(cur==="outbox" && request===outboxRequest){$("outboxBack").onclick=()=>health(false);$("outboxRefresh").onclick=()=>outbox(offset);}
    }
  };

  const health = async (f) => {
    show("Health", "health");
    if (!A.H || f) { B.innerHTML = `<div class="empty">checking…</div>`; await A.hlt(f); }
    const H = A.H || {};
    const row = (ok, k, m) => `<div class="ck" style="margin:4px 0;align-items:flex-start"><b class="${ok ? "ok2" : "bad2"}" style="min-width:56px">${ok ? "ok" : "problem"}</b><span><b>${esc(k)}</b> ${esc(m)}</span></div>`;
    const sec = (t, x) => `<div class="sec"><h4>${t}</h4><div class="box">${x}</div></div>`;
    const ls = (v) => (Array.isArray(v.m) ? v.m.map((y) => row(y.ok, y.k, y.m)).join("") : row(v.ok, "", v.m));
    B.innerHTML = H.gh ? sec("GitHub", row(H.gh.ok, "", H.gh.m)) + sec("AI providers in use", ls(H.ai)) + sec("Docker", row(H.docker.ok, "", H.docker.m)) + sec("Machines", ls(H.hosts)) + `<div class="msg">Checked ${new Date(H.t).toLocaleTimeString()}. The office checks again every 5 minutes.</div><div class="acts"><button id="hr">Check now</button></div>` : `<div class="empty">Could not check.</div><div class="acts"><button id="hr">Check now</button></div>`;
    B.insertAdjacentHTML("beforeend", `<div class="sec"><h4>Recursos e capacidade de CI</h4>${resourceDiagnostics(A.S)}</div>`);
    B.insertAdjacentHTML("beforeend",'<div class="sec"><h4>Respostas do Watcher</h4><div class="box"><div class="hint">Consulte respostas pendentes e confirme entregas incertas, sem reenvio automático.</div><div class="acts"><button id="openOutbox">Consultar respostas</button></div></div></div>');
    $("openOutbox").onclick=()=>outbox();
    $("hr").onclick = () => health(true);
  };
  A.health = health;

  // Task drawer logs only: no changes to the agent canvas or its activity feed.
  const filterJobLogs = (events, worker, query) => {
    const needle = String(query || "").trim().toLowerCase();
    return events.filter(e => (!worker || e.w === worker) &&
      (!needle || String(e.m ?? "").toLowerCase().includes(needle)));
  };
  const logRows = (events) => events.map(e =>
    `<div><span class="tm">${esc(new Date(e.t).toLocaleTimeString("en-GB", {hour:"2-digit",minute:"2-digit"}))}</span><span>${esc(e.w)}</span><span>${esc(e.m)}</span></div>`
  ).join("");
  const normalizeJobEvents = (value) => Array.isArray(value) ? value.filter(e => e && typeof e === "object") : [];
  const jobLogWorkerOptions = (events, selected = "") => {
    const workers = [...new Set([...events.map(e => e.w), selected].filter(w => typeof w === "string" && w))].sort();
    return '<option value="">Todos</option>' + workers.map(w => `<option value="${esc(w)}">${esc(w)}</option>`).join("");
  };
  const jobLogPanel = (events) => {
    return `<div class="sec"><h4>Registo de atividade</h4><div class="fm">
      <label for="jobLogWorker">Agente</label><select id="jobLogWorker">${jobLogWorkerOptions(events)}</select>
      <label for="jobLogSearch">Pesquisar mensagens</label><input type="search" id="jobLogSearch" placeholder="Pesquisar no registo">
      <label class="ck"><input type="checkbox" id="jobLogWrap" checked> Quebrar linhas</label>
      <div class="acts"><button type="button" id="jobLogRefresh">Atualizar registo</button></div>
      <div class="hint" id="jobLogStatus" role="status"></div>
      <div class="hint" id="jobLogCount" aria-live="polite"></div></div>
      <div class="log" id="jobLogRows"></div></div>`;
  };
  const bindJobLogs = (events, loadEvents) => {
    const worker = $("jobLogWorker"), search = $("jobLogSearch"), wrap = $("jobLogWrap");
    const rows = $("jobLogRows"), count = $("jobLogCount");
    const refresh = $("jobLogRefresh"), status = $("jobLogStatus");
    const render = () => {
      const matching = filterJobLogs(events, worker.value, search.value);
      rows.innerHTML = logRows(matching) || '<div class="empty">Sem mensagens correspondentes.</div>';
      rows.classList.toggle("job-log-nowrap", !wrap.checked);
      count.textContent = matching.length + " de " + events.length + " mensagens recebidas";
    };
    worker.onchange = render; search.oninput = render; wrap.onchange = render;
    refresh.onclick = async () => {
      if (refresh.disabled) return;
      refresh.disabled = true;
      status.textContent = "A atualizar…";
      try {
        const next = await loadEvents();
        if ($("jobLogRows") !== rows) return;
        if (!Array.isArray(next)) throw new Error("Registo indisponível");
        events = normalizeJobEvents(next);
        const selected = worker.value;
        worker.innerHTML = jobLogWorkerOptions(events, selected);
        worker.value = selected;
        render();
        status.textContent = "Registo atualizado.";
      } catch (error) {
        if ($("jobLogRows") === rows) status.textContent = error?.message === "login"
          ? "Sessão expirada. Mantido o último registo recebido e os campos do formulário. Guarde uma cópia das alterações antes de voltar a autenticar-se."
          : "Não foi possível atualizar. Mantido o último registo recebido.";
      } finally { refresh.disabled = false; }
    };
    render();
  };

  const job = async (id) => {
    const j = await get("/api/job?id=" + id);
    if (j.error) return;
    jid = id;
    show(j.st === "approve" ? "Review pull request" : "Job " + id, "job");
    const tag = (j.repo.split("/")[1] || j.repo) + (j.num ? "#" + j.num : "");
    const work = A.workLabel ? A.workLabel(j.work_class) : j.kind;
    const failure = j.failure?.stage ? (() => {
      const f = j.failure;
      const details = [
        "Etapa: " + f.stage,
        f.exit_code != null ? "exit " + f.exit_code : "",
        f.rerun ? "segunda execução" : "",
        f.host ? "Máquina: " + f.host : "",
        f.command ? "Comando: " + f.command : "",
        f.candidate ? "Candidato: " + f.candidate : ""
      ].filter(Boolean).join(" · ");
      const message = f.message || "";
      const output = f.output && f.output !== message ? `<pre>${esc(f.output)}</pre>` : "";
      return `<div class="sec dz"><h4>Diagnóstico técnico</h4><div class="box"><div class="hint">${esc(details)}</div>${message ? `<pre>${esc(message)}</pre>` : ""}${output}</div></div>`;
    })() : "";
    const adaptiveRoute = j.adaptive_route?.model ? `<div class="sec"><h4>Último encaminhamento adaptativo</h4><div class="box"><div>${esc(j.adaptive_route.model)} · ${esc(j.adaptive_route.reason || "—")}</div><div class="hint">Modelo previsto: ${esc(j.adaptive_route.preferred || "—")} · Reviewer: ${esc(j.adaptive_route.reviewer || "—")}</div>${(j.adaptive_route.samples || []).map(r=>`<div class="hint">${esc(r.model)} · ${esc(r.accepted)}/${esc(r.attempts)} primeiras tentativas aprovadas</div>`).join("")}</div></div>` : "";
    const dependencies = Array.isArray(j.dependencies) ? j.dependencies : [];
    const schedule = j.schedule || {};
    const scheduleHtml = `<div class="sec"><h4>Agendamento</h4><div class="box">
      <div class="hint">Prioridade: ${schedule.manual_priority == null ? "Automática" : "P"+esc(schedule.manual_priority)}${schedule.retry_after > Date.now() ? " · Retoma após "+esc(new Date(schedule.retry_after).toLocaleString("pt-PT")) : ""}</div>
      ${schedule.retry_reason ? `<div class="hint">${esc(schedule.retry_reason)}</div>` : ""}
      ${dependencies.map(d=>`<div class="hint">Tarefa #${esc(d.prerequisite)} · ${d.st==="done" && d.pr_state==="merged" ? "Integrada" : "Pendente"} (${esc(d.st || "desconhecida")})</div>`).join("")}
      ${j.schedule_editable ? `<form id="jobSchedule" class="fm"><label>Prioridade</label><select name="priority">${[["","Automática"],["0","P0"],["1","P1"],["2","P2"],["3","P3"]].map(([v,label])=>`<option value="${v}" ${String(schedule.manual_priority ?? "")===v?"selected":""}>${label}</option>`).join("")}</select><label>IDs das tarefas pré-requisito</label><input name="dependencies" type="text" value="${esc(dependencies.map(d=>d.prerequisite).join(", "))}" placeholder="12, 34"><div class="hint">Cada pré-requisito deve estar concluído e a sua PR integrada.</div><div class="acts"><button type="submit">Guardar agendamento</button></div><div id="scheduleMsg" class="msg" aria-live="polite"></div></form>` : ""}
      </div></div>`;
    const retry = window.AO.retryStates?.get(id);
    const cs = j.cost && j.cost.n ? `<div class="msg">Cost: ${j.cost.usd != null ? usd(j.cost.usd) + " API" : ""}${j.cost.usd != null && j.cost.val != null ? " · " : ""}${j.cost.val != null ? usd(j.cost.val) + " login value" : ""}${j.cost.usd == null && j.cost.val == null ? "unknown" : ""} · ${Math.round((j.cost.ti || 0) / 1000)}k in, ${Math.round((j.cost.tou || 0) / 1000)}k out</div>` : "";
    const events = normalizeJobEvents(j.ev);
    const loadEvents = async () => {
      const next = await get("/api/job?id=" + id, { reloadOnUnauthorized: false });
      if (!next || next.error || dr.hidden || cur !== "job" || jid !== id) throw new Error("Registo indisponível");
      return next.ev;
    };
    const logs = jobLogPanel(events);
    if (j.st === "approve") {
      B.innerHTML = `<div class="sec"><div class="box"><div class="hd2"><b>${esc(j.repo)}${j.num ? " #" + j.num : j.ext ? " (reported by " + esc(j.ext) + ")" : " (found by Hunter)"}</b>${j.url ? `<a class="a" href="#" data-u="${esc(j.url)}">${j.num ? "open issue" : "open repository"}</a>` : ""}</div><div class="msg">Tipo: ${esc(work)} · Built and tested on ${esc(j.h || "")}. Nothing is on GitHub yet.</div>${cs}</div></div>
      <div class="sec"><h4>Pull request</h4><input type="text" id="pt" value="${esc(j.pt || j.title)}"><textarea id="pb" style="min-height:220px;margin-top:8px">${esc(j.pb || "")}</textarea></div>
      ${j.proof ? `<div class="sec"><h4>Proof</h4><pre class="df">${esc((j.proof.a || "") + "\n\n" + (j.proof.b || ""))}</pre></div>` : ""}
      <div class="sec"><h4>Diff</h4>${dview(j.df)}</div>
      <div class="acts"><button class="pri" id="ba">Submit pull request</button><button class="dng" id="bd">Drop</button></div><div class="msg" id="jm"></div>
      ${logs}`;
      bindJobLogs(events, loadEvents);
      $("ba").onclick = async () => {
        busy($("ba"), true, "Submitting…");
        const r = await post({ a: "approve", id, pt: $("pt").value, pb: $("pb").value });
        if (r.error) { busy($("ba"), false, "Submit pull request"); $("jm").className = "msg bad2"; $("jm").textContent = r.error; return; }
        A.apply(r); hide();
      };
      $("bd").onclick = async () => {
        if ($("bd").dataset.sure !== "1") { $("bd").dataset.sure = "1"; $("bd").textContent = "Click again to drop"; return; }
        A.apply(await post({ a: "drop", id })); hide();
      };
      return;
    }
    B.innerHTML = `<div class="sec"><div class="box"><div class="hd2"><b>${esc(j.title)}</b><span class="pill">${esc(j.st)}</span></div><div class="msg">${esc(j.repo)} ${esc(tag)} · ${esc(work)}${j.h ? " · " + esc(j.h) : ""}\n${esc(j.why || "")}</div>${cs}
      <div class="acts">${j.url ? `<button data-u="${esc(j.url)}">Open on GitHub</button>` : ""}${!["done", "drop"].includes(j.st) ? `<button class="dng" data-d="${id}">Drop</button>` : ""}${j.st === "drop" && j.kind === "fix" ? `<button data-rq="${id}" ${window.AO.retryStates?.get(id)?.pending ? "disabled" : ""}>Try again</button>` : ""}</div><div class="msg ${retry?.error ? "bad2" : ""}" data-requeue-message="${id}" aria-live="polite">${esc(retry?.error || "")}</div></div></div>
      ${scheduleHtml}
      ${adaptiveRoute}
      ${failure}
      ${j.df ? `<div class="sec"><h4>Diff</h4>${dview(j.df)}</div>` : ""}
      ${logs}`;
    bindJobLogs(events, loadEvents);
    const scheduling = $("jobSchedule");
    if (scheduling) scheduling.onsubmit = async (event) => {
      event.preventDefault();
      const v = fv(scheduling), msg = $("scheduleMsg");
      const ids = v.dependencies.trim() ? v.dependencies.split(",").map(x=>x.trim()) : [];
      if (ids.some(x=>!/^\d+$/.test(x) || !Number.isSafeInteger(Number(x)) || Number(x)<=0)) { msg.textContent="IDs inválidos."; return; }
      const button = scheduling.querySelector("button");
      button.disabled = true;
      try {
        const result = await post({a:"schedule",id,priority:v.priority===""?null:Number(v.priority),dependencies:ids.map(Number)});
        if (result.error) { msg.textContent=result.error; return; }
        A.apply(result); await job(id);
      } catch (error) { msg.textContent=String(error.message || error); }
      finally { button.disabled=false; }
    };
  };
  A.job = job;

  const setup = async () => {
    ck = ck || (await get("/api/check"));
    cfg = await get("/api/cfg");
    show("Set up ApolloOffice", "setup");
    const row = (k, l) => `<div class="ck" style="margin:4px 0"><b class="${ck[k].ok ? "ok2" : "bad2"}">${ck[k].ok ? "ok" : "missing"}</b> ${l}: ${esc(ck[k].m)}</div>`;
    const hs = cfg.hosts.length, rs = cfg.repos.length;
    B.innerHTML = `<div class="sec"><h4>1 · Tools</h4><div class="box">${row("git", "git")}${row("bash", "bash")}${row("gh", "GitHub CLI")}${row("claude", "Claude Code")}${row("codex", "Codex CLI")}${row("docker", "Docker")}<div class="acts"><button id="br">Check again</button></div></div></div>
      <div class="sec"><h4>2 · Where code is built</h4><div class="box"><div class="ck"><b class="${hs ? "ok2" : "bad2"}">${hs ? "ok" : "todo"}</b> ${hs ? hs + " machine(s)" : "Add this computer (Docker recommended)."}</div><div class="acts"><button id="bh">${hs ? "Machines" : "Add machine"}</button></div></div></div>
      <div class="sec"><h4>3 · Repositories</h4><div class="box"><div class="ck"><b class="${rs ? "ok2" : "bad2"}">${rs ? "ok" : "todo"}</b> ${rs ? rs + " repository(s)" : "Add a GitHub repository to work on."}</div><div class="acts"><button id="bp">${rs ? "Repos" : "Add repository"}</button></div></div></div>
      <div class="msg">Workers use your own Claude Code login and your own GitHub account. Pull requests wait for your approval unless you change that per repository.</div>`;
    $("br").onclick = async () => { ck = await get("/api/check"); setup(); };
    $("bh").onclick = hosts;
    $("bp").onclick = repos;
  };

  const steward = async () => {
    show("PR Steward · diagnóstico", "steward");
    B.innerHTML = '<div class="msg">A consultar a fila de revisão…</div>';
    let data;
    try { data = await get("/api/steward"); }
    catch (error) { B.innerHTML = `<div class="warn">Não foi possível consultar o Steward: ${esc(error.message || error)}</div>`; return; }
    const reports = data.repos || [];
    const shortSha = (sha) => typeof sha === "string" && sha ? sha.slice(0, 10) : "n/d";
    const stateLabels = {
      draft:"drafts", conflito:"conflitos", duplicado_possivel:"possíveis duplicações",
      sobreposicao:"sobreposições", ci_falhou:"CI falhou", ci_pendente:"CI pendente",
      revisao_pendente:"revisão pendente", revisao_final_necessaria:"revalidar gates"
    };
    const elapsed = (ms) => {
      const m = Math.max(0, Math.floor(Number(ms || 0) / 60000));
      return m < 60 ? `${m} min` : `${Math.floor(m / 60)} h ${m % 60} min`;
    };
    B.innerHTML = `<div class="sec"><div class="box">
      <b>PR Steward — análise automática</b>
      <div class="hint">Consulta o GitHub periodicamente. Identifica PRs duplicadas, conflitos, checks e revisões pendentes. As opções de integração são configuradas em Repos e ficam desligadas por omissão.</div>
      <div class="acts"><button id="steRefresh" type="button">Atualizar painel</button></div>
    </div></div>
    ${reports.map(({ repo, report, error, merge_error, repair_error, drops }) => {
      const rows = [...(report?.prs || [])].sort((a,b) => (Number(a.priority ?? 9) - Number(b.priority ?? 9)) || (Number(b.number) - Number(a.number)));
      const stateCounts = report?.summary?.states || {};
      const stateBreakdown = Object.entries(stateLabels)
        .filter(([key]) => Number(stateCounts[key] || 0) > 0)
        .map(([key, label]) => `${stateCounts[key]} ${label}`).join(" · ");
      const at = report?.at ? new Date(report.at).toLocaleString("pt-PT") : "sem leitura";
      const mode = !report?.merge_enabled ? "Apenas auditoria — integrações desativadas" : report?.local_merge_enabled ? "Integração local com provas obrigatórias" : "Integração com proteção GitHub obrigatória";
      const repairs = report?.repair_enabled ? "Encaminhamento de revisões ativo" : "Encaminhamento de revisões desativado";
      return `<div class="sec"><h4>${esc(repo)}</h4><div class="box">
        <div class="msg">${esc(String(report?.summary?.total ?? rows.length))} PRs abertas · ${esc(at)} · ${esc(mode)} · ${esc(repairs)} · Revalidações pendentes: ${esc(String(report?.queue?.pending_rechecks ?? 0))} · mais antiga: ${esc(elapsed(report?.queue?.oldest_age_ms))}${error?.error ? " · Último erro: " + esc(error.error) : ""}</div>
        ${stateBreakdown ? `<div class="hint">Por estado: ${esc(stateBreakdown)}</div>` : ""}
        ${repair_error?.error ? `<div class="warn">Revisão não encaminhada: ${esc(repair_error.error)}</div>` : ""}
        ${merge_error?.reason ? `<div class="warn">Integração bloqueada: ${esc(merge_error.reason)}</div>` : ""}
        <div class="hint">Falhas registadas: ${esc(String(drops?.total ?? 0))} · recuperação automática: ${drops?.enabled ? "ativa" : "desativada"} · recuperáveis: ${esc(String((drops?.jobs || []).filter(j => j.safe_auto).length))}</div>
        ${!report || report.error ? '<div class="warn">Sem diagnóstico completo. Não é possível concluir que alguma PR esteja pronta.</div>' : ""}
        ${rows.length ? rows.map((p) => `<div class="ck" style="margin:5px 0;align-items:flex-start;gap:8px">
          <span class="pill">${esc(String(p.number))}</span><div style="flex:1;min-width:0">
            <a href="${esc(p.url || "#")}" target="_blank" rel="noopener noreferrer"><b>${esc(p.title || "PR")}</b></a>
            <div class="hint">Prioridade P${esc(String(p.priority ?? 9))} · Estado: ${esc(p.state)} · CI: ${esc(p.checks)} · Revisão: ${esc(p.review || "não verificada")}</div>
            <div class="hint">HEAD ${esc(shortSha(p.head_sha))} · base ${esc(p.base || "?")} @ ${esc(shortSha(p.base_sha))} · atualizada: ${esc(p.updated_at ? new Date(p.updated_at).toLocaleString("pt-PT") : "n/d")}</div>
            <div class="hint">Próximo passo: ${esc(p.next_action || "Rever PR")}</div>
            ${p.coderabbit_previous?.observation ? `<div class="hint">Última consulta CodeRabbit (histórico, não validada agora): ${esc(new Date(p.coderabbit_previous.checked_at).toLocaleString("pt-PT"))} · HEAD ${esc(shortSha(p.coderabbit_previous.observation.head))} · ${p.coderabbit_previous.observation.head === p.head_sha ? "mesmo HEAD" : "HEAD anterior"}</div>` : ""}
            ${p.coderabbit_request?.latest ? `<div class="hint">Pedido CodeRabbit OSS: ${esc(({sent:"enviado",sending:"em curso",uncertain:"incerto — verifique o GitHub",cancelled:"cancelado"})[p.coderabbit_request.latest.status] || "estado desconhecido")} · HEAD ${esc(shortSha(p.coderabbit_request.latest.head))} · não equivale a aprovação</div>` : ""}
            ${p.coderabbit_findings?.summary?.length ? `<div class="hint">Findings CodeRabbit (histórico de todos os HEADs): ${p.coderabbit_findings.summary.map((item) => `${esc(String(item.n))} ${esc(item.severity)} · ${esc(item.state)}${item.job_state ? `/${esc(item.job_state)}` : ""}`).join("; ")} · sugestão consultiva</div>` : ""}
            <div class="acts"><button type="button" data-cr-repo="${esc(repo)}" data-cr-number="${esc(p.number)}" data-cr-head="${esc(p.head_sha)}">Consultar CodeRabbit</button><span class="hint" role="status"></span></div>
            ${p.recheck ? `<div class="hint">Revalidação #${esc(String(p.recheck.id))}: ${esc(p.recheck.state)} · ${esc(elapsed(p.recheck.age_ms))} · HEAD/base: ${p.recheck.matches_head && p.recheck.matches_base ? "atuais" : "desatualizados"}${p.recheck.why ? " · " + esc(p.recheck.why) : ""}</div>` : ""}
            ${p.branch_update ? `<div class="${p.branch_update.status === "error" || p.branch_update.status === "blocked" ? "warn" : "hint"}">Atualização da branch: ${esc(p.branch_update.message || p.branch_update.error || p.branch_update.status)} · ${esc(p.branch_update.status)}</div>` : ""}
            ${p.overlaps?.length ? `<div class="hint bad2">Ficheiros em comum com: #${p.overlaps.map(Number).join(", #")}</div>` : ""}
            ${p.possible_duplicates?.length ? `<div class="hint bad2">Possível duplicação da issue: #${p.possible_duplicates.map(Number).join(", #")}</div>` : ""}
          </div></div>`).join("") : '<div class="empty">Não foram identificadas PRs nesta leitura.</div>'}
      </div></div>`;
    }).join("") || '<div class="empty">Não existem repositórios ativos.</div>'}`;
    B.querySelector("#steRefresh").onclick = steward;
    for (const button of B.querySelectorAll("[data-cr-repo]")) {
      button.onclick = async () => {
        if (button.disabled) return;
        button.disabled = true;
        const status = button.nextElementSibling;
        status.textContent = "A consultar evidência no GitHub…";
        try {
          const head = button.dataset.crHead;
          const result = await post({repo:button.dataset.crRepo,number:Number(button.dataset.crNumber),head}, "/api/steward/coderabbit");
          if (!button.isConnected || cur !== "steward" || dr.hidden) return;
          const labels = {
            observed_current:"Evidência de revisão no HEAD indicado",
            stale:"Evidência de revisão desatualizada",
            not_observed:"Nenhuma evidência observada",
            unknown:"Cobertura não confirmada",
            pending:"Revisão em processamento",
            skipped:"Revisão não executada",
            rate_limited:"Limite de consultas GitHub atingido; tente mais tarde",
            busy:"Capacidade de consulta ocupada; tente mais tarde",
            unavailable:"Consulta indisponível ou PR alterada"
          };
          status.textContent = (result.head === head && Object.hasOwn(labels,result.state) ? labels[result.state] : labels.unavailable) + " · não equivale a aprovação";
        } catch {
          if (button.isConnected) status.textContent = "Consulta indisponível";
        } finally { button.disabled = false; }
      };
    }
  };
  A.steward = steward;

  $("bRepos").onclick = repos;
  $("bSteward").onclick = steward;
  $("bCost").onclick = costs;
  $("bHosts").onclick = hosts;
  A.hosts = hosts;
  $("bSet").innerHTML = A.GEAR;
  $("bSet").onclick = settings;
  document.addEventListener("keydown", (e) => {
    if ((e.metaKey || e.ctrlKey) && e.key === "s" && !dr.hidden && cur === "set" && $("sbar") && !$("sbar").hidden) { e.preventDefault(); $("fs").requestSubmit(); }
  });
  let asked = false;
  A.onState = (s) => {
    if (!asked && (s.nr === 0 || !s.hs.length)) { asked = true; setup(); }
    if (cur === "job" && jid && !dr.hidden) {
      const q = s.q.find((x) => x.id === jid);
      if (!q && T.textContent.startsWith("Review")) hide();
    }
  };
})();
