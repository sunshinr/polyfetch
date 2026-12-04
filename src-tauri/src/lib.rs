// Tauri IPC layer over the download engine (see docs/ARCHITECTURE.md §1/§3).
//
// Commands: app_version / create_task / pause_task / resume_task /
// cancel_task / query_progress. Progress frames produced by the engine's
// broadcast channel are forwarded to the webview as `task-progress` events.

use engine::{EngineHandle, TaskId, TaskOptions, TaskProgress};
use std::sync::Arc;
use tauri::{AppHandle, Emitter, Manager, State};

/// Shared application state: one engine handle serves every task.
pub struct AppState {
    pub engine: Arc<EngineHandle>,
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
#[tauri::command]
async fn create_task(
    state: State<'_, AppState>,
    url: String,
    save_dir: String,
) -> Result<TaskId, String> {
    state
        .engine
        .create_task(url, &std::path::PathBuf::from(save_dir), TaskOptions::default())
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
            let engine = Arc::new(EngineHandle::new()?);
            app.manage(AppState {
                engine: engine.clone(),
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
            query_progress
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod tests {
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
}
