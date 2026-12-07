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
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, State};

mod bridge;
mod registry;
mod sysproxy;
mod updater;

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
    /// `pfdownload://` target URL decoded from the command line at startup,
    /// waiting for the webview to pull it (`take_pending_protocol_url`).
    /// `None` when this instance was not launched through the protocol.
    pub pending_protocol_url: Mutex<Option<String>>,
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
    /// Close button behavior: `true` (default) hides the window into the
    /// tray (process keeps running); `false` really exits the app.
    pub close_to_tray: bool,
    /// Autostart with Windows (HKCU Run entry `"<exe>" --hidden`), default off.
    pub launch_on_startup: bool,
    /// Register the `pfdownload://` protocol class in HKCU (shell dispatch →
    /// `"<exe>" "%1"`), default off.
    pub register_protocol: bool,
    /// Application self-update manifest URL (advanced setting); `None`/"" =
    /// disabled (v0.1.0 has no release channel — check-only framework, see
    /// docs/UPDATER.md). Must start with http:// or https://.
    pub update_manifest_url: Option<String>,
    /// INTERNAL, not exposed in the UI: base URL overriding the GitHub
    /// endpoints of the yt-dlp updater (tests/E2E point it at a local mock
    /// server). `None`/"" = production GitHub constants.
    pub updater_base_url: Option<String>,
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
            close_to_tray: true,
            launch_on_startup: false,
            register_protocol: false,
            update_manifest_url: None,
            updater_base_url: None,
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
        // Updater URLs: blank = disabled / production defaults; otherwise trim.
        for slot in [&mut self.update_manifest_url, &mut self.updater_base_url] {
            *slot = match slot.take() {
                Some(u) if u.trim().is_empty() => None,
                Some(u) => Some(u.trim().to_string()),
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
        for (label, u) in [
            ("更新清单地址", &self.update_manifest_url),
            ("更新器基址", &self.updater_base_url),
        ] {
            if let Some(u) = u {
                let ok = u.starts_with("http://") || u.starts_with("https://");
                if !ok {
                    return Err(format!("{label}必须以 http:// 或 https:// 开头: {u}"));
                }
            }
        }
        Ok(())
    }
}

impl From<&AppConfig> for EngineConfig {
    fn from(c: &AppConfig) -> Self {
        // NOTE: this literal must stay exhaustive over EngineConfig's fields.
        // The system-integration flags (close_to_tray / launch_on_startup /
        // register_protocol) are host-integration concerns and intentionally
        // do NOT map into the engine config.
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

/// One-click "detect system proxy" answer for the settings panel: reads the
/// current user's WinINET settings (READ-ONLY — this never writes any
/// registry value) and normalizes ProxyServer into a `http://host:port` the
/// engine accepts. `proxy: None` (also when enabled but `<local>`-only) means
/// "nothing usable detected" — the GUI toasts accordingly.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemProxyDto {
    pub enabled: bool,
    pub proxy: Option<String>,
}

/// Read-only detection of the Windows system proxy (WinINET, HKCU).
#[tauri::command]
fn get_system_proxy() -> Result<SystemProxyDto, String> {
    let status = sysproxy::get_system_proxy()?;
    Ok(SystemProxyDto {
        enabled: status.enabled,
        proxy: status.proxy,
    })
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
    let (bridge_changed, autostart_changed, protocol_changed) = {
        let old = state.config.lock().unwrap().clone();
        (
            old.bridge_enabled != normalized.bridge_enabled
                || old.bridge_port != normalized.bridge_port,
            old.launch_on_startup != normalized.launch_on_startup,
            old.register_protocol != normalized.register_protocol,
        )
    };
    // System-integration side effects run BEFORE the config commit: a failed
    // registry op aborts the save (frontend sees the error, state stays
    // consistent). Every op is idempotent, and the write paths verify their
    // own result, so a retry after a partial failure self-heals.
    if autostart_changed || protocol_changed {
        let exe = std::env::current_exe()
            .map_err(|e| format!("获取当前 exe 路径失败: {e}"))?;
        if autostart_changed {
            if normalized.launch_on_startup {
                registry::set_autostart(&exe)?;
                let want = registry::autostart_command_line(&exe);
                if registry::get_autostart()?.as_deref() != Some(want.as_str()) {
                    return Err("自启动注册表项写入后校验不一致".to_string());
                }
            } else {
                registry::unset_autostart()?;
            }
        }
        if protocol_changed {
            if normalized.register_protocol {
                registry::set_pfdownload_protocol(&exe)?;
                let want = registry::protocol_command_line(&exe);
                if registry::get_pfdownload_protocol()?.as_deref() != Some(want.as_str()) {
                    return Err("协议注册表项写入后校验不一致".to_string());
                }
            } else {
                registry::unset_pfdownload_protocol()?;
            }
        }
    }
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

/// Frontend-facing answer for a `pfdownload://` activation: the decoded
/// inner URL plus a save-dir fallback (env-overridable bridge dir, i.e.
/// Downloads) for instances whose webview localStorage is still empty.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingProtocol {
    pub url: String,
    pub suggested_save_dir: String,
}

/// The frontend pulls (and clears) the protocol URL once, right after mount.
/// Pull-based on purpose: an event emitted before the webview finished
/// loading would be lost, a pull cannot miss.
#[tauri::command]
fn take_pending_protocol_url(state: State<'_, AppState>) -> Option<PendingProtocol> {
    let url = state.pending_protocol_url.lock().unwrap().take()?;
    Some(PendingProtocol {
        url,
        suggested_save_dir: state.bridge_save_dir.display().to_string(),
    })
}

/* ==================== updater commands (docs/UPDATER.md) ==================== */

/// Local-only yt-dlp probe for the settings panel: resolved path + current
/// `--version` (honors `mediaYtDlpPath`, falls back to PATH/WinGet). No
/// network access — the GitHub check is `check_yt_dlp_update`.
#[tauri::command]
async fn yt_dlp_current_version(
    state: State<'_, AppState>,
) -> Result<updater::YtDlpToolInfo, String> {
    let cfg = state.config.lock().unwrap().clone();
    let tool = engine::media::find_yt_dlp_with(&EngineConfig::from(&cfg))
        .await
        .map_err(|e| e.to_string())?;
    Ok(updater::YtDlpToolInfo {
        path: tool.path.display().to_string(),
        version: tool.version,
    })
}

/// yt-dlp update check against GitHub (or the mock base when
/// `updaterBaseUrl` is set, tests/E2E only). Network failure is a soft
/// answer (`latest: null` + readable error), never a hard IPC error.
#[tauri::command]
async fn check_yt_dlp_update(state: State<'_, AppState>) -> Result<updater::YtDlpUpdateStatus, String> {
    let cfg = state.config.lock().unwrap().clone();
    let (api, _dl) = updater::bases_for(cfg.updater_base_url.as_deref());
    Ok(updater::check_yt_dlp_update_at(&EngineConfig::from(&cfg), &api).await)
}

/// yt-dlp self-update: download → sha256 verify (release SHA2-256SUMS) →
/// atomic replace of the currently effective binary → re-probe version.
/// The engine tool cache is cleared so the next parse uses the new binary.
#[tauri::command]
async fn update_yt_dlp(state: State<'_, AppState>) -> Result<updater::YtDlpUpdateResult, String> {
    let cfg = state.config.lock().unwrap().clone();
    let tool = engine::media::find_yt_dlp_with(&EngineConfig::from(&cfg))
        .await
        .map_err(|e| e.to_string())?;
    let (api, dl) = updater::bases_for(cfg.updater_base_url.as_deref());
    let res = updater::update_yt_dlp_at(&api, &dl, &tool.path).await?;
    // The replaced binary invalidates the cached (path → version) probes.
    engine::media::clear_tool_cache();
    Ok(res)
}

/// Application manifest update check (framework only; no auto-install in
/// v0.1.0). Unconfigured / unreachable / unparseable are all soft answers.
#[tauri::command]
async fn check_app_update(state: State<'_, AppState>) -> Result<updater::AppUpdateStatus, String> {
    let url = state.config.lock().unwrap().update_manifest_url.clone();
    Ok(updater::check_app_update_at(url.as_deref()).await)
}

/// Open the manifest-provided download URL in the system browser (opener
/// plugin). http(s) only — the URL comes from the remote manifest.
#[tauri::command]
fn open_app_update_url(app: AppHandle, url: String) -> Result<(), String> {
    let trimmed = url.trim();
    if !(trimmed.starts_with("http://") || trimmed.starts_with("https://")) {
        return Err(format!("仅允许打开 http(s) 链接: {trimmed}"));
    }
    use tauri_plugin_opener::OpenerExt;
    app.opener()
        .open_url(trimmed, None::<&str>)
        .map_err(|e| e.to_string())
}

/// Show (and focus) the main window — used by the tray icon click and the
/// tray "显示主窗口" menu item, and after protocol activation from the
/// hidden state.
fn show_main_window(app: &AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.show();
        let _ = win.unminimize();
        let _ = win.set_focus();
    }
}

/// Build the system tray: PolyFetch icon, tooltip, menu (显示主窗口 / 退出),
/// left-click restores the window. Menu "退出" is the one true exit path
/// (bypassing close-to-tray) via `app.exit(0)`.
fn build_tray(app: &AppHandle) -> tauri::Result<()> {
    let show_item = MenuItem::with_id(app, "pf-show", "显示主窗口", true, None::<&str>)?;
    let quit_item = MenuItem::with_id(app, "pf-quit", "退出", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show_item, &quit_item])?;
    TrayIconBuilder::with_id("polyfetch-tray")
        .icon(
            app.default_window_icon()
                .expect("tauri.conf.json bundle icon missing")
                .clone(),
        )
        .tooltip("PolyFetch")
        .menu(&menu)
        // Left click = restore window; right click opens the menu.
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "pf-show" => show_main_window(app),
            "pf-quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main_window(tray.app_handle());
            }
        })
        .build(app)?;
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

/// Best-effort exit cleanup: the bridge handshake file must not outlive the
/// bridge it describes — a stale `bridge.json` (port + token of a dead server)
/// misleads extension debugging. Runs on graceful exits only (tray 退出 via
/// `app.exit(0)`, or the last window closing); hard kills leave the file.
fn remove_bridge_handshake_file(path: &Option<PathBuf>) -> bool {
    match path {
        Some(p) => std::fs::remove_file(p).is_ok(),
        None => false,
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Command-line switches read once, before the event loop:
    //   --hidden              -> start with the main window hidden (tray
    //                            resident; written by the autostart Run entry)
    //   pfdownload://<target> -> protocol activation: decode the inner URL and
    //                            park it for the webview's first pull
    let args: Vec<String> = std::env::args().collect();
    let start_hidden = args.iter().any(|a| a == "--hidden");
    let pending_protocol = args.iter().find_map(|a| registry::parse_pfdownload_arg(a));
    let has_pending_protocol = pending_protocol.is_some();
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .on_window_event(|window, event| {
            // Close-button semantics, decided by the persisted toggle:
            // close_to_tray = true  -> prevent_close() + hide (tray keeps the
            //                         process alive; tray menu 退出 really exits)
            // close_to_tray = false -> fall through, window closes, app exits
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                let app = window.app_handle();
                let close_to_tray = {
                    let state = app.state::<AppState>();
                    state.config.lock().unwrap().close_to_tray
                };
                if close_to_tray {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
        })
        .setup(move |app| {
            // move: setup consumes `start_hidden` / `pending_protocol`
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
                pending_protocol_url: Mutex::new(pending_protocol),
            });
            if start_hidden {
                if let Some(win) = app.get_webview_window("main") {
                    let _ = win.hide();
                }
            } else if has_pending_protocol {
                // Protocol activation while the window is not shown yet (or
                // configured hidden): surface the window so the user sees the
                // task the link created.
                show_main_window(app.handle());
            }
            spawn_progress_forwarder(app.handle().clone(), engine.clone());
            spawn_video_forwarder(app.handle().clone(), engine);
            if let Err(e) = build_tray(app.handle()) {
                // Tray is optional infrastructure like the bridge: a failure
                // (rare, e.g. explorer dead) must not take the app down.
                eprintln!("[polyfetch] tray failed to start: {e}");
            }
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
            set_app_config,
            get_system_proxy,
            take_pending_protocol_url,
            yt_dlp_current_version,
            check_yt_dlp_update,
            update_yt_dlp,
            check_app_update,
            open_app_update_url
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app, event| {
            if let tauri::RunEvent::Exit = event {
                if let Some(state) = app.try_state::<AppState>() {
                    remove_bridge_handshake_file(&state.bridge_handshake_path);
                }
            }
        });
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
    fn bridge_handshake_removed_on_exit_cleanup() {
        let none_removed = remove_bridge_handshake_file(&None);
        assert!(!none_removed);

        let dir = std::env::temp_dir().join("polyfetch-test-handshake-cleanup");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("bridge.json");
        std::fs::write(&path, r#"{"port":17610,"token":"t"}"#).unwrap();
        let removed = remove_bridge_handshake_file(&Some(path.clone()));
        assert!(removed);
        assert!(!path.exists());

        // Missing file: best-effort semantics, removal reports failure but
        // must not panic (Exit hook is fire-and-forget).
        let missing = remove_bridge_handshake_file(&Some(dir.join("absent.json")));
        assert!(!missing);
        std::fs::remove_dir_all(&dir).ok();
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
    fn system_integration_defaults() {
        let d = AppConfig::default();
        assert!(d.close_to_tray, "close-to-tray defaults ON (tray-resident close)");
        assert!(!d.launch_on_startup, "autostart defaults OFF");
        assert!(!d.register_protocol, "protocol registration defaults OFF");
    }

    #[test]
    fn system_integration_wire_format_is_camel_case() {
        let json = serde_json::json!({
            "closeToTray": false,
            "launchOnStartup": true,
            "registerProtocol": true
        });
        let c: AppConfig = serde_json::from_value(json).unwrap();
        assert!(!c.close_to_tray);
        assert!(c.launch_on_startup);
        assert!(c.register_protocol);
    }

    #[test]
    fn system_integration_legacy_config_gets_defaults() {
        // Old config files (pre system-integration) load with the documented
        // defaults for the three new flags.
        let legacy: AppConfig = serde_json::from_value(serde_json::json!({
            "maxConcurrentTasks": 2,
            "bridgeEnabled": false
        }))
        .unwrap();
        assert_eq!(legacy.max_concurrent_tasks, 2);
        assert!(!legacy.bridge_enabled);
        assert!(legacy.close_to_tray);
        assert!(!legacy.launch_on_startup);
        assert!(!legacy.register_protocol);
    }

    #[test]
    fn system_integration_roundtrips_through_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let cfg = AppConfig {
            close_to_tray: false,
            launch_on_startup: true,
            register_protocol: true,
            ..Default::default()
        };
        persist_config(Some(&path), &cfg);
        assert_eq!(load_config_from_disk(Some(&path)), cfg);
    }

    #[test]
    fn system_integration_fields_stay_out_of_engine_config() {
        // The three host-integration flags do not exist in EngineConfig; the
        // From impl stays a complete literal over the engine's own fields.
        let cfg = AppConfig {
            close_to_tray: false,
            launch_on_startup: true,
            register_protocol: true,
            ..Default::default()
        };
        let ec = EngineConfig::from(&cfg);
        let base = EngineConfig::from(&AppConfig::default());
        assert_eq!(ec.global_speed_limit_bps, base.global_speed_limit_bps);
        assert_eq!(ec.max_concurrent_tasks, base.max_concurrent_tasks);
        assert_eq!(ec.default_proxy, base.default_proxy);
        assert_eq!(ec.media_yt_dlp_path, base.media_yt_dlp_path);
        assert_eq!(ec.media_ffmpeg_path, base.media_ffmpeg_path);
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

    /* ---------- updater config (docs/UPDATER.md) ---------- */

    #[test]
    fn updater_config_defaults_and_wire_format() {
        let d = AppConfig::default();
        assert_eq!(d.update_manifest_url, None, "app update check defaults OFF");
        assert_eq!(d.updater_base_url, None, "updater base defaults to GitHub");

        // camelCase wire keys, optional keys absent in old configs
        let json = serde_json::json!({
            "updateManifestUrl": " https://example.com/pf-manifest.json ",
            "updaterBaseUrl": "http://127.0.0.1:18899/"
        });
        let c: AppConfig = serde_json::from_value(json).unwrap();
        assert_eq!(
            c.update_manifest_url.as_deref(),
            Some(" https://example.com/pf-manifest.json ")
        );
        assert_eq!(c.updater_base_url.as_deref(), Some("http://127.0.0.1:18899/"));

        let legacy: AppConfig =
            serde_json::from_value(serde_json::json!({ "maxConcurrentTasks": 2 })).unwrap();
        assert_eq!(legacy.update_manifest_url, None);
        assert_eq!(legacy.updater_base_url, None);
    }

    #[test]
    fn updater_config_normalized_and_validated() {
        // blank = disabled / production defaults
        let cfg = AppConfig {
            update_manifest_url: Some("  ".into()),
            updater_base_url: Some("  ".into()),
            ..Default::default()
        }
        .normalized();
        assert_eq!(cfg.update_manifest_url, None);
        assert_eq!(cfg.updater_base_url, None);

        // trim on save
        let cfg = AppConfig {
            update_manifest_url: Some(" https://x/pf.json ".into()),
            updater_base_url: Some(" http://127.0.0.1:1/ ".into()),
            ..Default::default()
        }
        .normalized();
        assert_eq!(cfg.update_manifest_url.as_deref(), Some("https://x/pf.json"));
        assert_eq!(cfg.updater_base_url.as_deref(), Some("http://127.0.0.1:1/"));
        assert!(cfg.validated().is_ok());

        // bad scheme is rejected on save (both fields)
        let bad = AppConfig {
            update_manifest_url: Some("ftp://x/pf.json".into()),
            ..Default::default()
        };
        assert!(bad.validated().is_err());
        let bad = AppConfig {
            updater_base_url: Some("file:///tmp".into()),
            ..Default::default()
        };
        assert!(bad.validated().is_err());
    }

    #[test]
    fn updater_config_roundtrips_through_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let cfg = AppConfig {
            update_manifest_url: Some("https://x/pf.json".into()),
            updater_base_url: Some("http://127.0.0.1:18899".into()),
            ..Default::default()
        };
        persist_config(Some(&path), &cfg);
        assert_eq!(load_config_from_disk(Some(&path)), cfg);
    }
}
