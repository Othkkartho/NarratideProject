//! Narratide Desktop GUI backend powered by Tauri v2 and `narratide-core`.

pub mod commands;
pub mod state;

use tauri::{Emitter, Manager};

use crate::state::AppState;

/// Configures and launches the Tauri v2 desktop application.
pub fn run() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let app_state = AppState::new();
    let mut rx = app_state.events.subscribe();

    tauri::Builder::default()
        .manage(app_state)
        .setup(move |app| {
            let handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                loop {
                    match rx.recv().await {
                        Ok(ev) => {
                            let _ = handle.emit("pipeline-event", &ev);
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            });
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.set_focus();
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_app_defaults,
            commands::check_llm_health,
            commands::list_workspace_projects,
            commands::create_project,
            commands::get_project_snapshot,
            commands::run_synopsis,
            commands::save_and_sync_synopsis,
            commands::run_treatments,
            commands::import_yaml_treatment,
            commands::run_draft,
            commands::run_full_auto,
            commands::cancel_active_task,
            commands::run_overlap_audit,
            commands::run_proofread,
            commands::get_chapter_diff_view,
            commands::override_revision_patch,
            commands::run_export,
        ])
        .run(tauri::generate_context!())
        .expect("error while running Narratide desktop application");
}
