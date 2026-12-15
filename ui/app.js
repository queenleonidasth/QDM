(() => {
  "use strict";

  // ── IPC Bridge ──────────────────────────────────────────────────────────
  let nextReqId = 1;
  const pending = new Map();

  function send(cmd, payload = {}) {
    window.ipc.postMessage(JSON.stringify({ cmd, payload }));
  }

  function invoke(cmd, payload = {}) {
    return new Promise((resolve, reject) => {
      const req_id = nextReqId++;
      pending.set(req_id, { resolve, reject });
      window.ipc.postMessage(JSON.stringify({ req_id, cmd, payload }));
      setTimeout(() => {
        if (pending.has(req_id)) {
          pending.delete(req_id);
          reject(new Error("request timed out"));
        }
      }, 30000);
    });
  }

  window.__rdmReply = (reqId, resp) => {
    const p = pending.get(reqId);
    if (!p) return;
    pending.delete(reqId);
    if (resp && resp.ok) p.resolve(resp.data);
    else p.reject(new Error((resp && resp.data && resp.data.error) || "operation failed"));
  };

  // ── State ───────────────────────────────────────────────────────────────
  let appState = null;
  let activeFilter = "all";
  let activeCategory = "";
  let searchQuery = "";
  let searchDrawerOpen = false;
  let selectedId = null;
  let detailOpen = false;
  let detailBuiltForId = null;
  let addDrawerOpen = false;
  let lastAppliedTheme = null;
  let newConns = 16;
  let probeTimer = null;

  // Settings form state
  let setThemeVal = "dark";
  let setConnsVal = 16;
  let setConcVal = 3;
  let setChunkVal = 0;
  let setProxyMode = "system";
  let themeBeforeSettings = null;

  // Keyed DOM cache so interactive buttons are never destroyed mid-click
  const cardNodes = new Map();

  // ── Formatters ──────────────────────────────────────────────────────────
  const UNITS = ["B", "KB", "MB", "GB", "TB"];
  function humanBytes(n) {
    if (!n || n <= 0) return "0 B";
    let f = n;
    let i = 0;
    while (f >= 1024 && i < UNITS.length - 1) {
      f /= 1024;
      i++;
    }
    return i === 0 ? `${Math.round(f)} B` : `${f.toFixed(f >= 100 ? 1 : 2)} ${UNITS[i]}`;
  }

  function splitSpeed(bps) {
    if (!bps || bps <= 0) return { num: "0.0", unit: "MB/s" };
    let f = bps;
    let i = 0;
    while (f >= 1024 && i < UNITS.length - 1) {
      f /= 1024;
      i++;
    }
    const num = i === 0 ? String(Math.round(f)) : f.toFixed(1);
    return { num, unit: `${UNITS[i]}/s` };
  }

  function humanSpeed(bps) {
    if (!bps || bps <= 0) return "0.0 MB/s";
    const s = splitSpeed(bps);
    return `${s.num} ${s.unit}`;
  }

  function humanEta(secs) {
    if (secs === null || secs === undefined) return "—";
    if (secs < 1) return "<1s";
    const h = Math.floor(secs / 3600);
    const m = Math.floor((secs % 3600) / 60);
    const s = Math.floor(secs % 60);
    if (h > 0) return `${h}h ${m}m`;
    if (m > 0) return `${m}m ${s}s`;
    return `${s}s`;
  }

  function esc(str) {
    return String(str ?? "")
      .replace(/&/g, "&amp;")
      .replace(/</g, "&lt;")
      .replace(/>/g, "&gt;")
      .replace(/"/g, "&quot;");
  }

  function shortDir(p) {
    if (!p) return "Downloads\\QDM";
    const parts = p.split(/[\\/]/).filter(Boolean);
    return parts.length >= 2 ? parts.slice(-2).join("\\") : p;
  }

  function fileExtBadge(filename) {
    const m = String(filename || "").match(/\.([A-Za-z0-9]{1,4})$/);
    if (!m) return "FILE";
    return m[1].toUpperCase().slice(0, 4);
  }

  function fileTileSvg(ext) {
    const fontSize = ext.length >= 4 ? "5.8" : "6.6";
    return `
      <svg width="22" height="22" viewBox="0 0 24 24" fill="none">
        <path d="M6.5 2.75H14.2L18.75 7.3V20.25C18.75 20.8 18.3 21.25 17.75 21.25H6.5C5.95 21.25 5.5 20.8 5.5 20.25V3.75C5.5 3.2 5.95 2.75 6.5 2.75Z" stroke="currentColor" stroke-width="1.35" stroke-linejoin="round"/>
        <path d="M14 2.9V7.5H18.6" stroke="currentColor" stroke-width="1.35" stroke-linejoin="round"/>
        <text x="12.1" y="16.2" text-anchor="middle" fill="currentColor" font-family="Inter, Segoe UI, sans-serif" font-size="${fontSize}" font-weight="600" letter-spacing="0.2">${esc(ext)}</text>
      </svg>
    `;
  }

  function toast(msg, bad = false) {
    const stack = document.getElementById("toast-stack");
    const el = document.createElement("div");
    el.className = "toast" + (bad ? " bad" : "");
    el.textContent = msg;
    stack.appendChild(el);
    setTimeout(() => {
      el.classList.add("leaving");
      setTimeout(() => el.remove(), 200);
    }, 2400);
  }

  // ── Sovereign Noir 60-Second Champagne Area Chart ───────────────────────
  function renderHeroChart(samples, height, gradId) {
    const arr = samples && samples.length > 1 ? samples : new Array(24).fill(0);
    const active = arr.some((v) => v > 0);
    const maxVal = Math.max(...arr, 1024);
    const ceiling = maxVal * 1.16;
    const w = 310;
    const h = height;
    const padTop = 5;
    const padBot = 3;
    const usable = h - padTop - padBot;

    const pts = arr.map((v, i) => [
      (i / (arr.length - 1)) * w,
      padTop + usable - (v / ceiling) * usable,
    ]);
    const line = pts.map(([x, y], i) => `${i === 0 ? "M" : "L"}${x.toFixed(1)},${y.toFixed(1)}`).join(" ");
    const area = `${line} L${w},${h} L0,${h} Z`;
    const last = pts[pts.length - 1];

    const g1 = (padTop + usable * 0.28).toFixed(1);
    const g2 = (padTop + usable * 0.64).toFixed(1);
    const g3 = (padTop + usable).toFixed(1);

    return `
      <svg viewBox="0 0 ${w} ${h}" preserveAspectRatio="none">
        <defs>
          <linearGradient id="${gradId}" x1="0" y1="0" x2="0" y2="1">
            <stop offset="0%" stop-color="var(--brand-gold)" stop-opacity="${active ? "0.24" : "0.04"}"/>
            <stop offset="100%" stop-color="var(--brand-gold)" stop-opacity="0"/>
          </linearGradient>
        </defs>
        <line x1="0" y1="${g1}" x2="${w}" y2="${g1}" stroke="currentColor" stroke-opacity="0.06" stroke-dasharray="3 4" stroke-width="1"/>
        <line x1="0" y1="${g2}" x2="${w}" y2="${g2}" stroke="currentColor" stroke-opacity="0.06" stroke-dasharray="3 4" stroke-width="1"/>
        <line x1="0" y1="${g3}" x2="${w}" y2="${g3}" stroke="currentColor" stroke-opacity="0.09" stroke-width="1"/>
        <path d="${area}" fill="url(#${gradId})"/>
        <path d="${line}" fill="none" stroke="${active ? "var(--brand-gold)" : "var(--border-control)"}" stroke-width="${active ? "1.6" : "1.1"}" stroke-linejoin="round" stroke-linecap="round"/>
        ${active ? `<circle cx="${last[0].toFixed(1)}" cy="${last[1].toFixed(1)}" r="2.6" fill="var(--gold-light)"/>` : ""}
      </svg>
    `;
  }

  // ── 64-Cell Sovereign Noir Segment Grid (Spec Section 7.2) ──────────────
  function renderSegmentGrid(job) {
    const CELLS = 64;
    const states = new Array(CELLS).fill("pending");
    let doneCount = 0;
    let activeCount = 0;
    let pendingCount = 0;

    if (job.status === "completed") {
      states.fill("done");
      doneCount = CELLS;
    } else if (job.total > 0) {
      if (!job.spans || job.spans.length === 0) {
        const filled = Math.round(((job.progress || 0) / 100) * CELLS);
        for (let i = 0; i < CELLS; i++) {
          if (i < filled) {
            states[i] = job.status === "failed" ? "failed" : "done";
          } else {
            states[i] = "pending";
          }
        }
      } else {
        // Default all cells to done, then paint remaining/inflight/failed spans over them
        states.fill("done");
        const cellBytes = job.total / CELLS;
        for (const sp of job.spans) {
          const sIdx = Math.max(0, Math.min(CELLS - 1, Math.floor(sp.start / cellBytes)));
          const eIdx = Math.max(sIdx, Math.min(CELLS - 1, Math.floor(Math.max(sp.start, sp.end - 1) / cellBytes)));
          for (let i = sIdx; i <= eIdx; i++) {
            if (sp.state === "inflight" && job.status === "downloading") {
              states[i] = "active";
            } else if (sp.state === "failed" || job.status === "failed") {
              states[i] = "failed";
            } else {
              states[i] = "pending";
            }
          }
        }
      }
      for (const st of states) {
        if (st === "done") doneCount++;
        else if (st === "active") activeCount++;
        else pendingCount++;
      }
    } else {
      pendingCount = CELLS;
    }

    const cellsHtml = states.map((st) => `<div class="seg-cell ${st}"></div>`).join("");
    const summary = `Completed ${doneCount} · Active ${activeCount} · Pending ${pendingCount}`;
    return { cellsHtml, summary };
  }

  function statusLabel(st) {
    switch (st) {
      case "probing": return "Connecting…";
      case "downloading": return "Downloading";
      case "queued": return "Queued";
      case "paused": return "Paused";
      case "completed": return "Completed";
      case "failed": return "Failed";
      default: return st;
    }
  }

  function filteredJobs() {
    if (!appState) return [];
    const q = searchQuery.trim().toLowerCase();
    return appState.jobs.filter((j) => {
      if (activeFilter === "active" && j.status !== "downloading" && j.status !== "probing" && j.status !== "queued") return false;
      if (activeFilter === "paused" && j.status !== "paused") return false;
      if (activeFilter === "completed" && j.status !== "completed") return false;
      if (activeFilter === "failed" && j.status !== "failed") return false;
      if (activeCategory && j.category !== activeCategory) return false;
      if (q && !`${j.filename} ${j.host} ${j.url}`.toLowerCase().includes(q)) return false;
      return true;
    });
  }

  function applyTheme(theme) {
    const t = theme === "light" ? "light" : "dark";
    if (t === lastAppliedTheme) return;
    lastAppliedTheme = t;
    document.documentElement.setAttribute("data-theme", t);
  }

  // ── Sliding Filter Pill Positioner ──────────────────────────────────────
  function syncFilterPill() {
    const pill = document.getElementById("filter-pill-bg");
    const activeBtn = document.querySelector("#status-tabs .ftab.active:not(.hidden)");
    if (!pill || !activeBtn) return;
    pill.style.width = `${activeBtn.offsetWidth}px`;
    pill.style.transform = `translateX(${activeBtn.offsetLeft}px)`;
  }

  function setActiveFilter(filter) {
    activeFilter = filter;
    document.querySelectorAll("#status-tabs .ftab").forEach((b) => {
      const isAct = b.dataset.filter === filter;
      b.classList.toggle("active", isAct);
      b.setAttribute("aria-selected", isAct ? "true" : "false");
    });
    syncFilterPill();
    render();
  }

  // ── Add Drawer & Search Drawer ──────────────────────────────────────────
  function syncDrawers() {
    const addEl = document.getElementById("add-drawer");
    const addBtn = document.getElementById("btn-toggle-add");
    addEl.classList.toggle("open", addDrawerOpen);
    addEl.setAttribute("aria-hidden", addDrawerOpen ? "false" : "true");
    addBtn.classList.toggle("open", addDrawerOpen);
    addBtn.setAttribute("aria-expanded", addDrawerOpen ? "true" : "false");
    addBtn.querySelector("span").textContent = addDrawerOpen ? "Close" : "New Download";

    const searchEl = document.getElementById("search-drawer");
    const searchBtn = document.getElementById("btn-toggle-search");
    searchEl.classList.toggle("open", searchDrawerOpen);
    searchEl.setAttribute("aria-hidden", searchDrawerOpen ? "false" : "true");
    searchBtn.classList.toggle("active", searchDrawerOpen || !!searchQuery || !!activeCategory);
    searchBtn.setAttribute("aria-expanded", searchDrawerOpen ? "true" : "false");
  }

  function setNewConns(n) {
    const valid = [4, 8, 16, 32].includes(n) ? n : 16;
    newConns = valid;
    document.querySelectorAll("#conn-segment button").forEach((b) => {
      b.classList.toggle("active", Number(b.dataset.conns) === valid);
    });
  }

  function openAddDrawer(prefillUrl = "") {
    const urlEl = document.getElementById("new-url");
    if (prefillUrl) urlEl.value = prefillUrl;
    else if (!addDrawerOpen) urlEl.value = "";

    const dir = (appState && appState.settings.download_dir) || "";
    document.getElementById("new-dir").value = dir;
    document.getElementById("new-dir-label").textContent = shortDir(dir);
    document.getElementById("new-filename").value = "";
    document.getElementById("new-referer").value = "";
    document.getElementById("new-cookie").value = "";
    document.getElementById("new-proxy").value = "";
    document.getElementById("new-ua").value = "";
    document.getElementById("new-insecure").checked = false;
    document.getElementById("new-paused").checked = false;
    document.getElementById("new-advanced").open = false;

    const strip = document.getElementById("probe-strip");
    strip.classList.add("hidden");
    strip.classList.remove("bad");
    setNewConns((appState && appState.settings.connections) || 16);

    addDrawerOpen = true;
    syncDrawers();
    setTimeout(() => {
      urlEl.focus();
      if (prefillUrl) triggerProbe();
    }, 60);
  }

  function closeAddDrawer() {
    if (!addDrawerOpen) return;
    addDrawerOpen = false;
    syncDrawers();
  }

  window.__rdmOpenNew = () => openAddDrawer();

  // ── Keyed Transfer Card Reconciliation ──────────────────────────────────
  function createCardNode(j) {
    const el = document.createElement("article");
    el.className = "dl-card";
    el.dataset.id = String(j.id);
    el.tabIndex = 0;
    el.innerHTML = `
      <div class="file-tile" data-role="tile"></div>
      <div class="card-main">
        <div class="card-row-top">
          <div class="file-title" data-role="title"></div>
          <div class="card-right-slot">
            <span class="card-pct tabular" data-role="pct"></span>
            <span class="done-check hidden" data-role="done-check" aria-label="Completed">
              <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.6" stroke-linecap="round" stroke-linejoin="round"><polyline points="20 6 9 17 4 12"/></svg>
            </span>
            <div class="card-hover-acts">
              <button type="button" class="row-act" data-act="pause" data-id="${j.id}" title="Pause">
                <svg width="11" height="11" viewBox="0 0 24 24" fill="currentColor"><rect x="6" y="4" width="4" height="16" rx="1"/><rect x="14" y="4" width="4" height="16" rx="1"/></svg>
              </button>
              <button type="button" class="row-act" data-act="resume" data-id="${j.id}" title="Resume">
                <svg width="11" height="11" viewBox="0 0 24 24" fill="currentColor"><polygon points="6 4 20 12 6 20 6 4"/></svg>
              </button>
              <button type="button" class="row-act" data-act="open" data-id="${j.id}" title="Open File">
                <svg width="11" height="11" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.1" stroke-linecap="round"><path d="M18 13v6a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h6"/><polyline points="15 3 21 3 21 9"/><line x1="10" y1="14" x2="21" y2="3"/></svg>
              </button>
              <button type="button" class="row-act" data-act="reveal" data-id="${j.id}" title="Show in Folder">
                <svg width="11" height="11" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round"><path d="M22 19a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h5l2 3h9a2 2 0 0 1 2 2z"/></svg>
              </button>
              <button type="button" class="row-act danger" data-act="remove" data-id="${j.id}" title="Remove from List">
                <svg width="11" height="11" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.1" stroke-linecap="round"><line x1="18" y1="6" x2="6" y2="18"/><line x1="6" y1="6" x2="18" y2="18"/></svg>
              </button>
            </div>
          </div>
        </div>
        <div class="card-size-line tabular" data-role="size"></div>
        <div class="prog-track" data-role="track"><div class="prog-fill" data-role="fill"></div></div>
        <div class="card-meta-row" data-role="meta-row">
          <span class="meta-left" data-role="meta-left"></span>
          <span class="meta-speed tabular" data-role="meta-speed"></span>
        </div>
        <div class="cf-banner hidden" data-role="cf">
          <span>Browser verification required</span>
          <button type="button" class="cf-banner-btn" data-act="open_browser" data-id="${j.id}">Open in Browser</button>
        </div>
      </div>
    `;
    el._refs = {
      tile: el.querySelector('[data-role="tile"]'),
      title: el.querySelector('[data-role="title"]'),
      pct: el.querySelector('[data-role="pct"]'),
      doneCheck: el.querySelector('[data-role="done-check"]'),
      btnPause: el.querySelector('[data-act="pause"]'),
      btnResume: el.querySelector('[data-act="resume"]'),
      btnOpen: el.querySelector('[data-act="open"]'),
      size: el.querySelector('[data-role="size"]'),
      track: el.querySelector('[data-role="track"]'),
      fill: el.querySelector('[data-role="fill"]'),
      metaRow: el.querySelector('[data-role="meta-row"]'),
      metaLeft: el.querySelector('[data-role="meta-left"]'),
      metaSpeed: el.querySelector('[data-role="meta-speed"]'),
      cf: el.querySelector('[data-role="cf"]'),
      lastExt: null,
      lastScale: -1,
    };
    return el;
  }

  function patchCardNode(el, j) {
    const r = el._refs;
    const active = j.status === "downloading" || j.status === "probing";
    const completed = j.status === "completed";
    const paused = j.status === "paused" || j.status === "queued";
    const failed = j.status === "failed";

    el.classList.toggle("selected", j.id === selectedId);
    el.classList.toggle("is-active", active);
    el.classList.toggle("is-completed", completed);
    el.classList.toggle("is-paused", paused);
    el.classList.toggle("is-failed", failed);

    const ext = fileExtBadge(j.filename);
    if (r.lastExt !== ext) {
      r.lastExt = ext;
      r.tile.innerHTML = fileTileSvg(ext);
    }

    if (r.title.textContent !== j.filename) {
      r.title.textContent = j.filename;
      r.title.title = j.filename;
    }

    // Hover action visibility
    const showPause = active || j.status === "queued";
    r.btnPause.classList.toggle("hidden", !showPause);
    r.btnOpen.classList.toggle("hidden", !completed);
    r.btnResume.classList.toggle("hidden", showPause || completed);

    // Completed card uses compact Sovereign Noir layout
    r.doneCheck.classList.toggle("hidden", !completed);
    r.pct.classList.toggle("hidden", completed);
    r.track.classList.toggle("hidden", completed);
    r.metaRow.classList.toggle("hidden", completed);

    if (completed) {
      const doneLine = `${humanBytes(j.total || j.done)} · Completed`;
      if (r.size.textContent !== doneLine) r.size.textContent = doneLine;
      r.cf.classList.add("hidden");
      return;
    }

    // Non-completed card
    const hasTotal = j.total > 0;
    const pctNum = hasTotal ? Math.min(100, Math.max(0, j.progress || 0)) : 0;
    const pctTxt = hasTotal ? `${Math.round(pctNum)}%` : "";
    if (r.pct.textContent !== pctTxt) r.pct.textContent = pctTxt;

    const sizeTxt = hasTotal
      ? `${humanBytes(j.done)} / ${humanBytes(j.total)}`
      : `${humanBytes(j.done)} · Total unknown`;
    if (r.size.textContent !== sizeTxt) r.size.textContent = sizeTxt;

    const indet = j.status === "probing" || (j.status === "downloading" && !hasTotal);
    r.track.classList.toggle("indeterminate", indet);
    if (!indet) {
      const scale = pctNum / 100;
      if (Math.abs(scale - r.lastScale) >= 0.0005) {
        r.lastScale = scale;
        r.fill.style.transform = `scaleX(${scale.toFixed(4)})`;
      }
    }

    let leftTxt = "";
    let speedTxt = "";
    if (active) {
      leftTxt = j.accepts_ranges
        ? `${j.active_conns || j.conn_limit || j.connections} connections`
        : j.status === "probing"
        ? "Connecting…"
        : "Single stream";
      speedTxt = j.speed_bps > 0 ? humanSpeed(j.speed_bps) : "";
    } else if (j.status === "paused") {
      leftTxt = "Paused";
    } else if (j.status === "queued") {
      leftTxt = "Queued";
    } else if (failed) {
      leftTxt = j.error ? `Failed · ${j.error}` : "Failed";
    }

    if (r.metaLeft.textContent !== leftTxt) {
      r.metaLeft.textContent = leftTxt;
      r.metaLeft.title = leftTxt;
    }
    if (r.metaSpeed.textContent !== speedTxt) r.metaSpeed.textContent = speedTxt;

    const isChallenge = failed && j.error && /cloudflare|challenge|403/i.test(j.error);
    r.cf.classList.toggle("hidden", !isChallenge);
  }

  // ── Main Render ─────────────────────────────────────────────────────────

  // Paint only the Live panel between genuine telemetry snapshots.
  const LIVE_FRAME = 1000 / 120;
  const liveMotionPreference = matchMedia("(prefers-reduced-motion: reduce)");
  let liveNodes = null;
  let liveShown = null;
  let liveTarget = null;
  let liveFrom = null;
  let liveStarted = 0;
  let liveNextFrame = 0;
  let liveRaf = 0;

  function liveElements() {
    if (liveNodes) return liveNodes;
    const chart = document.getElementById("global-sparkline");
    chart.innerHTML = renderHeroChart([1, 1], 28, "grad-hero-gold");
    const [area, line] = chart.querySelectorAll("path");
    liveNodes = {
      area, line, tip: chart.querySelector("circle"),
      num: document.getElementById("global-speed-num"),
      unit: document.getElementById("global-speed-unit"),
      path: "",
    };
    return liveNodes;
  }

  function paintLive(value) {
    const n = liveElements();
    const speed = splitSpeed(value.speed);
    if (n.num.textContent !== speed.num) n.num.textContent = speed.num;
    if (n.unit.textContent !== speed.unit) n.unit.textContent = speed.unit;
    const last = value.ys.length - 1;
    const path = value.ys.map((y, i) =>
      (i ? "L" : "M") + (310 * i / last).toFixed(1) + "," + y.toFixed(2),
    ).join("");
    if (path !== n.path) {
      n.path = path;
      n.line.setAttribute("d", path);
      n.area.setAttribute("d", path + "L310,28L0,28Z");
      n.tip.setAttribute("cy", value.ys[last].toFixed(2));
    }
  }

  function cancelLiveFrame() {
    if (liveRaf) cancelAnimationFrame(liveRaf);
    liveRaf = 0;
    liveNextFrame = 0;
  }

  function liveFrame(now) {
    liveRaf = 0;
    if (!liveTarget || document.hidden) {
      liveNextFrame = 0;
      return;
    }
    if (now + 0.2 >= liveNextFrame) {
      liveNextFrame += Math.max(1, Math.floor((now - liveNextFrame) / LIVE_FRAME) + 1) * LIVE_FRAME;
      const f = Math.min(1, Math.max(0, (now - liveStarted) / 210));
      if (f === 1) {
        liveShown = liveTarget;
        paintLive(liveShown);
        liveNextFrame = 0;
        return;
      }
      liveShown = {
        speed: liveFrom.speed + (liveTarget.speed - liveFrom.speed) * f,
        ys: liveFrom.ys.map((y, i) => y + (liveTarget.ys[i] - y) * f),
      };
      paintLive(liveShown);
    }
    liveRaf = requestAnimationFrame(liveFrame);
  }

  function updateLiveMotion(speed, history, transferring) {
    if (!transferring) {
      cancelLiveFrame();
      liveShown = liveTarget = liveFrom = null;
      return;
    }
    const samples = history.length > 1 ? history : [0, 0];
    const ceiling = Math.max(1024, speed, ...samples) * 1.16;
    const next = {
      speed,
      ys: samples.map((v, i) => 25 - 20 * (i === samples.length - 1 ? speed : v) / ceiling),
    };
    if (document.hidden || liveMotionPreference.matches || !liveShown ||
        liveShown.ys.length !== next.ys.length) {
      cancelLiveFrame();
      liveShown = liveTarget = next;
      if (!document.hidden) paintLive(next);
      return;
    }
    if (liveTarget && liveTarget.speed === speed &&
        liveTarget.ys.every((v, i) => v === next.ys[i])) return;
    liveFrom = liveShown;
    liveTarget = next;
    liveStarted = performance.now();
    if (!liveRaf) {
      liveNextFrame = liveStarted;
      liveRaf = requestAnimationFrame(liveFrame);
    }
  }

  function resetLiveMotion() {
    cancelLiveFrame();
    liveShown = liveTarget = liveFrom = null;
    if (!document.hidden && appState) {
      updateLiveMotion(appState.total_speed_bps || 0, appState.global_speed_history || [],
        appState.counts.active > 0 || appState.counts.queued > 0);
    }
  }
  document.addEventListener("visibilitychange", resetLiveMotion);
  liveMotionPreference.addEventListener("change", resetLiveMotion);
  function render() {
    if (!appState) return;
    if (!document.getElementById("modal-settings").classList.contains("open")) {
      applyTheme(appState.settings.theme);
    }

    const c = appState.counts;
    const isLive = c.active > 0;
    const isTransferring = c.active > 0 || c.queued > 0;

    // Compact Live Transfer Hero Card (auto-hides smoothly when idle)
    const heroCollapse = document.getElementById("hero-collapse");
    heroCollapse.classList.toggle("open", isTransferring);
    heroCollapse.setAttribute("aria-hidden", isTransferring ? "false" : "true");

    document.getElementById("hero-card").classList.toggle("is-live", isLive);
    document.getElementById("hero-dot").classList.toggle("live", isLive);

    const connPill = document.getElementById("hero-conns-pill");
    connPill.textContent = isLive
      ? `${appState.total_active_conns} STREAMS`
      : `${c.queued} QUEUED`;

    const hist = appState.global_speed_history || [];
    const peak60 = Math.max(0, ...hist, appState.total_speed_bps || 0);
    document.getElementById("global-peak").textContent =
      peak60 > 0 ? `PEAK ${humanSpeed(peak60)}` : "60S HISTORY";

    updateLiveMotion(appState.total_speed_bps || 0, hist, isTransferring);

    // Action Toolbar enable/disable state (Spec Section 6.3)
    document.getElementById("btn-pause-all").disabled = c.active + c.queued === 0;
    document.getElementById("btn-resume-all").disabled = c.paused + c.failed === 0;

    // Downloads count & filter tabs
    const pad2 = (n) => (n < 10 ? `0${n}` : String(n));
    document.getElementById("total-files-label").textContent =
      `${pad2(c.all)} ${c.all === 1 ? "FILE" : "FILES"}`;

    document.getElementById("cnt-all").textContent = String(c.all);
    document.getElementById("cnt-active").textContent = String(c.active + c.queued);
    document.getElementById("cnt-paused").textContent = String(c.paused);
    document.getElementById("cnt-completed").textContent = String(c.completed);
    document.getElementById("cnt-failed").textContent = String(c.failed);

    const failedTab = document.getElementById("tab-failed");
    const showFailed = c.failed > 0 || activeFilter === "failed";
    failedTab.classList.toggle("hidden", !showFailed);
    requestAnimationFrame(syncFilterPill);

    // Bottom Status Footer
    const connected = !!appState.chrome_connected;
    document.getElementById("engine-dot").classList.toggle("connected", connected);
    document.getElementById("engine-status-text").textContent = connected
      ? "Engine ready · Bridge"
      : "Engine ready";
    document.getElementById("footer-active-text").textContent =
      c.active > 0
        ? `${c.active} active`
        : c.queued > 0
        ? `${c.queued} queued`
        : "Idle";

    // Chrome modal status banner
    const bnr = document.getElementById("chrome-banner");
    if (bnr) {
      bnr.classList.toggle("connected", connected);
      document.getElementById("chrome-banner-dot").classList.toggle("live", connected);
      document.getElementById("chrome-banner-title").textContent = connected
        ? "Connected to Browser Extension"
        : "Waiting for browser extension";
      document.getElementById("chrome-banner-sub").textContent = connected
        ? "Bridge active on 127.0.0.1:45821 — downloads route here automatically"
        : "Works with Chrome, Dia, Edge, Brave & Arc via local bridge";
      document.getElementById("chrome-ext-path").value = appState.extension_dir || "";
    }
    const setExtSub = document.getElementById("set-ext-sub");
    if (setExtSub) {
      setExtSub.textContent = connected
        ? "Connected — catching browser downloads automatically"
        : "Auto-catch downloads from Chrome, Dia & Edge";
    }

    syncDrawers();

    // Transfer List
    const list = filteredJobs();
    const listEl = document.getElementById("download-list");
    const emptyEl = document.getElementById("empty-state");

    if (list.length === 0) {
      listEl.classList.add("hidden");
      emptyEl.classList.remove("hidden");
      const t = document.getElementById("empty-title");
      const s = document.getElementById("empty-sub");
      const showAllBtn = document.getElementById("empty-show-all");
      if (appState.jobs.length === 0) {
        t.textContent = "No downloads yet";
        s.innerHTML = `Click <strong>New Download</strong>, press <kbd class="kbd">Ctrl V</kbd> to paste a link, or drop URLs here.`;
        showAllBtn.classList.add("hidden");
      } else {
        t.textContent = `No ${activeFilter === "all" ? "matching" : activeFilter} downloads`;
        s.textContent = "Clear your filter or switch back to All transfers.";
        showAllBtn.classList.remove("hidden");
      }
    } else {
      listEl.classList.remove("hidden");
      emptyEl.classList.add("hidden");

      const wanted = new Set(list.map((j) => j.id));
      for (const [id, node] of cardNodes.entries()) {
        if (!wanted.has(id)) {
          node.remove();
          cardNodes.delete(id);
        }
      }

      list.forEach((j, idx) => {
        let node = cardNodes.get(j.id);
        if (!node) {
          node = createCardNode(j);
          cardNodes.set(j.id, node);
        }
        patchCardNode(node, j);
        const curChild = listEl.children[idx];
        if (curChild !== node) listEl.insertBefore(node, curChild || null);
      });
    }

    renderDetailSheet();
  }

  // ── Keyed Detail Sheet with 64-Cell Segment Grid ────────────────────────
  function buildDetailSkeleton(job) {
    const body = document.getElementById("detail-body");
    body.innerHTML = `
      <div class="insp-file-head">
        <div class="file-tile" data-d="tile"></div>
        <div style="min-width:0;flex:1">
          <div class="insp-filename" data-d="name"></div>
          <div class="insp-sub">
            <span class="status-pill" data-d="status"></span>
            <span class="proto-tag" data-d="proto"></span>
            <span class="tabular" style="font-size:11px;color:var(--text-secondary)" data-d="bytes"></span>
          </div>
        </div>
      </div>

      <div class="insp-actions">
        <button type="button" class="btn-secondary btn-sm" data-insp="pause" data-id="${job.id}" data-d="btn-pause">Pause</button>
        <button type="button" class="btn-gold-sm" data-insp="resume" data-id="${job.id}" data-d="btn-resume">Resume</button>
        <button type="button" class="btn-gold-sm" data-insp="open" data-id="${job.id}" data-d="btn-open">Open File</button>
        <button type="button" class="btn-secondary btn-sm" data-insp="reveal" data-id="${job.id}">Show in Folder</button>
        <button type="button" class="btn-secondary btn-sm" data-insp="restart" data-id="${job.id}">Restart</button>
        <button type="button" class="btn-danger btn-sm" data-insp="delete" data-id="${job.id}">Delete File</button>
      </div>

      <div class="error-box hidden" data-d="err-wrap">
        <div data-d="err-text"></div>
        <div style="margin-top:8px" class="hidden" data-d="err-cf">
          <button type="button" class="btn-gold-sm" data-insp="open_browser" data-id="${job.id}">Open in Browser</button>
        </div>
      </div>

      <div class="insp-card">
        <div class="insp-card-head">
          <span>Segments</span>
          <span class="tabular" data-d="streams"></span>
        </div>
        <div class="seg-grid" data-d="seg-grid"></div>
        <div class="seg-summary tabular" data-d="seg-summary"></div>
      </div>

      <div class="insp-card">
        <div class="insp-card-head">
          <span>Throughput</span>
          <span class="tabular" data-d="speed-now"></span>
        </div>
        <div class="chart-box" data-d="chart"></div>
        <div class="metrics-3">
          <div class="metric-box"><span class="metric-lbl">Peak</span><span class="metric-val" data-d="peak"></span></div>
          <div class="metric-box"><span class="metric-lbl">Average</span><span class="metric-val" data-d="avg"></span></div>
          <div class="metric-box"><span class="metric-lbl">ETA</span><span class="metric-val" data-d="eta"></span></div>
        </div>
      </div>

      <div class="insp-card">
        <div class="insp-card-head"><span>Details</span></div>
        <div class="kv-list">
          <div class="kv-row">
            <span class="kv-k">Source URL (click to copy)</span>
            <span class="kv-v mono clickable" data-d="url"></span>
          </div>
          <div class="kv-row">
            <span class="kv-k">Saved path</span>
            <span class="kv-v mono clickable" data-insp="reveal" data-id="${job.id}" data-d="path"></span>
          </div>
          <div class="kv-row hidden" data-d="etag-row">
            <span class="kv-k">ETag</span>
            <span class="kv-v mono" data-d="etag"></span>
          </div>
        </div>
      </div>
    `;
    detailBuiltForId = job.id;
  }

  function renderDetailSheet() {
    const backdrop = document.getElementById("detail-sheet");
    const job = appState && appState.jobs.find((j) => j.id === selectedId);
    const shouldShow = !!(detailOpen && job);
    backdrop.classList.toggle("open", shouldShow);
    backdrop.setAttribute("aria-hidden", shouldShow ? "false" : "true");
    if (!shouldShow) return;

    if (detailBuiltForId !== job.id) buildDetailSkeleton(job);

    const q = (k) => document.querySelector(`#detail-body [data-d="${k}"]`);
    const tile = q("tile");
    const ext = fileExtBadge(job.filename);
    if (tile._ext !== ext) {
      tile._ext = ext;
      tile.innerHTML = fileTileSvg(ext);
    }
    q("name").textContent = job.filename;
    const stEl = q("status");
    stEl.className = `status-pill ${job.status}`;
    stEl.textContent = statusLabel(job.status);
    q("proto").textContent = job.protocol;
    q("bytes").textContent =
      job.total > 0 ? `${humanBytes(job.done)} / ${humanBytes(job.total)}` : humanBytes(job.done);

    const active = job.status === "downloading" || job.status === "probing";
    const showPause = active || job.status === "queued";
    const showOpen = job.status === "completed";
    const showResume = !showPause && !showOpen;
    q("btn-pause").classList.toggle("hidden", !showPause);
    q("btn-open").classList.toggle("hidden", !showOpen);
    q("btn-resume").classList.toggle("hidden", !showResume);

    const errWrap = q("err-wrap");
    if (job.error) {
      errWrap.classList.remove("hidden");
      q("err-text").textContent = job.error;
      q("err-cf").classList.toggle("hidden", !/cloudflare|challenge|403/i.test(job.error));
    } else {
      errWrap.classList.add("hidden");
    }

    q("streams").textContent = job.accepts_ranges
      ? `${job.active_conns} / ${job.conn_limit || job.connections} connections`
      : "Single stream";
    const seg = renderSegmentGrid(job);
    const segGrid = q("seg-grid");
    if (segGrid._last !== seg.cellsHtml) {
      segGrid._last = seg.cellsHtml;
      segGrid.innerHTML = seg.cellsHtml;
    }
    q("seg-summary").textContent = seg.summary;

    const avgBps = job.elapsed_secs > 0.2 && job.done > 0 ? Math.round(job.done / job.elapsed_secs) : 0;
    q("speed-now").textContent = active
      ? humanSpeed(job.speed_bps)
      : job.status === "completed"
      ? `${humanSpeed(avgBps)} avg`
      : "Idle";
    q("chart").innerHTML = renderHeroChart(job.speed_history, 64, "grad-job-gold");
    q("peak").textContent = humanSpeed(job.peak_speed_bps);
    q("avg").textContent = humanSpeed(avgBps);
    q("eta").textContent =
      active && job.eta_secs !== null
        ? humanEta(job.eta_secs)
        : job.status === "completed"
        ? `${job.elapsed_secs.toFixed(1)}s`
        : "—";

    const urlEl = q("url");
    urlEl.textContent = job.url;
    urlEl.dataset.copy = job.url;
    q("path").textContent = job.path;
    const etagRow = q("etag-row");
    if (job.etag) {
      etagRow.classList.remove("hidden");
      q("etag").textContent = job.etag;
    } else {
      etagRow.classList.add("hidden");
    }
  }

  window.__rdmState = (state) => {
    appState = state;
    if (selectedId && !state.jobs.some((j) => j.id === selectedId)) {
      selectedId = null;
      detailOpen = false;
    }
    render();
  };

  // ── Animated Modals ─────────────────────────────────────────────────────
  function openModal(id) {
    const el = document.getElementById(id);
    if (!el) return;
    el.classList.add("open");
    el.setAttribute("aria-hidden", "false");
  }

  function closeModal(id) {
    const el = document.getElementById(id);
    if (!el) return;
    el.classList.remove("open");
    el.setAttribute("aria-hidden", "true");
    if (id === "modal-settings" && themeBeforeSettings) {
      applyTheme(themeBeforeSettings);
      themeBeforeSettings = null;
    }
  }

  async function triggerProbe() {
    const raw = document.getElementById("new-url").value.trim();
    const lines = raw.split(/\r?\n/).map((s) => s.trim()).filter(Boolean);
    const strip = document.getElementById("probe-strip");
    if (lines.length !== 1 || !/^(https?|ftp):\/\//i.test(lines[0])) {
      if (lines.length > 1) {
        strip.classList.remove("hidden", "bad");
        strip.innerHTML = `<span>Batch ready: <strong>${lines.length} URLs</strong></span><span class="proto-tag conns">Parallel</span>`;
      } else {
        strip.classList.add("hidden");
      }
      return;
    }
    strip.classList.remove("hidden", "bad");
    strip.textContent = "Inspecting remote headers…";
    try {
      const res = await invoke("probe_url", {
        url: lines[0],
        referer: document.getElementById("new-referer").value.trim() || null,
        cookie: document.getElementById("new-cookie").value.trim() || null,
        user_agent: document.getElementById("new-ua").value.trim() || null,
        proxy: document.getElementById("new-proxy").value.trim() || null,
        insecure: document.getElementById("new-insecure").checked,
      });
      const fnInput = document.getElementById("new-filename");
      if (!fnInput.value.trim() && res.filename) fnInput.placeholder = res.filename;
      strip.innerHTML = `
        <span style="overflow:hidden;text-overflow:ellipsis;white-space:nowrap"><strong>${esc(res.filename)}</strong> &middot; ${res.total > 0 ? humanBytes(res.total) : "Unknown"}</span>
        <span class="proto-tag ${res.accepts_ranges ? "conns" : ""}">${res.accepts_ranges ? "Range OK" : "Single"}</span>
      `;
    } catch (e) {
      strip.classList.add("bad");
      strip.textContent = `Probe failed: ${e.message}`;
    }
  }

  // ── Settings Tabs & Controls ────────────────────────────────────────────
  function switchSettingsTab(tab, idx) {
    document.querySelectorAll("#settings-tabs .stab").forEach((b) => {
      b.classList.toggle("active", b.dataset.stab === tab);
    });
    const slider = document.getElementById("settings-slider");
    if (slider) slider.style.setProperty("--stab-idx", String(idx));
    ["general", "speed", "network"].forEach((t) => {
      document.getElementById(`stab-${t}`).classList.toggle("hidden", t !== tab);
    });
  }

  function setSegmentedVal(containerId, val) {
    document.querySelectorAll(`#${containerId} button`).forEach((b) => {
      b.classList.toggle("active", String(b.dataset.val) === String(val));
    });
  }

  function syncStartupSub() {
    const on = document.getElementById("set-startup").checked;
    const sub = document.getElementById("set-startup-sub");
    sub.classList.toggle("open", on);
    document.getElementById("set-startup-min").tabIndex = on ? 0 : -1;
  }

  function syncSettingsControls(s) {
    document.getElementById("set-dir").value = s.download_dir || "";
    setThemeVal = s.theme === "light" ? "light" : "dark";
    document.querySelectorAll("#theme-segment button").forEach((b) => {
      b.classList.toggle("active", b.dataset.themeVal === setThemeVal);
    });
    document.getElementById("set-tray").checked = s.minimize_to_tray !== false;
    document.getElementById("set-widget").checked = s.taskbar_widget !== false;
    document.getElementById("set-startup").checked = s.launch_at_startup === true;
    document.getElementById("set-startup-min").checked = s.startup_minimized !== false;
    syncStartupSub();

    setConnsVal = [4, 8, 16, 32].includes(s.connections) ? s.connections : 16;
    setSegmentedVal("set-conns-seg", setConnsVal);
    document.getElementById("set-conns-hint").textContent = `${setConnsVal} streams`;

    setConcVal = [1, 2, 3, 5, 8].includes(s.max_concurrent) ? s.max_concurrent : 3;
    setSegmentedVal("set-conc-seg", setConcVal);
    document.getElementById("set-conc-hint").textContent = `${setConcVal} at once`;

    setChunkVal = [0, 4194304, 8388608, 16777216].includes(s.chunk_bytes) ? s.chunk_bytes : 0;
    setSegmentedVal("set-chunk-seg", setChunkVal);

    document.getElementById("set-timeout").value = s.timeout_secs || 30;
    document.getElementById("set-retries").value = s.retries || 5;

    const hasProxy = !!(s.proxy && s.proxy.trim());
    setProxyMode = hasProxy ? "custom" : "system";
    document.querySelectorAll("#set-proxy-mode button").forEach((b) => {
      b.classList.toggle("active", b.dataset.mode === setProxyMode);
    });
    document.getElementById("custom-proxy-fields").classList.toggle("hidden", !hasProxy);
    document.getElementById("set-proxy").value = s.proxy || "";
    document.getElementById("set-proxy-user").value = s.proxy_user || "";
    document.getElementById("set-proxy-pass").value = s.proxy_pass || "";
    document.getElementById("set-ua").value = s.user_agent || "";
    document.getElementById("set-insecure").checked = !!s.insecure;
  }

  function openSettingsModal() {
    if (!appState) return;
    themeBeforeSettings = appState.settings.theme;
    switchSettingsTab("general", 0);
    syncSettingsControls(appState.settings);
    openModal("modal-settings");
  }

  // ── Context Menu ────────────────────────────────────────────────────────
  function hideCtx() {
    const m = document.getElementById("ctx-menu");
    m.classList.remove("open");
    m.setAttribute("aria-hidden", "true");
  }

  function openCtx(e, job) {
    e.preventDefault();
    const menu = document.getElementById("ctx-menu");
    const active = job.status === "downloading" || job.status === "probing";
    const items = [];
    if (active || job.status === "queued") {
      items.push(`<button type="button" class="ctx-item" data-ctx="pause" data-id="${job.id}">Pause</button>`);
    } else if (job.status !== "completed") {
      items.push(`<button type="button" class="ctx-item" data-ctx="resume" data-id="${job.id}">${job.status === "failed" ? "Retry" : "Resume"}</button>`);
    }
    items.push(`<button type="button" class="ctx-item" data-ctx="details" data-id="${job.id}">Transfer details</button>`);
    items.push(`<div class="ctx-sep"></div>`);
    if (job.status === "completed") {
      items.push(`<button type="button" class="ctx-item" data-ctx="open" data-id="${job.id}">Open File</button>`);
    }
    items.push(`<button type="button" class="ctx-item" data-ctx="reveal" data-id="${job.id}">Show file in folder</button>`);
    items.push(`<button type="button" class="ctx-item" data-ctx="copy" data-id="${job.id}">Copy source URL</button>`);
    items.push(`<button type="button" class="ctx-item" data-ctx="open_browser" data-id="${job.id}">Open URL in Browser</button>`);
    items.push(`<div class="ctx-sep"></div>`);
    items.push(`<button type="button" class="ctx-item" data-ctx="restart" data-id="${job.id}">Restart</button>`);
    items.push(`<button type="button" class="ctx-item" data-ctx="remove" data-id="${job.id}">Remove from list</button>`);
    items.push(`<button type="button" class="ctx-item danger" data-ctx="delete" data-id="${job.id}">Delete file…</button>`);

    menu.innerHTML = items.join("");
    const x = Math.min(e.clientX, window.innerWidth - 208);
    const y = Math.min(e.clientY, window.innerHeight - 280);
    menu.style.left = `${Math.max(8, x)}px`;
    menu.style.top = `${Math.max(8, y)}px`;
    menu.classList.add("open");
    menu.setAttribute("aria-hidden", "false");
  }

  function runJobAction(act, id) {
    const job = appState && appState.jobs.find((j) => j.id === id);
    if (!job) return;
    if (act === "pause") send("pause_job", { id });
    else if (act === "resume") send("resume_job", { id });
    else if (act === "restart") send("restart_job", { id });
    else if (act === "details") {
      selectedId = id;
      detailOpen = true;
      render();
    } else if (act === "reveal") send("reveal_in_explorer", { id });
    else if (act === "open") invoke("open_file", { id }).catch((e) => toast(e.message, true));
    else if (act === "open_browser") {
      send("open_url", { url: job.url });
      toast("Opened in browser — extension catches resolved download");
    } else if (act === "copy") {
      navigator.clipboard?.writeText(job.url);
      toast("Source URL copied");
    } else if (act === "remove") {
      send("remove_job", { id, delete_files: false });
      if (selectedId === id) detailOpen = false;
    } else if (act === "delete") {
      send("remove_job", { id, delete_files: true });
      if (selectedId === id) detailOpen = false;
      toast(`Deleted ${job.filename}`);
    }
  }

  // ── Titlebar Window Controls & Dragging ─────────────────────────────────
  const titlebar = document.getElementById("titlebar");
  titlebar.addEventListener("pointerdown", (e) => {
    if (e.button !== 0) return;
    if (e.target.closest("[data-nodrag], button")) return;
    send("win_drag");
  });
  titlebar.addEventListener("dblclick", (e) => {
    if (e.target.closest("[data-nodrag], button")) return;
    send("win_maximize");
  });
  document.getElementById("win-min").addEventListener("click", () => send("win_minimize"));
  document.getElementById("win-max").addEventListener("click", () => send("win_maximize"));
  document.getElementById("win-close").addEventListener("click", () => send("win_close"));

  // ── Event Wiring ────────────────────────────────────────────────────────
  document.getElementById("btn-toggle-add").addEventListener("click", () => {
    if (addDrawerOpen) closeAddDrawer();
    else openAddDrawer();
  });
  document.getElementById("btn-cancel-add").addEventListener("click", closeAddDrawer);
  document.getElementById("btn-pause-all").addEventListener("click", () => send("pause_all"));
  document.getElementById("btn-resume-all").addEventListener("click", () => send("resume_all"));
  document.getElementById("btn-chrome-connect").addEventListener("click", () => openModal("modal-chrome"));
  document.getElementById("empty-chrome-btn").addEventListener("click", () => openModal("modal-chrome"));
  document.getElementById("btn-settings").addEventListener("click", openSettingsModal);

  document.getElementById("empty-show-all").addEventListener("click", () => {
    searchQuery = "";
    activeCategory = "";
    document.getElementById("search-input").value = "";
    document.getElementById("category-select").value = "";
    document.getElementById("search-clear").classList.add("hidden");
    setActiveFilter("all");
  });

  document.getElementById("btn-toggle-search").addEventListener("click", () => {
    searchDrawerOpen = !searchDrawerOpen;
    syncDrawers();
    if (searchDrawerOpen) {
      setTimeout(() => document.getElementById("search-input").focus(), 60);
    }
  });

  // Chrome setup actions
  document.getElementById("btn-launch-chrome-setup").addEventListener("click", () => {
    if (appState && appState.extension_dir) navigator.clipboard?.writeText(appState.extension_dir);
    send("open_chrome_extensions");
    toast("Opened Extensions page + extension folder");
  });
  document.getElementById("btn-copy-chrome-path").addEventListener("click", () => {
    const p = document.getElementById("chrome-ext-path").value;
    if (p) {
      navigator.clipboard?.writeText(p);
      toast("Extension folder path copied");
    }
  });
  document.getElementById("btn-open-chrome-folder").addEventListener("click", () => {
    if (appState && appState.extension_dir) send("open_folder", { path: appState.extension_dir });
  });

  // Status filter tabs
  document.querySelectorAll("#status-tabs .ftab").forEach((btn) => {
    btn.addEventListener("click", () => setActiveFilter(btn.dataset.filter));
  });
  window.addEventListener("resize", () => requestAnimationFrame(syncFilterPill));

  document.getElementById("category-select").addEventListener("change", (e) => {
    activeCategory = e.target.value;
    render();
  });

  const searchInput = document.getElementById("search-input");
  const searchClear = document.getElementById("search-clear");
  searchInput.addEventListener("input", () => {
    searchQuery = searchInput.value;
    searchClear.classList.toggle("hidden", !searchQuery);
    render();
  });
  searchClear.addEventListener("click", () => {
    searchInput.value = "";
    searchQuery = "";
    searchClear.classList.add("hidden");
    render();
    searchInput.focus();
  });

  // Card clicks, keyboard Enter, & context menu
  const listEl = document.getElementById("download-list");
  listEl.addEventListener("click", (e) => {
    const actBtn = e.target.closest("[data-act]");
    if (actBtn) {
      e.stopPropagation();
      runJobAction(actBtn.dataset.act, Number(actBtn.dataset.id));
      return;
    }
    const card = e.target.closest(".dl-card");
    if (!card) return;
    selectedId = Number(card.dataset.id);
    detailOpen = true;
    render();
  });

  listEl.addEventListener("keydown", (e) => {
    const card = e.target.closest(".dl-card");
    if (!card) return;
    if (e.key === "Enter" || e.key === " ") {
      e.preventDefault();
      selectedId = Number(card.dataset.id);
      detailOpen = true;
      render();
    } else if (e.key === "ArrowDown" && card.nextElementSibling) {
      e.preventDefault();
      card.nextElementSibling.focus();
    } else if (e.key === "ArrowUp" && card.previousElementSibling) {
      e.preventDefault();
      card.previousElementSibling.focus();
    }
  });

  listEl.addEventListener("contextmenu", (e) => {
    const card = e.target.closest(".dl-card");
    if (!card) return;
    const id = Number(card.dataset.id);
    selectedId = id;
    render();
    const job = appState && appState.jobs.find((j) => j.id === id);
    if (job) openCtx(e, job);
  });

  document.getElementById("ctx-menu").addEventListener("click", (e) => {
    const item = e.target.closest(".ctx-item");
    if (!item) return;
    hideCtx();
    runJobAction(item.dataset.ctx, Number(item.dataset.id));
  });

  document.addEventListener("click", (e) => {
    if (!e.target.closest("#ctx-menu")) hideCtx();
  });

  // Detail sheet
  document.getElementById("detail-close").addEventListener("click", () => {
    detailOpen = false;
    renderDetailSheet();
  });
  document.getElementById("detail-sheet").addEventListener("click", (e) => {
    if (e.target.id === "detail-sheet") {
      detailOpen = false;
      renderDetailSheet();
    }
  });
  document.getElementById("detail-body").addEventListener("click", (e) => {
    const copyEl = e.target.closest("[data-copy]");
    if (copyEl) {
      navigator.clipboard?.writeText(copyEl.dataset.copy);
      toast("Source URL copied");
      return;
    }
    const btn = e.target.closest("[data-insp]");
    if (!btn) return;
    runJobAction(btn.dataset.insp, Number(btn.dataset.id));
  });

  // Modal close
  document.querySelectorAll("[data-close]").forEach((b) => {
    b.addEventListener("click", () => closeModal(b.dataset.close));
  });
  document.querySelectorAll(".modal-backdrop").forEach((bd) => {
    bd.addEventListener("click", (e) => {
      if (e.target === bd) closeModal(bd.id);
    });
  });

  // Download composer controls
  document.querySelectorAll("#conn-segment button").forEach((b) => {
    b.addEventListener("click", () => setNewConns(Number(b.dataset.conns)));
  });
  document.getElementById("btn-probe").addEventListener("click", triggerProbe);
  document.getElementById("new-url").addEventListener("input", () => {
    clearTimeout(probeTimer);
    probeTimer = setTimeout(triggerProbe, 450);
  });
  document.getElementById("new-url").addEventListener("keydown", (e) => {
    if (e.key === "Enter" && !e.shiftKey) {
      e.preventDefault();
      document.getElementById("form-new").requestSubmit();
    }
  });
  document.getElementById("btn-browse-new").addEventListener("click", async () => {
    const res = await invoke("pick_folder", { initial: document.getElementById("new-dir").value }).catch(() => null);
    if (res && res.path) {
      document.getElementById("new-dir").value = res.path;
      document.getElementById("new-dir-label").textContent = shortDir(res.path);
    }
  });

  document.getElementById("form-new").addEventListener("submit", async (e) => {
    e.preventDefault();
    const raw = document.getElementById("new-url").value.trim();
    const urls = raw.split(/\r?\n/).map((s) => s.trim()).filter(Boolean);
    if (!urls.length) return;
    const dir = document.getElementById("new-dir").value.trim() || null;
    const filename = urls.length === 1 ? document.getElementById("new-filename").value.trim() || null : null;
    const referer = document.getElementById("new-referer").value.trim() || null;
    const cookie = document.getElementById("new-cookie").value.trim() || null;
    const proxy = document.getElementById("new-proxy").value.trim() || null;
    const user_agent = document.getElementById("new-ua").value.trim() || null;
    const insecure = document.getElementById("new-insecure").checked;
    const start_paused = document.getElementById("new-paused").checked;
    try {
      if (urls.length === 1) {
        await invoke("add_download", {
          url: urls[0], filename, dir, connections: newConns, headers: [],
          referer, cookie, user_agent, proxy, insecure, start_paused,
        });
        toast(start_paused ? "Added paused" : "Download started");
      } else {
        const res = await invoke("add_batch", urls.map((u) => ({
          url: u, filename: null, dir, connections: newConns, headers: [],
          referer, cookie, user_agent, proxy, insecure, start_paused,
        })));
        toast(`Added ${res.ids.length} downloads`);
      }
      document.getElementById("new-url").value = "";
      closeAddDrawer();
    } catch (err) {
      toast(err.message, true);
    }
  });

  // Tabbed Settings interactions
  document.querySelectorAll("#settings-tabs .stab").forEach((b) => {
    b.addEventListener("click", () => switchSettingsTab(b.dataset.stab, Number(b.dataset.idx || 0)));
  });

  document.querySelectorAll("#theme-segment button").forEach((b) => {
    b.addEventListener("click", () => {
      setThemeVal = b.dataset.themeVal;
      document.querySelectorAll("#theme-segment button").forEach((x) => x.classList.toggle("active", x === b));
      applyTheme(setThemeVal);
    });
  });

  document.querySelectorAll("#set-conns-seg button").forEach((b) => {
    b.addEventListener("click", () => {
      setConnsVal = Number(b.dataset.val);
      setSegmentedVal("set-conns-seg", setConnsVal);
      document.getElementById("set-conns-hint").textContent = `${setConnsVal} streams`;
    });
  });

  document.querySelectorAll("#set-conc-seg button").forEach((b) => {
    b.addEventListener("click", () => {
      setConcVal = Number(b.dataset.val);
      setSegmentedVal("set-conc-seg", setConcVal);
      document.getElementById("set-conc-hint").textContent = `${setConcVal} at once`;
    });
  });

  document.querySelectorAll("#set-chunk-seg button").forEach((b) => {
    b.addEventListener("click", () => {
      setChunkVal = Number(b.dataset.val);
      setSegmentedVal("set-chunk-seg", setChunkVal);
    });
  });

  document.querySelectorAll("#set-proxy-mode button").forEach((b) => {
    b.addEventListener("click", () => {
      setProxyMode = b.dataset.mode;
      document.querySelectorAll("#set-proxy-mode button").forEach((x) => x.classList.toggle("active", x === b));
      document.getElementById("custom-proxy-fields").classList.toggle("hidden", setProxyMode !== "custom");
    });
  });

  document.getElementById("btn-set-chrome").addEventListener("click", () => {
    closeModal("modal-settings");
    openModal("modal-chrome");
  });

  document.getElementById("set-startup").addEventListener("change", syncStartupSub);

  document.getElementById("btn-browse-set").addEventListener("click", async () => {
    const res = await invoke("pick_folder", { initial: document.getElementById("set-dir").value }).catch(() => null);
    if (res && res.path) document.getElementById("set-dir").value = res.path;
  });

  document.getElementById("btn-reset-settings").addEventListener("click", () => {
    syncSettingsControls({
      download_dir: (appState && appState.settings.download_dir) || "",
      theme: setThemeVal,
      minimize_to_tray: true,
      taskbar_widget: true,
      launch_at_startup: false,
      startup_minimized: true,
      connections: 16,
      max_concurrent: 3,
      chunk_bytes: 0,
      timeout_secs: 30,
      retries: 5,
      proxy: "",
      proxy_user: "",
      proxy_pass: "",
      user_agent: "",
      insecure: false,
    });
    toast("Defaults loaded — click Save Changes to apply");
  });

  document.getElementById("form-settings").addEventListener("submit", async (e) => {
    e.preventDefault();
    try {
      await invoke("save_settings", {
        download_dir: document.getElementById("set-dir").value.trim(),
        connections: setConnsVal,
        max_concurrent: setConcVal,
        chunk_bytes: setChunkVal,
        timeout_secs: Number(document.getElementById("set-timeout").value) || 30,
        retries: Number(document.getElementById("set-retries").value) || 5,
        min_split: (appState && appState.settings.min_split) || 1048576,
        proxy: setProxyMode === "custom" ? document.getElementById("set-proxy").value.trim() : "",
        proxy_user: setProxyMode === "custom" ? document.getElementById("set-proxy-user").value.trim() : "",
        proxy_pass: setProxyMode === "custom" ? document.getElementById("set-proxy-pass").value : "",
        user_agent: document.getElementById("set-ua").value.trim(),
        insecure: document.getElementById("set-insecure").checked,
        theme: setThemeVal,
        minimize_to_tray: document.getElementById("set-tray").checked,
        taskbar_widget: document.getElementById("set-widget").checked,
        launch_at_startup: document.getElementById("set-startup").checked,
        startup_minimized: document.getElementById("set-startup-min").checked,
      });
      themeBeforeSettings = null;
      closeModal("modal-settings");
      toast("Settings saved");
    } catch (err) {
      toast(err.message, true);
    }
  });

  // Keyboard shortcuts + paste + drag/drop
  document.addEventListener("keydown", (e) => {
    if (e.key === "Escape") {
      hideCtx();
      detailOpen = false;
      renderDetailSheet();
      closeAddDrawer();
      closeModal("modal-settings");
      closeModal("modal-chrome");
      if (searchDrawerOpen) {
        searchDrawerOpen = false;
        syncDrawers();
      }
      return;
    }
    if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "n") {
      e.preventDefault();
      if (addDrawerOpen) closeAddDrawer();
      else openAddDrawer();
    } else if ((e.ctrlKey || e.metaKey) && e.key === ",") {
      e.preventDefault();
      openSettingsModal();
    } else if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "f") {
      e.preventDefault();
      searchDrawerOpen = true;
      syncDrawers();
      setTimeout(() => {
        searchInput.focus();
        searchInput.select();
      }, 60);
    }
  });

  document.addEventListener("paste", (e) => {
    const tag = (document.activeElement && document.activeElement.tagName) || "";
    if (tag === "INPUT" || tag === "TEXTAREA") return;
    const text = ((e.clipboardData && e.clipboardData.getData("text")) || "").trim();
    if (/^(https?|ftp):\/\//i.test(text)) {
      e.preventDefault();
      openAddDrawer(text);
    }
  });

  let dragDepth = 0;
  const dropOverlay = document.getElementById("drop-overlay");
  window.addEventListener("dragenter", (e) => {
    e.preventDefault();
    dragDepth++;
    dropOverlay.classList.add("open");
    dropOverlay.setAttribute("aria-hidden", "false");
  });
  window.addEventListener("dragover", (e) => e.preventDefault());
  window.addEventListener("dragleave", () => {
    dragDepth = Math.max(0, dragDepth - 1);
    if (dragDepth === 0) {
      dropOverlay.classList.remove("open");
      dropOverlay.setAttribute("aria-hidden", "true");
    }
  });
  window.addEventListener("drop", (e) => {
    e.preventDefault();
    dragDepth = 0;
    dropOverlay.classList.remove("open");
    dropOverlay.setAttribute("aria-hidden", "true");
    const raw = e.dataTransfer.getData("text/uri-list") || e.dataTransfer.getData("text/plain") || "";
    const clean = raw.split(/\r?\n/).map((l) => l.trim()).filter((l) => l && !l.startsWith("#") && /^(https?|ftp):\/\//i.test(l));
    if (clean.length > 0) openAddDrawer(clean.join("\n"));
  });

  requestAnimationFrame(syncFilterPill);
  send("get_state");
})();
