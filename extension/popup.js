"use strict";

const listEl = document.getElementById("capture-list");
const emptyEl = document.getElementById("empty");
const statusEl = document.getElementById("status");
const toastEl = document.getElementById("toast");
const portInput = document.getElementById("port");

let captures = [];

function showToast(text, ok) {
  toastEl.textContent = text;
  toastEl.classList.toggle("error", !ok);
  toastEl.classList.remove("hidden");
  setTimeout(() => toastEl.classList.add("hidden"), ok ? 2500 : 5000);
}

function fmtSize(bytes) {
  if (typeof bytes !== "number" || !Number.isFinite(bytes) || bytes <= 0) return "";
  const units = ["B", "KB", "MB", "GB"];
  let v = bytes;
  let i = 0;
  while (v >= 1024 && i < units.length - 1) {
    v /= 1024;
    i++;
  }
  return `${v >= 100 || i === 0 ? Math.round(v) : v.toFixed(1)} ${units[i]}`;
}

function fmtTime(ts) {
  const d = new Date(ts || Date.now());
  const p = (n) => String(n).padStart(2, "0");
  return `${p(d.getHours())}:${p(d.getMinutes())}:${p(d.getSeconds())}`;
}

function typeLabel(type) {
  if (type === "video") return "视频";
  if (type === "audio") return "音频";
  if (type === "binary") return "文件";
  if (type && type.startsWith("bigfile")) return "大文件";
  if (type && type.startsWith("link.")) return "链接 ." + type.slice(5);
  return "资源";
}

function send(msg) {
  return new Promise((resolve) => {
    chrome.runtime.sendMessage(msg, (res) => {
      void chrome.runtime.lastError; // swallow closed-port errors
      resolve(res);
    });
  });
}

async function downloadOne(item) {
  const res = await send({ type: "pf-download", url: item.url });
  if (res && res.ok) {
    showToast(`已交给 PolyFetch（任务 ${String(res.taskId || "").slice(0, 8)}…）`, true);
  } else {
    showToast(`失败：${(res && res.error) || "桥不可达"}`, false);
  }
}

function render() {
  listEl.innerHTML = "";
  for (const item of captures) {
    const li = document.createElement("li");
    li.className = "capture";

    const meta = document.createElement("div");
    meta.className = "meta";
    const badge = document.createElement("span");
    badge.className = "badge";
    badge.textContent = typeLabel(item.type);
    const time = document.createElement("span");
    time.className = "time";
    time.textContent = fmtTime(item.time);
    const size = document.createElement("span");
    size.className = "size";
    size.textContent = fmtSize(item.size);
    meta.append(badge, time, size);

    const urlEl = document.createElement("div");
    urlEl.className = "url";
    urlEl.textContent = item.url;
    urlEl.title = item.url;

    const btn = document.createElement("button");
    btn.className = "download";
    btn.textContent = "下载";
    btn.addEventListener("click", () => downloadOne(item));

    li.append(meta, urlEl, btn);
    listEl.appendChild(li);
  }
  emptyEl.style.display = captures.length > 0 ? "none" : "block";
  document.getElementById("download-all").disabled = captures.length === 0;
}

async function refreshCaptures() {
  const res = await send({ type: "pf-get-captures" });
  captures = res && Array.isArray(res.captures) ? res.captures : [];
  render();
}

async function refreshStatus() {
  const res = await send({ type: "pf-status" });
  const online = res && res.online;
  statusEl.textContent = online ? `已连接 :${res.port}` : "未连接";
  statusEl.classList.toggle("on", !!online);
  statusEl.classList.toggle("off", !online);
}

async function restorePort() {
  const v = await chrome.storage.local.get("bridgePort");
  if (typeof v.bridgePort === "number") portInput.value = v.bridgePort;
}

document.getElementById("download-all").addEventListener("click", async () => {
  let okCount = 0;
  for (const item of captures) {
    const res = await send({ type: "pf-download", url: item.url });
    if (res && res.ok) okCount++;
  }
  showToast(`已交给 PolyFetch ${okCount}/${captures.length} 项`, okCount > 0);
});

document.getElementById("clear").addEventListener("click", async () => {
  await send({ type: "pf-clear-captures" });
  await refreshCaptures();
});

document.getElementById("save-port").addEventListener("click", async () => {
  const res = await send({ type: "pf-set-port", port: Number(portInput.value) });
  if (res && res.ok) {
    showToast(`已连接 :${res.port}`, true);
  } else {
    showToast((res && res.error) || "未发现 PolyFetch 桥", false);
  }
  await refreshStatus();
});

refreshCaptures();
refreshStatus();
restorePort();
setInterval(refreshStatus, 5000);
