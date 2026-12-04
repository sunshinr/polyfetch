// Tauri IPC layer over the download engine (see docs/ARCHITECTURE.md §1/§3).
//
// Commands: app_version / create_task / pause_task / resume_task /
// cancel_task / query_progress / get_app_config / set_app_config.
// Progress frames produced by the engine's broadcast channel are forwarded to
// the webview as `task-progress` events.

use engine::{EngineConfig, EngineHandle, TaskId, TaskOptions, TaskProgress};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter, Manager, State};

/// Shared application state: one engine handle serves every task, plus the
/// persisted app configuration (mirror of the engine's `EngineConfig`).
pub struct AppState {
    pub engine: Arc<EngineHandle>,
    pub config: Mutex<AppConfig>,
    /// JSON file backing `AppConfig`; empty when the platform config dir is
    /// unavailable (config then lives in memory only).
    pub config_path: Option<PathBuf>,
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
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            max_concurrent_tasks: 3,
            global_speed_limit_bps: None,
            default_proxy: None,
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
        Ok(())
    }
}

impl From<&AppConfig> for EngineConfig {
    fn from(c: &AppConfig) -> Self {
        EngineConfig {
            global_speed_limit_bps: c.global_speed_limit_bps,
            max_concurrent_tasks: c.max_concurrent_tasks,
            default_proxy: c.default_proxy.clone(),
            // Media-tool paths are engine-side configuration without an
            // AppConfig mirror yet (engine defaults: None = PATH/WinGet).
            ..Default::default()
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
    state: State<'_, AppState>,
    config: AppConfig,
) -> Result<AppConfig, String> {
    let normalized = config.normalized();
    normalized.validated()?;
    {
        let mut guard = state.config.lock().unwrap();
        *guard = normalized.clone();
    }
    state
        .engine
        .set_config(EngineConfig::from(&normalized));
    persist_config(state.config_path.as_ref(), &normalized);
    Ok(normalized)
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
            let config = load_config_from_disk(config_path.as_ref());
            let engine = Arc::new(EngineHandle::new_with_config(EngineConfig::from(&config))?);
            app.manage(AppState {
                engine: engine.clone(),
                config: Mutex::new(config),
                config_path,
            });
            spawn_progress_forwarder(app.handle().clone(), engine);
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            app_version,
            create_task,
            pause_task,
            resume_task,
            cancel_task,
            query_progress,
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
            "defaultProxy": "http://p:1"
        });
        let c: AppConfig = serde_json::from_value(json).unwrap();
        assert_eq!(c.max_concurrent_tasks, 4);
        let empty: AppConfig = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(empty, AppConfig::default());
    }

    #[test]
    fn config_roundtrips_through_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let cfg = AppConfig {
            max_concurrent_tasks: 5,
            global_speed_limit_bps: Some(2048),
            default_proxy: Some("socks5://h:1".into()),
        };
        persist_config(Some(&path), &cfg);
        assert_eq!(load_config_from_disk(Some(&path)), cfg);
        assert_eq!(load_config_from_disk(None), AppConfig::default());
    }
}
