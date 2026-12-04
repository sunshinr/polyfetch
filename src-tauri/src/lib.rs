// Tauri IPC layer over the download engine (see docs/ARCHITECTURE.md §1/§3).
//
// Commands: app_version / create_task / pause_task / resume_task /
// cancel_task / query_progress / get_app_config / set_app_config.
// Progress frames produced by the engine's broadcast channel are forwarded to
// the webview as `task-progress` events.

use engine::media::{VideoInfo, VideoTask, VideoTaskStatus};
use engine::{EngineConfig, EngineHandle, TaskId, TaskOptions, TaskProgress};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter, Manager, State};

mod bridge;

/// Shared application state: one engine handle serves every task, plus the
/// persisted app configuration (mirror of the engine's `EngineConfig`) and
/// the optional browser-extension bridge runtime.
pub struct AppState {
    pub engine: Arc<EngineHandle>,
    pub config: Mutex<AppConfig>,
    /// JSON file backing `AppConfig`; empty when the platform config dir is
    /// unavailable (config then lives in memory only).
    pub config_path: Option<PathBuf>,
    /// Live bridge server (browser extension); `None` when disabled or the
    /// startup spawn failed. Shutdown + rebind happens on config change.
    pub bridge: Mutex<Option<bridge::BridgeHandle>>,
    /// `%APPDATA%/com.polyfetch.app/bridge.json` handshake file path.
    pub bridge_handshake_path: Option<PathBuf>,
    /// Where bridge downloads land (Downloads dir, env-overridable).
    pub bridge_save_dir: PathBuf,
}

/// Frontend-facing application settings (camelCase on the wire).
///
/// Storage choice: a plain JSON file in the OS config dir
/// (`%APPDATA%/com.polyfetch.app/config.json`), read once at startup into
/// `AppState` and re-written atomically-ish on save. Chosen over
/// localStorage because these three values must reach the **Rust** engine
/// before any task is created (global rate limit / concurrency gate / default
/// proxy are enforced engine-side; the per-task default thread count is a
/// pure frontend preference and stays in localStorage).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AppConfig {
    /// Engine `max_concurrent_tasks` (≥ 1).
    pub max_concurrent_tasks: usize,
    /// Engine-wide speed limit in bytes/s; `None`/0 = unlimited.
    pub global_speed_limit_bps: Option<u64>,
    /// Default proxy for new tasks; `None`/"" = direct connection.
    pub default_proxy: Option<String>,
    /// Explicit yt-dlp executable path for the media pipeline; `None`/"" =
    /// auto-discover (`PATH` → standard WinGet locations). A configured path
    /// that does not exist is rejected on save (no silent fallback).
    pub media_yt_dlp_path: Option<String>,
    /// Explicit ffmpeg executable path for the media pipeline. Same rules as
    /// `media_yt_dlp_path`.
    pub media_ffmpeg_path: Option<String>,
    /// Browser-extension bridge service toggle (localhost HTTP, default on).
    pub bridge_enabled: bool,
    /// Bridge listen port (first attempt; occupied ports increment up to
    /// 10 tries and the winning port is written to the handshake file).
    pub bridge_port: u16,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            max_concurrent_tasks: 3,
            global_speed_limit_bps: None,
            default_proxy: None,
            media_yt_dlp_path: None,
            media_ffmpeg_path: None,
            bridge_enabled: true,
            bridge_port: bridge::DEFAULT_BRIDGE_PORT,
        }
    }
}

impl AppConfig {
    fn normalized(mut self) -> Self {
        self.max_concurrent_tasks = self.max_concurrent_tasks.clamp(1, 64);
        if self.global_speed_limit_bps == Some(0) {
            self.global_speed_limit_bps = None;
        }
        match &self.default_proxy {
            Some(p) if p.trim().is_empty() => self.default_proxy = None,
            Some(p) => self.default_proxy = Some(p.trim().to_string()),
            None => {}
        }
        // Media tool paths: blank = auto-discover; otherwise trim. Existence
        // is validated separately (validated()) so saving a broken path fails
        // loudly instead of surfacing as ToolMissing at parse time.
        for slot in [&mut self.media_yt_dlp_path, &mut self.media_ffmpeg_path] {
            *slot = match slot.take() {
                Some(p) if p.trim().is_empty() => None,
                Some(p) => Some(p.trim().to_string()),
                None => None,
            };
        }
        if self.bridge_port == 0 {
            self.bridge_port = bridge::DEFAULT_BRIDGE_PORT;
        }
        self
    }

    fn validated(&self) -> Result<(), String> {
        if let Some(p) = &self.default_proxy {
            let ok = ["http://", "https://", "socks5://", "socks5h://"]
                .iter()
                .any(|scheme| p.to_ascii_lowercase().starts_with(scheme));
            if !ok {
                return Err(format!(
                    "invalid proxy URL {p:?}: expected http:// https:// socks5:// or socks5h://"
                ));
            }
        }
        for (label, p) in [
            ("yt-dlp", &self.media_yt_dlp_path),
            ("ffmpeg", &self.media_ffmpeg_path),
        ] {
            if let Some(p) = p {
                if !Path::new(p).exists() {
                    return Err(format!("{label} 路径不存在: {p}"));
                }
            }
        }
        Ok(())
    }
}

impl From<&AppConfig> for EngineConfig {
    fn from(c: &AppConfig) -> Self {
        EngineConfig {
            global_speed_limit_bps: c.global_speed_limit_bps,
            max_concurrent_tasks: c.max_concurrent_tasks,
            default_proxy: c.default_proxy.clone(),
            media_yt_dlp_path: c.media_yt_dlp_path.as_ref().map(PathBuf::from),
            media_ffmpeg_path: c.media_ffmpeg_path.as_ref().map(PathBuf::from),
        }
    }
}

fn load_config_from_disk(path: Option<&PathBuf>) -> AppConfig {
    path.and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn persist_config(path: Option<&PathBuf>, config: &AppConfig) {
    let Some(p) = path else { return };
    if let Ok(json) = serde_json::to_string_pretty(config) {
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(p, json);
    }
}

/// Minimal end-to-end IPC proof: frontend -> Rust -> engine crate.
#[tauri::command]
fn app_version() -> String {
    format!(
        "PolyFetch {} (engine {})",
        env!("CARGO_PKG_VERSION"),
        engine::version()
    )
}

/// Create a download task; returns the engine task id immediately (the probe
/// happens inside this call, progress arrives via events / query_progress).
/// `options` is optional: `None`/`{}` resolves to engine defaults
/// (8 connections, unlimited speed, engine default proxy).
#[tauri::command]
async fn create_task(
    state: State<'_, AppState>,
    url: String,
    save_dir: String,
    options: Option<TaskOptions>,
) -> Result<TaskId, String> {
    state
        .engine
        .create_task(
            url,
            &std::path::PathBuf::from(save_dir),
            options.unwrap_or_default(),
        )
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn pause_task(state: State<'_, AppState>, task_id: String) -> Result<(), String> {
    state
        .engine
        .pause(&task_id)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn resume_task(state: State<'_, AppState>, task_id: String) -> Result<(), String> {
    state
        .engine
        .resume(&task_id)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn cancel_task(state: State<'_, AppState>, task_id: String) -> Result<(), String> {
    state
        .engine
        .cancel(&task_id)
        .await
        .map_err(|e| e.to_string())
}

/// Point-in-time snapshot of one task (fallback / initial fill for the UI).
#[tauri::command]
fn query_progress(state: State<'_, AppState>, task_id: String) -> Result<TaskProgress, String> {
    state
        .engine
        .query_progress(&task_id)
        .map_err(|e| e.to_string())
}

/// Parse a video page with yt-dlp (media pipeline, engine `media::parse_video`).
/// The yt-dlp binary comes from the app config (`mediaYtDlpPath`, empty =
/// auto-discover via `PATH`/WinGet). Runs `yt-dlp -J` (up to 120 s).
#[tauri::command]
async fn parse_video(state: State<'_, AppState>, url: String) -> Result<VideoInfo, String> {
    let cfg = EngineConfig::from(&state.config.lock().unwrap().clone());
    let tool = engine::media::find_yt_dlp_with(&cfg)
        .await
        .map_err(|e| e.to_string())?;
    engine::media::parse_video(&tool.path, url.trim(), &[])
        .await
        .map_err(|e| e.to_string())
}

/// Start a video download (parse → dual-track download → ffmpeg merge).
/// Returns the video task handle immediately after parsing and both track
/// tasks are created; live status flows through `video-progress` events and
/// `query_video_status`. `videoFormatId`/`audioFormatId` = `None` selects the
/// best pair. `options` is optional (`None`/`{}` = engine defaults).
#[tauri::command]
async fn download_video(
    state: State<'_, AppState>,
    url: String,
    save_dir: String,
    options: Option<TaskOptions>,
    video_format_id: Option<String>,
    audio_format_id: Option<String>,
    keep_temp: Option<bool>,
) -> Result<VideoTask, String> {
    let req = engine::media::VideoRequest {
        url: url.trim().to_string(),
        save_dir: PathBuf::from(save_dir.trim()),
        options: options.unwrap_or_default(),
        video_format_id,
        audio_format_id,
        keep_temp: keep_temp.unwrap_or(false),
        ..Default::default()
    };
    engine::media::download_video_with(&state.engine, req)
        .await
        .map_err(|e| e.to_string())
}

/// Cancel a video task at any stage (idempotent; no-op on terminal tasks).
#[tauri::command]
fn cancel_video(state: State<'_, AppState>, video_task_id: String) -> Result<(), String> {
    state
        .engine
        .cancel_video(&video_task_id)
        .map_err(|e| e.to_string())
}

/// Point-in-time snapshot of one video task's state machine position
/// (fallback / initial fill for the UI; live updates come via events).
#[tauri::command]
fn query_video_status(
    state: State<'_, AppState>,
    video_task_id: String,
) -> Result<VideoTaskStatus, String> {
    state
        .engine
        .query_video_status(&video_task_id)
        .map_err(|e| e.to_string())
}

/// Read the current application settings.
#[tauri::command]
fn get_app_config(state: State<'_, AppState>) -> AppConfig {
    state.config.lock().unwrap().clone()
}

/// Persist application settings: updates the in-memory mirror, live-updates
/// the engine (global rate limit bucket, concurrency gate, default proxy) and
/// writes the JSON config file. Returns the normalized stored config.
/// Settings apply to **new** tasks (the global rate limit also applies to
/// running tasks immediately).
#[tauri::command]
async fn set_app_config(
    app: AppHandle,
    state: State<'_, AppState>,
    config: AppConfig,
) -> Result<AppConfig, String> {
    let normalized = config.normalized();
    normalized.validated()?;
    let bridge_changed = {
        let old = state.config.lock().unwrap().clone();
        old.bridge_enabled != normalized.bridge_enabled
            || old.bridge_port != normalized.bridge_port
    };
    {
        let mut guard = state.config.lock().unwrap();
        *guard = normalized.clone();
    }
    state
        .engine
        .set_config(EngineConfig::from(&normalized));
    persist_config(state.config_path.as_ref(), &normalized);
    if bridge_changed {
        restart_bridge(state.inner(), Some(app)).await?;
    }
    Ok(normalized)
}

/// Stop any running bridge; if `bridge_enabled` is on, (re)spawn it from the
/// current config (port retry + handshake rewrite). Returns the error only
/// when the bridge is enabled but could not start. `notify` reaches the
/// bridge so GUI rows can appear for bridge-created tasks.
async fn restart_bridge(state: &AppState, notify: Option<tauri::AppHandle>) -> Result<(), String> {
    // Narrow scope: the std MutexGuard must be dropped before any `.await`
    // (a !Send guard across await would make the async command future !Send).
    let had_running = {
        let mut guard = state.bridge.lock().unwrap();
        let stopped = guard.take();
        if let Some(handle) = stopped {
            handle.shutdown();
            true
        } else {
            false
        }
    };
    if had_running {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    let config = state.config.lock().unwrap().clone();
    let Some(handshake_path) = state.bridge_handshake_path.clone() else {
        return if config.bridge_enabled {
            Err("bridge: 系统配置目录不可用".to_string())
        } else {
            Ok(())
        };
    };
    if !config.bridge_enabled {
        // Remove the handshake so extensions can no longer discover the port.
        let _ = std::fs::remove_file(&handshake_path);
        return Ok(());
    }
    let handle = bridge::spawn_bridge(
        state.engine.clone(),
        state.bridge_save_dir.clone(),
        config.bridge_port,
        handshake_path,
        notify,
    )
    .await?;
    *state.bridge.lock().unwrap() = Some(handle);
    Ok(())
}

/// Forward every engine progress frame to the webview as `task-progress`.
/// Broadcast lag means slow consumers: skip the missed frames gracefully and
/// keep going — the UI also polls `query_progress`, so nothing is lost.
fn spawn_progress_forwarder(app: AppHandle, engine: Arc<EngineHandle>) {
    tauri::async_runtime::spawn(async move {
        let mut rx = engine.subscribe();
        loop {
            match rx.recv().await {
                Ok(frame) => {
                    let _ = app.emit("task-progress", &frame);
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    eprintln!("[polyfetch] progress forwarder lagged, skipped {n} frame(s)");
                    continue;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });
}

/// Forward every engine video frame (`subscribe_video`, media pipeline) to
/// the webview as `video-progress`. Broadcast lag skips missed frames
/// gracefully (same policy as the `task-progress` forwarder; the UI can
/// always fall back to `query_video_status`).
fn spawn_video_forwarder(app: AppHandle, engine: Arc<EngineHandle>) {
    tauri::async_runtime::spawn(async move {
        let mut rx = engine.subscribe_video();
        loop {
            match rx.recv().await {
                Ok(frame) => {
                    let _ = app.emit("video-progress", &frame);
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    eprintln!("[polyfetch] video forwarder lagged, skipped {n} frame(s)");
                    continue;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            let config_path = app
                .path()
                .app_config_dir()
                .ok()
                .map(|dir| dir.join("config.json"));
            let handshake_path = app
                .path()
                .app_config_dir()
                .ok()
                .map(|dir| dir.join("bridge.json"));
            let config = load_config_from_disk(config_path.as_ref());
            let engine = Arc::new(EngineHandle::new_with_config(EngineConfig::from(&config))?);
            let bridge_save_dir = bridge::resolve_save_dir(app.handle());
            app.manage(AppState {
                engine: engine.clone(),
                config: Mutex::new(config.clone()),
                config_path,
                bridge: Mutex::new(None),
                bridge_handshake_path: handshake_path.clone(),
                bridge_save_dir: bridge_save_dir.clone(),
            });
            spawn_progress_forwarder(app.handle().clone(), engine.clone());
            spawn_video_forwarder(app.handle().clone(), engine);
            if config.bridge_enabled {
                // The bridge is optional infrastructure: a bind/handshake
                // failure must not take the app down — log and keep going.
                if let Err(e) = tauri::async_runtime::block_on(restart_bridge(
                    app.state::<AppState>().inner(),
                    Some(app.handle().clone()),
                )) {
                    eprintln!("[polyfetch] bridge failed to start: {e}");
                }
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            app_version,
            create_task,
            pause_task,
            resume_task,
            cancel_task,
            query_progress,
            parse_video,
            download_video,
            cancel_video,
            query_video_status,
            get_app_config,
            set_app_config
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_version_format() {
        assert_eq!(
            super::app_version(),
            format!(
                "PolyFetch {} (engine {})",
                env!("CARGO_PKG_VERSION"),
                engine::version()
            )
        );
    }

    #[test]
    fn app_config_normalizes_and_validates() {
        let cfg = AppConfig {
            max_concurrent_tasks: 0,
            global_speed_limit_bps: Some(0),
            default_proxy: Some("  ".into()),
            ..Default::default()
        }
        .normalized();
        assert_eq!(cfg.max_concurrent_tasks, 1);
        assert_eq!(cfg.global_speed_limit_bps, None);
        assert_eq!(cfg.default_proxy, None);

        let bad = AppConfig {
            default_proxy: Some("ftp://x".into()),
            ..Default::default()
        };
        assert!(bad.validated().is_err());

        let good = AppConfig {
            max_concurrent_tasks: 999,
            global_speed_limit_bps: Some(1048576),
            default_proxy: Some(" socks5://127.0.0.1:1080 ".into()),
            ..Default::default()
        }
        .normalized();
        assert_eq!(good.max_concurrent_tasks, 64);
        assert_eq!(
            good.default_proxy.as_deref(),
            Some("socks5://127.0.0.1:1080")
        );
        assert!(good.validated().is_ok());
    }

    #[test]
    fn app_config_wire_format_is_camel_case() {
        let json = serde_json::json!({
            "maxConcurrentTasks": 4,
            "globalSpeedLimitBps": 1048576,
            "defaultProxy": "http://p:1",
            "bridgeEnabled": false,
            "bridgePort": 20000
        });
        let c: AppConfig = serde_json::from_value(json).unwrap();
        assert_eq!(c.max_concurrent_tasks, 4);
        assert!(!c.bridge_enabled);
        assert_eq!(c.bridge_port, 20000);
        let empty: AppConfig = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(empty, AppConfig::default());
    }

    #[test]
    fn bridge_config_defaults_and_normalization() {
        let d = AppConfig::default();
        assert!(d.bridge_enabled);
        assert_eq!(d.bridge_port, bridge::DEFAULT_BRIDGE_PORT);

        // port 0 is meaningless -> reset to the default
        let fixed = AppConfig {
            bridge_port: 0,
            ..Default::default()
        }
        .normalized();
        assert_eq!(fixed.bridge_port, bridge::DEFAULT_BRIDGE_PORT);
        // explicit values survive
        let fixed = AppConfig {
            bridge_enabled: false,
            bridge_port: 30000,
            ..Default::default()
        }
        .normalized();
        assert!(!fixed.bridge_enabled);
        assert_eq!(fixed.bridge_port, 30000);

        // legacy config files (no bridge keys) still load with defaults
        let legacy: AppConfig =
            serde_json::from_value(serde_json::json!({ "maxConcurrentTasks": 2 })).unwrap();
        assert_eq!(legacy.max_concurrent_tasks, 2);
        assert_eq!(legacy.bridge_enabled, true);
        assert_eq!(legacy.bridge_port, bridge::DEFAULT_BRIDGE_PORT);
    }

    #[test]
    fn config_roundtrips_through_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let cfg = AppConfig {
            max_concurrent_tasks: 5,
            global_speed_limit_bps: Some(2048),
            default_proxy: Some("socks5://h:1".into()),
            ..Default::default()
        };
        persist_config(Some(&path), &cfg);
        assert_eq!(load_config_from_disk(Some(&path)), cfg);
        assert_eq!(load_config_from_disk(None), AppConfig::default());
    }

    #[test]
    fn media_tool_paths_wire_format_is_camel_case() {
        let json = serde_json::json!({
            "maxConcurrentTasks": 2,
            "mediaYtDlpPath": "C:\\tools\\fake-yt-dlp.cmd",
            "mediaFfmpegPath": ""
        });
        let c: AppConfig = serde_json::from_value(json).unwrap();
        assert_eq!(c.media_yt_dlp_path.as_deref(), Some("C:\\tools\\fake-yt-dlp.cmd"));
        // "" arrives as Some("") and is cleared by normalized() (blank = auto).
        assert_eq!(c.media_ffmpeg_path.as_deref(), Some(""));
        assert_eq!(c.normalized().media_ffmpeg_path, None);
        // Old config files without the new keys still load.
        let legacy: AppConfig = serde_json::from_value(serde_json::json!({
            "maxConcurrentTasks": 4
        }))
        .unwrap();
        assert_eq!(legacy.media_yt_dlp_path, None);
        assert_eq!(legacy.media_ffmpeg_path, None);
    }

    #[test]
    fn media_tool_paths_normalized_and_validated() {
        let cfg = AppConfig {
            media_yt_dlp_path: Some("  ".into()),
            media_ffmpeg_path: Some(" C:\\x\\ffmpeg.exe ".into()),
            ..Default::default()
        }
        .normalized();
        assert_eq!(cfg.media_yt_dlp_path, None);
        assert_eq!(cfg.media_ffmpeg_path.as_deref(), Some("C:\\x\\ffmpeg.exe"));

        // A configured-but-missing path must be rejected on save.
        let bad = AppConfig {
            media_yt_dlp_path: Some("C:\\definitely\\missing\\yt-dlp.exe".into()),
            ..Default::default()
        };
        assert!(bad.validated().is_err());
        // An existing path (any readable file) passes validation.
        let good = AppConfig {
            media_yt_dlp_path: Some(env!("CARGO_MANIFEST_DIR").replace('/', "\\") + "\\..\\Cargo.toml"),
            ..Default::default()
        };
        assert!(good.validated().is_ok());
    }

    #[test]
    fn media_tool_paths_map_into_engine_config() {
        let cfg = AppConfig {
            media_yt_dlp_path: Some("C:\\t\\yt.cmd".into()),
            media_ffmpeg_path: Some("C:\\t\\ff.exe".into()),
            ..Default::default()
        };
        let ec = EngineConfig::from(&cfg);
        assert_eq!(
            ec.media_yt_dlp_path.as_deref(),
            Some(std::path::Path::new("C:\\t\\yt.cmd"))
        );
        assert_eq!(
            ec.media_ffmpeg_path.as_deref(),
            Some(std::path::Path::new("C:\\t\\ff.exe"))
        );
        let none = EngineConfig::from(&AppConfig::default());
        assert_eq!(none.media_yt_dlp_path, None);
        assert_eq!(none.media_ffmpeg_path, None);
    }
}
