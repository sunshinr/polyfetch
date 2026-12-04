// Learn more about Tauri commands at https://tauri.app/develop/calling-rust/

/// Minimal end-to-end IPC proof: frontend -> Rust -> engine crate.
#[tauri::command]
fn app_version() -> String {
    format!(
        "PolyFetch {} (engine {})",
        env!("CARGO_PKG_VERSION"),
        engine::version()
    )
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .invoke_handler(tauri::generate_handler![app_version])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod tests {
    #[test]
    fn app_version_format() {
        let v = super::app_version();
        assert_eq!(
            v,
            format!(
                "PolyFetch {} (engine {})",
                env!("CARGO_PKG_VERSION"),
                engine::version()
            )
        );
    }
}
