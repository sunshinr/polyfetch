// PolyFetch content script: lightweight page link scan for common download
// file extensions; found links are merged into the background capture list
// (dedup happens there). Incremental: initial scan + debounced MutationObserver.

"use strict";

const SCAN_EXTENSIONS = new Set([
  "pdf", "zip", "rar", "7z", "tar", "gz", "iso",
  "mp4", "mkv", "avi", "mov", "wmv", "flv", "webm", "rmvb", "m4v", "ts",
  "mp3", "flac", "wav", "ogg", "m4a", "aac", "ape",
  "epub", "mobi", "azw3",
  "torrent",
  "exe", "msi", "dmg", "apk", "appimage",
  "docx", "xlsx", "pptx", "doc", "xls", "ppt",
]);

const RESCAN_DEBOUNCE_MS = 1500;
const MAX_PER_SCAN = 50;

let rescanTimer = null;

function extractExtension(url) {
  try {
    const u = new URL(url, location.href);
    const m = /\.([a-z0-9]{1,5})$/i.exec(u.pathname);
    return m ? m[1].toLowerCase() : null;
  } catch {
    return null;
  }
}

function scanLinks() {
  const items = [];
  const anchors = document.querySelectorAll("a[href]");
  for (const a of anchors) {
    const href = a.getAttribute("href") || "";
    if (/^(javascript:|mailto:|#|data:|blob:)/i.test(href)) continue;
    const abs = (() => {
      try {
        return new URL(href, location.href).href;
      } catch {
        return null;
      }
    })();
    if (!abs || !/^https?:/i.test(abs)) continue;
    const ext = extractExtension(abs);
    if (!ext || !SCAN_EXTENSIONS.has(ext)) continue;
    items.push({
      url: abs,
      type: "link." + ext,
      size: null,
      time: Date.now(),
    });
    if (items.length >= MAX_PER_SCAN) break;
  }
  if (items.length > 0) {
    try {
      chrome.runtime.sendMessage({ type: "pf-capture-manual", items }).catch(() => {});
    } catch {
      /* extension context invalidated */
    }
  }
}

function scheduleScan() {
  if (rescanTimer) return;
  rescanTimer = setTimeout(() => {
    rescanTimer = null;
    scanLinks();
  }, RESCAN_DEBOUNCE_MS);
}

// initial scan + incremental re-scan on DOM changes
scanLinks();
new MutationObserver(scheduleScan).observe(document.documentElement, {
  childList: true,
  subtree: true,
});

// show hand-off feedback as a transient toast when the context menu path reports back
chrome.runtime.onMessage.addListener((msg) => {
  if (!msg || msg.type !== "pf-handoff-result") return;
  const text = msg.ok
    ? `PolyFetch 已接管下载（任务 ${String(msg.taskId || "").slice(0, 8)}…）`
    : `PolyFetch 接管失败：${msg.error || "未知错误"}`;
  const el = document.createElement("div");
  el.textContent = text;
  el.style.cssText =
    "position:fixed;left:16px;bottom:16px;z-index:2147483647;background:#1f2937;color:#fff;" +
    "padding:10px 14px;border-radius:8px;font:13px/1.4 system-ui,sans-serif;box-shadow:0 4px 12px rgba(0,0,0,.3);";
  document.documentElement.appendChild(el);
  setTimeout(() => el.remove(), msg.ok ? 3500 : 7000);
});
