import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { open } from "@tauri-apps/plugin-dialog";
import "./App.css";

/* ---------- types mirroring engine::types (serde wire format) ---------- */

type TaskStatus =
  | "probing"
  | "waiting"
  | "downloading"
  | "paused"
  | "completed"
  | { failed: string }
  | "cancelled";

interface TaskProgress {
  task_id: string;
  total: number | null;
  downloaded: number;
  speed_bps: number;
  status: TaskStatus;
  chunks: unknown[];
}

/** Mirrors src-tauri AppConfig (camelCase serde wire format). */
interface AppConfigDto {
  maxConcurrentTasks: number;
  globalSpeedLimitBps: number | null;
  defaultProxy: string | null;
  mediaYtDlpPath: string | null;
  mediaFfmpegPath: string | null;
  bridgeEnabled: boolean;
  bridgePort: number;
  closeToTray: boolean;
  launchOnStartup: boolean;
  registerProtocol: boolean;
  /** Advanced: app self-update manifest URL; null = disabled. */
  updateManifestUrl: string | null;
  /** INTERNAL (E2E/tests only, not shown in the UI): yt-dlp updater base URL
   * override; null = production GitHub endpoints. Preserved transparently on
   * save so test injections survive GUI saves. */
  updaterBaseUrl?: string | null;
}

/* ---------- updater DTOs (src-tauri/src/updater.rs wire formats) ---------- */

/** Answer of `yt_dlp_current_version` (local probe, no network). */
interface YtDlpToolDto {
  path: string;
  version: string;
}

/** Answer of `check_yt_dlp_update` (latest null = network failure). */
interface YtDlpUpdateStatusDto {
  current: string | null;
  path: string | null;
  latest: string | null;
  updateAvailable: boolean;
  error: string | null;
}

/** Answer of `update_yt_dlp`. */
interface YtDlpUpdateResultDto {
  newVersion: string;
}

/** Answer of `check_app_update`. */
interface AppUpdateStatusDto {
  configured: boolean;
  current: string;
  latest: string | null;
  updateAvailable: boolean;
  downloadUrl: string | null;
  notes: string | null;
  error: string | null;
}

/** Mirrors engine TaskOptions (camelCase serde wire format). */
interface TaskOptionsDto {
  maxConnections?: number;
  speedLimitBps?: number | null;
  proxy?: string | null;
}

/** Answer of `take_pending_protocol_url` (pfdownload:// activation). */
interface PendingProtocolDto {
  url: string;
  suggestedSaveDir: string;
}

/* ---------- media pipeline DTOs (engine/src/media.rs serde wire formats) ----------
 * VideoInfo / VideoFormat mirror the yt-dlp JSON keys verbatim (snake_case,
 * e.g. format_id / webpage_url); VideoProgress / VideoTask are camelCase. */

interface VideoFormatDto {
  format_id: string;
  url: string;
  ext: string;
  vcodec: string | null;
  acodec: string | null;
  height: number | null;
  width: number | null;
  filesize: number | null;
  filesize_approx: number | null;
  tbr: number | null;
  protocol: string;
  http_headers: Record<string, string>;
}

interface VideoInfoDto {
  extractor: string;
  title: string;
  webpage_url: string;
  duration: number | null;
  formats: VideoFormatDto[];
}

/** Serde snake_case wire of engine VideoTaskStatus. */
type VideoTaskStatusDto =
  | "parsing"
  | "merging"
  | "cancelled"
  | { downloading_tracks: { video: TaskStatus; audio: TaskStatus } }
  | { completed: { path: string } }
  | { failed: string };

interface VideoProgressDto {
  videoTaskId: string;
  title: string;
  status: VideoTaskStatusDto;
  videoTrackId: string | null;
  audioTrackId: string | null;
}

interface VideoTaskDto {
  id: string;
  title: string;
  webpage_url: string;
  videoTrackId: string;
  audioTrackId: string;
  tempDir: string;
  outputPath: string;
  keepTemp: boolean;
  status: VideoTaskStatusDto;
}

interface VideoTaskRow {
  /** null while the download_video invoke is still in flight (optimistic row). */
  id: string | null;
  title: string;
  status: VideoTaskStatusDto;
  videoTrackId: string | null;
  audioTrackId: string | null;
  vprog: TaskProgress | null;
  aprog: TaskProgress | null;
  /** Distinct status keys observed for this row, in order. */
  history: string[];
  pending: boolean;
}

interface TaskRow {
  id: string;
  url: string;
  name: string;
  progress: TaskProgress | null;
}

const SAVE_DIR_KEY = "pf-save-dir";
const DEFAULT_CONNECTIONS_KEY = "pf-default-connections";
const MIB = 1024 * 1024;

/* ---------- formatting helpers ---------- */

function statusKey(s: TaskStatus | undefined): string {
  if (!s) return "probing";
  if (typeof s === "string") return s;
  return "failed";
}

const STATUS_LABELS: Record<string, string> = {
  probing: "探测中",
  waiting: "排队中",
  downloading: "下载中",
  paused: "已暂停",
  completed: "已完成",
  failed: "失败",
  cancelled: "已取消",
};

function statusLabel(s: TaskStatus | undefined): string {
  return STATUS_LABELS[statusKey(s)] ?? statusKey(s);
}

function fmtBytes(n: number | null | undefined): string {
  if (n === null || n === undefined) return "?";
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
  if (n < 1024 * 1024 * 1024) return `${(n / (1024 * 1024)).toFixed(2)} MB`;
  return `${(n / (1024 * 1024 * 1024)).toFixed(2)} GB`;
}

function fmtSpeed(bps: number): string {
  return `${(bps / (1024 * 1024)).toFixed(2)} MB/s`;
}

function fmtDuration(d: number | null | undefined): string {
  if (d === null || d === undefined || !Number.isFinite(d) || d <= 0) return "—";
  const total = Math.round(d);
  const m = Math.floor(total / 60);
  const r = total % 60;
  return m > 0 ? `${m}:${String(r).padStart(2, "0")}` : `${r}s`;
}

function nameFromUrl(url: string): string {
  try {
    const u = new URL(url);
    const seg = u.pathname.split("/").filter(Boolean).pop();
    if (seg) return decodeURIComponent(seg);
  } catch {
    /* not a valid absolute URL yet */
  }
  return url;
}

function outputFileName(p: string): string {
  const segs = p.split(/[\\/]/).filter(Boolean);
  return segs.length ? segs[segs.length - 1] : p;
}

function clampConnections(value: number): number {
  if (!Number.isFinite(value)) return 8;
  return Math.min(64, Math.max(1, Math.round(value)));
}

function defaultConnections(): number {
  const raw = localStorage.getItem(DEFAULT_CONNECTIONS_KEY);
  return clampConnections(raw ? Number(raw) : 8);
}

/* ---------- video status helpers (serde wire alignment) ---------- */

function videoStatusKey(s: VideoTaskStatusDto): string {
  if (typeof s === "string") return s;
  if ("downloading_tracks" in s) return "downloading_tracks";
  if ("completed" in s) return "completed";
  return "failed";
}

const VIDEO_STATUS_LABELS: Record<string, string> = {
  parsing: "解析中",
  downloading_tracks: "下载轨道",
  merging: "合并中",
  completed: "已完成",
  failed: "失败",
  cancelled: "已取消",
};

function isVideoTerminal(s: VideoTaskStatusDto): boolean {
  const k = videoStatusKey(s);
  return k === "completed" || k === "failed" || k === "cancelled";
}

/** Track progress percentage (0-100) or null when unknown. */
function trackPct(p: TaskProgress | null | undefined): number | null {
  if (!p || p.total === null || p.total === undefined || p.total <= 0) return null;
  return Math.min(100, Math.floor((p.downloaded / p.total) * 100));
}

/** Badge text of one video task (双轨进度按百分比内联展示). */
function videoStatusLabel(
  s: VideoTaskStatusDto,
  vprog: TaskProgress | null,
  aprog: TaskProgress | null,
): string {
  const k = videoStatusKey(s);
  if (k === "downloading_tracks") {
    const vp = trackPct(vprog);
    const ap = trackPct(aprog);
    return `下载轨道(视频 ${vp === null ? "--" : vp}%·音频 ${ap === null ? "--" : ap}%)`;
  }
  return VIDEO_STATUS_LABELS[k] ?? k;
}

/* ---------- format selection helpers (mirror engine ordering) ---------- */

function isHttpFormat(f: VideoFormatDto): boolean {
  return f.url.startsWith("http");
}

function hasVideoTrack(f: VideoFormatDto): boolean {
  return !!f.vcodec && f.vcodec !== "none";
}

function hasAudioTrack(f: VideoFormatDto): boolean {
  return !!f.acodec && f.acodec !== "none";
}

function fmtSize(f: VideoFormatDto): number | null {
  return f.filesize ?? f.filesize_approx ?? null;
}

/** best_video() order: height ↓ → tbr ↓ → size ↓. */
function cmpVideo(a: VideoFormatDto, b: VideoFormatDto): number {
  const h = (b.height ?? 0) - (a.height ?? 0);
  if (h !== 0) return h;
  const t = Math.floor(b.tbr ?? 0) - Math.floor(a.tbr ?? 0);
  if (t !== 0) return t;
  return (fmtSize(b) ?? 0) - (fmtSize(a) ?? 0);
}

function bestVideoId(info: VideoInfoDto): string | null {
  const pool = info.formats.filter((f) => hasVideoTrack(f) && isHttpFormat(f));
  if (!pool.length) return null;
  // cmpVideo(a, b) < 0 means a ranks before (is better than) b.
  return pool.reduce((best, f) => (cmpVideo(f, best) < 0 ? f : best)).format_id;
}

/** best_audio() order: tbr ↓ → size ↓. */
function bestAudioId(info: VideoInfoDto): string | null {
  const pool = info.formats.filter((f) => hasAudioTrack(f) && isHttpFormat(f));
  if (!pool.length) return null;
  return pool.reduce((best, f) => {
    const t = Math.floor(best.tbr ?? 0) - Math.floor(f.tbr ?? 0);
    if (t !== 0) return t > 0 ? best : f;
    return (fmtSize(best) ?? 0) >= (fmtSize(f) ?? 0) ? best : f;
  }).format_id;
}

/** Map engine ToolMissing errors to a friendly Chinese hint. */
function toolMissingMessage(raw: string): string {
  if (/required tool not found|ToolMissing/i.test(raw)) {
    if (/ffmpeg/i.test(raw)) return "未找到 ffmpeg，请在设置中指定路径或安装";
    return "未找到 yt-dlp，请在设置中指定路径或安装";
  }
  return raw;
}

function formatLabel(f: VideoFormatDto, kind: "video" | "audio"): string {
  const size = fmtSize(f);
  if (kind === "video") {
    return [
      f.height !== null ? `${f.height}p` : "清晰度未知",
      f.vcodec ?? "",
      `.${f.ext}`,
      size !== null ? fmtBytes(size) : "",
    ]
      .filter(Boolean)
      .join(" · ");
  }
  return [
    f.acodec ?? "",
    `.${f.ext}`,
    f.tbr !== null ? `${Math.floor(f.tbr)}kbps` : "",
    size !== null ? fmtBytes(size) : "",
  ]
    .filter(Boolean)
    .join(" · ");
}

/* ---------- App ---------- */

function App() {
  const [activeTab, setActiveTab] = useState<"download" | "video">("download");
  const [url, setUrl] = useState("");
  const [version, setVersion] = useState("");
  const [saveDir, setSaveDir] = useState(
    () => localStorage.getItem(SAVE_DIR_KEY) ?? "",
  );
  const [tasks, setTasks] = useState<TaskRow[]>([]);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState<string[]>([]);
  const [showSettings, setShowSettings] = useState(false);
  const [setConn, setSetConn] = useState(() =>
    String(defaultConnections()),
  );
  const [setSpeed, setSetSpeed] = useState("0");
  const [setProxy, setSetProxy] = useState("");
  const [setYtDlp, setSetYtDlp] = useState("");
  const [setFfmpeg, setSetFfmpeg] = useState("");
  const [setBridge, setSetBridge] = useState(true);
  const [setBridgePort, setSetBridgePort] = useState("17610");
  // System-integration toggles (close behavior / autostart / protocol class).
  const [setCloseToTray, setSetCloseToTray] = useState(true);
  const [setLaunchOnStartup, setSetLaunchOnStartup] = useState(false);
  const [setRegisterProtocol, setSetRegisterProtocol] = useState(false);
  const [settingsMsg, setSettingsMsg] = useState<string | null>(null);
  // Engine-side concurrency value returned by get_app_config (kept and sent
  // back unchanged on save; the UI does not expose it).
  const engineMaxTasks = useRef<number>(3);
  // Internal updater base URL override (E2E/tests injection only; the UI does
  // not expose it) — kept and sent back unchanged on save.
  const updaterBaseRef = useRef<string | null>(null);
  /* ----- updater section state (「更新」) ----- */
  const [updYtdlpVer, setUpdYtdlpVer] = useState("");
  const [updYtdlpBusy, setUpdYtdlpBusy] = useState(false);
  const [updYtdlpUpdating, setUpdYtdlpUpdating] = useState(false);
  const [updYtdlpMsg, setUpdYtdlpMsg] = useState<string | null>(null);
  const [updYtdlpLatest, setUpdYtdlpLatest] = useState<string | null>(null);
  const [setUpdManifest, setSetUpdManifest] = useState("");
  const [updAppBusy, setUpdAppBusy] = useState(false);
  const [updAppMsg, setUpdAppMsg] = useState<string | null>(null);
  const [updAppUrl, setUpdAppUrl] = useState<string | null>(null);
  const tasksRef = useRef<TaskRow[]>([]);
  tasksRef.current = tasks;

  /* ----- video tab state ----- */
  const [vUrl, setVUrl] = useState("");
  const [vParsing, setVParsing] = useState(false);
  const [vInfo, setVInfo] = useState<VideoInfoDto | null>(null);
  const [vError, setVError] = useState<string | null>(null);
  const [selVideo, setSelVideo] = useState<string | null>(null);
  const [selAudio, setSelAudio] = useState<string | null>(null);
  const [vBusy, setVBusy] = useState(false);
  const [videoTasks, setVideoTasks] = useState<VideoTaskRow[]>([]);

  // Dependency-chain proof: frontend -> Rust -> engine (IPC round trip).
  useEffect(() => {
    invoke<string>("app_version")
      .then(setVersion)
      .catch(() => {});
  }, []);

  // Bridge-created tasks (browser extension → localhost bridge → engine):
  // the GUI never invoked create_task for them, so the `bridge-task` event
  // appends the row here; byte progress then rides the normal task-progress
  // stream (same as GUI-created tasks).
  useEffect(() => {
    type BridgeTaskPayload = { taskId: string; url: string };
    const p = listen<BridgeTaskPayload>("bridge-task", (e) => {
      const { taskId, url } = e.payload;
      setTasks((prev) => {
        if (prev.some((t) => t.id === taskId)) return prev;
        return [
          ...prev,
          { id: taskId, url, name: nameFromUrl(url), progress: null },
        ];
      });
      invoke<TaskProgress>("query_progress", { taskId })
        .then((snap) =>
          setTasks((prev) =>
            prev.map((t) => (t.id === taskId ? { ...t, progress: snap } : t)),
          ),
        )
        .catch(() => {});
    });
    return () => {
      p.then((unlisten) => unlisten());
    };
  }, []);

  // Load persisted engine-side settings (global limit / default proxy / tool paths).
  useEffect(() => {
    invoke<AppConfigDto>("get_app_config")
      .then((c) => {
        engineMaxTasks.current = c.maxConcurrentTasks;
        setSetSpeed(
          c.globalSpeedLimitBps && c.globalSpeedLimitBps > 0
            ? String(c.globalSpeedLimitBps / MIB)
            : "0",
        );
        setSetProxy(c.defaultProxy ?? "");
        setSetYtDlp(c.mediaYtDlpPath ?? "");
        setSetFfmpeg(c.mediaFfmpegPath ?? "");
        setSetBridge(c.bridgeEnabled);
        setSetBridgePort(String(c.bridgePort || 17610));
        setSetCloseToTray(c.closeToTray);
        setSetLaunchOnStartup(c.launchOnStartup);
        setSetRegisterProtocol(c.registerProtocol);
        setSetUpdManifest(c.updateManifestUrl ?? "");
        updaterBaseRef.current = c.updaterBaseUrl ?? null;
      })
      .catch(() => {});
  }, []);

  // pfdownload:// activation (fresh instance): pull the URL the Rust side
  // decoded from the command line and start the download with the remembered
  // save dir; when this webview's localStorage is empty (first ever launch
  // via the protocol) fall back to the Rust-suggested dir (Downloads).
  useEffect(() => {
    invoke<PendingProtocolDto | null>("take_pending_protocol_url")
      .then((pending) => {
        if (!pending?.url) return;
        const dir = (saveDir || pending.suggestedSaveDir).trim();
        startTask(pending.url, dir);
      })
      .catch(() => {});
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  // Live progress stream: one event carries every task's frames (frame has task_id).
  useEffect(() => {
    const p = listen<TaskProgress>("task-progress", (e) => {
      const frame = e.payload;
      setTasks((prev) =>
        prev.map((t) =>
          t.id === frame.task_id ? { ...t, progress: frame } : t,
        ),
      );
    });
    return () => {
      p.then((unlisten) => unlisten());
    };
  }, []);

  // Video task status stream: frames drive the video task panel badges.
  useEffect(() => {
    const p = listen<VideoProgressDto>("video-progress", (e) => {
      const f = e.payload;
      setVideoTasks((prev) =>
        prev.map((t) => {
          if (t.id !== f.videoTaskId) return t;
          const k = videoStatusKey(f.status);
          const history = t.history.includes(k)
            ? t.history
            : [...t.history, k];
          return {
            ...t,
            title: f.title || t.title,
            status: f.status,
            videoTrackId: f.videoTrackId ?? t.videoTrackId,
            audioTrackId: f.audioTrackId ?? t.audioTrackId,
            history,
          };
        }),
      );
    });
    return () => {
      p.then((unlisten) => unlisten());
    };
  }, []);

  // Dual-track byte progress: track ids arrive on video frames, the byte
  // progress rides the existing task-progress channel. Merging / terminal
  // rows stop consuming track frames (the tracks are finished by then).
  useEffect(() => {
    const p = listen<TaskProgress>("task-progress", (e) => {
      const frame = e.payload;
      setVideoTasks((prev) =>
        prev.map((t) => {
          if (
            t.pending ||
            isVideoTerminal(t.status) ||
            videoStatusKey(t.status) === "merging"
          ) {
            return t;
          }
          if (t.videoTrackId && frame.task_id === t.videoTrackId) {
            return { ...t, vprog: frame };
          }
          if (t.audioTrackId && frame.task_id === t.audioTrackId) {
            return { ...t, aprog: frame };
          }
          return t;
        }),
      );
    });
    return () => {
      p.then((unlisten) => unlisten());
    };
  }, []);

  // Remember last save directory.
  useEffect(() => {
    localStorage.setItem(SAVE_DIR_KEY, saveDir);
  }, [saveDir]);

  // Refresh the local yt-dlp version display each time the settings panel
  // opens (and after a successful self-update). Local probe only, no network.
  useEffect(() => {
    if (!showSettings) return;
    invoke<YtDlpToolDto>("yt_dlp_current_version")
      .then((t) => setUpdYtdlpVer(t.version || "未知"))
      .catch(() => setUpdYtdlpVer("未找到 yt-dlp"));
  }, [showSettings]);

  async function pickDir() {
    const sel = await open({
      directory: true,
      multiple: false,
      title: "选择保存目录",
    });
    if (typeof sel === "string") setSaveDir(sel);
  }

  /** Shared task-creation path: GUI 开始下载 button and pfdownload:// activation. */
  async function startTask(taskUrl: string, dir: string) {
    setError(null);
    try {
      const options: TaskOptionsDto = {
        maxConnections: clampConnections(Number(setConn)),
      };
      const id = await invoke<string>("create_task", {
        url: taskUrl,
        saveDir: dir,
        options,
      });
      // Initial fill (the first broadcast frame may race with the row render).
      const snap = await invoke<TaskProgress>("query_progress", {
        taskId: id,
      }).catch(() => null);
      setTasks((prev) => [
        ...prev,
        { id, url: taskUrl, name: nameFromUrl(taskUrl), progress: snap },
      ]);
    } catch (e) {
      setError(String(e));
    }
  }

  async function handleStart() {
    const taskUrl = url.trim();
    if (!taskUrl) return;
    await startTask(taskUrl, saveDir.trim());
    setUrl("");
  }

  /** One-click system proxy detection (WinINET, read-only IPC). On a hit the
   * proxy input is pre-filled; the user still presses 保存设置 to apply. */
  async function detectSystemProxy() {
    setError(null);
    setSettingsMsg(null);
    try {
      const r = await invoke<{ enabled: boolean; proxy: string | null }>(
        "get_system_proxy",
      );
      if (r.proxy) {
        setSetProxy(r.proxy);
        setSettingsMsg("已检测到系统代理，点保存生效");
      } else {
        setSettingsMsg("未检测到系统代理");
      }
    } catch (e) {
      setError(`检测系统代理失败: ${String(e)}`);
    }
  }

  async function saveSettings() {
    setError(null);
    setSettingsMsg(null);
    try {
      const speed = Number(setSpeed);
      const stored: AppConfigDto = {
        maxConcurrentTasks: engineMaxTasks.current,
        globalSpeedLimitBps:
          Number.isFinite(speed) && speed > 0
            ? Math.round(speed * MIB)
            : null,
        defaultProxy: setProxy.trim() ? setProxy.trim() : null,
        mediaYtDlpPath: setYtDlp.trim() ? setYtDlp.trim() : null,
        mediaFfmpegPath: setFfmpeg.trim() ? setFfmpeg.trim() : null,
        bridgeEnabled: setBridge,
        bridgePort: Number.isFinite(Number(setBridgePort)) && Number(setBridgePort) > 0
          ? Math.floor(Number(setBridgePort))
          : 0,
        closeToTray: setCloseToTray,
        launchOnStartup: setLaunchOnStartup,
        registerProtocol: setRegisterProtocol,
        updateManifestUrl: setUpdManifest.trim() ? setUpdManifest.trim() : null,
        updaterBaseUrl: updaterBaseRef.current ?? null,
      };
      await invoke<AppConfigDto>("set_app_config", { config: stored });
      localStorage.setItem(
        DEFAULT_CONNECTIONS_KEY,
        String(clampConnections(Number(setConn))),
      );
      setSettingsMsg("已保存，对新任务生效（工具路径对下次解析/下载生效）");
    } catch (e) {
      setError(`设置保存失败: ${String(e)}`);
    }
  }

  function runOp(op: "pause_task" | "resume_task" | "cancel_task", id: string) {
    setError(null);
    setBusy((b) => [...b, id]);
    invoke<void>(op, { taskId: id })
      .catch((e) => setError(`${op}: ${String(e)}`))
      .finally(() => setBusy((b) => b.filter((x) => x !== id)));
  }

  /* ----- video tab handlers ----- */

  async function handleVideoParse() {
    setVError(null);
    setVParsing(true);
    setVInfo(null);
    setSelVideo(null);
    setSelAudio(null);
    try {
      const info = await invoke<VideoInfoDto>("parse_video", {
        url: vUrl.trim(),
      });
      setVInfo(info);
      setSelVideo(bestVideoId(info));
      setSelAudio(bestAudioId(info));
    } catch (e) {
      setVError(toolMissingMessage(String(e)));
    } finally {
      setVParsing(false);
    }
  }

  async function handleVideoStart() {
    if (!vInfo || !saveDir.trim() || vBusy) return;
    setVError(null);
    setVBusy(true);
    // Optimistic row: the engine re-parses inside download_video, so the
    // row shows 解析中 until the invoke returns the real video task.
    setVideoTasks((prev) => [
      ...prev,
      {
        id: null,
        title: vInfo.title,
        status: "parsing",
        videoTrackId: null,
        audioTrackId: null,
        vprog: null,
        aprog: null,
        history: ["parsing"],
        pending: true,
      },
    ]);
    try {
      const options: TaskOptionsDto = {
        maxConnections: clampConnections(Number(setConn)),
      };
      const task = await invoke<VideoTaskDto>("download_video", {
        url: vUrl.trim(),
        saveDir: saveDir.trim(),
        options,
        videoFormatId: selVideo,
        audioFormatId: selAudio,
        keepTemp: false,
      });
      const k = videoStatusKey(task.status);
      setVideoTasks((prev) =>
        prev.map((t) =>
          t.pending
            ? {
                id: task.id,
                title: task.title || t.title,
                status: task.status,
                videoTrackId: task.videoTrackId,
                audioTrackId: task.audioTrackId,
                vprog: null,
                aprog: null,
                history: t.history.includes(k)
                  ? t.history
                  : [...t.history, k],
                pending: false,
              }
            : t,
        ),
      );
      // Initial track fill (mirrors the plain-task initial fill).
      for (const tid of [task.videoTrackId, task.audioTrackId]) {
        invoke<TaskProgress>("query_progress", { taskId: tid })
          .then((snap) => {
            setVideoTasks((prev) =>
              prev.map((t) => {
                if (
                  t.id !== task.id ||
                  t.pending ||
                  isVideoTerminal(t.status) ||
                  videoStatusKey(t.status) === "merging"
                ) {
                  return t;
                }
                return tid === task.videoTrackId
                  ? { ...t, vprog: snap }
                  : { ...t, aprog: snap };
              }),
            );
          })
          .catch(() => {});
      }
    } catch (e) {
      setVideoTasks((prev) => prev.filter((t) => !t.pending));
      setVError(toolMissingMessage(String(e)));
    } finally {
      setVBusy(false);
    }
  }

  function runVideoCancel(id: string) {
    setVError(null);
    invoke<void>("cancel_video", { videoTaskId: id }).catch((e) =>
      setVError(`cancel_video: ${String(e)}`),
    );
  }

  /* ----- updater handlers (「更新」分区，docs/UPDATER.md) ----- */

  async function handleYtdlpCheck() {
    setUpdYtdlpBusy(true);
    setUpdYtdlpMsg(null);
    setUpdYtdlpLatest(null);
    try {
      const s = await invoke<YtDlpUpdateStatusDto>("check_yt_dlp_update");
      if (s.error) {
        // 温和失败：网络不可达/限流只是提示，不是错误弹窗
        setUpdYtdlpMsg(`检查失败：${s.error}`);
      } else if (s.updateAvailable && s.latest) {
        setUpdYtdlpLatest(s.latest);
        setUpdYtdlpMsg(`发现新版本 ${s.latest}（当前 ${s.current ?? "?"}）`);
      } else {
        setUpdYtdlpMsg(`已是最新（${s.current ?? s.latest ?? "?"}）`);
      }
    } catch (e) {
      setUpdYtdlpMsg(`检查失败：${String(e)}`);
    } finally {
      setUpdYtdlpBusy(false);
    }
  }

  async function handleYtdlpUpdate() {
    if (!updYtdlpLatest || updYtdlpUpdating) return;
    setUpdYtdlpUpdating(true);
    setUpdYtdlpMsg("正在下载并校验更新（sha256）…");
    try {
      const r = await invoke<YtDlpUpdateResultDto>("update_yt_dlp");
      setUpdYtdlpMsg(`更新完成，当前版本 ${r.newVersion}`);
      // 刷新本地版本显示（工具缓存已在 Rust 侧清除，这里重新探测）
      const cur = await invoke<YtDlpToolDto>("yt_dlp_current_version").catch(
        () => null,
      );
      if (cur) setUpdYtdlpVer(cur.version || "未知");
    } catch (e) {
      setUpdYtdlpMsg(`更新失败：${String(e)}`);
    } finally {
      setUpdYtdlpUpdating(false);
      setUpdYtdlpLatest(null);
    }
  }

  async function handleAppCheck() {
    setUpdAppBusy(true);
    setUpdAppMsg(null);
    setUpdAppUrl(null);
    try {
      const s = await invoke<AppUpdateStatusDto>("check_app_update");
      if (!s.configured) {
        setUpdAppMsg("未配置更新清单地址（在下方填入 manifest URL 并保存后可检查）");
      } else if (s.error) {
        setUpdAppMsg(`检查失败：${s.error}`);
      } else if (s.updateAvailable && s.latest) {
        setUpdAppMsg(`新版本 v${s.latest} 可用（当前 v${s.current}）`);
        setUpdAppUrl(s.downloadUrl);
      } else {
        setUpdAppMsg(`已是最新（v${s.current}）`);
      }
    } catch (e) {
      setUpdAppMsg(`检查失败：${String(e)}`);
    } finally {
      setUpdAppBusy(false);
    }
  }

  function openAppDownloadPage() {
    if (!updAppUrl) return;
    invoke<void>("open_app_update_url", { url: updAppUrl }).catch((e) =>
      setUpdAppMsg(`打开下载页失败：${String(e)}`),
    );
  }

  const canStart = /^https?:\/\//i.test(url.trim()) && saveDir.trim().length > 0;
  const canParse = /^https?:\/\//i.test(vUrl.trim()) && !vParsing;
  const canVideoStart =
    !!vInfo && saveDir.trim().length > 0 && !vBusy && !vParsing;

  // Format pools: engine filter (has track + direct http url), video sorted
  // by height descending, capped at 20 entries per group.
  const videoFormats = (
    vInfo
      ? vInfo.formats.filter((f) => hasVideoTrack(f) && isHttpFormat(f))
      : []
  )
    .slice()
    .sort((a, b) => cmpVideo(a, b))
    .slice(0, 20);
  const audioFormats = (
    vInfo
      ? vInfo.formats.filter((f) => hasAudioTrack(f) && isHttpFormat(f))
      : []
  )
    .slice()
    .sort((a, b) => Math.floor(b.tbr ?? 0) - Math.floor(a.tbr ?? 0))
    .slice(0, 20);

  return (
    <main className="container">
      <header className="header">
        <div className="header-row">
          <div>
            <h1>PolyFetch</h1>
            <p className="subtitle" data-testid="app-version">
              {version || "多线程断点续传下载器"}
            </p>
          </div>
          <button
            data-testid="settings-toggle"
            className="btn small"
            onClick={() => setShowSettings((s) => !s)}
          >
            {showSettings ? "收起设置" : "下载设置"}
          </button>
        </div>
      </header>

      {showSettings && (
        <section className="settings" data-testid="settings-panel">
          <label className="field">
            <span>默认线程数（1-64）</span>
            <input
              data-testid="set-conn"
              className="input"
              type="number"
              min={1}
              max={64}
              value={setConn}
              onChange={(e) => setSetConn(e.target.value)}
            />
          </label>
          <label className="field">
            <span>全局限速（MB/s，0=不限）</span>
            <input
              data-testid="set-speed"
              className="input"
              type="number"
              min={0}
              step={0.5}
              value={setSpeed}
              onChange={(e) => setSetSpeed(e.target.value)}
            />
          </label>
          <label className="field">
            <span>代理地址（空=直连）</span>
            <div className="proxy-row">
              <input
                data-testid="set-proxy"
                className="input"
                type="text"
                placeholder="http://… 或 socks5://…"
                value={setProxy}
                onChange={(e) => setSetProxy(e.target.value)}
              />
              <button
                data-testid="btn-detect-proxy"
                className="btn"
                onClick={detectSystemProxy}
              >
                检测系统代理
              </button>
            </div>
          </label>
          <p className="settings-heading">工具路径（高级）</p>
          <label className="field">
            <span>yt-dlp 路径（空=自动发现）</span>
            <input
              data-testid="set-ytdlp"
              className="input"
              type="text"
              placeholder="C:\…\yt-dlp.exe"
              value={setYtDlp}
              onChange={(e) => setSetYtDlp(e.target.value)}
            />
          </label>
          <label className="field">
            <span>ffmpeg 路径（空=自动发现）</span>
            <input
              data-testid="set-ffmpeg"
              className="input"
              type="text"
              placeholder="C:\…\bin\ffmpeg.exe"
              value={setFfmpeg}
              onChange={(e) => setSetFfmpeg(e.target.value)}
            />
          </label>
          <p className="settings-heading">浏览器桥（扩展接管下载）</p>
          <label className="field checkbox">
            <input
              data-testid="set-bridge"
              type="checkbox"
              checked={setBridge}
              onChange={(e) => setSetBridge(e.target.checked)}
            />
            <span>启用本地桥服务（127.0.0.1，供浏览器扩展接管下载）</span>
          </label>
          <label className="field">
            <span>桥端口（默认 17610；被占用时自动递增重试）</span>
            <input
              data-testid="set-bridge-port"
              className="input"
              type="number"
              min={0}
              max={65535}
              value={setBridgePort}
              onChange={(e) => setSetBridgePort(e.target.value)}
            />
          </label>
          <p className="settings-heading">系统集成</p>
          <label className="field checkbox">
            <input
              data-testid="set-close-to-tray"
              type="checkbox"
              checked={setCloseToTray}
              onChange={(e) => setSetCloseToTray(e.target.checked)}
            />
            <span>关闭时最小化到托盘（关闭按钮隐藏窗口，托盘「退出」才真正退出）</span>
          </label>
          <label className="field checkbox">
            <input
              data-testid="set-launch-on-startup"
              type="checkbox"
              checked={setLaunchOnStartup}
              onChange={(e) => setSetLaunchOnStartup(e.target.checked)}
            />
            <span>开机自启动（写入当前用户注册表 Run 项，以托盘方式启动）</span>
          </label>
          <label className="field checkbox">
            <input
              data-testid="set-register-protocol"
              type="checkbox"
              checked={setRegisterProtocol}
              onChange={(e) => setSetRegisterProtocol(e.target.checked)}
            />
            <span>注册 pfdownload:// 协议（浏览器/网页可唤起 PolyFetch 下载）</span>
          </label>
          <p className="settings-heading">更新</p>
          <label className="field">
            <span>yt-dlp 当前版本</span>
            <div className="upd-row">
              <span className="upd-version" data-testid="upd-ytdlp-version">
                {updYtdlpVer || "检测中…"}
              </span>
              <button
                data-testid="upd-ytdlp-check"
                className="btn small"
                disabled={updYtdlpBusy || updYtdlpUpdating}
                onClick={handleYtdlpCheck}
              >
                {updYtdlpBusy ? "检查中…" : "检查更新"}
              </button>
            </div>
          </label>
          {updYtdlpMsg && (
            <p className="saved" data-testid="upd-ytdlp-msg">
              {updYtdlpMsg}
            </p>
          )}
          {updYtdlpUpdating && (
            <p className="saved" data-testid="upd-ytdlp-status">
              正在下载并校验更新（sha256）…请勿关闭应用
            </p>
          )}
          {updYtdlpLatest && !updYtdlpUpdating && (
            <div className="settings-actions">
              <button
                data-testid="upd-ytdlp-update"
                className="btn primary"
                onClick={handleYtdlpUpdate}
              >
                立即更新
              </button>
            </div>
          )}
          <label className="field">
            <span>应用更新清单地址（高级，空=禁用；JSON {`{version, notes?, url?, sha256?}`}）</span>
            <input
              data-testid="upd-manifest-url"
              className="input"
              type="text"
              placeholder="https://example.com/polyfetch-manifest.json"
              value={setUpdManifest}
              onChange={(e) => setSetUpdManifest(e.target.value)}
            />
          </label>
          <div className="upd-row">
            <button
              data-testid="upd-app-check"
              className="btn small"
              disabled={updAppBusy}
              onClick={handleAppCheck}
            >
              {updAppBusy ? "检查中…" : "检查应用更新"}
            </button>
            {updAppUrl && (
              <button
                data-testid="upd-app-open"
                className="btn small"
                onClick={openAppDownloadPage}
              >
                打开下载页
              </button>
            )}
          </div>
          {updAppMsg && (
            <p className="saved" data-testid="upd-app-msg">
              {updAppMsg}
            </p>
          )}
          <div className="settings-actions">
            <button
              data-testid="btn-save-settings"
              className="btn primary"
              onClick={saveSettings}
            >
              保存设置
            </button>
            {settingsMsg && (
              <span className="saved" data-testid="settings-saved">
                {settingsMsg}
              </span>
            )}
          </div>
        </section>
      )}

      <nav className="tabs" data-testid="mode-tabs">
        <button
          data-testid="tab-download"
          className={activeTab === "download" ? "tab active" : "tab"}
          onClick={() => setActiveTab("download")}
        >
          普通下载
        </button>
        <button
          data-testid="tab-video"
          className={activeTab === "video" ? "tab active" : "tab"}
          onClick={() => setActiveTab("video")}
        >
          视频解析
        </button>
      </nav>

      {activeTab === "download" && (
        <>
          <section className="new-task">
            <input
              data-testid="url-input"
              className="input url"
              placeholder="下载链接（http/https）"
              value={url}
              onChange={(e) => setUrl(e.target.value)}
            />
            <div className="dir-row">
              <input
                data-testid="dir-input"
                className="input dir"
                placeholder="保存目录"
                value={saveDir}
                onChange={(e) => setSaveDir(e.target.value)}
              />
              <button data-testid="btn-pick-dir" className="btn" onClick={pickDir}>
                选择目录
              </button>
            </div>
            <button
              data-testid="btn-start"
              className="btn primary"
              disabled={!canStart}
              onClick={handleStart}
            >
              开始下载
            </button>
            {error && (
              <p className="error" data-testid="error-line">
                {error}
              </p>
            )}
          </section>

          <section className="task-list" data-testid="task-list">
            {tasks.length === 0 ? (
              <p className="empty">暂无任务，输入链接开始下载。</p>
            ) : (
              tasks.map((t, i) => (
                <TaskCard
                  key={t.id}
                  index={i}
                  task={t}
                  busy={busy.includes(t.id)}
                  onPause={() => runOp("pause_task", t.id)}
                  onResume={() => runOp("resume_task", t.id)}
                  onCancel={() => runOp("cancel_task", t.id)}
                />
              ))
            )}
          </section>
        </>
      )}

      {activeTab === "video" && (
        <>
          <section className="new-task" data-testid="video-panel">
            <input
              data-testid="video-url-input"
              className="input url"
              placeholder="视频页面链接（http/https）"
              value={vUrl}
              onChange={(e) => setVUrl(e.target.value)}
            />
            <div className="dir-row">
              <input
                data-testid="video-dir-input"
                className="input dir"
                placeholder="保存目录"
                value={saveDir}
                onChange={(e) => setSaveDir(e.target.value)}
              />
              <button
                data-testid="video-pick-dir"
                className="btn"
                onClick={pickDir}
              >
                选择目录
              </button>
            </div>
            <button
              data-testid="video-parse-btn"
              className="btn primary"
              disabled={!canParse}
              onClick={handleVideoParse}
            >
              {vParsing ? "解析中…" : "解析"}
            </button>
            {vParsing && (
              <p className="parsing-hint" data-testid="video-parsing">
                正在调用 yt-dlp 解析视频信息…
              </p>
            )}
            {vError && (
              <p className="error" data-testid="video-error">
                {vError}
              </p>
            )}
            {vInfo && (
              <div className="video-result" data-testid="video-info">
                <div className="video-head">
                  <span className="video-title" data-testid="video-title">
                    {vInfo.title}
                  </span>
                  <span className="video-sub">
                    <span data-testid="video-duration">
                      时长 {fmtDuration(vInfo.duration)}
                    </span>
                    <span data-testid="video-site">
                      站点 {vInfo.extractor || vInfo.webpage_url}
                    </span>
                  </span>
                </div>

                <div className="fmt-group">
                  <p className="fmt-title">视频轨（单选，默认最高清晰度）</p>
                  {videoFormats.length === 0 && (
                    <p className="parsing-hint">没有可下载的视频轨</p>
                  )}
                  {videoFormats.map((f, i) => (
                    <div
                      key={f.format_id}
                      data-testid={`video-format-video-${i}`}
                      data-fid={f.format_id}
                      data-height={f.height ?? ""}
                      data-selected={selVideo === f.format_id ? "1" : "0"}
                      className={
                        selVideo === f.format_id
                          ? "fmt-row selected"
                          : "fmt-row"
                      }
                      onClick={() => setSelVideo(f.format_id)}
                    >
                      {formatLabel(f, "video")}
                    </div>
                  ))}
                </div>

                <div className="fmt-group">
                  <p className="fmt-title">音频轨（单选，默认最高音质）</p>
                  {audioFormats.length === 0 && (
                    <p className="parsing-hint">没有可下载的音频轨</p>
                  )}
                  {audioFormats.map((f, i) => (
                    <div
                      key={f.format_id}
                      data-testid={`video-format-audio-${i}`}
                      data-fid={f.format_id}
                      data-selected={selAudio === f.format_id ? "1" : "0"}
                      className={
                        selAudio === f.format_id
                          ? "fmt-row selected"
                          : "fmt-row"
                      }
                      onClick={() => setSelAudio(f.format_id)}
                    >
                      {formatLabel(f, "audio")}
                    </div>
                  ))}
                </div>

                <button
                  data-testid="video-start-btn"
                  className="btn primary"
                  disabled={!canVideoStart}
                  onClick={handleVideoStart}
                >
                  开始下载
                </button>
              </div>
            )}
          </section>

          <section className="task-list" data-testid="video-task-list">
            {videoTasks.length === 0 ? (
              <p className="empty">暂无视频任务，解析后点击开始下载。</p>
            ) : (
              videoTasks.map((t, i) => (
                <VideoTaskCard
                  key={t.pending ? `pending-${i}` : (t.id ?? `row-${i}`)}
                  row={t}
                  onCancel={() => t.id && runVideoCancel(t.id)}
                />
              ))
            )}
          </section>
        </>
      )}
    </main>
  );
}

/* ---------- one task card (plain download tab) ---------- */

function TaskCard(props: {
  index: number;
  task: TaskRow;
  busy: boolean;
  onPause: () => void;
  onResume: () => void;
  onCancel: () => void;
}) {
  const { task, busy } = props;
  const p = task.progress;
  const key = statusKey(p?.status);
  const total = p?.total ?? null;
  const downloaded = p?.downloaded ?? 0;
  const pct =
    total && total > 0 ? Math.min(100, (downloaded / total) * 100) : null;

  return (
    <div className="task" data-testid="task-row" data-state={key}>
      <div className="task-head">
        <span
          className="task-name"
          data-testid="task-name"
          title={task.url}
        >
          {task.name}
        </span>
        <span
          className={`badge badge-${key}`}
          data-testid="task-status"
          data-state={key}
          title={p?.status && typeof p.status === "object" ? p.status.failed : ""}
        >
          {statusLabel(p?.status)}
        </span>
      </div>

      <div
        className={`bar ${pct === null ? "indeterminate" : ""}`}
        data-testid="task-bar"
        data-progress={pct === null ? "-1" : pct.toFixed(1)}
      >
        <div
          className="bar-fill"
          style={{ width: pct === null ? "30%" : `${pct}%` }}
        />
      </div>

      <div className="task-meta">
        <span data-testid="task-bytes">
          已下载 {fmtBytes(downloaded)}
          {total !== null ? ` / ${fmtBytes(total)}` : ""}
        </span>
        <span data-testid="task-speed">
          {key === "downloading" ? fmtSpeed(p?.speed_bps ?? 0) : "\u00a0"}
        </span>
      </div>

      <div className="task-actions">
        {(key === "downloading" || key === "probing") && (
          <button
            data-testid="btn-pause"
            className="btn small"
            disabled={busy}
            onClick={props.onPause}
          >
            暂停
          </button>
        )}
        {(key === "paused" || key === "failed") && (
          <button
            data-testid="btn-resume"
            className="btn small"
            disabled={busy}
            onClick={props.onResume}
          >
            {key === "failed" ? "重试" : "恢复"}
          </button>
        )}
        {(key === "downloading" ||
          key === "probing" ||
          key === "paused" ||
          key === "failed" ||
          key === "waiting") && (
          <button
            data-testid="btn-cancel"
            className="btn small danger"
            disabled={busy}
            onClick={props.onCancel}
          >
            取消
          </button>
        )}
        {key === "completed" && (
          <span className="done-hint" data-testid="done-hint">
            文件已保存
          </span>
        )}
      </div>
    </div>
  );
}

/* ---------- one video task card ---------- */

function VideoTaskCard(props: {
  row: VideoTaskRow;
  onCancel: () => void;
}) {
  const { row } = props;
  const key = videoStatusKey(row.status);
  const terminal = isVideoTerminal(row.status);
  const merging = key === "merging";
  const completedPath =
    typeof row.status === "object" && "completed" in row.status
      ? row.status.completed.path
      : null;
  const failedMsg =
    typeof row.status === "object" && "failed" in row.status
      ? row.status.failed
      : "";

  return (
    <div
      className="task"
      data-testid="video-row"
      data-state={key}
      data-history={row.history.join(">")}
    >
      <div className="task-head">
        <span
          className="task-name"
          data-testid="video-row-title"
          title={row.title}
        >
          {row.title}
        </span>
        <span
          className={`badge badge-${key}`}
          data-testid="video-status"
          data-state={key}
          title={failedMsg}
        >
          {videoStatusLabel(row.status, row.vprog, row.aprog)}
        </span>
      </div>

      <div className="task-meta">
        <span className="video-id" data-testid="video-task-id">
          {row.pending ? "任务创建中…" : row.id}
        </span>
        {completedPath !== null && (
          <span className="done-hint" data-testid="video-output">
            输出文件 {outputFileName(completedPath)}
          </span>
        )}
      </div>

      {!terminal && !merging && (
        <div className="task-actions">
          <button
            data-testid="btn-cancel-video"
            className="btn small danger"
            onClick={props.onCancel}
          >
            取消
          </button>
        </div>
      )}
    </div>
  );
}

export default App;
