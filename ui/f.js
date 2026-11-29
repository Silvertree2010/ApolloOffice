(() => {
  const A = window.AO, { get, post, esc, $ } = A;
  const I = {
    play: '<path d="M7 5l12 7-12 7z"/>',
    clock: '<circle cx="12" cy="12" r="8"/><path d="M12 8v4l3 2"/>',
    hook: '<path d="M8 12a4 4 0 1 1 4 4M16 12a4 4 0 1 1-4-4"/>',
    issue: '<circle cx="12" cy="12" r="8"/><circle cx="12" cy="12" r="1.5"/>',
    pr: '<circle cx="7" cy="6" r="2"/><circle cx="7" cy="18" r="2"/><circle cx="17" cy="18" r="2"/><path d="M7 8v8M17 16V9a3 3 0 0 0-3-3h-3"/>',
    person: '<circle cx="12" cy="8" r="3.5"/><path d="M5 20c1-4 4-6 7-6s6 2 7 6"/>',
    server: '<rect x="4" y="4" width="16" height="7" rx="1.5"/><rect x="4" y="13" width="16" height="7" rx="1.5"/><path d="M8 7.5h.01M8 16.5h.01"/>',
    check: '<path d="M5 12.5l4.5 4.5L19 7.5"/>',
    fork: '<circle cx="6" cy="6" r="2"/><circle cx="18" cy="6" r="2"/><circle cx="12" cy="19" r="2"/><path d="M6 8c0 5 6 5 6 9M18 8c0 5-6 5-6 9"/>',
    par: '<path d="M5 7h14M5 12h14M5 17h14"/>',
    join: '<path d="M5 6c6 0 7 6 7 6s1-6 7-6M12 12v7"/>',
    hand: '<path d="M8 12V6.5a1.5 1.5 0 0 1 3 0V11m0-5.5a1.5 1.5 0 0 1 3 0V11m0-3.5a1.5 1.5 0 0 1 3 0V14c0 4-3 6-6 6s-4-1-6-4l-2-3a1.5 1.5 0 0 1 2.5-1.5L8 13"/>',
    flag: '<path d="M6 20V4M6 5h11l-2 4 2 4H6"/>',
    plus: '<path d="M12 5v14M5 12h14"/>',
    x: '<path d="M7 7l10 10M17 7L7 17"/>',
  };
  const ic = (k) => `<svg viewBox="0 0 24 24" aria-hidden="true">${I[k]}</svg>`;
  const CR = [["0 * * * *", "Every hour"], ["0 9 * * *", "Every day at 9:00"], ["0 9 * * 1-5", "Weekdays at 9:00"], ["0 9 * * 1", "Every Monday at 9:00"], ["0 18 * * 5", "Every Friday at 18:00"], ["*/15 * * * *", "Every 15 minutes"]];
  const BK = {
    "t.manual": { g: "t", ic: "play", n: "When I press Start", o: ["out"] },
    "t.cron": { g: "t", ic: "clock", n: "On a schedule", o: ["out"], f: [["cron", "When", "cron"]] },
    "t.issue": { g: "t", ic: "issue", n: "When a new issue comes in", o: ["out"], f: [["repo", "In which repository", "repo"], ["label", "Only issues with this label", "text", "leave empty for all"]] },
    "t.pr": { g: "t", ic: "pr", n: "When a new pull request comes in", o: ["out"], f: [["repo", "In which repository", "repo"]] },
    "t.hook": { g: "t", ic: "hook", n: "When another app calls", o: ["out"] },
    worker: { g: "w", ic: "person", n: "Do something", i: 1, o: ["out"], f: [["w", "Who does it", "crew"], ["task", "What should they do", "area", "e.g. Write release notes from the merged pull requests"], ["h", "Where does it run", "host"]] },
    check: { g: "c", ic: "check", n: "Check the work", i: 1, o: ["ok", "back"], f: [["w", "Who checks", "crew"], ["task", "What should they look for", "area", "e.g. Is it correct, complete and easy to read?"], ["h", "Where does it run", "host"]] },
    approve: { g: "x", ic: "hand", n: "Ask me first", i: 1, o: ["yes", "no"], f: [["ask", "Question (say what Yes does)", "text", "e.g. Post these release notes on GitHub?"]] },
    end: { g: "x", ic: "flag", n: "Done", i: 1, o: [] },
    branch: { g: "l", ic: "fork", n: "Choose a way", i: 1, o: (c) => [...String(c.cases || "yes,no").split(",").map((x) => x.trim().toLowerCase().replace(/[^a-z0-9_-]/g, "")).filter(Boolean).slice(0, 6), "else"], f: [["field", "Decide by", "text", "e.g. kind"], ["cases", "Ways", "text", "e.g. bug,feature"]] },
    parallel: { g: "l", ic: "par", n: "Do at the same time", i: 1, o: ["out"] },
    join: { g: "l", ic: "join", n: "Wait for all", i: 1, o: ["out"] },
  };
  const PN = { ok: "good", back: "fix it", yes: "yes", no: "no" };
  const GR = { t: "#3fb6a8", w: "#6fa8dc", c: "#d0649f", l: "#9c7ae0", x: "#8d9199" };
  const TLN = { shell: "Run commands on my machines", files: "Read and change files", github: "Use GitHub: read issues and pull requests, comment and label in your repositories", web: "Look things up on the web" };
  let D = null, cfg = null, cur = null, sel = null, esel = null, open = false, view = { x: 40, y: 40, k: 1 }, tmo = 0, hist = [], menu = null, hireFor = null, tab = "set", ren = false;
  const R = $("fe");
  const outs = (n) => { const b = BK[n.t]; return typeof b.o === "function" ? b.o(n.c || {}) : b.o; };
  const fl = () => D.flows.find((f) => f.id === cur);
  const uid = (p, xs) => { let i = 1; while (xs.some((x) => x.id === p + i)) i++; return p + i; };
  const put = async () => {
    const r = await post({ flows: D.flows, crew: D.crew, rev: D.rev }, "/api/flows");
    if (r.error === "conflict") { D = { ...D, ...r }; if (!fl()) cur = D.flows[0]?.id || null; sel = null; esel = null; if (open) { side(); paint(); } alert("Pipelines were changed in another tab or by the API. The newest version is loaded now, your last change was not saved."); return r; }
    if (r.rev != null) D.rev = r.rev;
    if (Array.isArray(r.flows) && JSON.stringify(r.flows) !== JSON.stringify(D.flows)) { D.flows = r.flows; if (open) { side(); paint(); } }
    return r;
  };
  const save = () => { clearTimeout(tmo); tmo = setTimeout(() => put().catch(() => {}), 400); };
  const snap = () => { hist.push(JSON.stringify(D)); if (hist.length > 80) hist.shift(); };
  const who = (id) => D.crew.find((w) => w.id === id);
  const up = (id) => A.S?.o?.net?.[id] !== false;
  const W = 196, H = 92;

  const sub = (n) => {
    if (n.c.x || fl()?.core) return n.c.task || "";
    if (n.t === "worker" || n.t === "check") return who(n.c.w) ? n.c.task || who(n.c.w).r || "" : "";
    if (n.t === "t.cron") return (CR.find((c) => c[0] === n.c.cron) || [0, n.c.cron || ""])[1];
    if (n.t === "t.issue" || n.t === "t.pr") return n.c.repo || "Any repository";
    if (n.t === "approve") return n.c.ask || "";
    if (n.t === "branch") return n.c.field ? "by " + n.c.field : "";
    return "";
  };
  const title = (n) => { if (n.c.x) return n.c.x; if (fl()?.core && n.t === "t.issue") return "Scout finds an issue"; const w = (n.t === "worker" || n.t === "check") && who(n.c.w); return w ? (n.t === "check" ? `${w.n} checks` : w.n) : BK[n.t].n; };
  const miss = (n) => ((n.t === "worker" || n.t === "check") && !who(n.c.w) && !n.c.x) ? "Pick who does this" : n.t === "t.cron" && !n.c.cron ? "Pick when" : n.t === "branch" && !n.c.field ? "Pick what to decide by" : "";

  const shell = () => {
    R.innerHTML = `<div class="fbar" id="fB"></div><aside class="fs" id="fS"></aside><div class="fc" id="fC"><div class="fw" id="fW"><svg class="fe2" id="fE"></svg><div id="fN"></div></div><div class="flg" aria-hidden="true"><span><i></i>next step</span><span><i class="bk"></i>sent back with feedback</span></div><div class="fz"><button type="button" data-z="-" aria-label="Zoom out">−</button><span id="fZ"></span><button type="button" data-z="+" aria-label="Zoom in">+</button><button type="button" data-z="0">Fit</button></div><div class="fm2" id="fM" hidden></div></div>`;
    const C = $("fC");
    let pan = null;
    C.addEventListener("pointerdown", (e) => {
      if (e.target !== C && e.target.id !== "fW" && e.target.id !== "fE" && e.target.id !== "fN") return;
      hideMenu(); sel = null; esel = null; side(); paint();
      pan = { x: e.clientX - view.x, y: e.clientY - view.y }; C.setPointerCapture(e.pointerId); C.classList.add("pan");
    });
    C.addEventListener("pointermove", (e) => { if (pan) { view.x = e.clientX - pan.x; view.y = e.clientY - pan.y; tf(); } });
    C.addEventListener("pointerup", () => { pan = null; C.classList.remove("pan"); });
    C.addEventListener("wheel", (e) => {
      e.preventDefault(); hideMenu();
      if (e.ctrlKey || e.metaKey) { const r = C.getBoundingClientRect(), mx = e.clientX - r.left, my = e.clientY - r.top, k = Math.min(1.6, Math.max(0.4, view.k * Math.exp(-e.deltaY * 0.01))); view.x = mx - (mx - view.x) * k / view.k; view.y = my - (my - view.y) * k / view.k; view.k = k; }
      else { view.x -= e.deltaX; view.y -= e.deltaY; }
      tf();
    }, { passive: false });
    C.querySelector(".fz").onclick = (e) => { const z = e.target.dataset.z; if (!z) return; if (z === "0") fit(); else { view.k = Math.min(1.6, Math.max(0.4, view.k * (z === "+" ? 1.2 : 1 / 1.2))); tf(); } };
  };
  const tf = () => { $("fW").style.transform = `translate(${view.x}px, ${view.y}px) scale(${view.k})`; $("fZ").textContent = Math.round(view.k * 100) + "%"; };
  const fit = () => {
    const f = fl(), C = $("fC");
    if (!f || !f.nodes.length) { view = { x: 0, y: 0, k: 1 }; tf(); return lines(); }
    const xs = f.nodes.map((n) => n.x), ys = f.nodes.map((n) => n.y), x0 = Math.min(...xs) - 60, y0 = Math.min(...ys) - 60, x1 = Math.max(...xs) + W + 120, y1 = Math.max(...ys) + H + 120;
    const k = Math.min(1.1, Math.max(0.45, Math.min(C.clientWidth / (x1 - x0), C.clientHeight / (y1 - y0))));
    const wx = (x1 - x0) * k, wy = (y1 - y0) * k;
    view = { k, x: wx > C.clientWidth ? 20 - x0 * k : (C.clientWidth - wx) / 2 - x0 * k, y: wy > C.clientHeight ? 20 - y0 * k : (C.clientHeight - wy) / 2 - y0 * k };
    tf(); lines();
  };
  const spot = (f, x, y) => { while (f.nodes.some((n) => Math.abs(n.x - x) < W && Math.abs(n.y - y) < H + 20)) y += H + 40; return [x, y]; };

  const addAfter = (a, p, t, c = {}) => {
    const f = fl(); if (!f) return;
    snap();
    const s = f.nodes.find((n) => n.id === a);
    const oi = s ? outs(s).indexOf(p) : 0;
    const [x, y] = s ? spot(f, s.x + W + 70, s.y + Math.max(0, oi) * (H + 40)) : spot(f, 0, 0);
    const n = { id: uid("n", f.nodes), t, x, y, c };
    f.nodes.push(n);
    if (s) { f.edges = f.edges.filter((e) => !(e.a === a && e.p === p)); f.edges.push({ a, p, b: n.id }); }
    if (t === "check") {
      const prev = s && (s.t === "worker" ? s : f.nodes.find((m) => m.t === "worker" && f.edges.some((e) => e.a === m.id && e.b === a)));
      if (prev) f.edges.push({ a: n.id, p: "back", b: prev.id });
    }
    sel = n.id; esel = null; save(); paint(); side();
    const C = $("fC"), sx = view.x + (n.x + W) * view.k, sy = view.y + (n.y + H) * view.k;
    if (sx > C.clientWidth - 40 || sy > C.clientHeight - 40 || sx < 0 || sy < 0) fit();
    return n;
  };
  const start = (t) => { const f = fl(); snap(); f.nodes = [{ id: "n1", t, x: 0, y: 0, c: {} }]; f.edges = []; sel = "n1"; save(); side(); paint(); fit(); };

  const hideMenu = () => { menu = null; const M = $("fM"); if (M) M.hidden = true; };
  const showMenu = (a, p, el) => {
    menu = { a, p };
    const M = $("fM"), C = $("fC"), r = el.getBoundingClientRect(), c = C.getBoundingClientRect();
    const it = (t, l) => `<button type="button" class="mi" data-t="${t}"><span class="mic" style="--g:${GR[BK[t].g]}">${ic(BK[t].ic)}</span><span><b>${l}</b></span></button>`;
    M.innerHTML = `<div class="mh">What happens next?</div>
      ${it("worker", "Someone does something", "Pick a team member and give them a task")}
      ${it("check", "Someone checks it", "If something is wrong, it goes back to be fixed")}
      ${it("approve", "Ask me first", "Wait until you say yes")}
      ${it("end", "Done", "Nothing more to do")}
      <details><summary>More</summary>${it("branch", "Choose a way", "Go different ways depending on the answer")}${it("parallel", "Do at the same time", "Start several steps together")}${it("join", "Wait for all", "Continue when every step is done")}</details>`;
    M.hidden = false;
    const mw = 300, x = Math.min(c.width - mw - 10, Math.max(10, r.right - c.left + 10)), y = Math.min(c.height - M.offsetHeight - 10, Math.max(10, r.top - c.top - 20));
    M.style.left = x + "px"; M.style.top = y + "px";
    for (const b of M.querySelectorAll("[data-t]")) b.onclick = () => { hideMenu(); addAfter(a, p, b.dataset.t); };
  };

  const paint = () => {
    const f = fl(), N = $("fN"), E = $("fE");
    if (!f) { N.innerHTML = ""; E.innerHTML = ""; return; }
    if (!f.nodes.length) {
      E.innerHTML = "";
      const st = (t, l) => `<button type="button" class="sc" data-st="${t}"><span class="mic" style="--g:${GR.t}">${ic(BK[t].ic)}</span><b>${l}</b></button>`;
      N.innerHTML = `<div class="fstart"><h3>When should this run?</h3><div class="scs">${st("t.manual", "When I press Start", "You start it yourself")}${st("t.cron", "On a schedule", "Every day, every hour, …")}${st("t.issue", "When an issue comes in", "For each new GitHub issue")}${st("t.pr", "When a pull request comes in", "For each new pull request")}${st("t.hook", "When another app calls", "A webhook link starts it")}</div></div>`;
      const C = $("fC"); view = { x: Math.max(20, (C.clientWidth - 640) / 2), y: Math.max(20, C.clientHeight / 2 - 160), k: 1 }; tf();
      for (const b of N.querySelectorAll("[data-st]")) b.onclick = () => start(b.dataset.st);
      return;
    }
    N.innerHTML = f.nodes.map((n) => {
      const b = BK[n.t], o = outs(n), m = miss(n), sb = sub(n);
      return `<div class="nd2 ${n.id === sel ? "on" : ""} ${m ? "warn" : ""}" data-n="${n.id}" style="left:${n.x}px;top:${n.y}px;--g:${GR[b.g]}">${b.i ? `<i class="pi" data-in="${n.id}"></i>` : ""}
        ${f.core ? "" : `<button type="button" class="nx" data-x="${n.id}" title="Remove" aria-label="Remove">${ic("x")}</button>`}
        <div class="nh"><span class="mic">${ic(n.c.m ? "server" : b.ic)}</span><span>${esc(title(n))}</span></div>
        <div class="nb">${m ? `<em>${m}</em>` : esc(sb)}</div>${n.c.h ? `<span class="nm2">${ic("server")}${esc(n.c.h)}</span>` : ""}
        ${o.length ? `<div class="po">${o.map((p) => { const used = f.edges.some((e) => e.a === n.id && e.p === p); return `<span class="pp">${o.length > 1 ? `<span class="pl2">${esc(PN[p] || p)}</span>` : ""}<i class="pt" data-out="${n.id}" data-p="${esc(p)}"></i>${used || f.core ? "" : `<button type="button" class="pa" data-add="${n.id}" data-p="${esc(p)}" aria-label="Add next step">${ic("plus")}</button>`}</span>`; }).join("")}</div>` : ""}</div>`;
    }).join("");
    measure(); lines();
    for (const el of N.querySelectorAll(".nd2")) {
      el.addEventListener("pointerdown", (e) => {
        if (e.target.closest(".pt,.pa,.nx") || e.button) return;
        e.stopPropagation(); hideMenu();
        const n = f.nodes.find((m) => m.id === el.dataset.n); sel = n.id; esel = null;
        for (const x of N.querySelectorAll(".nd2")) x.classList.toggle("on", x === el);
        side(); lines();
        const sx = e.clientX, sy = e.clientY, ox = n.x, oy = n.y; let mv = false;
        el.setPointerCapture(e.pointerId);
        if (f.core) return;
        el.onpointermove = (ev) => { const dx = (ev.clientX - sx) / view.k, dy = (ev.clientY - sy) / view.k; if (!mv && Math.hypot(dx, dy) < 4) return; if (!mv) { snap(); mv = true; el.classList.add("drag"); } const nx = Math.round((ox + dx) / 8) * 8, ny = Math.round((oy + dy) / 8) * 8; if (nx === n.x && ny === n.y) return; n.x = nx; n.y = ny; el.style.left = n.x + "px"; el.style.top = n.y + "px"; if (!raf) raf = requestAnimationFrame(() => { raf = 0; lines(); }); };
        el.onpointerup = () => { el.onpointermove = null; el.onpointerup = null; el.classList.remove("drag"); if (mv) save(); };
      });
      el.addEventListener("contextmenu", (e) => { e.preventDefault(); if (!f.core) del(el.dataset.n); });
    }
    for (const b of N.querySelectorAll("[data-add]")) b.addEventListener("click", (e) => { e.stopPropagation(); showMenu(b.dataset.add, b.dataset.p, b); });
    for (const b of N.querySelectorAll("[data-x]")) b.addEventListener("click", (e) => { e.stopPropagation(); del(b.dataset.x); });
    for (const pt of N.querySelectorAll(".pt")) pt.addEventListener("pointerdown", (e) => {
      e.stopPropagation(); e.preventDefault(); hideMenu();
      if (f.core) return;
      const a = pt.dataset.out, p = pt.dataset.p, C = $("fC"), r = C.getBoundingClientRect();
      const tmp = document.createElementNS("http://www.w3.org/2000/svg", "path"); tmp.setAttribute("class", "tmp"); E.appendChild(tmp);
      const [x0, y0] = port(pt);
      const mv = (ev) => { tmp.setAttribute("d", cv(x0, y0, (ev.clientX - r.left - view.x) / view.k, (ev.clientY - r.top - view.y) / view.k)); };
      const up = (ev) => {
        window.removeEventListener("pointermove", mv); window.removeEventListener("pointerup", up); tmp.remove();
        const b = document.elementFromPoint(ev.clientX, ev.clientY)?.closest(".nd2")?.dataset.n;
        if (b && b !== a && BK[f.nodes.find((m) => m.id === b).t].i) { snap(); f.edges = f.edges.filter((x) => !(x.a === a && x.p === p)); f.edges.push({ a, p, b }); save(); paint(); }
      };
      window.addEventListener("pointermove", mv); window.addEventListener("pointerup", up);
    });
  };
  const port = (el) => { const r = el.getBoundingClientRect(), c = $("fC").getBoundingClientRect(); return [(r.left + r.width / 2 - c.left - view.x) / view.k, (r.top + r.height / 2 - c.top - view.y) / view.k]; };
  let PO = {}, raf = 0;
  const measure = () => {
    const f = fl(), N = $("fN"); PO = {}; if (!f) return;
    for (const n of f.nodes) {
      const el = N.querySelector(`.nd2[data-n="${n.id}"]`); if (!el) continue;
      const o = {};
      for (const pt of el.querySelectorAll(".pt")) { const [x, y] = port(pt); o[pt.dataset.p] = [x - n.x, y - n.y]; }
      const pi = el.querySelector(".pi"); if (pi) { const [x, y] = port(pi); o["@in"] = [x - n.x, y - n.y]; }
      PO[n.id] = o;
    }
  };
  const cv = (x0, y0, x1, y1) => {
    if (x1 < x0 + 30) { const yb = y1 > y0 + 120 ? y1 - 60 : Math.max(y0, y1) + 80, m = (x0 + x1) / 2; return `M${x0},${y0} C${x0 + 60},${y0} ${x0 + 60},${yb} ${m},${yb} S${x1 - 60},${y1} ${x1},${y1}`; }
    const d = Math.max(40, Math.abs(x1 - x0) / 2);
    return `M${x0},${y0} C${x0 + d},${y0} ${x1 - d},${y1} ${x1},${y1}`;
  };
  const lines = () => {
    const f = fl(), E = $("fE"), N = $("fN"); if (!f) return;
    E.innerHTML = f.edges.map((e, i) => {
      const na = f.nodes.find((n) => n.id === e.a), nb = f.nodes.find((n) => n.id === e.b), oa = PO[e.a]?.[e.p], ib = PO[e.b]?.["@in"];
      if (!na || !nb || !oa || !ib) return "";
      const x0 = na.x + oa[0], y0 = na.y + oa[1], x1 = nb.x + ib[0], y1 = nb.y + ib[1], back = e.p === "back" || e.p === "no";
      return `<path class="${back ? "bk" : ""} ${i === esel ? "on" : ""}" data-l="${back ? esc(PN[e.p] || e.p) : ""}" d="${cv(x0, y0, x1, y1)}"/><path class="hit" data-e="${i}" d="${cv(x0, y0, x1, y1)}"/>`;
    }).join("");
    for (const pth of E.querySelectorAll("path[data-l]:not([data-l=''])")) {
      try { const L = pth.getTotalLength(), pt = pth.getPointAtLength(L / 2), tx = document.createElementNS("http://www.w3.org/2000/svg", "text"); tx.setAttribute("x", pt.x); tx.setAttribute("y", pt.y - 6); tx.setAttribute("class", "el"); tx.textContent = pth.dataset.l; E.appendChild(tx); } catch {}
    }
    for (const h of E.querySelectorAll(".hit")) {
      h.addEventListener("pointerdown", (ev) => { ev.stopPropagation(); hideMenu(); esel = +h.dataset.e; sel = null; for (const x of N.querySelectorAll(".nd2")) x.classList.remove("on"); side(); lines(); });
      h.addEventListener("contextmenu", (ev) => { ev.preventDefault(); if (f.core) return; snap(); f.edges.splice(+h.dataset.e, 1); esel = null; save(); paint(); side(); });
    }
  };
  const del = (id) => {
    const f = fl(); if (!f || f.core) return; snap();
    const ins = f.edges.filter((e) => e.b === id && e.p !== "back" && e.p !== "no"), out = f.edges.filter((e) => e.a === id && e.p !== "back" && e.p !== "no");
    f.nodes = f.nodes.filter((n) => n.id !== id); f.edges = f.edges.filter((e) => e.a !== id && e.b !== id);
    if (ins.length === 1 && out.length === 1) f.edges.push({ a: ins[0].a, p: ins[0].p, b: out[0].b });
    if (sel === id) sel = null; hideMenu(); save(); paint(); side();
  };

  const field = (n, [k, l, ty, ph]) => {
    const v = n.c[k] ?? "";
    if (ty === "crew") return `<label>${l}</label><div class="pk">${D.crew.filter((w) => !w.core).map((w) => `<button type="button" class="pkb ${w.id === v ? "on" : ""}" aria-pressed="${w.id === v}" data-pick="${w.id}">${esc(w.n)}${w.r && w.r !== w.n ? `<small>${esc(w.r)}</small>` : ""}</button>`).join("")}<button type="button" class="pkb add" data-newfor="${n.id}">${ic("plus")}Hire someone new</button></div>${v && A.unseated && A.unseated([v]).length ? `<div class="hint warnl">${esc((who(v) || {}).n || "This worker")} has no desk with a chair yet, so this step will wait. <button type="button" class="lnk" data-deskgo>Edit office</button></div>` : ""}`;
    if (ty === "host") { const hs = (cfg?.hosts || []).filter((h) => h.on_); return `<label>${l}</label><div class="pk"><button type="button" class="pkb ${!v ? "on" : ""}" aria-pressed="${!v}" data-host="">Any free machine</button>${hs.map((h) => `<button type="button" class="pkb ${h.id === v ? "on" : ""}" aria-pressed="${h.id === v}" data-host="${esc(h.id)}">${esc(h.id)}<small>${up(h.id) ? "online" : "offline"}</small></button>`).join("")}</div>`; }
    if (ty === "cron") return `<label>${l}</label><div class="pk">${CR.map(([c, t]) => `<button type="button" class="pkb ${c === v ? "on" : ""}" aria-pressed="${c === v}" data-cron="${c}">${t}</button>`).join("")}</div>`;
    if (ty === "repo") return `<label>${l}</label><select data-k="${k}"><option value="">Any repository</option>${(cfg?.repos || []).map((r) => `<option ${r.full === v ? "selected" : ""}>${esc(r.full)}</option>`).join("")}</select>`;
    if (ty === "area") return `<label>${l}</label><textarea data-k="${k}" placeholder="${esc(ph)}" rows="4">${esc(v)}</textarea>`;
    return `<label>${l}</label><input type="text" data-k="${k}" value="${esc(v)}" placeholder="${esc(ph || "")}">`;
  };
  const GN = [["check", "Checks"], ["code", "Code"], ["text", "Writing"], ["data", "Data and research"], ["ops", "Operations"], ["lead", "Planning"]];
  let custom = false, q = "";
  const hireForm = () => {
    const rs = (D.roles || []).filter((r) => !q || (r.n + " " + r.d + " " + (r.p || "")).toLowerCase().includes(q.toLowerCase()));
    return `<div class="fsec fi"><h5><span>Hire someone</span><button type="button" class="ic" id="fHx" aria-label="Cancel">${ic("x")}</button></h5>
    ${custom ? `<form id="fHf" class="ff"><label>Name</label><input type="text" name="n" maxlength="40" required placeholder="e.g. Ada">
      <label>What is their job?</label><textarea name="p" rows="5" maxlength="8000" placeholder="e.g. You write short, friendly release notes."></textarea>
      <details><summary>More settings</summary><div class="ff"><label>Model</label><input type="text" name="md" maxlength="120" placeholder="default model"><label>Allowed to</label><div class="tl">${D.tl.map((t) => `<label class="ck"><input type="checkbox" name="tl" value="${t}"> ${TLN[t] || t}</label>`).join("")}</div></div></details>
      <div class="ac"><button type="button" id="fHback">Back</button><span class="sp"></span><button class="go">Hire</button></div></form>`
    : `<input type="text" id="fQ" placeholder="Search roles" value="${esc(q)}" autocomplete="off">
      ${GN.map(([g, gn]) => { const xs = rs.filter((r) => r.g === g); return xs.length ? `<h6>${gn}</h6><div class="rl">${xs.map((r) => `<button type="button" class="rc2" data-hrole="${r.t}" title="${esc(r.d)}"><b>${esc(r.n)}</b><small>${esc(r.d)}</small></button>`).join("")}</div>` : ""; }).join("")}
      <button type="button" class="pkb add" id="fCustom">${ic("plus")}Someone else, I'll describe them</button>`}</div>`;
  };
  const hireRole = (r, quiet, want) => {
    const base = (want || "").trim() || r.n;
    let nm = base, k = 2;
    while (D.crew.some((w) => w.n === nm)) nm = `${base} ${k++}`;
    const id = uid((nm.toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-|-$/g, "").slice(0, 20) || "w") + "-", D.crew);
    D.crew.push({ id, n: nm, r: r.n, md: r.md || "", p: r.p || "", tl: r.tl || [] });
    if (!quiet) { const f = fl(), t = f?.nodes.find((m) => m.id === hireFor); if (t) { t.c.w = id; sel = t.id; tab = "set"; } hireFor = null; custom = false; q = ""; save(); side(); paint(); }
    return id;
  };
  const side = () => {
    const S = $("fS"), f = fl();
    const n = f && sel ? f.nodes.find((m) => m.id === sel) : null;
    let mid = "";
    if (hireFor !== null) mid = hireForm();
    else if (n && f.core) {
      const w = who(n.c.w), b = BK[n.t];
      mid = `<div class="fsec fi"><h5><span class="mic" style="--g:${GR[b.g]}">${ic(b.ic)}</span><span>${esc(title(n))}</span></h5><div class="ff"><p class="hint">${esc(n.c.task || "")}</p>${w?.d ? `<p class="hint">${esc(w.d)}</p>` : ""}${w && w.md ? `<label>Model</label><p title="${esc(w.md)}">${esc(window.AO.mdn ? window.AO.mdn(w.md) : w.md)}</p>` : ""}</div>
        <div class="ac">${w && w.id !== "submit" && A.role ? `<button type="button" id="fRole" data-role="${esc(w.id)}">Model and provider</button>` : ""}${n.c.m ? `<button type="button" id="fMgr2">Machines</button>` : n.c.x ? `<button type="button" id="fXc">Edit checks</button>` : ""}</div></div>`;
    } else if (n) {
      const b = BK[n.t];
      const hk = n.t === "t.hook" ? (D.hooks || {})[`${cur}/${n.id}`] : null;
      const hook = n.t !== "t.hook" ? "" : `<div class="ff"><label>Link for other apps</label><div class="hint">${hk ? `Active since ${new Date(hk.t0).toLocaleDateString()}${hk.last ? ", last call " + new Date(hk.last).toLocaleString() : ", not called yet"}.` : "No link yet."}</div>
        <div id="hkV" hidden><label>Address</label><input type="text" readonly id="hkU"><label>Key</label><input type="text" readonly id="hkK"><div class="hint">Shown only once. Send it as X-Hook-Key.</div><pre class="df" id="hkC" style="white-space:pre-wrap"></pre><div class="hint">No header support: add ?key=… to the address.</div></div>
        <div class="ac"><button type="button" class="go" id="hkN">${hk ? "Replace link" : "Create link"}</button>${hk ? `<button type="button" class="dng" id="hkD">Revoke</button>` : ""}</div>
        ${f.on ? "" : `<div class="hint">Switch the pipeline On, otherwise calls are refused.</div>`}</div>`;
      mid = `<div class="fsec fi"><h5><span class="mic" style="--g:${GR[b.g]}">${ic(b.ic)}</span><span>${esc(title(n))}</span></h5><div class="ff">${(b.f || []).map((x) => field(n, x)).join("") || ""}</div>${hook}
        <div class="ac">${outs(n).length ? `<button type="button" id="fNext">${ic("plus")}Add next step</button>` : ""}<span class="sp"></span><button type="button" class="dng" id="fDel">Remove</button></div></div>`;
    } else if (esel != null) {
      mid = `<div class="fsec fi"><h5><span>Line</span></h5><div class="ac"><span class="sp"></span><button type="button" class="dng" id="fEdel">Remove line</button></div></div>`;
    }
    if (hireFor === "") tab = "team";
    else if (hireFor !== null) tab = "set";
    else if (n || esel != null) tab = "set";
    const hs = (cfg?.hosts || []).filter((h) => h.on_), upn = hs.filter((h) => up(h.id)).length;
    const team = hireFor === "" ? mid : `<div class="fsec">${D.crew.length ? `<div class="fcl">${D.crew.map((w) => `<div class="cw"><span class="mic" style="--g:${GR.w}">${ic("person")}</span><b>${esc(w.n)}</b><span>${esc(w.r && w.r !== w.n ? w.r : "")}</span>${w.core ? `<small class="mut">Bug-fix team</small>` : `<button type="button" class="dng" data-fire="${w.id}">Remove</button>`}</div>`).join("")}</div>` : `<p class="hint">Nobody here yet. Steps need someone who does the work.</p>`}<button type="button" id="fHire">${ic("plus")}Hire someone</button></div>`;
    const set = f ? (mid || (f.core ? `<div class="fsec"><p class="hint">The bug-fix team: Scout, Guard, Vet, Repro, Fixer, Reviewer, Submit and Watcher, plus your extra checks. CI runs on your machines. Click a step to see who does it.</p></div>` : `<div class="fsec"><p class="hint">Click a step to change it. A + on a free dot adds the next step, dragging from a dot connects two steps.</p></div>`)) + `<div class="fsec fbot">${(() => { const used = new Set([...(A.S?.staff || []), ...(fl()?.nodes || []).map((m) => m.c?.w).filter(Boolean)]), st = [...used].filter((id) => D.crew.some((w) => w.id === id)).length, dk = A.places ? A.places().length : 0, hasF = !!fl()?.on; return st ? `<div class="fmh"><span><i class="dot2 ${dk >= st ? "up" : "dn"}"></i>${dk >= st ? `All ${st} workers at work have a desk · ${dk - st} ${dk - st === 1 ? "desk" : "desks"} free` : `${st - dk} of ${st} workers at work need a desk`}${hasF ? "" : " (counting this pipeline)"}</span><button type="button" class="lnk" id="fDesk">Edit office</button></div>` : ""; })()}<div class="fmh"><span><i class="dot2 ${upn ? "up" : "dn"}"></i>${upn} of ${hs.length} machines online</span><button type="button" class="lnk" id="fMgr">Manage</button></div>${f.core ? "" : `<div class="ac"><button type="button" id="fUndo" ${hist.length ? "" : "disabled"}>Undo</button><span class="sp"></span><button type="button" class="dng" id="fRm">Delete pipeline</button></div>`}</div>` : "";
    $("fB").innerHTML = `<select id="fSel" aria-label="Pipeline">${D.flows.map((x) => `<option value="${x.id}" ${x.id === cur ? "selected" : ""}>${esc(fln(x))}</option>`).join("")}</select><button type="button" id="fNew">${ic("plus")}New</button>
      ${f?.core ? `<span class="sp"></span><span class="mut fcore">Works on its own in your repositories. Pause office stops it.</span>` : f ? `${ren ? `<input type="text" id="fName" value="${esc(f.n)}" maxlength="60" aria-label="Pipeline name">` : `<button type="button" id="fRen" title="Rename this pipeline">Rename</button>`}<span class="sp"></span><button type="button" class="sw ${f.on ? "on" : ""}" id="fOn" role="switch" aria-checked="${f.on}" title="Active: schedules, GitHub and webhooks start this pipeline by themselves, and its workers take a desk. Run now works either way."><i></i>${f.on ? "Starts by itself" : "Only by Run now"}</button><button type="button" class="go fRun" id="fRun" ${f.nodes.some((n) => n.t.startsWith("t.")) ? "" : "disabled"}>${ic("play")}Run now</button>` : ""}`;
    { const C = $("fC"), bk = (window.AO.S?.rn || []).find((r) => r.flow === cur && r.blk); let e = $("fBlk"); if (bk && C) { if (!e) { e = document.createElement("div"); e.id = "fBlk"; e.className = "fblk"; C.appendChild(e); } e.innerHTML = `<span>${esc(bk.blk)} The run waits until there is a free desk with a chair.</span><button type="button">Edit office</button>`; e.querySelector("button").onclick = () => { window.AO.go("office"); setTimeout(() => $("bCz")?.click(), 250); }; } else if (e) e.remove(); }
    S.innerHTML = `<div class="seg ftb" role="tablist">${[["set", n ? "Step" : esel != null ? "Line" : "Settings"], ["runs", "Runs"], ["team", `Team${D.crew.filter((w) => w.id !== "ci").length ? ` <span>${D.crew.filter((w) => w.id !== "ci").length}</span>` : ""}`]].map(([k, l]) => `<button type="button" role="tab" data-ft="${k}" class="${tab === k ? "on" : ""}" aria-selected="${tab === k}">${l}</button>`).join("")}</div>
      ${tab === "set" ? set : tab === "runs" ? `<div class="fsec"><div id="fRuns" class="fruns"><p class="hint">Loading…</p></div></div>` : team}`;
    bind();
  };
  let rT = 0;
  const runs = async () => {
    clearTimeout(rT);
    const f = fl(), el = $("fRuns"); if (!f || !el || !open) return;
    let rs = [];
    try { rs = await get(`/api/v2/runs?flow=${encodeURIComponent(f.id)}&limit=20`); } catch {}
    if (!Array.isArray(rs) || $("fRuns") !== el) return;
    el.innerHTML = rs.length ? `${rs.map((r) => `<button type="button" class="frn" data-run="${r.id}"><i class="dot2 rd-${esc(r.st)}"></i><span>${esc((A.runSt || {})[r.st] || r.st)}</span><small>${new Date(r.t0).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" })} · ${r.steps} steps</small></button>`).join("")}` : `<p class="hint">No runs yet. Press Run now, or turn on Starts by itself.</p>`;
    for (const b of el.querySelectorAll("[data-run]")) b.onclick = () => A.runView && A.runView(+b.dataset.run);
    if (rs.some((r) => ["queued", "run"].includes(r.st))) rT = setTimeout(runs, 3000);
  };
  const uqn = (nm, me) => { const u = D.flows.filter((f) => f.id !== me).map((f) => f.n.toLowerCase()); if (!u.includes(nm.toLowerCase())) return nm; let i = 2; while (u.includes((nm + " " + i).toLowerCase())) i++; return nm + " " + i; };
  const fln = (x) => { const s = D.flows.filter((f) => f.n === x.n); return s.length > 1 ? `${x.n} (${s.indexOf(x) + 1})` : x.n; };
  const nxn = () => { const u = D.flows.filter((f) => !f.core).map((f) => f.n); let i = 1; while (u.includes("My pipeline " + i)) i++; return "My pipeline " + i; };
  const newFlow = async (ask) => { const nm = ask === true && A.ask ? await A.ask("Name of the new pipeline", nxn()) : nxn(); if (nm === null) return; snap(); const id = uid("p", D.flows); D.flows.push({ id, n: uqn((nm || "").trim().slice(0, 60) || nxn()), on: false, nodes: [], edges: [] }); cur = id; sel = null; save(); side(); paint(); };
  const bind = () => {
    const f = fl(), on = (id, ev, fn) => { const e = $(id); if (e) e[ev] = fn; };
    const n = f && sel ? f.nodes.find((m) => m.id === sel) : null;
    on("fRun", "onclick", async () => {
      const ws = [...new Set(f.nodes.map((m) => m.c?.w).filter(Boolean))], miss = A.unseated ? A.unseated(ws) : [];
      if (miss.length) {
        const ans = await A.confirm(`${miss.map((id) => (who(id) || {}).n || id).join(", ")} ${miss.length === 1 ? "has" : "have"} no desk with a chair yet. Start anyway? The run waits until everyone has one.`, "Start anyway", "Edit office");
        if (ans === "alt") { A.go("office"); setTimeout(() => $("bCz").click(), 250); return; }
        if (!ans) return;
      }
      clearTimeout(tmo); await put();
      const r = await fetch(`/api/v2/flows/${encodeURIComponent(f.id)}/run`, { method: "POST", headers: { "content-type": "application/json", "x-ao": "1" }, body: "{}" }).then((x) => x.json());
      if (r.run) { tab = "runs"; sel = null; esel = null; side(); paint(); A.runView && A.runView(r.run); } else if (r.error) alert(r.error);
    });
    if (f) runs();
    const hop = async (op) => {
      clearTimeout(tmo); await put();
      const r = await post({ op, flow: cur, node: sel }, "/api/flows/hook");
      if (r.error) return alert(r.error);
      D.hooks = r.hooks;
      const hn = fl()?.nodes.find((m) => m.id === sel);
      if (hn) { if (r.tag) hn.c.hk = r.tag; else if (op === "del") delete hn.c.hk; }
      side();
      if (r.key) { const u = `${location.origin}/v1/run/${encodeURIComponent(cur)}/${encodeURIComponent(sel)}`; $("hkV").hidden = false; $("hkU").value = u; $("hkK").value = r.key; $("hkK").select(); $("hkC").textContent = `curl -X POST '${u}' \\\n  -H "X-Hook-Key: $KEY" \\\n  -H 'Content-Type: application/json' \\\n  -d '{"text": "hello"}'`; }
    };
    on("hkN", "onclick", async (e) => { if (e.target.textContent.startsWith("Replace") && !(await A.danger({ title: "Replace the link for this webhook?", items: ["The current link and key stop working right away.", "Apps that call the old link get refused until you give them the new one."], ok: "Replace link" }))) return; hop("new"); });
    on("hkD", "onclick", async () => { if (!(await A.danger({ title: "Revoke the link for this webhook?", items: ["The link and key stop working right away.", "You can create a new link later; apps need the new one."], ok: "Revoke link" }))) return; hop("del"); });
    on("fSel", "onchange", (e) => { cur = e.target.value; sel = null; esel = null; hideMenu(); side(); paint(); fit(); });
    on("fNew", "onclick", () => newFlow(true));
    on("fName", "onchange", (e) => { f.n = uqn(e.target.value.trim().slice(0, 60) || "Untitled", f.id); ren = false; save(); side(); });
    on("fName", "onkeydown", (e) => { if (e.key === "Enter") e.target.blur(); if (e.key === "Escape") { ren = false; side(); } });
    on("fName", "onblur", () => { if (ren) { ren = false; side(); } });
    on("fRen", "onclick", () => { ren = true; side(); const i = $("fName"); i.focus(); i.select(); });
    on("fOn", "onclick", () => { f.on = !f.on; save(); side(); });
    on("fRm", "onclick", () => { const nm = f.n; snap(); D.flows = D.flows.filter((x) => x !== f); if (!D.flows.length) newFlow(); cur = D.flows[0].id; sel = null; save(); side(); paint(); fit(); A.undo && A.undo(`Pipeline ${nm} deleted`, undo); });
    on("fUndo", "onclick", undo);
    on("fDel", "onclick", () => del(sel));
    on("fNext", "onclick", () => { const o = outs(n), p = o.find((x) => !f.edges.some((e) => e.a === n.id && e.p === x)) || o[0], b = $("fN").querySelector(`.pt[data-out="${n.id}"][data-p="${p}"]`); showMenu(n.id, p, b); });
    on("fEdel", "onclick", () => { snap(); f.edges.splice(esel, 1); esel = null; save(); paint(); side(); });
    on("fHire", "onclick", () => { hireFor = ""; side(); $("fHf")?.n.focus(); });
    on("fHx", "onclick", () => { hireFor = null; custom = false; q = ""; side(); });
    on("fRole", "onclick", (e) => A.role && A.role(e.target.dataset.role));
    on("fXc", "onclick", () => A.go && A.go("settings"));
    on("fMgr2", "onclick", () => A.go && A.go("machines"));
    on("fCustom", "onclick", () => { custom = true; side(); $("fHf")?.n.focus(); });
    on("fHback", "onclick", () => { custom = false; side(); });
    on("fQ", "oninput", (e) => { q = e.target.value; side(); const i = $("fQ"); i.focus(); i.setSelectionRange(q.length, q.length); });
    for (const b of $("fS").querySelectorAll("[data-hrole]")) b.onclick = async () => { const r = (D.roles || []).find((x) => x.t === b.dataset.hrole); if (!r) return; const nm = A.ask ? await A.ask(`Name for the new ${r.n}`, r.n, "Hire") : ""; if (nm === null) return; snap(); hireRole(r, false, nm); };
    for (const i of $("fS").querySelectorAll("[data-k]")) i.oninput = () => { n.c[i.dataset.k] = i.value; save(); const el = $("fN").querySelector(`.nd2[data-n="${n.id}"]`), m = miss(n); if (el) { el.querySelector(".nb").innerHTML = m ? `<em>${m}</em>` : esc(sub(n)); el.classList.toggle("warn", !!m); measure(); lines(); } };
    for (const b of $("fS").querySelectorAll("[data-pick]")) b.onclick = () => { snap(); n.c.w = b.dataset.pick; save(); paint(); side(); };
    for (const b of $("fS").querySelectorAll("[data-host]")) b.onclick = () => { snap(); if (b.dataset.host) n.c.h = b.dataset.host; else delete n.c.h; save(); paint(); side(); };
    on("fMgr", "onclick", () => A.go && A.go("machines"));
    for (const b of $("fS").querySelectorAll("[data-deskgo]")) b.onclick = () => { A.go && A.go("office"); setTimeout(() => $("bCz").click(), 250); };
    on("fDesk", "onclick", () => { A.go && A.go("office"); setTimeout(() => $("bCz").click(), 200); });
    for (const b of $("fS").querySelectorAll("[data-ft]")) b.onclick = () => { tab = b.dataset.ft; sel = null; esel = null; hireFor = null; custom = false; hideMenu(); side(); paint(); };
    for (const b of $("fS").querySelectorAll("[data-cron]")) b.onclick = () => { snap(); n.c.cron = b.dataset.cron; save(); paint(); side(); };
    for (const b of $("fS").querySelectorAll("[data-newfor]")) b.onclick = () => { hireFor = b.dataset.newfor; side(); $("fHf")?.n.focus(); };
    for (const b of $("fS").querySelectorAll("[data-fire]")) b.onclick = async () => { const w = who(b.dataset.fire), uses = D.flows.reduce((s, x) => s + x.nodes.filter((m) => m.c?.w === w.id).length, 0); if (!(await A.danger({ title: `Remove ${w.n} from the team?`, items: [uses ? `${w.n} is taken off ${uses} pipeline ${uses === 1 ? "step" : "steps"}; those steps need someone new.` : `${w.n} is not used in any pipeline.`, "Their instructions, model and permissions are deleted.", "Their chair becomes free."], ok: `Remove ${w.n}` }))) return; snap(); D.crew = D.crew.filter((x) => x !== w); save(); side(); paint(); };
    const F = $("fHf");
    if (F) F.onsubmit = (e) => {
      e.preventDefault(); const nm = F.n.value.trim(); if (!nm) return; snap();
      hireRole({ n: nm, p: F.p.value.trim(), md: F.md.value.trim(), tl: [...F.querySelectorAll("[name=tl]:checked")].map((x) => x.value) });
    };
  };
  const undo = () => { if (!hist.length) return; D = JSON.parse(hist.pop()); if (!fl()) cur = D.flows[0]?.id || null; sel = null; esel = null; hideMenu(); save(); side(); paint(); };
  const key = (e) => {
    if (!open || /INPUT|TEXTAREA|SELECT/.test(document.activeElement?.tagName || "")) return;
    if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "z") { e.preventDefault(); undo(); }
    else if ((e.key === "Delete" || e.key === "Backspace") && sel) { e.preventDefault(); del(sel); }
    else if ((e.key === "Delete" || e.key === "Backspace") && esel != null) { e.preventDefault(); const f = fl(); snap(); f.edges.splice(esel, 1); esel = null; save(); paint(); side(); }
    else if (e.key === "Escape") { e.stopPropagation(); if (menu || sel || esel != null || hireFor !== null) { hideMenu(); sel = null; esel = null; hireFor = null; side(); paint(); } else close(); }
  };
  const close = () => { if (A.route && A.route() === "pipelines") { location.hash = "#/office"; return; } open = false; clearTimeout(tmo); put().catch(() => {}); document.body.classList.remove("fed"); R.hidden = true; document.removeEventListener("keydown", key, true); window.removeEventListener("resize", lines); };
  A.flowPick = (id) => { if (!open || !D.flows.some((x) => x.id === id)) return; cur = id; sel = null; esel = null; hideMenu(); side(); paint(); fit(); };
  A.flows = async () => {
    if (open) return close();
    [D, cfg] = await Promise.all([get("/api/flows"), get("/api/cfg")]);
    open = true; hist = []; sel = null; esel = null; hireFor = null; menu = null;
    document.body.classList.add("fed"); R.hidden = false;
    shell(); tf();
    if (!D.flows.length) { const id = "p1"; D.flows.push({ id, n: "My pipeline 1", on: false, nodes: [], edges: [] }); cur = id; }
    if (!fl()) cur = D.flows[0].id;
    side(); paint(); if (fl().nodes.length) fit();
    document.addEventListener("keydown", key, true);
    window.addEventListener("resize", lines);
  };
})();
