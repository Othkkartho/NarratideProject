//! Narratide Desktop GUI backend powered by Tauri v2 and `narratide-core`.

pub mod commands;
pub mod state;

use narratide_core::logging::{install_panic_hook, ErrorFileLayer};
use narratide_core::updater::cleanup_old_binaries;
use tauri::{Emitter, Manager};
use tracing_subscriber::prelude::*;

use crate::state::AppState;

/// Configures and launches the Tauri v2 desktop application.
pub fn run() {
    cleanup_old_binaries();

    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer())
        .with(ErrorFileLayer::current_dir())
        .init();
    install_panic_hook();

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
            commands::get_app_settings,
            commands::save_app_settings,
            commands::list_error_logs,
            commands::check_app_update,
            commands::apply_app_update,
            commands::restart_app,
            commands::open_project_folder,
            commands::open_genres_folder,
            commands::open_glossaries_folder,
            commands::open_model_profiles_folder,
            commands::list_model_profiles,
            commands::create_model_profile,
            commands::update_model_profile,
            commands::delete_model_profile,
            commands::reset_builtin_model_profile,
            commands::export_model_profiles,
            commands::import_model_profiles,
            commands::probe_llm_environment,
            commands::list_genres,
            commands::save_genre,
            commands::delete_genre,
            commands::reset_builtin_genre,
            commands::get_genre_glossary,
            commands::save_genre_glossary,
            commands::resolve_model_context_limit,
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
