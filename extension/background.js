// PolyFetch bridge client + resource sniffer (MV3 service worker).
// Talks to the PolyFetch localhost bridge:
//   GET  http://127.0.0.1:<port>/ping      -> {ok, version, port, token}  (auth-free)
//   POST http://127.0.0.1:<port>/download  -> {taskId}                    (Bearer token)
// Port discovery: storage.local cached port first, then the default 17610,
// then a short ascending scan (17611..17619). The token comes from /ping and
// is persisted in chrome.storage.local.

"use strict";

const DEFAULT_PORT = 17610;
const PORT_SCAN_RANGE = 9; // try port..port+9
// The bridge rotates its token on every app start, so a cached {port, token}
// pair is only trusted for this long; after it expires the next hand-off
// re-pings (cheap on loopback) and picks up the fresh token.
const BRIDGE_CACHE_TTL_MS = 5000;
const BRIDGE_NOT_RUNNING =
  "未检测到 PolyFetch——请先启动 PolyFetch 应用（任务栏或托盘图标）；若应用已在运行，请到扩展弹窗「桥设置」点保存重新发现";
const MAX_CAPTURES = 500;
const BIG_FILE_BYTES = 8 * 1024 * 1024; // content-length heuristic threshold
const BADGE_MAX = "99+";

// In-memory capture list (authoritative); mirrored into storage.session so a
// restarted service worker (same browser session) still sees recent items.
const state = {
  captures: [], // {url, type, size, time, source: "webRequest"|"content"}
  byUrl: new Map(), // url -> capture
  bridge: { port: null, token: null, checkedAt: 0 },
};

/* ---------------- storage + discovery ---------------- */

function loadPersisted() {
  return chrome.storage.local.get(["bridgePort", "bridgeToken"]).then((v) => {
    if (typeof v.bridgePort === "number") state.bridge.port = v.bridgePort;
    if (typeof v.bridgeToken === "string") state.bridge.token = v.bridgeToken;
  });
}

function saveBridge() {
  return chrome.storage.local.set({
    bridgePort: state.bridge.port,
    bridgeToken: state.bridge.token,
  });
}

async function pingPort(port) {
  const ctrl = new AbortController();
  const timer = setTimeout(() => ctrl.abort(), 1200);
  try {
    const res = await fetch(`http://127.0.0.1:${port}/ping`, {
      signal: ctrl.signal,
    });
    if (!res.ok) return null;
    const data = await res.json();
    if (data && data.ok && typeof data.token === "string") {
      return { port: typeof data.port === "number" ? data.port : port, token: data.token };
    }
    return null;
  } catch {
    return null;
  } finally {
    clearTimeout(timer);
  }
}

// TTL-validated cached-token fast path -> cached port -> default -> ascending
// scan. `force` skips the TTL window (used when a hand-off just failed with a
// network error or 401 and the cache is presumed stale).
async function ensureBridge(force = false) {
  const cached = state.bridge;
  if (
    !force &&
    cached.port &&
    cached.token &&
    cached.checkedAt &&
    Date.now() - cached.checkedAt < BRIDGE_CACHE_TTL_MS
  ) {
    return cached;
  }
  await loadPersisted();
  const first = state.bridge.port || DEFAULT_PORT;
  const hit = await pingPort(first);
  if (hit) {
    state.bridge = { ...hit, checkedAt: Date.now() };
    await saveBridge();
    return state.bridge;
  }
  if (state.bridge.port) {
    // cached port went stale; also try the default before scanning
    const alt = await pingPort(DEFAULT_PORT);
    if (alt) {
      state.bridge = { ...alt, checkedAt: Date.now() };
      await saveBridge();
      return state.bridge;
    }
  }
  for (let i = 1; i <= PORT_SCAN_RANGE; i++) {
    const hit2 = await pingPort(first + i);
    if (hit2) {
      state.bridge = { ...hit2, checkedAt: Date.now() };
      await saveBridge();
      return state.bridge;
    }
  }
  return null;
}

async function bridgeStatus() {
  const b = await ensureBridge();
  return { online: !!b, port: b ? b.port : (state.bridge.port || DEFAULT_PORT) };
}

/* ---------------- download hand-off ---------------- */

async function postDownload(port, token, payload) {
  return fetch(`http://127.0.0.1:${port}/download`, {
    method: "POST",
    headers: {
      "Content-Type": "application/json",
      Authorization: `Bearer ${token}`,
    },
    body: JSON.stringify(payload),
  });
}

// Hand-off with self-healing. The bridge rotates its token on every app
// restart, so a cached token can go stale between runs: a 401 forces one
// re-discovery (fresh /ping -> fresh token) and a single retry. A network
// failure ("Failed to fetch" = app not running) is translated into a human
// message instead of surfacing the raw TypeError. Both failures share the
// two-attempt loop below (attempt 0 = cached path, attempt 1 = forced
// re-discovery).
async function handOffToPolyFetch(url, opts = {}) {
  const payload = {
    url,
    referer: opts.referer || undefined,
    headers: opts.headers || undefined,
    filename: opts.filename || undefined,
  };
  for (let attempt = 0; attempt < 2; attempt++) {
    const b = await ensureBridge(attempt > 0);
    if (!b) throw new Error(BRIDGE_NOT_RUNNING);
    let res;
    try {
      res = await postDownload(b.port, b.token, payload);
    } catch {
      // Cached discovery said "up" but the socket refused (app closed right
      // after the ping, or a stale cache entry). Force re-discovery once.
      if (attempt === 1) throw new Error(BRIDGE_NOT_RUNNING);
      continue;
    }
    const data = await res.json().catch(() => ({}));
    if (res.ok) return data.taskId;
    if (res.status === 401 && attempt === 0) continue; // token rotated: re-ping, retry once
    throw new Error(data.error || `桥返回 HTTP ${res.status}`);
  }
  throw new Error(BRIDGE_NOT_RUNNING);
}

/* ---------------- capture list ---------------- */

function addCapture(item) {
  if (!item || typeof item.url !== "string") return false;
  if (!/^https?:\/\//i.test(item.url)) return false;
  if (state.byUrl.has(item.url)) return false;
  const cap = {
    url: item.url,
    type: item.type || "unknown",
    size: typeof item.size === "number" ? item.size : null,
    time: item.time || Date.now(),
    source: item.source || "webRequest",
  };
  state.byUrl.set(cap.url, cap);
  state.captures.unshift(cap);
  if (state.captures.length > MAX_CAPTURES) {
    const dropped = state.captures.splice(MAX_CAPTURES);
    for (const d of dropped) state.byUrl.delete(d.url);
  }
  updateBadge();
  void mirrorToSession();
  return true;
}

async function mirrorToSession() {
  try {
    await chrome.storage.session.set({ captures: state.captures.slice(0, 200) });
  } catch {
    /* session storage unavailable (older Chrome) — memory copy still works */
  }
}

async function restoreFromSession() {
  try {
    const v = await chrome.storage.session.get("captures");
    if (Array.isArray(v.captures)) {
      for (const item of v.captures.slice().reverse()) addCapture(item);
    }
  } catch {
    /* ignore */
  }
}

async function updateBadge() {
  const n = state.captures.length;
  try {
    await chrome.action.setBadgeText({ text: n > 0 ? (n > 99 ? BADGE_MAX : String(n)) : "" });
    await chrome.action.setBadgeBackgroundColor({ color: "#3a7bd5" });
  } catch {
    /* action API unavailable in some contexts */
  }
}

/* ---------------- sniffer (webRequest, observe-only) ---------------- */

const SNIFF_CT_RULES = [
  [/^video\//i, "video"],
  [/^audio\//i, "audio"],
  [/^application\/(octet-stream|zip|x-zip-compressed|x-7z-compressed|x-rar-compressed|rar|x-tar|gzip|x-gzip|x-msdownload|vnd\.android\.package-archive|epub\+zip|x-iso9660-image|pdf)/i, "binary"],
];

function headerOf(headers, name) {
  const lower = name.toLowerCase();
  const h = headers.find((h2) => h2.name.toLowerCase() === lower);
  return h ? h.value : null;
}

function classifyResponse(contentType, contentLength, url) {
  for (const [re, label] of SNIFF_CT_RULES) {
    if (re.test(contentType || "")) {
      return { type: label, size: contentLength };
    }
  }
  // big binary by size only (not html/json/images)
  if (
    contentLength >= BIG_FILE_BYTES &&
    !/^(text\/|image\/|application\/(json|xml|xhtml))/i.test(contentType || "")
  ) {
    const ext = (url.split("?")[0].split("#")[0].match(/\.([a-z0-9]{2,5})$/i) || [])[1];
    return { type: `bigfile${ext ? "." + ext.toLowerCase() : ""}`, size: contentLength };
  }
  return null;
}

chrome.webRequest.onResponseStarted.addListener(
  (details) => {
    if (!/^https?:/i.test(details.url)) return;
    const headers = details.responseHeaders || [];
    const contentType = headerOf(headers, "Content-Type") || "";
    const cl = headerOf(headers, "Content-Length");
    const contentLength = cl ? Number(cl) : NaN;
    const hit = classifyResponse(contentType, Number.isFinite(contentLength) ? contentLength : null, details.url);
    if (!hit) return;
    addCapture({
      url: details.url,
      type: hit.type,
      size: hit.size,
      source: "webRequest",
    });
  },
  { urls: ["http://*/*", "https://*/*"] },
  ["responseHeaders"],
);

/* ---------------- context menus ---------------- */

chrome.runtime.onInstalled.addListener(() => {
  chrome.contextMenus.removeAll(() => {
    chrome.contextMenus.create({
      id: "pf-download-link",
      title: "用 PolyFetch 下载此链接",
      contexts: ["link"],
    });
    chrome.contextMenus.create({
      id: "pf-download-media",
      title: "用 PolyFetch 下载此媒体",
      contexts: ["video", "audio"],
    });
    chrome.contextMenus.create({
      id: "pf-download-image",
      title: "用 PolyFetch 下载此图片",
      contexts: ["image"],
    });
  });
});

chrome.contextMenus.onClicked.addListener((info, tab) => {
  const target = info.linkUrl || info.srcUrl || info.pageUrl;
  if (!target) return;
  const referer = tab && tab.url && /^https?:/i.test(tab.url) ? tab.url : undefined;
  handOffToPolyFetch(target, { referer })
    .then((taskId) => {
      notifyPage(tab, { ok: true, taskId, url: target });
    })
    .catch((e) => {
      notifyPage(tab, { ok: false, error: String(e && e.message || e) });
    });
});

function notifyPage(tab, message) {
  if (tab && tab.id) {
    chrome.tabs.sendMessage(tab.id, { type: "pf-handoff-result", ...message }).catch(() => {});
  }
}

/* ---------------- popup / content message bus ---------------- */

chrome.runtime.onMessage.addListener((msg, _sender, sendResponse) => {
  if (!msg || typeof msg.type !== "string") return;
  switch (msg.type) {
    case "pf-get-captures": {
      sendResponse({ captures: state.captures });
      break;
    }
    case "pf-clear-captures": {
      state.captures = [];
      state.byUrl.clear();
      updateBadge();
      void mirrorToSession();
      sendResponse({ ok: true });
      break;
    }
    case "pf-capture-manual": {
      // from content.js: page link scan, incremental
      let added = 0;
      if (Array.isArray(msg.items)) {
        for (const item of msg.items) {
          if (addCapture({ ...item, source: "content" })) added++;
        }
      }
      sendResponse({ added });
      break;
    }
    case "pf-download": {
      handOffToPolyFetch(msg.url, {
        referer: msg.referer,
        headers: msg.headers,
        filename: msg.filename,
      })
        .then((taskId) => sendResponse({ ok: true, taskId }))
        .catch((e) => sendResponse({ ok: false, error: String(e && e.message || e) }));
      return true; // async response
    }
    case "pf-status": {
      bridgeStatus().then((s) => sendResponse(s));
      return true;
    }
    case "pf-set-port": {
      const port = Number(msg.port);
      if (!Number.isInteger(port) || port < 1 || port > 65535) {
        sendResponse({ ok: false, error: "端口必须是 1-65535 的整数" });
        return;
      }
      state.bridge = { port: null, token: null, checkedAt: 0 };
      void chrome.storage.local.set({ bridgePort: port }).then(() => {
        state.bridge.port = port; // scan starts here
        return ensureBridge();
      }).then((b) => sendResponse({ ok: !!b, port: b ? b.port : null }));
      return true;
    }
    default:
      break;
  }
});

// service worker cold start: restore captures + pre-warm bridge discovery
chrome.runtime.onStartup.addListener(() => {
  void restoreFromSession();
  void ensureBridge();
});
void restoreFromSession();
void ensureBridge();
