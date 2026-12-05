//! Tauri IPC commands and testable service functions wrapping `narratide-core`.

use std::fs;
use std::path::Path;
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
use narratide_core::export::{export_project, ExportFormat};
use narratide_core::genre::{parse_glossary_entries, GenreCatalog, GenreProfile};
use narratide_core::llm::retry::RetryPolicy;
use narratide_core::llm::{
    create_provider_with_retry, resolve_effective_context_limit, ContextLimitSource, LlmProvider,
    ProviderHealth, ResolvedContextLimit,
};
use narratide_core::logging::{default_log_dir, inspect_error_logs, log_error, ErrorLogSummary};
use narratide_core::memory::budget::TokenEstimator;
use narratide_core::pipeline::auto::{run_full_auto_pipeline, FullAutoConfig, FullAutoResult};
use narratide_core::pipeline::drafting::{draft_all_remaining, draft_chapter};
use narratide_core::pipeline::overlap::{audit_project_overlaps_cancellable, OverlapAuditOptions};
use narratide_core::pipeline::proofread::{
    proofread_all_chapters_cancellable, proofread_chapter_cancellable, ProofreadConfig,
};
use narratide_core::pipeline::synopsis::{
    create_project_workspace_with_glossary, generate_synopsis, resolve_project_identity,
    save_synopsis_direct,
};
use narratide_core::pipeline::treatment::{generate_treatments_cancellable, import_treatment_yaml};
use narratide_core::pipeline::PipelineContext;
use narratide_core::prompt::PromptEngine;
use narratide_core::settings::{default_config_dir, AppSettings};
use narratide_core::storage::ProjectStorage;
use narratide_core::updater::{
    check_for_update, download_and_apply_update, UpdateCheckResult, UpdateInstallResult,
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
    pub profiles: Vec<(&'static str, ModelProfile)>,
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

/// Result returned after Stage 5A overlap auditing.
#[derive(Debug, Clone, Serialize)]
pub struct OverlapAuditDto {
    pub reports_created: usize,
    pub total_findings: usize,
    pub foreign_script_hits: usize,
    pub meta_artifact_hits: usize,
    pub report_path: String,
    pub report_text: String,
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
    AppDefaultsDto {
        app_version: env!("CARGO_PKG_VERSION").to_string(),
        default_min_chars: DEFAULT_CHAPTER_MIN_CHARS,
        default_max_chars: DEFAULT_CHAPTER_MAX_CHARS,
        max_chapter_chars: MAX_CHAPTER_CHARS,
        recommended_chapters: RECOMMENDED_CHAPTERS,
        max_chapters: MAX_CHAPTERS,
        profiles: vec![
            ("small", ModelProfile::small()),
            ("medium", ModelProfile::medium_gemma4_31b()),
            ("large", ModelProfile::large()),
        ],
    }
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
    p.health_check()
        .await
        .map_err(|e| map_cmd_err("check_llm_health", e))
}

#[tauri::command]
pub async fn list_workspace_projects(
    workspace_dir: String,
) -> Result<Vec<WorkspaceProjectItem>, String> {
    list_workspace_projects_inner(Path::new(&workspace_dir))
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
    run_full_auto_pipeline(&ctx, project.id, &FullAutoConfig::default(), cancel)
        .await
        .map_err(|e| map_cmd_err("run_full_auto", e))
}

#[tauri::command]
pub fn cancel_active_task(state: tauri::State<'_, AppState>) -> bool {
    state.cancel_active()
}

#[tauri::command]
pub async fn run_overlap_audit(
    state: tauri::State<'_, AppState>,
    project_dir: String,
    mode: String,
    window_size: usize,
    use_llm: bool,
    api_key: Option<String>,
) -> Result<OverlapAuditDto, String> {
    let (_guard, cancel) = state.begin_operation()?;
    let (db, storage, project, prompts) = load_project_bundle(Path::new(&project_dir))
        .await
        .map_err(|e| map_cmd_err("run_overlap_audit", e))?;
    let provider =
        make_provider_from_settings(project.llm_provider, &project.llm_base_url, api_key)?;
    let ctx = PipelineContext {
        db: &db,
        storage: &storage,
        provider: provider.as_ref(),
        prompts: &prompts,
        events: &state.events,
    };

    let opts = OverlapAuditOptions {
        run_batch_window: mode == "batch" || mode == "both",
        run_slice_compare: mode == "slice" || mode == "both",
        window_size: window_size.clamp(2, 3),
        use_llm_semantic: use_llm,
        ..Default::default()
    };

    let summary = audit_project_overlaps_cancellable(&ctx, project.id, &opts, cancel)
        .await
        .map_err(|e| map_cmd_err("run_overlap_audit", e))?;
    let report_text = fs::read_to_string(&summary.report_path).unwrap_or_default();

    Ok(OverlapAuditDto {
        reports_created: summary.reports_created,
        total_findings: summary.total_findings,
        foreign_script_hits: summary.foreign_script_hits,
        meta_artifact_hits: summary.meta_artifact_hits,
        report_path: summary.report_path.display().to_string(),
        report_text,
    })
}

#[tauri::command]
pub async fn run_proofread(
    state: tauri::State<'_, AppState>,
    project_dir: String,
    chapter_number: Option<i64>,
    min_retention: f64,
    api_key: Option<String>,
) -> Result<usize, String> {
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
    let cfg = ProofreadConfig {
        min_retention_ratio: min_retention.clamp(0.4, 0.95),
        ..Default::default()
    };

    if let Some(ch) = chapter_number {
        proofread_chapter_cancellable(&ctx, project.id, ch, &cfg, cancel)
            .await
            .map_err(|e| map_cmd_err("run_proofread", e))?;
        Ok(1)
    } else {
        let list = proofread_all_chapters_cancellable(&ctx, project.id, &cfg, cancel)
            .await
            .map_err(|e| map_cmd_err("run_proofread", e))?;
        Ok(list.len())
    }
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
    let workspace_path = Path::new(&input.workspace_dir);
    let prompts = PromptEngine::new();

    let model_profile = match input.profile.as_str() {
        "small" => ModelProfile::small(),
        "large" => ModelProfile::large(),
        _ => ModelProfile::medium_gemma4_31b(),
    };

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

    let identity = resolve_project_identity(
        identity_provider,
        &prompts,
        workspace_path,
        &input.model,
        resolved_ctx,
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
    format: &str,
) -> anyhow::Result<Vec<String>> {
    let (db, storage, project, _) = load_project_bundle(project_dir).await?;
    let mut paths = Vec::new();
    match format {
        "txt" => {
            let p = export_project(&db, &storage, project.id, ExportFormat::Txt).await?;
            paths.push(p.display().to_string());
        }
        "md" => {
            let p = export_project(&db, &storage, project.id, ExportFormat::Markdown).await?;
            paths.push(p.display().to_string());
        }
        _ => {
            let p1 = export_project(&db, &storage, project.id, ExportFormat::Txt).await?;
            let p2 = export_project(&db, &storage, project.id, ExportFormat::Markdown).await?;
            paths.push(p1.display().to_string());
            paths.push(p2.display().to_string());
        }
    }
    Ok(paths)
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
    use std::path::PathBuf;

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
}
