// rdm Chrome / Chromium bridge (auto-connects via loopback HTTP + native host fallback).
const HOST = "com.rdm.host";
const BRIDGE = "http://127.0.0.1:45821";

const DEFAULTS = {
  intercept: true,
  sendCookies: true,
  sendReferer: true,
};

async function getSettings() {
  const stored = await chrome.storage.sync.get(DEFAULTS);
  return { ...DEFAULTS, ...stored };
}

async function bridgeFetch(path, payload = null) {
  const ctrl = new AbortController();
  const timer = setTimeout(() => ctrl.abort(), 900);
  try {
    const opts = {
      method: payload === null ? "GET" : "POST",
      headers: { "X-Rdm-Ext": "1" },
      signal: ctrl.signal,
    };
    if (payload !== null) {
      opts.headers["Content-Type"] = "application/json";
      opts.body = JSON.stringify(payload);
    }
    const resp = await fetch(`${BRIDGE}${path}`, opts);
    const data = await resp.json();
    if (!resp.ok || data.ok === false) {
      throw new Error(data.error || `bridge HTTP ${resp.status}`);
    }
    return data;
  } finally {
    clearTimeout(timer);
  }
}

function native(msg) {
  return new Promise((resolve, reject) => {
    chrome.runtime.sendNativeMessage(HOST, msg, (resp) => {
      const err = chrome.runtime.lastError;
      if (err) {
        reject(new Error(err.message));
        return;
      }
      if (!resp) {
        reject(new Error("rdm is not running (open rdm or run installer)"));
        return;
      }
      if (resp.ok === false) {
        reject(new Error(resp.error || "rdm host error"));
        return;
      }
      resolve(resp);
    });
  });
}

async function sendToRdm(path, nativeMsg, body = null) {
  try {
    return await bridgeFetch(path, body);
  } catch {
    return native(nativeMsg);
  }
}

async function pingRdm() {
  try {
    await bridgeFetch("/ping");
  } catch {
    /* rdm-gui not currently open */
  }
}

async function cookieHeader(url) {
  try {
    const cookies = await chrome.cookies.getAll({ url });
    if (!cookies.length) return "";
    return cookies.map((c) => `${c.name}=${c.value}`).join("; ");
  } catch {
    return "";
  }
}

function baseName(value) {
  if (!value) return undefined;
  const parts = String(value).split(/[\\/]/);
  const last = parts[parts.length - 1];
  return last && last !== "." && last !== ".." ? last : undefined;
}

async function submit(url, opts = {}) {
  if (!/^(https?|ftp):/i.test(url)) {
    throw new Error("unsupported URL scheme");
  }
  const st = await getSettings();
  const payload = { url };
  const filename = baseName(opts.filename);
  if (filename) payload.filename = filename;
  if (st.sendReferer && opts.referer) payload.referer = opts.referer;
  if (st.sendCookies && /^https?:/i.test(url)) {
    const cookie = await cookieHeader(url);
    if (cookie) payload.cookie = cookie;
  }
  if (opts.userAgent) payload.user_agent = opts.userAgent;

  return sendToRdm("/download", { cmd: "download", ...payload }, payload);
}

function notify(title, message) {
  try {
    chrome.notifications.create({
      type: "basic",
      iconUrl: "icons/128.png",
      title,
      message: String(message).slice(0, 220),
    });
  } catch {
    /* notifications can be disabled */
  }
}

function ensureHeartbeat() {
  try {
    chrome.alarms.create("rdm-ping", { periodInMinutes: 1 });
  } catch {
    /* ignore */
  }
  pingRdm();
}

chrome.runtime.onInstalled.addListener(() => {
  chrome.contextMenus.removeAll(() => {
    chrome.contextMenus.create({
      id: "rdm-link",
      title: "Download with QDM",
      contexts: ["link"],
    });
    chrome.contextMenus.create({
      id: "rdm-media",
      title: "Download with QDM",
      contexts: ["video", "audio", "image"],
    });
  });
  chrome.storage.sync.get(DEFAULTS).then((s) => chrome.storage.sync.set({ ...DEFAULTS, ...s }));
  ensureHeartbeat();
});

chrome.runtime.onStartup.addListener(ensureHeartbeat);
chrome.alarms.onAlarm.addListener((a) => {
  if (a.name === "rdm-ping") pingRdm();
});

chrome.contextMenus.onClicked.addListener(async (info, tab) => {
  const url = info.linkUrl || info.srcUrl;
  if (!url) return;
  try {
    await submit(url, {
      referer: tab && tab.url,
      userAgent: navigator.userAgent,
    });
  } catch (e) {
    console.warn("QDM context-menu download failed:", e.message);
  }
});

// Intercept Chrome downloads and route into rdm-gui automatically.
// Prefer item.finalUrl (already resolved past redirects / Cloudflare shortlinks)
// and pass the browser's exact User-Agent + cookies for that final host.
chrome.downloads.onCreated.addListener(async (item) => {
  const st = await getSettings();
  if (!st.intercept) return;
  const targetUrl =
    item.finalUrl && /^https?:\/\//i.test(item.finalUrl)
      ? item.finalUrl
      : item.url;
  if (!targetUrl || !/^https?:\/\//i.test(targetUrl)) return;
  if (item.byExtensionId) return;

  let referer = item.referrer || "";
  if (!referer) {
    try {
      const [tab] = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
      if (tab && tab.url && /^https?:\/\//i.test(tab.url)) referer = tab.url;
    } catch {
      /* ignore */
    }
  }

  try {
    await submit(targetUrl, {
      referer,
      filename: baseName(item.filename),
      userAgent: navigator.userAgent,
    });
    // Cancel browser download only after rdm accepted it so nothing is lost if rdm is offline.
    try {
      await chrome.downloads.cancel(item.id);
      await chrome.downloads.erase({ id: item.id });
    } catch {
      /* download may have completed already */
    }
  } catch (e) {
    // Leave Chrome's native download running if QDM is closed/unreachable.
    console.warn("QDM offline — kept in browser:", e.message);
  }
});

chrome.runtime.onMessage.addListener((msg, _sender, sendResponse) => {
  (async () => {
    try {
      if (msg.type === "download") {
        const r = await submit(msg.url, {
          referer: msg.referer,
          filename: msg.filename,
          userAgent: msg.userAgent,
        });
        sendResponse({ ok: true, result: r });
      } else if (msg.type === "info") {
        const r = await sendToRdm("/ping", { cmd: "info" });
        sendResponse({ ok: true, result: r });
      } else if (msg.type === "focus") {
        await bridgeFetch("/focus", {});
        sendResponse({ ok: true });
      } else if (msg.type === "setDir") {
        const r = await sendToRdm("/set_dir", { cmd: "set_dir", dir: msg.dir }, { dir: msg.dir });
        sendResponse({ ok: true, result: r });
      } else if (msg.type === "settings") {
        sendResponse({ ok: true, result: await getSettings() });
      } else if (msg.type === "saveSettings") {
        await chrome.storage.sync.set(msg.settings || {});
        sendResponse({ ok: true });
      } else {
        sendResponse({ ok: false, error: "unknown message" });
      }
    } catch (e) {
      sendResponse({ ok: false, error: e.message });
    }
  })();
  return true;
});

ensureHeartbeat();
