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
}

/** Mirrors engine TaskOptions (camelCase serde wire format). */
interface TaskOptionsDto {
  maxConnections?: number;
  speedLimitBps?: number | null;
  proxy?: string | null;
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

function clampConnections(value: number): number {
  if (!Number.isFinite(value)) return 8;
  return Math.min(64, Math.max(1, Math.round(value)));
}

function defaultConnections(): number {
  const raw = localStorage.getItem(DEFAULT_CONNECTIONS_KEY);
  return clampConnections(raw ? Number(raw) : 8);
}

/* ---------- App ---------- */

function App() {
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
  const [settingsMsg, setSettingsMsg] = useState<string | null>(null);
  // Engine-side concurrency value returned by get_app_config (kept and sent
  // back unchanged on save; the UI does not expose it).
  const engineMaxTasks = useRef<number>(3);
  const tasksRef = useRef<TaskRow[]>([]);
  tasksRef.current = tasks;

  // Dependency-chain proof: frontend -> Rust -> engine (IPC round trip).
  useEffect(() => {
    invoke<string>("app_version")
      .then(setVersion)
      .catch(() => {});
  }, []);

  // Load persisted engine-side settings (global limit / default proxy).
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
      })
      .catch(() => {});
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

  // Remember last save directory.
  useEffect(() => {
    localStorage.setItem(SAVE_DIR_KEY, saveDir);
  }, [saveDir]);

  async function pickDir() {
    const sel = await open({
      directory: true,
      multiple: false,
      title: "选择保存目录",
    });
    if (typeof sel === "string") setSaveDir(sel);
  }

  async function handleStart() {
    setError(null);
    try {
      const options: TaskOptionsDto = {
        maxConnections: clampConnections(Number(setConn)),
      };
      const id = await invoke<string>("create_task", {
        url: url.trim(),
        saveDir: saveDir.trim(),
        options,
      });
      // Initial fill (the first broadcast frame may race with the row render).
      const snap = await invoke<TaskProgress>("query_progress", {
        taskId: id,
      }).catch(() => null);
      setTasks((prev) => [
        ...prev,
        { id, url: url.trim(), name: nameFromUrl(url.trim()), progress: snap },
      ]);
      setUrl("");
    } catch (e) {
      setError(String(e));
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
      };
      await invoke<AppConfigDto>("set_app_config", { config: stored });
      localStorage.setItem(
        DEFAULT_CONNECTIONS_KEY,
        String(clampConnections(Number(setConn))),
      );
      setSettingsMsg("已保存，对新任务生效");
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

  const canStart = /^https?:\/\//i.test(url.trim()) && saveDir.trim().length > 0;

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
            <input
              data-testid="set-proxy"
              className="input"
              type="text"
              placeholder="http://… 或 socks5://…"
              value={setProxy}
              onChange={(e) => setSetProxy(e.target.value)}
            />
          </label>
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
    </main>
  );
}

/* ---------- one task card ---------- */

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

export default App;
