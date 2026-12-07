//! Tauri IPC commands and testable service functions wrapping `narratide-core`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use narratide_core::config::{
    LlmProviderKind, ModelProfile, ProjectConfig, DEFAULT_CHAPTER_MAX_CHARS,
    DEFAULT_CHAPTER_MIN_CHARS, MAX_CHAPTERS, MAX_CHAPTER_CHARS, RECOMMENDED_CHAPTERS,
};
use narratide_core::db::models::{
    Chapter, Character, OverlapReport, PatchStatus, PlotThread, Project, RevisionPatch,
};
use narratide_core::db::Database;
use narratide_core::events::{EventBus, PipelineEvent};
use narratide_core::explorer::open_directory_in_os_explorer;
use narratide_core::export::{export_project, ExportFormat};
use narratide_core::genre::{parse_glossary_entries, GenreCatalog, GenreProfile};
use narratide_core::llm::retry::RetryPolicy;
use narratide_core::llm::{
    create_provider_with_retry, resolve_effective_context_limit, ContextLimitSource, LlmProvider,
    ModelInfo, ParameterSizeSource, ProviderHealth, ResolvedContextLimit, NO_LOADED_MODEL_ERROR,
};
use narratide_core::logging::{default_log_dir, inspect_error_logs, log_error, ErrorLogSummary};
use narratide_core::memory::budget::TokenEstimator;
use narratide_core::pipeline::auto::{run_full_auto_pipeline, FullAutoConfig, FullAutoResult};
use narratide_core::pipeline::drafting::{draft_all_remaining, draft_chapter};
use narratide_core::pipeline::overlap::OverlapAuditOptions;
use narratide_core::pipeline::proofread::{
    proofread_all_chapters_with_audit_cancellable, proofread_chapter_cancellable, ProofreadConfig,
};
use narratide_core::pipeline::synopsis::{
    create_project_workspace_with_glossary, generate_synopsis,
    resolve_project_identity_with_profile, save_synopsis_direct,
};
use narratide_core::pipeline::treatment::{generate_treatments_cancellable, import_treatment_yaml};
use narratide_core::pipeline::PipelineContext;
use narratide_core::profile_catalog::{
    builtin_model_profiles, sanitize_profile_id, ModelProfileCatalog, ProfileShareFormat,
};
use narratide_core::prompt::PromptEngine;
use narratide_core::settings::{default_config_dir, resolve_workspace_dir, AppSettings};
use narratide_core::storage::ProjectStorage;
use narratide_core::updater::{
    check_for_update, download_and_apply_update, resolve_restart_executable, UpdateCheckResult,
    UpdateInstallResult,
};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::state::AppState;

/// Default bounds and profile metadata exposed to the UI.
#[derive(Debug, Clone, Serialize)]
pub struct AppDefaultsDto {
    pub app_version: String,
    pub default_min_chars: u32,
    pub default_max_chars: u32,
    pub max_chapter_chars: u32,
    pub recommended_chapters: u32,
    pub max_chapters: u32,
    pub profiles: Vec<(String, ModelProfile)>,
}

/// Result of verifying the LLM server, resolving model specs, and matching parameter ranges.
#[derive(Debug, Clone, Serialize)]
pub struct LlmEnvironmentProbeDto {
    pub ok: bool,
    pub provider: LlmProviderKind,
    pub base_url: String,
    pub available_models: Vec<String>,
    pub models: Vec<ModelInfo>,
    pub selected_model: String,
    pub context_limit: u32,
    pub context_limit_source: String,
    pub parameter_billions: Option<f64>,
    pub parameter_source: Option<String>,
    pub selected_profile_id: String,
    pub matching_profile_ids: Vec<String>,
    pub ambiguous_profile_match: bool,
    pub detail: String,
}

/// Optional stage-range and stage-toggle inputs for `run_full_auto`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct FullAutoOptionsInput {
    pub start_stage: Option<u8>,
    pub end_stage: Option<u8>,
    pub include_overlap_audit: Option<bool>,
    pub include_proofread: Option<bool>,
    pub export_txt: Option<bool>,
}

/// Exported JSON/YAML bundle payload returned to the Desktop UI.
#[derive(Debug, Clone, Serialize)]
pub struct ExportedModelProfilesDto {
    pub file_path: String,
    pub format: String,
    pub content: String,
}

/// Summary card for a discovered project directory inside the workspace.
#[derive(Debug, Clone, Serialize)]
pub struct WorkspaceProjectItem {
    pub project_dir: String,
    pub slug: String,
    pub title: String,
    pub genre: String,
    pub target_chapters: i64,
    pub current_stage: String,
    pub llm_model: String,
}

/// Payload submitted by the UI project creation wizard.
#[derive(Debug, Clone, Deserialize)]
pub struct CreateProjectInput {
    pub workspace_dir: String,
    pub slug: String,
    pub title: String,
    #[serde(default)]
    pub genre_id: String,
    #[serde(default)]
    pub genre_name: String,
    #[serde(default)]
    pub glossary_text: Option<String>,
    pub topic_prompt: String,
    pub system_prompt: String,
    pub target_chapters: u32,
    pub chapter_min_chars: u32,
    pub chapter_max_chars: u32,
    pub profile: String,
    pub provider: LlmProviderKind,
    pub base_url: String,
    pub model: String,
    pub context_limit: u32,
}

/// Payload returned after Stage 1 project creation (with resolved/auto-generated identity).
#[derive(Debug, Clone, Serialize)]
pub struct CreatedProjectDto {
    pub project_dir: String,
    pub slug: String,
    pub title: String,
    pub genre: String,
    pub context_limit: u32,
    pub context_limit_source: String,
    pub auto_generated_title: bool,
    pub auto_generated_slug: bool,
}

/// Genre glossary file payload returned to and saved from the Desktop UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GenreGlossaryDto {
    pub id: String,
    pub file_path: String,
    pub content: String,
    pub entry_count: usize,
}

/// Complete project snapshot used to populate all desktop views.
#[derive(Debug, Clone, Serialize)]
pub struct ProjectSnapshot {
    pub project: Project,
    pub characters: Vec<Character>,
    pub chapters: Vec<Chapter>,
    pub plot_threads: Vec<PlotThread>,
    pub overlap_reports: Vec<OverlapReport>,
    pub synopsis_file_text: String,
    pub overlap_report_text: String,
}

/// Combined result returned after unified Stage 5 proofreading (including duplication/repetition checks).
#[derive(Debug, Clone, Serialize)]
pub struct ProofreadRunDto {
    pub chapters_proofread: usize,
    pub total_applied: usize,
    pub total_rejected: usize,
    pub remaining_foreign_hits: usize,
    pub overlap_findings: usize,
    pub foreign_script_hits: usize,
    pub meta_artifact_hits: usize,
    pub overlap_report_text: String,
}

/// Side-by-side draft vs revised data and patch log for a single episode.
#[derive(Debug, Clone, Serialize)]
pub struct ChapterDiffView {
    pub chapter_number: i64,
    pub title: String,
    pub draft_content: String,
    pub revised_content: String,
    pub patches: Vec<RevisionPatch>,
    pub diff_log_text: String,
}

fn map_cmd_err<E: std::fmt::Display>(cmd: &str, err: E) -> String {
    let msg = err.to_string();
    log_error(&format!("desktop:{cmd}"), &msg);
    msg
}

fn make_provider_from_settings(
    kind: LlmProviderKind,
    base_url: &str,
    api_key: Option<String>,
) -> Result<Arc<dyn LlmProvider>, String> {
    let settings = AppSettings::load_default();
    let policy = RetryPolicy::new(settings.ai_retry_count, settings.ai_retry_backoff_ms);
    create_provider_with_retry(kind, base_url, api_key, policy)
        .map_err(|e| map_cmd_err("create_provider", e))
}

#[tauri::command]
pub fn get_app_defaults() -> AppDefaultsDto {
    let profiles = ModelProfileCatalog::load_from_dir(&default_config_dir())
        .map(|c| c.list().to_vec())
        .unwrap_or_else(|_| builtin_model_profiles())
        .into_iter()
        .map(|p| (p.id.clone(), p))
        .collect();

    AppDefaultsDto {
        app_version: env!("CARGO_PKG_VERSION").to_string(),
        default_min_chars: DEFAULT_CHAPTER_MIN_CHARS,
        default_max_chars: DEFAULT_CHAPTER_MAX_CHARS,
        max_chapter_chars: MAX_CHAPTER_CHARS,
        recommended_chapters: RECOMMENDED_CHAPTERS,
        max_chapters: MAX_CHAPTERS,
        profiles,
    }
}

#[tauri::command]
pub fn open_project_folder(project_dir: String) -> Result<String, String> {
    let resolved = resolve_workspace_dir(&project_dir);
    let target = if Path::new(project_dir.trim()).is_absolute() {
        Path::new(project_dir.trim()).to_path_buf()
    } else {
        resolved
    };
    open_directory_in_os_explorer(&target)
        .map(|p| p.display().to_string())
        .map_err(|e| map_cmd_err("open_project_folder", e))
}

#[tauri::command]
pub fn open_genres_folder() -> Result<String, String> {
    let cfg_dir = default_config_dir();
    let _ = GenreCatalog::load_from_dir(&cfg_dir);
    open_directory_in_os_explorer(&cfg_dir)
        .map(|p| p.display().to_string())
        .map_err(|e| map_cmd_err("open_genres_folder", e))
}

#[tauri::command]
pub fn open_glossaries_folder(genre_id: Option<String>) -> Result<String, String> {
    let cfg_dir = default_config_dir();
    let catalog = GenreCatalog::load_from_dir(&cfg_dir)
        .map_err(|e| map_cmd_err("open_glossaries_folder", e))?;
    let target = genre_id
        .as_deref()
        .and_then(|id| catalog.find(id))
        .and_then(|g| {
            catalog
                .resolve_glossary_path(g)
                .parent()
                .map(Path::to_path_buf)
        })
        .unwrap_or_else(|| cfg_dir.join("glossaries"));
    open_directory_in_os_explorer(&target)
        .map(|p| p.display().to_string())
        .map_err(|e| map_cmd_err("open_glossaries_folder", e))
}

#[tauri::command]
pub fn open_model_profiles_folder() -> Result<String, String> {
    let cfg_dir = default_config_dir();
    let _ = ModelProfileCatalog::load_from_dir(&cfg_dir);
    open_directory_in_os_explorer(&cfg_dir)
        .map(|p| p.display().to_string())
        .map_err(|e| map_cmd_err("open_model_profiles_folder", e))
}

#[tauri::command]
pub fn list_model_profiles() -> Result<Vec<ModelProfile>, String> {
    list_model_profiles_inner(&default_config_dir())
        .map_err(|e| map_cmd_err("list_model_profiles", e))
}

#[tauri::command]
pub fn create_model_profile(profile: ModelProfile) -> Result<ModelProfile, String> {
    create_model_profile_inner(&default_config_dir(), profile)
        .map_err(|e| map_cmd_err("create_model_profile", e))
}

#[tauri::command]
pub async fn update_model_profile(
    profile: ModelProfile,
    active_project_dir: Option<String>,
) -> Result<ModelProfile, String> {
    let proj_path = active_project_dir
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    update_model_profile_inner(&default_config_dir(), profile, proj_path.as_deref())
        .await
        .map_err(|e| map_cmd_err("update_model_profile", e))
}

#[tauri::command]
pub fn delete_model_profile(id: String) -> Result<Vec<ModelProfile>, String> {
    delete_model_profile_inner(&default_config_dir(), &id)
        .map_err(|e| map_cmd_err("delete_model_profile", e))
}

#[tauri::command]
pub fn reset_builtin_model_profile(id: String) -> Result<ModelProfile, String> {
    reset_builtin_model_profile_inner(&default_config_dir(), &id)
        .map_err(|e| map_cmd_err("reset_builtin_model_profile", e))
}

#[tauri::command]
pub fn export_model_profiles(
    profile_id: Option<String>,
    format: String,
) -> Result<ExportedModelProfilesDto, String> {
    export_model_profiles_inner(&default_config_dir(), profile_id.as_deref(), &format)
        .map_err(|e| map_cmd_err("export_model_profiles", e))
}

#[tauri::command]
pub fn import_model_profiles(
    content: String,
    format_hint: Option<String>,
) -> Result<Vec<ModelProfile>, String> {
    import_model_profiles_inner(&default_config_dir(), &content, format_hint.as_deref())
        .map_err(|e| map_cmd_err("import_model_profiles", e))
}

#[tauri::command]
pub async fn probe_llm_environment(
    provider: LlmProviderKind,
    base_url: String,
    preferred_model: Option<String>,
    user_fallback_ctx: u32,
    api_key: Option<String>,
) -> Result<LlmEnvironmentProbeDto, String> {
    let p = create_provider_with_retry(provider, &base_url, api_key, RetryPolicy::none())
        .map_err(|e| map_cmd_err("probe_llm_environment", e))?;
    probe_llm_environment_with_provider(
        p.as_ref(),
        provider,
        &base_url,
        preferred_model.as_deref(),
        user_fallback_ctx,
        &default_config_dir(),
    )
    .await
    .map_err(|e| map_cmd_err("probe_llm_environment", e))
}

#[tauri::command]
pub fn get_app_settings() -> Result<AppSettings, String> {
    get_app_settings_inner(&default_config_dir()).map_err(|e| map_cmd_err("get_app_settings", e))
}

#[tauri::command]
pub fn save_app_settings(settings: AppSettings) -> Result<AppSettings, String> {
    save_app_settings_inner(&default_config_dir(), settings)
        .map_err(|e| map_cmd_err("save_app_settings", e))
}

#[tauri::command]
pub fn list_error_logs() -> ErrorLogSummary {
    inspect_error_logs(&default_log_dir(), 80)
}

#[tauri::command]
pub async fn check_app_update(github_repo: Option<String>) -> Result<UpdateCheckResult, String> {
    let repo = github_repo
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| AppSettings::load_default().github_repo);
    check_for_update(&repo)
        .await
        .map_err(|e| map_cmd_err("check_app_update", e))
}

#[tauri::command]
pub async fn apply_app_update(check: UpdateCheckResult) -> Result<UpdateInstallResult, String> {
    download_and_apply_update(&check)
        .await
        .map_err(|e| map_cmd_err("apply_app_update", e))
}

#[tauri::command]
pub fn restart_app(app: tauri::AppHandle) -> Result<(), String> {
    let current = std::env::current_exe().map_err(|e| map_cmd_err("restart_app", e))?;
    let target_exe = resolve_restart_executable(&current);
    if !target_exe.is_file() {
        return Err(map_cmd_err(
            "restart_app",
            format!("restart executable not found: {}", target_exe.display()),
        ));
    }

    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    std::process::Command::new(&target_exe)
        .args(&args)
        .spawn()
        .map_err(|e| map_cmd_err("restart_app", e))?;

    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(80));
        app.exit(0);
    });
    Ok(())
}

#[tauri::command]
pub fn list_genres() -> Result<Vec<GenreProfile>, String> {
    list_genres_inner(&default_config_dir()).map_err(|e| map_cmd_err("list_genres", e))
}

#[tauri::command]
pub fn save_genre(profile: GenreProfile) -> Result<GenreProfile, String> {
    save_genre_inner(&default_config_dir(), profile).map_err(|e| map_cmd_err("save_genre", e))
}

#[tauri::command]
pub fn delete_genre(id: String) -> Result<Vec<GenreProfile>, String> {
    delete_genre_inner(&default_config_dir(), &id).map_err(|e| map_cmd_err("delete_genre", e))
}

#[tauri::command]
pub fn reset_builtin_genre(id: String) -> Result<GenreProfile, String> {
    reset_builtin_genre_inner(&default_config_dir(), &id)
        .map_err(|e| map_cmd_err("reset_builtin_genre", e))
}

#[tauri::command]
pub fn get_genre_glossary(id: String) -> Result<GenreGlossaryDto, String> {
    get_genre_glossary_inner(&default_config_dir(), &id)
        .map_err(|e| map_cmd_err("get_genre_glossary", e))
}

#[tauri::command]
pub fn save_genre_glossary(id: String, content: String) -> Result<GenreGlossaryDto, String> {
    save_genre_glossary_inner(&default_config_dir(), &id, &content)
        .map_err(|e| map_cmd_err("save_genre_glossary", e))
}

#[tauri::command]
pub async fn resolve_model_context_limit(
    provider: LlmProviderKind,
    base_url: String,
    model: String,
    user_fallback: u32,
    api_key: Option<String>,
) -> Result<ResolvedContextLimit, String> {
    let p = create_provider_with_retry(provider, base_url, api_key, RetryPolicy::none())
        .map_err(|e| map_cmd_err("resolve_model_context_limit", e))?;
    Ok(resolve_effective_context_limit(p.as_ref(), &model, user_fallback, 512).await)
}

#[tauri::command]
pub async fn check_llm_health(
    provider: LlmProviderKind,
    base_url: String,
    api_key: Option<String>,
) -> Result<ProviderHealth, String> {
    let p = create_provider_with_retry(provider, base_url, api_key, RetryPolicy::none())
        .map_err(|e| map_cmd_err("check_llm_health", e))?;
    let mut health = p
        .health_check()
        .await
        .map_err(|e| map_cmd_err("check_llm_health", e))?;
    let loaded = p
        .list_loaded_models()
        .await
        .map_err(|e| map_cmd_err("check_llm_health", e))?;
    health.available_models = loaded.iter().map(|m| m.id.clone()).collect();
    Ok(health)
}

#[tauri::command]
pub async fn list_workspace_projects(
    workspace_dir: String,
) -> Result<Vec<WorkspaceProjectItem>, String> {
    let resolved = resolve_workspace_dir(&workspace_dir);
    list_workspace_projects_inner(&resolved)
        .await
        .map_err(|e| map_cmd_err("list_workspace_projects", e))
}

#[tauri::command]
pub async fn create_project(
    state: tauri::State<'_, AppState>,
    input: CreateProjectInput,
    api_key: Option<String>,
) -> Result<CreatedProjectDto, String> {
    let needs_identity = input.title.trim().is_empty() || input.slug.trim().is_empty();
    let probe_provider = create_provider_with_retry(
        input.provider,
        &input.base_url,
        api_key.clone(),
        RetryPolicy::none(),
    )
    .ok();

    if needs_identity {
        let (_guard, cancel) = state.begin_operation()?;
        state.events.emit(PipelineEvent::StageStarted {
            project_id: 0,
            stage: "identity".to_string(),
            message: "Auto-generating novel title and slug from topic prompt...".to_string(),
        });
        let provider = make_provider_from_settings(input.provider, &input.base_url, api_key)?;
        let res = create_project_with_provider(
            input,
            Some(provider.as_ref()),
            probe_provider.as_deref(),
            &default_config_dir(),
            cancel,
        )
        .await;
        match res {
            Ok(dto) => {
                state.events.emit(PipelineEvent::StageCompleted {
                    project_id: 0,
                    stage: "identity".to_string(),
                });
                Ok(dto)
            }
            Err(err) => {
                let msg = map_cmd_err("create_project", err);
                state.events.emit(PipelineEvent::Error {
                    stage: "identity".to_string(),
                    recoverable: true,
                    message: msg.clone(),
                });
                Err(msg)
            }
        }
    } else {
        create_project_with_provider(
            input,
            None,
            probe_provider.as_deref(),
            &default_config_dir(),
            CancellationToken::new(),
        )
        .await
        .map_err(|e| map_cmd_err("create_project", e))
    }
}

#[tauri::command]
pub async fn get_project_snapshot(project_dir: String) -> Result<ProjectSnapshot, String> {
    get_project_snapshot_inner(Path::new(&project_dir))
        .await
        .map_err(|e| map_cmd_err("get_project_snapshot", e))
}

#[tauri::command]
pub async fn run_synopsis(
    state: tauri::State<'_, AppState>,
    project_dir: String,
    api_key: Option<String>,
) -> Result<Project, String> {
    let (_guard, cancel) = state.begin_operation()?;
    let (db, storage, project, prompts) = load_project_bundle(Path::new(&project_dir))
        .await
        .map_err(|e| map_cmd_err("run_synopsis", e))?;
    let provider =
        make_provider_from_settings(project.llm_provider, &project.llm_base_url, api_key)?;
    let ctx = PipelineContext {
        db: &db,
        storage: &storage,
        provider: provider.as_ref(),
        prompts: &prompts,
        events: &state.events,
    };
    generate_synopsis(&ctx, project.id, cancel)
        .await
        .map_err(|e| map_cmd_err("run_synopsis", e))
}

#[tauri::command]
pub async fn save_and_sync_synopsis(
    project_dir: String,
    synopsis_text: String,
    _api_key: Option<String>,
) -> Result<bool, String> {
    save_synopsis_inner(Path::new(&project_dir), &synopsis_text)
        .await
        .map_err(|e| map_cmd_err("save_and_sync_synopsis", e))
}

#[tauri::command]
pub async fn run_treatments(
    state: tauri::State<'_, AppState>,
    project_dir: String,
    api_key: Option<String>,
) -> Result<Vec<Chapter>, String> {
    let (_guard, cancel) = state.begin_operation()?;
    let (db, storage, project, prompts) = load_project_bundle(Path::new(&project_dir))
        .await
        .map_err(|e| map_cmd_err("run_treatments", e))?;
    let provider =
        make_provider_from_settings(project.llm_provider, &project.llm_base_url, api_key)?;
    let ctx = PipelineContext {
        db: &db,
        storage: &storage,
        provider: provider.as_ref(),
        prompts: &prompts,
        events: &state.events,
    };
    generate_treatments_cancellable(&ctx, project.id, cancel)
        .await
        .map_err(|e| map_cmd_err("run_treatments", e))
}

#[tauri::command]
pub async fn import_yaml_treatment(
    state: tauri::State<'_, AppState>,
    project_dir: String,
    yaml_content: String,
) -> Result<Vec<Chapter>, String> {
    let (db, storage, project, prompts) = load_project_bundle(Path::new(&project_dir))
        .await
        .map_err(|e| map_cmd_err("import_yaml_treatment", e))?;
    let provider = make_provider_from_settings(project.llm_provider, &project.llm_base_url, None)?;
    let ctx = PipelineContext {
        db: &db,
        storage: &storage,
        provider: provider.as_ref(),
        prompts: &prompts,
        events: &state.events,
    };
    import_treatment_yaml(&ctx, project.id, &yaml_content)
        .await
        .map_err(|e| map_cmd_err("import_yaml_treatment", e))
}

#[tauri::command]
pub async fn run_draft(
    state: tauri::State<'_, AppState>,
    project_dir: String,
    chapter_number: Option<i64>,
    api_key: Option<String>,
) -> Result<Vec<Chapter>, String> {
    let (_guard, cancel) = state.begin_operation()?;
    let (db, storage, project, prompts) = load_project_bundle(Path::new(&project_dir))
        .await
        .map_err(|e| map_cmd_err("run_draft", e))?;
    let provider =
        make_provider_from_settings(project.llm_provider, &project.llm_base_url, api_key)?;
    let ctx = PipelineContext {
        db: &db,
        storage: &storage,
        provider: provider.as_ref(),
        prompts: &prompts,
        events: &state.events,
    };
    if let Some(ch) = chapter_number {
        let one = draft_chapter(&ctx, project.id, ch, cancel)
            .await
            .map_err(|e| map_cmd_err("run_draft", e))?;
        Ok(vec![one])
    } else {
        draft_all_remaining(&ctx, project.id, cancel)
            .await
            .map_err(|e| map_cmd_err("run_draft", e))
    }
}

#[tauri::command]
pub async fn run_full_auto(
    state: tauri::State<'_, AppState>,
    project_dir: String,
    options: Option<FullAutoOptionsInput>,
    api_key: Option<String>,
) -> Result<FullAutoResult, String> {
    let (_guard, cancel) = state.begin_operation()?;
    let (db, storage, project, prompts) = load_project_bundle(Path::new(&project_dir))
        .await
        .map_err(|e| map_cmd_err("run_full_auto", e))?;
    let provider =
        make_provider_from_settings(project.llm_provider, &project.llm_base_url, api_key)?;
    let ctx = PipelineContext {
        db: &db,
        storage: &storage,
        provider: provider.as_ref(),
        prompts: &prompts,
        events: &state.events,
    };
    let opts = options.unwrap_or_default();
    let include_proofread = opts.include_proofread.unwrap_or(true);
    let cfg = FullAutoConfig {
        start_stage: opts.start_stage.unwrap_or(1),
        end_stage: opts.end_stage.unwrap_or(6),
        include_overlap_audit: include_proofread && opts.include_overlap_audit.unwrap_or(true),
        include_proofread,
        export_txt: opts.export_txt.unwrap_or(true),
        ..Default::default()
    };
    run_full_auto_pipeline(&ctx, project.id, &cfg, cancel)
        .await
        .map_err(|e| map_cmd_err("run_full_auto", e))
}

#[tauri::command]
pub fn cancel_active_task(state: tauri::State<'_, AppState>) -> bool {
    state.cancel_active()
}

#[allow(clippy::too_many_arguments)]
#[tauri::command]
pub async fn run_proofread(
    state: tauri::State<'_, AppState>,
    project_dir: String,
    chapter_number: Option<i64>,
    min_retention: f64,
    audit_mode: Option<String>,
    window_size: Option<usize>,
    use_llm_audit: Option<bool>,
    api_key: Option<String>,
) -> Result<ProofreadRunDto, String> {
    let (_guard, cancel) = state.begin_operation()?;
    let (db, storage, project, prompts) = load_project_bundle(Path::new(&project_dir))
        .await
        .map_err(|e| map_cmd_err("run_proofread", e))?;
    let provider =
        make_provider_from_settings(project.llm_provider, &project.llm_base_url, api_key)?;
    let ctx = PipelineContext {
        db: &db,
        storage: &storage,
        provider: provider.as_ref(),
        prompts: &prompts,
        events: &state.events,
    };

    let mode = audit_mode.as_deref().unwrap_or("both");
    let overlap_options = OverlapAuditOptions {
        run_batch_window: mode == "batch" || mode == "both",
        run_slice_compare: mode == "slice" || mode == "both",
        window_size: window_size.unwrap_or(3).clamp(2, 3),
        use_llm_semantic: use_llm_audit.unwrap_or(true),
        ..Default::default()
    };
    let cfg = ProofreadConfig {
        min_retention_ratio: min_retention.clamp(0.4, 0.95),
        run_overlap_audit: true,
        overlap_options,
        ..Default::default()
    };

    let dto = if let Some(ch) = chapter_number {
        let s = proofread_chapter_cancellable(&ctx, project.id, ch, &cfg, cancel)
            .await
            .map_err(|e| map_cmd_err("run_proofread", e))?;
        let overlap_report_text = fs::read_to_string(
            s.overlap_report_path
                .unwrap_or_else(|| storage.root_dir().join("04_reviews/overlap_report.txt")),
        )
        .unwrap_or_default();
        ProofreadRunDto {
            chapters_proofread: 1,
            total_applied: s.applied_count,
            total_rejected: s.rejected_count,
            remaining_foreign_hits: s.remaining_foreign_hits,
            overlap_findings: s.overlap_findings_count,
            foreign_script_hits: s.remaining_foreign_hits,
            meta_artifact_hits: 0,
            overlap_report_text,
        }
    } else {
        let all = proofread_all_chapters_with_audit_cancellable(&ctx, project.id, &cfg, cancel)
            .await
            .map_err(|e| map_cmd_err("run_proofread", e))?;
        let overlap_report_text = fs::read_to_string(
            all.overlap_summary
                .as_ref()
                .map(|o| o.report_path.clone())
                .unwrap_or_else(|| storage.root_dir().join("04_reviews/overlap_report.txt")),
        )
        .unwrap_or_default();
        ProofreadRunDto {
            chapters_proofread: all.chapters.len(),
            total_applied: all.chapters.iter().map(|c| c.applied_count).sum(),
            total_rejected: all.chapters.iter().map(|c| c.rejected_count).sum(),
            remaining_foreign_hits: all.chapters.iter().map(|c| c.remaining_foreign_hits).sum(),
            overlap_findings: all.overlap_summary.as_ref().map_or(0, |o| o.total_findings),
            foreign_script_hits: all
                .overlap_summary
                .as_ref()
                .map_or(0, |o| o.foreign_script_hits),
            meta_artifact_hits: all
                .overlap_summary
                .as_ref()
                .map_or(0, |o| o.meta_artifact_hits),
            overlap_report_text,
        }
    };

    Ok(dto)
}

#[tauri::command]
pub async fn get_chapter_diff_view(
    project_dir: String,
    chapter_number: i64,
) -> Result<ChapterDiffView, String> {
    get_chapter_diff_view_inner(Path::new(&project_dir), chapter_number)
        .await
        .map_err(|e| map_cmd_err("get_chapter_diff_view", e))
}

#[tauri::command]
pub async fn override_revision_patch(
    project_dir: String,
    chapter_number: i64,
    patch_id: i64,
    apply: bool,
) -> Result<ChapterDiffView, String> {
    override_revision_patch_inner(Path::new(&project_dir), chapter_number, patch_id, apply)
        .await
        .map_err(|e| map_cmd_err("override_revision_patch", e))
}

#[tauri::command]
pub async fn run_export(project_dir: String, format: String) -> Result<Vec<String>, String> {
    run_export_inner(Path::new(&project_dir), &format)
        .await
        .map_err(|e| map_cmd_err("run_export", e))
}

// -----------------------------------------------------------------------------
// Pure testable service implementations
// -----------------------------------------------------------------------------

pub(crate) fn get_app_settings_inner(config_dir: &Path) -> anyhow::Result<AppSettings> {
    Ok(AppSettings::load_from_dir(config_dir)?)
}

pub(crate) fn save_app_settings_inner(
    config_dir: &Path,
    settings: AppSettings,
) -> anyhow::Result<AppSettings> {
    settings.save_to_dir(config_dir)?;
    Ok(settings)
}

pub(crate) fn list_model_profiles_inner(config_dir: &Path) -> anyhow::Result<Vec<ModelProfile>> {
    let catalog = ModelProfileCatalog::load_from_dir(config_dir)?;
    Ok(catalog.list().to_vec())
}

pub(crate) fn create_model_profile_inner(
    config_dir: &Path,
    profile: ModelProfile,
) -> anyhow::Result<ModelProfile> {
    let mut catalog = ModelProfileCatalog::load_from_dir(config_dir)?;
    Ok(catalog.create_custom(profile)?)
}

pub(crate) async fn update_model_profile_inner(
    config_dir: &Path,
    profile: ModelProfile,
    active_project_dir: Option<&Path>,
) -> anyhow::Result<ModelProfile> {
    let mut catalog = ModelProfileCatalog::load_from_dir(config_dir)?;
    let updated = catalog.update_existing(profile)?;

    if let Some(proj_dir) = active_project_dir {
        if proj_dir.join("project.toml").is_file() {
            let storage = ProjectStorage::new(proj_dir);
            if let Ok(mut cfg) = storage.read_project_toml() {
                if cfg.model_profile.id.eq_ignore_ascii_case(&updated.id) {
                    cfg.model_profile = updated.clone();
                    if cfg.validate().is_ok() {
                        let _ = storage.write_project_toml(&cfg);
                        if let Ok(db) = Database::connect(&storage.db_path()).await {
                            if let Ok(project) = db.get_project_by_slug(&cfg.slug).await {
                                if let Ok(json_str) = serde_json::to_string(&updated) {
                                    let _ = db
                                        .update_project_model_profile(project.id, &json_str)
                                        .await;
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    Ok(updated)
}

pub(crate) fn delete_model_profile_inner(
    config_dir: &Path,
    id: &str,
) -> anyhow::Result<Vec<ModelProfile>> {
    let mut catalog = ModelProfileCatalog::load_from_dir(config_dir)?;
    catalog.delete(id)?;
    Ok(catalog.list().to_vec())
}

pub(crate) fn reset_builtin_model_profile_inner(
    config_dir: &Path,
    id: &str,
) -> anyhow::Result<ModelProfile> {
    let mut catalog = ModelProfileCatalog::load_from_dir(config_dir)?;
    Ok(catalog.reset_builtin(id)?)
}

pub(crate) fn export_model_profiles_inner(
    config_dir: &Path,
    profile_id: Option<&str>,
    format: &str,
) -> anyhow::Result<ExportedModelProfilesDto> {
    let catalog = ModelProfileCatalog::load_from_dir(config_dir)?;
    let fmt = ProfileShareFormat::from_str_name(format)?;
    let file_stem = match profile_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(id) => {
            let clean = sanitize_profile_id(id);
            format!(
                "narratide-profile-{}",
                if clean.is_empty() { "custom" } else { &clean }
            )
        }
        None => "narratide-profiles-all".to_string(),
    };
    let out_path = config_dir
        .join("exports")
        .join(format!("{file_stem}.{}", fmt.extension()));
    let (saved_path, content) = catalog.export_to_file(profile_id, fmt, &out_path)?;
    Ok(ExportedModelProfilesDto {
        file_path: saved_path.display().to_string(),
        format: fmt.extension().to_string(),
        content,
    })
}

pub(crate) fn import_model_profiles_inner(
    config_dir: &Path,
    content: &str,
    format_hint: Option<&str>,
) -> anyhow::Result<Vec<ModelProfile>> {
    let mut catalog = ModelProfileCatalog::load_from_dir(config_dir)?;
    let hint = match format_hint.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => Some(ProfileShareFormat::from_str_name(raw)?),
        None => None,
    };
    Ok(catalog.import_from_str(content, hint)?)
}

pub(crate) async fn probe_llm_environment_with_provider(
    provider: &dyn LlmProvider,
    kind: LlmProviderKind,
    base_url: &str,
    preferred_model: Option<&str>,
    user_fallback_ctx: u32,
    config_dir: &Path,
) -> anyhow::Result<LlmEnvironmentProbeDto> {
    let mut models = provider.list_loaded_models().await?;
    if models.is_empty() {
        anyhow::bail!("{NO_LOADED_MODEL_ERROR}");
    }

    let available_models: Vec<String> = models.iter().map(|m| m.id.clone()).collect();
    let pref = preferred_model.map(str::trim).filter(|s| !s.is_empty());
    let selected_model = pref
        .and_then(|needle| {
            models
                .iter()
                .find(|m| m.id == needle)
                .or_else(|| models.iter().find(|m| m.id.eq_ignore_ascii_case(needle)))
                .map(|m| m.id.clone())
        })
        .unwrap_or_else(|| models[0].id.clone());

    let fallback_ctx = user_fallback_ctx.max(2_048);
    let spec = provider
        .resolve_model_spec(&selected_model, fallback_ctx, 512)
        .await?;

    if let Some(m) = models.iter_mut().find(|m| m.id == selected_model) {
        if spec.context_source == ContextLimitSource::ApiDetected {
            m.context_length = Some(spec.context_limit);
        }
        if m.parameter_billions.is_none() {
            m.parameter_billions = spec.parameter_billions;
            m.parameter_source = spec.parameter_source;
        }
    }

    let catalog = ModelProfileCatalog::load_from_dir(config_dir)?;
    let matches = spec
        .parameter_billions
        .map(|b| catalog.match_by_param_size(b))
        .unwrap_or_default();

    let (matching_profile_ids, selected_profile_id, ambiguous_profile_match) = if matches.len() > 1
    {
        let ids: Vec<String> = matches.iter().map(|p| p.id.clone()).collect();
        let first = ids[0].clone();
        (ids, first, true)
    } else if matches.len() == 1 {
        let id = matches[0].id.clone();
        (vec![id.clone()], id, false)
    } else {
        let fallback_id = if catalog.find("medium").is_some() {
            "medium".to_string()
        } else {
            catalog
                .list()
                .first()
                .map(|p| p.id.clone())
                .unwrap_or_else(|| "medium".to_string())
        };
        (vec![fallback_id.clone()], fallback_id, false)
    };

    let context_limit_source = match spec.context_source {
        ContextLimitSource::ApiDetected => "api_detected".to_string(),
        ContextLimitSource::UserFallback => "user_fallback".to_string(),
    };
    let parameter_source = spec.parameter_source.map(|s| match s {
        ParameterSizeSource::ApiReported => "api_reported".to_string(),
        ParameterSizeSource::ModelIdParsed => "model_id_parsed".to_string(),
    });

    Ok(LlmEnvironmentProbeDto {
        ok: true,
        provider: kind,
        base_url: base_url.to_string(),
        detail: format!("connected ({} loaded models)", available_models.len()),
        available_models,
        models,
        selected_model,
        context_limit: spec.context_limit,
        context_limit_source,
        parameter_billions: spec.parameter_billions,
        parameter_source,
        selected_profile_id,
        matching_profile_ids,
        ambiguous_profile_match,
    })
}

pub(crate) fn list_genres_inner(config_dir: &Path) -> anyhow::Result<Vec<GenreProfile>> {
    let catalog = GenreCatalog::load_from_dir(config_dir)?;
    Ok(catalog.list().to_vec())
}

pub(crate) fn save_genre_inner(
    config_dir: &Path,
    profile: GenreProfile,
) -> anyhow::Result<GenreProfile> {
    let mut catalog = GenreCatalog::load_from_dir(config_dir)?;
    Ok(catalog.upsert(profile)?)
}

pub(crate) fn delete_genre_inner(config_dir: &Path, id: &str) -> anyhow::Result<Vec<GenreProfile>> {
    let mut catalog = GenreCatalog::load_from_dir(config_dir)?;
    catalog.delete(id)?;
    Ok(catalog.list().to_vec())
}

pub(crate) fn reset_builtin_genre_inner(
    config_dir: &Path,
    id: &str,
) -> anyhow::Result<GenreProfile> {
    let mut catalog = GenreCatalog::load_from_dir(config_dir)?;
    Ok(catalog.reset_builtin(id)?)
}

pub(crate) fn get_genre_glossary_inner(
    config_dir: &Path,
    id: &str,
) -> anyhow::Result<GenreGlossaryDto> {
    let catalog = GenreCatalog::load_from_dir(config_dir)?;
    let (path, content) = catalog.read_glossary_text(id)?;
    let entry_count = parse_glossary_entries(&content).len();
    Ok(GenreGlossaryDto {
        id: id.to_string(),
        file_path: path.display().to_string(),
        content,
        entry_count,
    })
}

pub(crate) fn save_genre_glossary_inner(
    config_dir: &Path,
    id: &str,
    content: &str,
) -> anyhow::Result<GenreGlossaryDto> {
    let catalog = GenreCatalog::load_from_dir(config_dir)?;
    let path = catalog.save_glossary_text(id, content)?;
    let entry_count = parse_glossary_entries(content).len();
    Ok(GenreGlossaryDto {
        id: id.to_string(),
        file_path: path.display().to_string(),
        content: content.to_string(),
        entry_count,
    })
}

pub(crate) async fn list_workspace_projects_inner(
    workspace_dir: &Path,
) -> anyhow::Result<Vec<WorkspaceProjectItem>> {
    if !workspace_dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut items = Vec::new();
    for entry in fs::read_dir(workspace_dir)? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_dir() || !path.join("project.toml").is_file() {
            continue;
        }
        let storage = ProjectStorage::new(&path);
        if let Ok(cfg) = storage.read_project_toml() {
            let db_path = storage.db_path();
            let (current_stage, db_genre) = if db_path.is_file() {
                let db = Database::connect(&db_path).await?;
                db.get_project_by_slug(&cfg.slug)
                    .await
                    .map(|p| (format!("{:?}", p.current_stage), p.genre))
                    .unwrap_or_else(|_| ("UNKNOWN".to_string(), String::new()))
            } else {
                ("TOPIC_SETUP".to_string(), String::new())
            };
            let genre = if !cfg.genre.trim().is_empty() {
                cfg.genre
            } else {
                db_genre
            };
            items.push(WorkspaceProjectItem {
                project_dir: path.display().to_string(),
                slug: cfg.slug,
                title: cfg.title,
                genre,
                target_chapters: i64::from(cfg.target_chapters),
                current_stage,
                llm_model: cfg.llm_model,
            });
        }
    }
    items.sort_by(|a, b| a.slug.cmp(&b.slug));
    Ok(items)
}

#[cfg(test)]
pub(crate) async fn create_project_inner(
    input: CreateProjectInput,
    config_dir: &Path,
) -> anyhow::Result<CreatedProjectDto> {
    create_project_with_provider(input, None, None, config_dir, CancellationToken::new()).await
}

pub(crate) async fn create_project_with_provider(
    input: CreateProjectInput,
    identity_provider: Option<&dyn LlmProvider>,
    context_probe_provider: Option<&dyn LlmProvider>,
    config_dir: &Path,
    cancel: CancellationToken,
) -> anyhow::Result<CreatedProjectDto> {
    let auto_generated_title = input.title.trim().is_empty();
    let auto_generated_slug = input.slug.trim().is_empty();
    let workspace_path = resolve_workspace_dir(&input.workspace_dir);
    let prompts = PromptEngine::new();

    let profile_catalog = ModelProfileCatalog::load_from_dir(config_dir)?;
    let model_profile = profile_catalog.resolve_or_builtin(&input.profile);

    let (resolved_ctx, ctx_source) = match context_probe_provider {
        Some(probe) => {
            let res = resolve_effective_context_limit(
                probe,
                &input.model,
                input.context_limit,
                model_profile.safe_output_tokens + 512,
            )
            .await;
            let src = match res.source {
                ContextLimitSource::ApiDetected => "api_detected".to_string(),
                ContextLimitSource::UserFallback => "user_fallback".to_string(),
            };
            (res.context_limit, src)
        }
        None => (input.context_limit, "user_fallback".to_string()),
    };

    let identity = resolve_project_identity_with_profile(
        identity_provider,
        &prompts,
        &workspace_path,
        &input.model,
        resolved_ctx,
        Some(&model_profile),
        &input.topic_prompt,
        Some(&input.title),
        Some(&input.slug),
        cancel,
    )
    .await?;

    let mut genre_id = input.genre_id.trim().to_string();
    let mut genre_name = input.genre_name.trim().to_string();
    let mut glossary_text = input
        .glossary_text
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    if let Ok(catalog) = GenreCatalog::load_from_dir(config_dir) {
        let matched = if !genre_id.is_empty() {
            catalog.find(&genre_id)
        } else if !genre_name.is_empty() {
            catalog.find(&genre_name)
        } else {
            None
        };
        if let Some(g) = matched {
            if genre_id.is_empty() {
                genre_id = g.id.clone();
            }
            if genre_name.is_empty() {
                genre_name = g.name_ko.clone();
            }
            if glossary_text.is_none() {
                if let Ok((_, content)) = catalog.read_glossary_text(&g.id) {
                    if !content.trim().is_empty() {
                        glossary_text = Some(content);
                    }
                }
            }
        }
    }

    let config = ProjectConfig {
        slug: identity.slug.clone(),
        title: identity.title.clone(),
        genre_id,
        genre: genre_name.clone(),
        target_chapters: input.target_chapters,
        chapter_min_chars: input.chapter_min_chars,
        chapter_max_chars: input.chapter_max_chars,
        llm_provider: input.provider,
        llm_base_url: input.base_url,
        llm_model: input.model,
        context_limit: resolved_ctx,
        model_profile,
    };
    let project_dir = workspace_path.join(&identity.slug);
    let storage = ProjectStorage::new(&project_dir);
    let db = Database::connect(&storage.db_path()).await?;
    create_project_workspace_with_glossary(
        &db,
        &storage,
        &config,
        &input.topic_prompt,
        &input.system_prompt,
        glossary_text.as_deref(),
    )
    .await?;

    Ok(CreatedProjectDto {
        project_dir: project_dir.display().to_string(),
        slug: identity.slug,
        title: identity.title,
        genre: genre_name,
        context_limit: resolved_ctx,
        context_limit_source: ctx_source,
        auto_generated_title,
        auto_generated_slug,
    })
}

pub(crate) async fn save_synopsis_inner(
    project_dir: &Path,
    synopsis_text: &str,
) -> anyhow::Result<bool> {
    let (db, storage, project, _) = load_project_bundle(project_dir).await?;
    save_synopsis_direct(&db, &storage, project.id, synopsis_text).await?;
    Ok(true)
}

pub(crate) async fn get_project_snapshot_inner(
    project_dir: &Path,
) -> anyhow::Result<ProjectSnapshot> {
    let (db, storage, project, _) = load_project_bundle(project_dir).await?;
    let characters = db.list_characters(project.id).await?;
    let chapters = db.list_chapters(project.id).await?;
    let plot_threads = db.list_all_plot_threads(project.id).await?;
    let overlap_reports = db.list_overlap_reports(project.id).await?;

    let synopsis_file_text =
        fs::read_to_string(storage.root_dir().join("01_synopsis/synopsis.txt")).unwrap_or_default();
    let overlap_report_text =
        fs::read_to_string(storage.root_dir().join("04_reviews/overlap_report.txt"))
            .unwrap_or_default();

    Ok(ProjectSnapshot {
        project,
        characters,
        chapters,
        plot_threads,
        overlap_reports,
        synopsis_file_text,
        overlap_report_text,
    })
}

pub(crate) async fn get_chapter_diff_view_inner(
    project_dir: &Path,
    chapter_number: i64,
) -> anyhow::Result<ChapterDiffView> {
    let (db, storage, project, _) = load_project_bundle(project_dir).await?;
    let chapter = db.get_chapter(project.id, chapter_number).await?;
    let patches = db.list_revision_patches(chapter.id).await?;
    let diff_log_text = fs::read_to_string(
        storage
            .root_dir()
            .join(format!("04_reviews/diffs/ep_{chapter_number:03}_diff.txt")),
    )
    .unwrap_or_default();

    Ok(ChapterDiffView {
        chapter_number: chapter.chapter_number,
        title: chapter.title,
        draft_content: chapter.draft_content,
        revised_content: chapter.revised_content,
        patches,
        diff_log_text,
    })
}

pub(crate) async fn override_revision_patch_inner(
    project_dir: &Path,
    chapter_number: i64,
    patch_id: i64,
    apply: bool,
) -> anyhow::Result<ChapterDiffView> {
    let (db, storage, project, _) = load_project_bundle(project_dir).await?;
    let chapter = db.get_chapter(project.id, chapter_number).await?;
    let patches = db.list_revision_patches(chapter.id).await?;
    let patch = patches
        .into_iter()
        .find(|p| p.id == patch_id)
        .ok_or_else(|| anyhow::anyhow!("patch id {patch_id} not found"))?;

    if apply {
        let base_text = if chapter.revised_content.trim().is_empty() {
            &chapter.draft_content
        } else {
            &chapter.revised_content
        };

        let mut paragraphs: Vec<String> = base_text
            .split("\n\n")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .collect();

        let p_idx = usize::try_from(patch.paragraph_index - 1)
            .map_err(|_| anyhow::anyhow!("invalid paragraph_index"))?;
        let para = paragraphs
            .get_mut(p_idx)
            .ok_or_else(|| anyhow::anyhow!("paragraph index out of range"))?;

        if !para.contains(&patch.original_span) {
            anyhow::bail!(
                "original_span not found in paragraph {}",
                patch.paragraph_index
            );
        }
        *para = para.replacen(&patch.original_span, &patch.revised_span, 1);

        let updated_text = paragraphs.join("\n\n");
        let char_count = TokenEstimator::count_chars(&updated_text) as i64;
        db.update_revision_patch_status(patch.id, PatchStatus::UserOverridden)
            .await?;
        db.save_chapter_revised(chapter.id, &updated_text, char_count, chapter.status)
            .await?;
        storage.write_revised(chapter_number as u32, &updated_text)?;
    } else {
        db.update_revision_patch_status(patch.id, PatchStatus::RejectedGuardrail)
            .await?;
    }

    get_chapter_diff_view_inner(project_dir, chapter_number).await
}

pub(crate) async fn run_export_inner(
    project_dir: &Path,
    _format: &str,
) -> anyhow::Result<Vec<String>> {
    let (db, storage, project, _) = load_project_bundle(project_dir).await?;
    let p = export_project(&db, &storage, project.id, ExportFormat::Txt).await?;
    Ok(vec![p.display().to_string()])
}

async fn load_project_bundle(
    project_dir: &Path,
) -> anyhow::Result<(Database, ProjectStorage, Project, PromptEngine)> {
    let storage = ProjectStorage::new(project_dir);
    let config = storage.read_project_toml()?;
    let db = Database::connect(&storage.db_path()).await?;
    let project = db.get_project_by_slug(&config.slug).await?;
    let prompts = PromptEngine::with_override_dir(project_dir.join("prompts"))?;
    Ok((db, storage, project, prompts))
}

#[allow(dead_code)]
fn _unused_bus_check(_bus: &EventBus) {}

#[cfg(test)]
mod tests {
    use super::*;
    use narratide_core::db::models::{ChapterStatus, NewChapter, NewRevisionPatch, PatchCategory};
    use narratide_core::settings::AppLanguage;
    use tempfile::tempdir;

    #[tokio::test]
    async fn desktop_backend_creates_lists_snapshots_and_overrides_patch() {
        let ws = tempdir().unwrap();
        let cfg_dir = ws.path().join("config");
        let created = create_project_inner(
            CreateProjectInput {
                workspace_dir: ws.path().display().to_string(),
                slug: "desk-test".to_string(),
                title: "데스크톱 테스트".to_string(),
                genre_id: "wuxia".to_string(),
                genre_name: "무협지".to_string(),
                glossary_text: None,
                topic_prompt: "주제 프롬프트".to_string(),
                system_prompt: "시스템 프롬프트".to_string(),
                target_chapters: 20,
                chapter_min_chars: 2500,
                chapter_max_chars: 5500,
                profile: "medium".to_string(),
                provider: LlmProviderKind::OpenAiCompat,
                base_url: "http://127.0.0.1:1234/v1".to_string(),
                model: "gemma-4-31b".to_string(),
                context_limit: 24_576,
            },
            &cfg_dir,
        )
        .await
        .unwrap();
        assert_eq!(created.genre, "무협지");
        assert_eq!(created.context_limit_source, "user_fallback");
        let proj_dir_str = created.project_dir;
        assert!(Path::new(&proj_dir_str)
            .join("00_prompts/glossary.txt")
            .is_file());

        // Also verify auto title/slug fallback and instant direct synopsis saving.
        let auto_created = create_project_inner(
            CreateProjectInput {
                workspace_dir: ws.path().display().to_string(),
                slug: "".to_string(),
                title: "".to_string(),
                genre_id: String::new(),
                genre_name: String::new(),
                glossary_text: None,
                topic_prompt: "만년설이 내리는 북부 관문에서 사라진 수비대를 찾는 이야기"
                    .to_string(),
                system_prompt: "시스템 프롬프트".to_string(),
                target_chapters: 5,
                chapter_min_chars: 2500,
                chapter_max_chars: 5500,
                profile: "medium".to_string(),
                provider: LlmProviderKind::OpenAiCompat,
                base_url: "http://127.0.0.1:1234/v1".to_string(),
                model: "gemma-4-31b".to_string(),
                context_limit: 24_576,
            },
            &cfg_dir,
        )
        .await
        .unwrap();
        assert!(auto_created.auto_generated_title);
        assert!(auto_created.auto_generated_slug);
        assert!(auto_created.slug.starts_with("novel-"));
        assert!(save_synopsis_inner(
            Path::new(&auto_created.project_dir),
            "1. 배경 설정: 설원.\n2. 인물 설정: 이안, 세라."
        )
        .await
        .unwrap());

        let listed = list_workspace_projects_inner(ws.path()).await.unwrap();
        assert_eq!(listed.len(), 2);
        assert!(listed.iter().any(|p| p.slug == "desk-test"));

        let proj_path = PathBuf::from(&proj_dir_str);
        let (db, storage, project, _) = load_project_bundle(&proj_path).await.unwrap();
        let ch = db
            .upsert_chapter(&NewChapter {
                project_id: project.id,
                chapter_number: 1,
                title: "1화".to_string(),
                treatment_text: "트리트먼트".to_string(),
                treatment_hash: "h".to_string(),
                key_dialogues_json: "[]".to_string(),
                target_chars: 2500,
                status: ChapterStatus::Revised,
            })
            .await
            .unwrap();
        let draft = "첫째 문단입니다.\n\n둘째 문단의 어색한 표현입니다.";
        db.save_chapter_draft(ch.id, draft, 27, "끝", ChapterStatus::Revised)
            .await
            .unwrap();
        db.save_chapter_revised(ch.id, draft, 27, ChapterStatus::Revised)
            .await
            .unwrap();
        storage.write_revised(1, draft).unwrap();

        let patches = db
            .insert_revision_patches(&[NewRevisionPatch {
                chapter_id: ch.id,
                paragraph_index: 2,
                original_span: "어색한 표현입니다.".to_string(),
                revised_span: "매끄러운 문장입니다.".to_string(),
                category: PatchCategory::AwkwardStyle,
                reason: "테스트".to_string(),
                similarity_ratio: 0.65,
                status: PatchStatus::RejectedGuardrail,
            }])
            .await
            .unwrap();

        let snap = get_project_snapshot_inner(&proj_path).await.unwrap();
        assert_eq!(snap.chapters.len(), 1);

        let updated_diff = override_revision_patch_inner(&proj_path, 1, patches[0].id, true)
            .await
            .unwrap();
        assert!(updated_diff
            .revised_content
            .contains("매끄러운 문장입니다."));
        assert_eq!(updated_diff.patches[0].status, PatchStatus::UserOverridden);

        let exported = run_export_inner(&proj_path, "txt").await.unwrap();
        assert_eq!(exported.len(), 1);
        assert!(PathBuf::from(&exported[0]).is_file());
    }

    #[test]
    fn desktop_backend_manages_settings_and_custom_genres() {
        let tmp = tempdir().unwrap();
        let cfg_dir = tmp.path().join("config");

        let defaults = get_app_settings_inner(&cfg_dir).unwrap();
        assert_eq!(defaults.language, AppLanguage::En);

        let updated = save_app_settings_inner(
            &cfg_dir,
            AppSettings {
                language: AppLanguage::Ko,
                ai_retry_count: 4,
                ..defaults
            },
        )
        .unwrap();
        assert_eq!(updated.language, AppLanguage::Ko);
        assert_eq!(get_app_settings_inner(&cfg_dir).unwrap().ai_retry_count, 4);

        let initial_genres = list_genres_inner(&cfg_dir).unwrap();
        assert_eq!(initial_genres.len(), 8);

        let custom = save_genre_inner(
            &cfg_dir,
            GenreProfile {
                id: "academy".to_string(),
                name_ko: "아카데미물".to_string(),
                name_en: "Academy Fantasy".to_string(),
                description: "마법 학원 성장물".to_string(),
                system_prompt: "학원물 전용 시스템 프롬프트".to_string(),
                glossary_file: String::new(),
                builtin: false,
            },
        )
        .unwrap();
        assert_eq!(custom.id, "academy");

        let g_dto = save_genre_glossary_inner(
            &cfg_dir,
            "academy",
            "아르카나: 마법 학원 도시\n마도구: 마력 도구",
        )
        .unwrap();
        assert_eq!(g_dto.entry_count, 2);
        assert_eq!(
            get_genre_glossary_inner(&cfg_dir, "academy")
                .unwrap()
                .entry_count,
            2
        );

        let after_del = delete_genre_inner(&cfg_dir, "academy").unwrap();
        assert_eq!(after_del.len(), 8);
    }

    #[tokio::test]
    async fn desktop_backend_validates_explorer_and_manages_model_profiles() {
        use narratide_core::explorer::validate_directory_path;
        use std::sync::Arc;
        use tokio::sync::mpsc;

        let tmp = tempdir().unwrap();
        let cfg_dir = tmp.path().join("config");

        // Explorer validation must reject nonexistent folders.
        assert!(validate_directory_path(&tmp.path().join("missing-project")).is_err());
        assert!(validate_directory_path(tmp.path()).is_ok());

        // Custom profile creation, duplicate name rejection, and overlapping range match.
        let mut custom = ModelProfile::medium_gemma4_31b();
        custom.id = String::new();
        custom.name = "Custom 30B Range".to_string();
        custom.min_param_b = 25.0;
        custom.max_param_b = 35.0;
        let created = create_model_profile_inner(&cfg_dir, custom.clone()).unwrap();
        assert_eq!(created.id, "custom-30b-range");
        assert!(create_model_profile_inner(&cfg_dir, custom).is_err());

        // Export JSON + YAML and import into a second config dir.
        let exported =
            export_model_profiles_inner(&cfg_dir, Some("custom-30b-range"), "json").unwrap();
        assert!(Path::new(&exported.file_path).is_file());
        let cfg_dir2 = tmp.path().join("config2");
        let imported = import_model_profiles_inner(&cfg_dir2, &exported.content, None).unwrap();
        assert_eq!(imported.len(), 1);
        assert!(import_model_profiles_inner(&cfg_dir2, &exported.content, None).is_err());

        // Probe environment with a mock provider reporting a 31B model -> matches both medium and custom.
        struct MockProbeProvider;
        #[async_trait::async_trait]
        impl LlmProvider for MockProbeProvider {
            async fn generate_stream(
                &self,
                _req: narratide_core::llm::LlmRequest,
                _tx: mpsc::Sender<narratide_core::llm::StreamChunk>,
                _cancel: CancellationToken,
            ) -> narratide_core::error::CoreResult<narratide_core::llm::LlmResponseMeta>
            {
                unreachable!()
            }
            async fn generate_json_raw(
                &self,
                _req: narratide_core::llm::LlmRequest,
                _schema_name: &str,
                _json_schema: serde_json::Value,
            ) -> narratide_core::error::CoreResult<(String, narratide_core::llm::LlmResponseMeta)>
            {
                unreachable!()
            }
            async fn health_check(&self) -> narratide_core::error::CoreResult<ProviderHealth> {
                unreachable!()
            }
            async fn list_models(&self) -> narratide_core::error::CoreResult<Vec<ModelInfo>> {
                Ok(vec![ModelInfo {
                    id: "gemma-4-31b-it".to_string(),
                    owned_by: Some("lmstudio".to_string()),
                    context_length: Some(32_768),
                    parameter_billions: Some(31.0),
                    parameter_source: Some(ParameterSizeSource::ModelIdParsed),
                    state: Some("loaded".to_string()),
                    is_loaded: true,
                }])
            }
        }

        let probe = probe_llm_environment_with_provider(
            &MockProbeProvider,
            LlmProviderKind::OpenAiCompat,
            "http://127.0.0.1:1234/v1",
            None,
            24_576,
            &cfg_dir,
        )
        .await
        .unwrap();
        assert!(probe.ambiguous_profile_match);
        assert_eq!(probe.matching_profile_ids.len(), 2);
        assert_eq!(probe.context_limit, 32_768);
        let _ = Arc::new(probe);
    }

    #[tokio::test]
    async fn probe_llm_environment_selects_state_loaded_model_and_rejects_all_unloaded() {
        use tokio::sync::mpsc;

        struct MixedStateProvider {
            all_unloaded: bool,
        }

        #[async_trait::async_trait]
        impl LlmProvider for MixedStateProvider {
            async fn generate_stream(
                &self,
                _req: narratide_core::llm::LlmRequest,
                _tx: mpsc::Sender<narratide_core::llm::StreamChunk>,
                _cancel: CancellationToken,
            ) -> narratide_core::error::CoreResult<narratide_core::llm::LlmResponseMeta>
            {
                unreachable!()
            }

            async fn generate_json_raw(
                &self,
                _req: narratide_core::llm::LlmRequest,
                _schema_name: &str,
                _json_schema: serde_json::Value,
            ) -> narratide_core::error::CoreResult<(String, narratide_core::llm::LlmResponseMeta)>
            {
                unreachable!()
            }

            async fn health_check(&self) -> narratide_core::error::CoreResult<ProviderHealth> {
                unreachable!()
            }

            async fn list_models(&self) -> narratide_core::error::CoreResult<Vec<ModelInfo>> {
                if self.all_unloaded {
                    return Ok(vec![ModelInfo {
                        id: "gemma-4-31b-jang_4m-crack".to_string(),
                        owned_by: Some("lmstudio".to_string()),
                        context_length: None,
                        parameter_billions: Some(31.0),
                        parameter_source: Some(ParameterSizeSource::ModelIdParsed),
                        state: Some("not-loaded".to_string()),
                        is_loaded: false,
                    }]);
                }
                Ok(vec![
                    ModelInfo {
                        id: "gemma-4-31b-jang_4m-crack".to_string(),
                        owned_by: Some("lmstudio".to_string()),
                        context_length: None,
                        parameter_billions: Some(31.0),
                        parameter_source: Some(ParameterSizeSource::ModelIdParsed),
                        state: Some("not-loaded".to_string()),
                        is_loaded: false,
                    },
                    ModelInfo {
                        id: "qwen3-14b-it".to_string(),
                        owned_by: Some("lmstudio".to_string()),
                        context_length: Some(32_768),
                        parameter_billions: Some(14.0),
                        parameter_source: Some(ParameterSizeSource::ModelIdParsed),
                        state: Some("loaded".to_string()),
                        is_loaded: true,
                    },
                ])
            }
        }

        let tmp = tempdir().unwrap();
        let cfg_dir = tmp.path().join("config");

        // Even if preferred_model is the unloaded gemma model, probe must select only state == "loaded".
        let probe = probe_llm_environment_with_provider(
            &MixedStateProvider {
                all_unloaded: false,
            },
            LlmProviderKind::OpenAiCompat,
            "http://127.0.0.1:1234/v1",
            Some("gemma-4-31b-jang_4m-crack"),
            24_576,
            &cfg_dir,
        )
        .await
        .unwrap();
        assert_eq!(probe.selected_model, "qwen3-14b-it");
        assert_eq!(probe.available_models, vec!["qwen3-14b-it"]);
        assert_eq!(probe.selected_profile_id, "small");

        // When every model has state == "not-loaded", probe must fail.
        let err = probe_llm_environment_with_provider(
            &MixedStateProvider { all_unloaded: true },
            LlmProviderKind::OpenAiCompat,
            "http://127.0.0.1:1234/v1",
            None,
            24_576,
            &cfg_dir,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("loaded"));
    }
}
