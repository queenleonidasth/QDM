const $ = (id) => document.getElementById(id);

function bg(msg) {
  return new Promise((resolve) => chrome.runtime.sendMessage(msg, resolve));
}

function setStatus(text, cls = "") {
  const el = $("status");
  el.textContent = text;
  el.className = "status" + (cls ? " " + cls : "");
}

function humanSpeed(bps) {
  if (!bps || bps <= 0) return "0 B/s";
  const u = ["B", "KB", "MB", "GB"];
  let f = bps;
  let i = 0;
  while (f >= 1024 && i < u.length - 1) { f /= 1024; i++; }
  return `${f.toFixed(i === 0 ? 0 : 1)} ${u[i]}/s`;
}

function esc(s) {
  return String(s ?? "").replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;");
}

async function refresh() {
  const info = await bg({ type: "info" });
  const pill = $("conn-pill");
  const lbl = $("conn-lbl");
  const sub = $("conn-sub");

  if (info && info.ok) {
    const r = info.result;
    pill.classList.add("ok");
    lbl.textContent = "Connected";
    if (r.active_count > 0) {
      sub.textContent = `${r.active_count} active · ${humanSpeed(r.total_speed_bps)}`;
    } else {
      sub.textContent = `v${r.version || "0.2.0"} · Ready`;
    }

    const recent = r.recent || [];
    const wrap = $("recent-wrap");
    const list = $("recent-list");
    if (recent.length > 0) {
      wrap.classList.remove("hidden");
      list.innerHTML = recent.slice(0, 3).map((j) => {
        const done = j.status === "completed";
        const pct = done ? 100 : Math.min(100, Math.max(0, j.progress || 0));
        return `
          <div class="recent-item">
            <div class="recent-top">
              <span class="recent-name" title="${esc(j.filename)}">${esc(j.filename)}</span>
              <span class="recent-pct">${done ? "Done" : pct.toFixed(0) + "%"}</span>
            </div>
            <div class="recent-bar"><div class="recent-fill ${done ? "done" : ""}" style="width:${pct.toFixed(1)}%"></div></div>
          </div>
        `;
      }).join("");
    } else {
      wrap.classList.add("hidden");
    }
  } else {
    pill.classList.remove("ok");
    lbl.textContent = "Offline";
    sub.textContent = "Open QDM desktop app";
  }
}

async function init() {
  const st = await bg({ type: "settings" });
  if (st && st.ok) {
    $("intercept").checked = !!st.result.intercept;
  }

  await refresh();

  try {
    const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
    if (tab && tab.url && /^https?:\/\//i.test(tab.url)) {
      $("url").placeholder = tab.url;
    }
  } catch { /* ignore */ }
}

$("go").addEventListener("click", async () => {
  const url = $("url").value.trim();
  if (!url) {
    setStatus("Paste a URL first", "bad");
    $("url").focus();
    return;
  }
  setStatus("Sending to QDM...");
  const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
  const r = await bg({
    type: "download",
    url,
    referer: tab && tab.url,
    userAgent: navigator.userAgent,
  });
  if (r && r.ok) {
    setStatus("Started in QDM", "good");
    $("url").value = "";
    refresh();
  } else {
    setStatus((r && r.error) || "failed", "bad");
  }
});

$("url").addEventListener("keydown", (e) => {
  if (e.key === "Enter") $("go").click();
});

$("intercept").addEventListener("change", async (e) => {
  const st = await bg({ type: "settings" });
  const cur = (st && st.ok && st.result) || {};
  await bg({ type: "saveSettings", settings: { ...cur, intercept: e.target.checked } });
  setStatus(e.target.checked ? "Auto-catch enabled" : "Auto-catch paused", "good");
});

$("open-app").addEventListener("click", async () => {
  const r = await bg({ type: "focus" });
  if (!r || !r.ok) {
    setStatus("Start QDM from Start Menu first", "bad");
  }
});

$("options").addEventListener("click", (e) => {
  e.preventDefault();
  chrome.runtime.openOptionsPage();
});

init();
