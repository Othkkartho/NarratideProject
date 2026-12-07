//! Narratide CLI: full 6-stage local-LLM Korean novel writing workflow.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{bail, Context};
use clap::{Parser, Subcommand, ValueEnum};
use narratide_core::config::{
    LlmProviderKind, ModelProfile, ProjectConfig, DEFAULT_CHAPTER_MAX_CHARS,
    DEFAULT_CHAPTER_MIN_CHARS, MAX_CHAPTERS, MAX_CHAPTER_CHARS, RECOMMENDED_CHAPTERS,
};
use narratide_core::db::models::ChapterStatus;
use narratide_core::db::Database;
use narratide_core::events::{EventBus, PipelineEvent};
use narratide_core::export::{export_project, ExportFormat};
use narratide_core::genre::{GenreCatalog, GenreProfile};
use narratide_core::llm::retry::RetryPolicy;
use narratide_core::llm::{
    create_provider_with_retry, resolve_effective_context_limit, ContextLimitSource, LlmProvider,
    NO_LOADED_MODEL_ERROR,
};
use narratide_core::logging::{install_panic_hook, log_error, ErrorFileLayer};
use narratide_core::pipeline::auto::{run_full_auto_pipeline, FullAutoConfig};
use narratide_core::pipeline::drafting::{draft_all_remaining, draft_chapter};
use narratide_core::pipeline::overlap::{audit_project_overlaps_cancellable, OverlapAuditOptions};
use narratide_core::pipeline::proofread::{
    proofread_all_chapters_with_audit_cancellable, proofread_chapter_cancellable, ProofreadConfig,
};
use narratide_core::pipeline::synopsis::{
    create_project_workspace_with_glossary, generate_synopsis,
    resolve_project_identity_with_profile, sync_synopsis_from_file,
};
use narratide_core::pipeline::treatment::{generate_treatments_cancellable, import_treatment_yaml};
use narratide_core::pipeline::PipelineContext;
use narratide_core::profile_catalog::{ModelProfileCatalog, ProfileShareFormat};
use narratide_core::prompt::PromptEngine;
use narratide_core::settings::{resolve_workspace_dir, AppLanguage, AppSettings};
use narratide_core::storage::ProjectStorage;
use narratide_core::updater::{check_for_update, cleanup_old_binaries, download_and_apply_update};
use tokio_util::sync::CancellationToken;
use tracing_subscriber::prelude::*;

const DEFAULT_SYSTEM_PROMPT: &str = "당신은 일관성 있는 세계관, 생동감 있는 인물, 절제된 한국어 문장을 구사하는 소설가입니다. 시점을 일관되게 유지하고, 번역투와 설명조를 피하며, 장면과 행동으로 서술하세요.";

#[derive(Debug, Parser)]
#[command(
    name = "narratide",
    version,
    about = "Local-LLM novel writing engine (LM Studio / Ollama)"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ProviderArg {
    OpenaiCompat,
    Ollama,
}

impl From<ProviderArg> for LlmProviderKind {
    fn from(v: ProviderArg) -> Self {
        match v {
            ProviderArg::OpenaiCompat => LlmProviderKind::OpenAiCompat,
            ProviderArg::Ollama => LlmProviderKind::Ollama,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ProfileShareFormatArg {
    Json,
    Yaml,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum AuditModeArg {
    Batch,
    Slice,
    Both,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ExportFormatArg {
    Txt,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Display default model profiles, length caps, and supported limits.
    Info,

    /// Check connectivity and loaded models on LM Studio or Ollama.
    Doctor {
        #[arg(long, value_enum, default_value = "openai-compat")]
        provider: ProviderArg,
        #[arg(long, default_value = "http://127.0.0.1:1234/v1")]
        base_url: String,
        #[arg(long)]
        api_key: Option<String>,
    },

    /// Manage novel genres, per-genre system prompts, and glossary files.
    Genres {
        #[command(subcommand)]
        action: GenresAction,
    },

    /// Manage model profiles (stage settings, parameter ranges, JSON/YAML sharing).
    Profiles {
        #[command(subcommand)]
        action: ProfilesAction,
    },

    /// Manage global app settings (language, retry policy, GitHub releases updates).
    Settings {
        #[command(subcommand)]
        action: SettingsAction,
    },

    /// Stage 1: Create a new novel project workspace with topic, genre, glossary & system prompt.
    Init {
        #[arg(long)]
        slug: Option<String>,
        #[arg(long)]
        title: Option<String>,
        /// Genre ID or display name from `narratide genres list` (e.g. wuxia, modern_fantasy).
        #[arg(long, default_value = "general_fiction")]
        genre: String,
        #[arg(long)]
        topic: Option<String>,
        #[arg(long)]
        topic_file: Option<PathBuf>,
        #[arg(long)]
        system: Option<String>,
        #[arg(long)]
        system_file: Option<PathBuf>,
        /// Optional custom glossary file copied to the project's `00_prompts/glossary.txt`.
        #[arg(long)]
        glossary_file: Option<PathBuf>,
        #[arg(long, default_value_t = RECOMMENDED_CHAPTERS)]
        chapters: u32,
        #[arg(long, default_value_t = DEFAULT_CHAPTER_MIN_CHARS)]
        min_chars: u32,
        #[arg(long, default_value_t = DEFAULT_CHAPTER_MAX_CHARS)]
        max_chars: u32,
        #[arg(long, default_value = "medium")]
        profile: String,
        #[arg(long, value_enum, default_value = "openai-compat")]
        provider: ProviderArg,
        #[arg(long, default_value = "http://127.0.0.1:1234/v1")]
        base_url: String,
        /// Model ID (auto-detects the `state: "loaded"` model from the LLM server when omitted).
        #[arg(long)]
        model: Option<String>,
        /// Fallback context limit used when the LLM server API does not expose model context size.
        #[arg(long, default_value_t = 24_576)]
        context_limit: u32,
        #[arg(long)]
        workspace_dir: Option<PathBuf>,
        #[arg(long)]
        api_key: Option<String>,
        /// Automatically run Stages 1 through 6 end-to-end after initialization.
        #[arg(long)]
        full_auto: bool,
        /// First stage to execute when `--full-auto` is set (`1..=6`).
        #[arg(long, default_value_t = 1)]
        start_stage: u8,
        /// Last stage to execute when `--full-auto` is set (`1..=6`).
        #[arg(long, default_value_t = 6)]
        end_stage: u8,
        /// Skip the integrated overlap/repetition check inside Stage 5 during `--full-auto`.
        #[arg(long)]
        skip_audit: bool,
        /// Skip Stage 5 integrated proofreading (overlap check, repetition, Koreanization, revision) during `--full-auto`.
        #[arg(long)]
        skip_proofread: bool,
        /// Skip Stage 6 export during `--full-auto`.
        #[arg(long)]
        skip_export: bool,
    },

    /// Run or resume Full-Auto pipeline (configurable stages 1 → 6) on an existing project.
    Auto {
        #[arg(long)]
        project_dir: PathBuf,
        #[arg(long)]
        api_key: Option<String>,
        #[arg(long)]
        show_thinking: bool,
        #[arg(long, default_value_t = 1)]
        start_stage: u8,
        #[arg(long, default_value_t = 6)]
        end_stage: u8,
        /// Skip the integrated overlap/repetition check inside Stage 5.
        #[arg(long)]
        skip_audit: bool,
        /// Skip Stage 5 integrated proofreading (overlap check, repetition, Koreanization, revision).
        #[arg(long)]
        skip_proofread: bool,
        #[arg(long)]
        skip_export: bool,
    },

    /// Show project stage, episode statuses, plot threads, and audit/revision counts.
    Status {
        #[arg(long)]
        project_dir: PathBuf,
    },

    /// Stage 2: Generate synopsis (`01_synopsis/synopsis.txt`) or sync manual edits to DB.
    Synopsis {
        #[arg(long)]
        project_dir: PathBuf,
        #[arg(long)]
        sync: bool,
        #[arg(long)]
        api_key: Option<String>,
        #[arg(long)]
        show_thinking: bool,
    },

    /// Stage 3: Generate arc-chunked episode treatments or import a YAML treatment file.
    Treatment {
        #[arg(long)]
        project_dir: PathBuf,
        #[arg(long)]
        import_yaml: Option<PathBuf>,
        #[arg(long)]
        api_key: Option<String>,
    },

    /// Stage 4: Draft episode(s) beat-by-beat with automatic crash-safe resume.
    Draft {
        #[arg(long)]
        project_dir: PathBuf,
        #[arg(long, conflicts_with = "all")]
        chapter: Option<i64>,
        #[arg(long)]
        all: bool,
        #[arg(long)]
        api_key: Option<String>,
        #[arg(long)]
        show_thinking: bool,
    },

    /// Legacy Stage 5 overlap-only audit command (hidden; now integrated into `proofread`).
    #[command(hide = true)]
    AuditOverlap {
        #[arg(long)]
        project_dir: PathBuf,
        #[arg(long, value_enum, default_value = "both")]
        mode: AuditModeArg,
        #[arg(long, default_value_t = 3)]
        window: usize,
        #[arg(long)]
        no_llm: bool,
        #[arg(long)]
        api_key: Option<String>,
    },

    /// Stage 5: Run integrated proofreading (overlap & repetition check, Koreanization, and minimal-invasive revision).
    Proofread {
        #[arg(long)]
        project_dir: PathBuf,
        #[arg(long, conflicts_with = "all")]
        chapter: Option<i64>,
        #[arg(long)]
        all: bool,
        #[arg(long, default_value_t = 0.75)]
        min_retention: f64,
        #[arg(long, value_enum, default_value = "both")]
        audit_mode: AuditModeArg,
        #[arg(long, default_value_t = 3)]
        window: usize,
        #[arg(long)]
        no_llm_audit: bool,
        #[arg(long)]
        skip_overlap_audit: bool,
        #[arg(long)]
        api_key: Option<String>,
    },

    /// Stage 6: Export complete novel manuscript as plain text (`.txt`) into `06_export/`.
    Export {
        #[arg(long)]
        project_dir: PathBuf,
        #[arg(long, value_enum, default_value = "txt")]
        format: ExportFormatArg,
    },
}

#[derive(Debug, Subcommand)]
enum GenresAction {
    /// List all built-in and custom genres.
    List,
    /// Show details, system prompt, and glossary path for a genre.
    Show { id: String },
    /// Add or update a custom genre profile.
    Add {
        #[arg(long)]
        id: String,
        #[arg(long)]
        name_ko: String,
        #[arg(long)]
        name_en: Option<String>,
        #[arg(long, default_value = "")]
        description: String,
        #[arg(long)]
        system: Option<String>,
        #[arg(long)]
        system_file: Option<PathBuf>,
        #[arg(long)]
        glossary_file: Option<PathBuf>,
    },
    /// Update the system prompt profile for a genre.
    SetPrompt {
        id: String,
        #[arg(long)]
        prompt: Option<String>,
        #[arg(long)]
        prompt_file: Option<PathBuf>,
    },
    /// Update the glossary file contents for a genre.
    SetGlossary {
        id: String,
        #[arg(long)]
        content: Option<String>,
        #[arg(long)]
        file: Option<PathBuf>,
    },
    /// Delete a custom genre profile.
    Delete { id: String },
    /// Reset a built-in genre's system prompt and starter glossary to defaults.
    Reset { id: String },
}

#[derive(Debug, Subcommand)]
enum ProfilesAction {
    /// List all registered built-in and custom model profiles.
    List,
    /// Export one or all model profiles to JSON or YAML.
    Export {
        #[arg(long)]
        id: Option<String>,
        #[arg(long, value_enum, default_value = "json")]
        format: ProfileShareFormatArg,
        #[arg(long)]
        out_file: Option<PathBuf>,
    },
    /// Import model profile(s) from a JSON or YAML file.
    Import {
        #[arg(long)]
        file: PathBuf,
        #[arg(long, value_enum)]
        format: Option<ProfileShareFormatArg>,
    },
}

#[derive(Debug, Subcommand)]
enum SettingsAction {
    /// Show current application settings (`./config/settings.toml`).
    Show,
    /// Update application settings.
    Set {
        #[arg(long)]
        language: Option<String>,
        #[arg(long)]
        retry_count: Option<u32>,
        #[arg(long)]
        retry_backoff_ms: Option<u64>,
        #[arg(long)]
        github_repo: Option<String>,
        #[arg(long)]
        workspace_dir: Option<String>,
        #[arg(long)]
        auto_check_updates: Option<bool>,
        #[arg(long)]
        allow_edit_detected_model_info: Option<bool>,
    },
    /// Check GitHub Releases for a newer version.
    CheckUpdate,
    /// Download and install the latest GitHub Release if a newer version is available.
    Update,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    cleanup_old_binaries();

    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn"));
    tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer())
        .with(ErrorFileLayer::current_dir())
        .init();
    install_panic_hook();

    if let Err(err) = run().await {
        log_error("cli", &format!("{err:#}"));
        return Err(err);
    }
    Ok(())
}

async fn run() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let settings = AppSettings::load_default();

    match cli.command {
        Commands::Info => cmd_info(&settings),
        Commands::Doctor {
            provider,
            base_url,
            api_key,
        } => cmd_doctor(&settings, provider.into(), &base_url, api_key).await?,
        Commands::Genres { action } => cmd_genres(&settings, action)?,
        Commands::Profiles { action } => cmd_profiles(action)?,
        Commands::Settings { action } => cmd_settings(action).await?,
        Commands::Init {
            slug,
            title,
            genre,
            topic,
            topic_file,
            system,
            system_file,
            glossary_file,
            chapters,
            min_chars,
            max_chars,
            profile,
            provider,
            base_url,
            model,
            context_limit,
            workspace_dir,
            api_key,
            full_auto,
            start_stage,
            end_stage,
            skip_audit,
            skip_proofread,
            skip_export,
        } => {
            let workspace_dir = workspace_dir
                .unwrap_or_else(|| resolve_workspace_dir(&settings.default_workspace_dir));
            let catalog = GenreCatalog::load_default()?;
            let matched_genre = catalog.find(&genre).cloned();
            let (genre_id, genre_display) = match &matched_genre {
                Some(g) => (
                    g.id.clone(),
                    match settings.language {
                        AppLanguage::En => g.name_en.clone(),
                        AppLanguage::Ko => g.name_ko.clone(),
                    },
                ),
                None => (String::new(), genre.trim().to_string()),
            };

            let topic_prompt = read_inline_or_file(topic, topic_file, "topic")?;
            let system_prompt = match (system, system_file) {
                (None, None) => matched_genre
                    .as_ref()
                    .map(|g| g.system_prompt.clone())
                    .unwrap_or_else(|| DEFAULT_SYSTEM_PROMPT.to_string()),
                (s, f) => read_inline_or_file(s, f, "system")?,
            };
            let glossary_text =
                match glossary_file {
                    Some(path) => Some(std::fs::read_to_string(&path).with_context(|| {
                        format!("failed to read glossary file {}", path.display())
                    })?),
                    None => matched_genre
                        .as_ref()
                        .and_then(|g| catalog.read_glossary_text(&g.id).ok())
                        .map(|(_, content)| content)
                        .filter(|c| !c.trim().is_empty()),
                };

            let model_profile = ModelProfileCatalog::load_default()
                .map(|c| c.resolve_or_builtin(&profile))
                .unwrap_or_else(|_| match profile.to_ascii_lowercase().as_str() {
                    "small" => ModelProfile::small(),
                    "large" => ModelProfile::large(),
                    _ => ModelProfile::medium_gemma4_31b(),
                });
            let provider_kind: LlmProviderKind = provider.into();
            let prompts = PromptEngine::new();
            let cancel = install_ctrl_c_cancel();
            let probe_provider = create_provider_with_retry(
                provider_kind,
                &base_url,
                api_key.clone(),
                RetryPolicy::none(),
            )?;
            let needs_live_llm = title.as_deref().map(str::trim).unwrap_or("").is_empty()
                || slug.as_deref().map(str::trim).unwrap_or("").is_empty()
                || full_auto;
            let explicit_model = model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            let model = match explicit_model {
                Some(m) => m,
                None => match probe_provider.list_loaded_models().await {
                    Ok(loaded) if !loaded.is_empty() => loaded[0].id.clone(),
                    Ok(_) if needs_live_llm => {
                        bail!("{NO_LOADED_MODEL_ERROR}");
                    }
                    Err(err) if needs_live_llm => return Err(err.into()),
                    _ => "gemma-4-31b".to_string(),
                },
            };
            let resolved_ctx = resolve_effective_context_limit(
                probe_provider.as_ref(),
                &model,
                context_limit,
                model_profile.safe_output_tokens + 512,
            )
            .await;

            let llm_provider = if needs_live_llm {
                Some(provider_from_settings(
                    &settings,
                    provider_kind,
                    &base_url,
                    api_key.clone(),
                )?)
            } else {
                None
            };

            let identity = resolve_project_identity_with_profile(
                llm_provider.as_deref(),
                &prompts,
                &workspace_dir,
                &model,
                resolved_ctx.context_limit,
                Some(&model_profile),
                &topic_prompt,
                title.as_deref(),
                slug.as_deref(),
                cancel.clone(),
            )
            .await?;

            let config = ProjectConfig {
                slug: identity.slug.clone(),
                title: identity.title,
                genre_id,
                genre: genre_display,
                target_chapters: chapters,
                chapter_min_chars: min_chars,
                chapter_max_chars: max_chars,
                llm_provider: provider_kind,
                llm_base_url: base_url,
                llm_model: model,
                context_limit: resolved_ctx.context_limit,
                model_profile,
            };
            let project_dir = workspace_dir.join(&identity.slug);
            let storage = ProjectStorage::new(&project_dir);
            let db = Database::connect(&storage.db_path()).await?;
            let project = create_project_workspace_with_glossary(
                &db,
                &storage,
                &config,
                &topic_prompt,
                &system_prompt,
                glossary_text.as_deref(),
            )
            .await?;

            let ctx_src_label = match (resolved_ctx.source, settings.language) {
                (ContextLimitSource::ApiDetected, AppLanguage::En) => "API-detected",
                (ContextLimitSource::ApiDetected, AppLanguage::Ko) => "API 자동 감지",
                (ContextLimitSource::UserFallback, AppLanguage::En) => "user fallback",
                (ContextLimitSource::UserFallback, AppLanguage::Ko) => "사용자 입력값",
            };
            if settings.language == AppLanguage::En {
                println!(
                    "Project created: {} (slug={}, genre={}, id={}, ctx={} [{}])",
                    project.title,
                    project.slug,
                    project.genre,
                    project.id,
                    project.context_limit,
                    ctx_src_label
                );
                println!("Workspace: {}", project_dir.display());
            } else {
                println!(
                    "프로젝트 생성 완료: {} (slug={}, 장르={}, id={}, ctx={} [{}])",
                    project.title,
                    project.slug,
                    project.genre,
                    project.id,
                    project.context_limit,
                    ctx_src_label
                );
                println!("작업 경로: {}", project_dir.display());
            }

            if full_auto {
                let events = EventBus::default();
                let _printer = spawn_event_printer(&events, false);
                let prov = llm_provider.expect("provider initialized for full_auto");
                let ctx = PipelineContext {
                    db: &db,
                    storage: &storage,
                    provider: prov.as_ref(),
                    prompts: &prompts,
                    events: &events,
                };
                let auto_cfg = FullAutoConfig {
                    start_stage,
                    end_stage,
                    include_overlap_audit: !skip_proofread && !skip_audit,
                    include_proofread: !skip_proofread,
                    export_txt: !skip_export,
                    ..Default::default()
                };
                let summary = run_full_auto_pipeline(&ctx, project.id, &auto_cfg, cancel).await?;
                println!(
                    "\nFull-Auto completed: {} ({} drafted, {} proofread, exports {:?})",
                    summary.title,
                    summary.chapters_drafted,
                    summary.chapters_proofread,
                    summary.exported_paths
                );
            } else if settings.language == AppLanguage::En {
                println!(
                    "Next step: narratide synopsis --project-dir {}",
                    project_dir.display()
                );
            } else {
                println!(
                    "다음 단계: narratide synopsis --project-dir {}",
                    project_dir.display()
                );
            }
        }
        Commands::Auto {
            project_dir,
            api_key,
            show_thinking,
            start_stage,
            end_stage,
            skip_audit,
            skip_proofread,
            skip_export,
        } => {
            let (db, storage, project, prompts, events) = load_project(&project_dir).await?;
            let provider = provider_from_settings(
                &settings,
                project.llm_provider,
                &project.llm_base_url,
                api_key,
            )?;
            let _printer = spawn_event_printer(&events, show_thinking);
            let cancel = install_ctrl_c_cancel();
            let ctx = PipelineContext {
                db: &db,
                storage: &storage,
                provider: provider.as_ref(),
                prompts: &prompts,
                events: &events,
            };
            let auto_cfg = FullAutoConfig {
                start_stage,
                end_stage,
                include_overlap_audit: !skip_proofread && !skip_audit,
                include_proofread: !skip_proofread,
                export_txt: !skip_export,
                ..Default::default()
            };
            let summary = run_full_auto_pipeline(&ctx, project.id, &auto_cfg, cancel).await?;
            println!(
                "\nFull-Auto completed: {} ({} drafted, {} proofread, exports {:?})",
                summary.title,
                summary.chapters_drafted,
                summary.chapters_proofread,
                summary.exported_paths
            );
        }
        Commands::Status { project_dir } => cmd_status(&settings, &project_dir).await?,
        Commands::Synopsis {
            project_dir,
            sync,
            api_key,
            show_thinking,
        } => {
            let (db, storage, project, prompts, events) = load_project(&project_dir).await?;
            let provider = provider_from_settings(
                &settings,
                project.llm_provider,
                &project.llm_base_url,
                api_key,
            )?;
            let _printer = spawn_event_printer(&events, show_thinking);
            let cancel = install_ctrl_c_cancel();
            let ctx = PipelineContext {
                db: &db,
                storage: &storage,
                provider: provider.as_ref(),
                prompts: &prompts,
                events: &events,
            };
            if sync {
                let changed = sync_synopsis_from_file(&ctx, project.id).await?;
                println!(
                    "{}",
                    if changed {
                        "Synced modified synopsis.txt to SQLite."
                    } else {
                        "No changes detected in synopsis.txt."
                    }
                );
            } else {
                let updated = generate_synopsis(&ctx, project.id, cancel).await?;
                println!(
                    "\nSynopsis complete (genre: {}, pov: {}) -> {}",
                    updated.genre,
                    updated.pov,
                    storage
                        .root_dir()
                        .join("01_synopsis/synopsis.txt")
                        .display()
                );
            }
        }
        Commands::Treatment {
            project_dir,
            import_yaml,
            api_key,
        } => {
            let (db, storage, project, prompts, events) = load_project(&project_dir).await?;
            let provider = provider_from_settings(
                &settings,
                project.llm_provider,
                &project.llm_base_url,
                api_key,
            )?;
            let _printer = spawn_event_printer(&events, false);
            let ctx = PipelineContext {
                db: &db,
                storage: &storage,
                provider: provider.as_ref(),
                prompts: &prompts,
                events: &events,
            };
            let chapters = if let Some(yaml_path) = import_yaml {
                let raw = std::fs::read_to_string(&yaml_path)
                    .with_context(|| format!("failed to read YAML file {}", yaml_path.display()))?;
                import_treatment_yaml(&ctx, project.id, &raw).await?
            } else {
                let cancel = install_ctrl_c_cancel();
                generate_treatments_cancellable(&ctx, project.id, cancel).await?
            };
            println!(
                "Saved {} chapter treatments -> {}",
                chapters.len(),
                storage.root_dir().join("02_treatments").display()
            );
        }
        Commands::Draft {
            project_dir,
            chapter,
            all,
            api_key,
            show_thinking,
        } => {
            let (db, storage, project, prompts, events) = load_project(&project_dir).await?;
            let provider = provider_from_settings(
                &settings,
                project.llm_provider,
                &project.llm_base_url,
                api_key,
            )?;
            let _printer = spawn_event_printer(&events, show_thinking);
            let cancel = install_ctrl_c_cancel();
            let ctx = PipelineContext {
                db: &db,
                storage: &storage,
                provider: provider.as_ref(),
                prompts: &prompts,
                events: &events,
            };

            if let Some(ch_num) = chapter {
                let done = draft_chapter(&ctx, project.id, ch_num, cancel).await?;
                println!(
                    "\nChapter {} drafted ({} chars)",
                    done.chapter_number, done.draft_char_count
                );
            } else if all {
                let done = draft_all_remaining(&ctx, project.id, cancel).await?;
                println!("\nDrafted {} remaining chapters", done.len());
            } else {
                let chapters = db.list_chapters(project.id).await?;
                let next = chapters
                    .into_iter()
                    .find(|c| {
                        matches!(
                            c.status,
                            ChapterStatus::Pending
                                | ChapterStatus::TreatmentReady
                                | ChapterStatus::Drafting
                        )
                    })
                    .context("No pending chapters to draft. Specify --chapter N or --all.")?;
                let done = draft_chapter(&ctx, project.id, next.chapter_number, cancel).await?;
                println!(
                    "\nChapter {} drafted ({} chars)",
                    done.chapter_number, done.draft_char_count
                );
            }
        }
        Commands::AuditOverlap {
            project_dir,
            mode,
            window,
            no_llm,
            api_key,
        } => {
            let (db, storage, project, prompts, events) = load_project(&project_dir).await?;
            let provider = provider_from_settings(
                &settings,
                project.llm_provider,
                &project.llm_base_url,
                api_key,
            )?;
            let _printer = spawn_event_printer(&events, false);
            let ctx = PipelineContext {
                db: &db,
                storage: &storage,
                provider: provider.as_ref(),
                prompts: &prompts,
                events: &events,
            };
            let opts = OverlapAuditOptions {
                run_batch_window: matches!(mode, AuditModeArg::Batch | AuditModeArg::Both),
                run_slice_compare: matches!(mode, AuditModeArg::Slice | AuditModeArg::Both),
                window_size: window.clamp(2, 3),
                use_llm_semantic: !no_llm,
                ..Default::default()
            };
            let cancel = install_ctrl_c_cancel();
            let summary =
                audit_project_overlaps_cancellable(&ctx, project.id, &opts, cancel).await?;
            println!(
                "Overlap audit complete: reports={}, findings={}, foreign={}, meta={}\nReport: {}",
                summary.reports_created,
                summary.total_findings,
                summary.foreign_script_hits,
                summary.meta_artifact_hits,
                summary.report_path.display()
            );
        }
        Commands::Proofread {
            project_dir,
            chapter,
            all,
            min_retention,
            audit_mode,
            window,
            no_llm_audit,
            skip_overlap_audit,
            api_key,
        } => {
            let (db, storage, project, prompts, events) = load_project(&project_dir).await?;
            let provider = provider_from_settings(
                &settings,
                project.llm_provider,
                &project.llm_base_url,
                api_key,
            )?;
            let _printer = spawn_event_printer(&events, false);
            let ctx = PipelineContext {
                db: &db,
                storage: &storage,
                provider: provider.as_ref(),
                prompts: &prompts,
                events: &events,
            };
            let overlap_options = OverlapAuditOptions {
                run_batch_window: matches!(audit_mode, AuditModeArg::Batch | AuditModeArg::Both),
                run_slice_compare: matches!(audit_mode, AuditModeArg::Slice | AuditModeArg::Both),
                window_size: window.clamp(2, 3),
                use_llm_semantic: !no_llm_audit,
                ..Default::default()
            };
            let cfg = ProofreadConfig {
                min_retention_ratio: min_retention.clamp(0.4, 0.95),
                run_overlap_audit: !skip_overlap_audit,
                overlap_options,
                ..Default::default()
            };
            let cancel = install_ctrl_c_cancel();
            if let Some(ch_num) = chapter {
                let s =
                    proofread_chapter_cancellable(&ctx, project.id, ch_num, &cfg, cancel).await?;
                println!(
                    "Chapter {} proofread: applied={}, rejected={}, retention={:.2}, foreign_left={}, overlap_findings={}, intra_hints={}\nSaved: {}",
                    s.chapter_number,
                    s.applied_count,
                    s.rejected_count,
                    s.overall_retention_ratio,
                    s.remaining_foreign_hits,
                    s.overlap_findings_count,
                    s.intra_repetition_hints,
                    s.revised_path.display()
                );
            } else if all {
                let summary =
                    proofread_all_chapters_with_audit_cancellable(&ctx, project.id, &cfg, cancel)
                        .await?;
                let overlap_findings = summary
                    .overlap_summary
                    .as_ref()
                    .map_or(0, |o| o.total_findings);
                println!(
                    "Proofread {} chapters (overlap_findings={overlap_findings})",
                    summary.chapters.len()
                );
            } else {
                bail!("Specify either --chapter N or --all.");
            }
        }
        Commands::Export {
            project_dir,
            format,
        } => {
            let (db, storage, project, _, _) = load_project(&project_dir).await?;
            match format {
                ExportFormatArg::Txt => {
                    let p = export_project(&db, &storage, project.id, ExportFormat::Txt).await?;
                    println!("Exported: {}", p.display());
                }
            }
        }
    }

    Ok(())
}

fn provider_from_settings(
    settings: &AppSettings,
    kind: LlmProviderKind,
    base_url: &str,
    api_key: Option<String>,
) -> anyhow::Result<Arc<dyn LlmProvider>> {
    let policy = RetryPolicy::new(settings.ai_retry_count, settings.ai_retry_backoff_ms);
    Ok(create_provider_with_retry(kind, base_url, api_key, policy)?)
}

fn cmd_info(settings: &AppSettings) {
    let default_cfg = ProjectConfig::default_gemma4_31b("example-novel", "Example Novel");
    let small = ModelProfile::small();
    let medium = ModelProfile::medium_gemma4_31b();
    let large = ModelProfile::large();

    println!(
        "Narratide Core v{} (lang={})",
        env!("CARGO_PKG_VERSION"),
        settings.language.as_code()
    );
    println!(
        "Chapter length range : default {}~{} chars (hard max {} chars)",
        DEFAULT_CHAPTER_MIN_CHARS, DEFAULT_CHAPTER_MAX_CHARS, MAX_CHAPTER_CHARS
    );
    println!(
        "Chapter count range  : recommended {} episodes (hard max {} episodes)",
        RECOMMENDED_CHAPTERS, MAX_CHAPTERS
    );
    println!(
        "Default test target  : {:?} @ {} ({}, ctx {})",
        default_cfg.llm_provider,
        default_cfg.llm_base_url,
        default_cfg.llm_model,
        default_cfg.context_limit
    );
    println!(
        "AI retry policy      : max_retries={}, backoff={}ms",
        settings.ai_retry_count, settings.ai_retry_backoff_ms
    );
    println!(
        "Profiles (chars/beat): Small={}, Medium(Gemma4-31B)={}, Large={}",
        small.target_chars_per_beat, medium.target_chars_per_beat, large.target_chars_per_beat
    );
}

async fn cmd_doctor(
    settings: &AppSettings,
    kind: LlmProviderKind,
    base_url: &str,
    api_key: Option<String>,
) -> anyhow::Result<()> {
    let provider = create_provider_with_retry(kind, base_url, api_key, RetryPolicy::none())?;
    let mut health = provider.health_check().await?;
    let loaded = provider.list_loaded_models().await?;
    health.available_models = loaded.iter().map(|m| m.id.clone()).collect();
    if settings.language == AppLanguage::En {
        println!("Connection : {}", if health.ok { "OK" } else { "FAILED" });
        println!("Provider   : {:?} ({})", health.provider, health.base_url);
        println!("Detail     : {}", health.detail);
        println!("Loaded     : {:?}", health.available_models);
    } else {
        println!(
            "연결 상태 : {}",
            if health.ok { "정상 (OK)" } else { "실패" }
        );
        println!("프로바이더: {:?} ({})", health.provider, health.base_url);
        println!("세부 정보 : {}", health.detail);
        println!("로드된 모델: {:?}", health.available_models);
    }
    if health.models.iter().any(|m| m.state.is_some()) {
        for m in &health.models {
            println!(
                "  - {} [state={}]",
                m.id,
                m.state.as_deref().unwrap_or("unknown")
            );
        }
    }
    Ok(())
}

fn cmd_genres(settings: &AppSettings, action: GenresAction) -> anyhow::Result<()> {
    let mut catalog = GenreCatalog::load_default()?;
    match action {
        GenresAction::List => {
            for g in catalog.list() {
                let kind = if g.builtin { "builtin" } else { "custom" };
                let label = match settings.language {
                    AppLanguage::En => format!("{} ({})", g.name_en, g.name_ko),
                    AppLanguage::Ko => format!("{} ({})", g.name_ko, g.name_en),
                };
                println!("- [{}] {} [{}] -> {}", g.id, label, kind, g.glossary_file);
            }
        }
        GenresAction::Show { id } => {
            let g = catalog
                .find(&id)
                .with_context(|| format!("genre '{id}' not found"))?
                .clone();
            let (glossary_path, glossary_text) = catalog.read_glossary_text(&g.id)?;
            println!("ID          : {}", g.id);
            println!("Name (EN/KO): {} / {}", g.name_en, g.name_ko);
            println!("Built-in    : {}", g.builtin);
            println!("Description : {}", g.description);
            println!("SystemPrompt: {}", g.system_prompt);
            println!("GlossaryFile: {}", glossary_path.display());
            if !glossary_text.trim().is_empty() {
                println!("--- Glossary ---\n{glossary_text}");
            }
        }
        GenresAction::Add {
            id,
            name_ko,
            name_en,
            description,
            system,
            system_file,
            glossary_file,
        } => {
            let system_prompt = match (system, system_file) {
                (None, None) => DEFAULT_SYSTEM_PROMPT.to_string(),
                (s, f) => read_inline_or_file(s, f, "system")?,
            };
            let saved = catalog.upsert(GenreProfile {
                id,
                name_ko: name_ko.clone(),
                name_en: name_en.unwrap_or(name_ko),
                description,
                system_prompt,
                glossary_file: String::new(),
                builtin: false,
            })?;
            if let Some(gf) = glossary_file {
                let content = std::fs::read_to_string(&gf)
                    .with_context(|| format!("failed to read glossary file {}", gf.display()))?;
                catalog.save_glossary_text(&saved.id, &content)?;
            }
            println!("Saved genre '{}' ({})", saved.id, saved.name_en);
        }
        GenresAction::SetPrompt {
            id,
            prompt,
            prompt_file,
        } => {
            let mut g = catalog
                .find(&id)
                .with_context(|| format!("genre '{id}' not found"))?
                .clone();
            g.system_prompt = read_inline_or_file(prompt, prompt_file, "prompt")?;
            let saved = catalog.upsert(g)?;
            println!("Updated system prompt for genre '{}'", saved.id);
        }
        GenresAction::SetGlossary { id, content, file } => {
            let g = catalog
                .find(&id)
                .with_context(|| format!("genre '{id}' not found"))?
                .clone();
            let text = read_inline_or_file(content, file, "content")?;
            let path = catalog.save_glossary_text(&g.id, &text)?;
            println!("Saved glossary for '{}' -> {}", g.id, path.display());
        }
        GenresAction::Delete { id } => {
            catalog.delete(&id)?;
            println!("Deleted custom genre '{id}'");
        }
        GenresAction::Reset { id } => {
            let restored = catalog.reset_builtin(&id)?;
            println!("Reset built-in genre '{}'", restored.id);
        }
    }
    Ok(())
}

fn cmd_profiles(action: ProfilesAction) -> anyhow::Result<()> {
    let mut catalog = ModelProfileCatalog::load_default()?;
    match action {
        ProfilesAction::List => {
            for p in catalog.list() {
                let kind = if p.builtin { "builtin" } else { "custom" };
                let stages = p.resolved_stage_configs();
                println!(
                    "- [{}] {} [{}] ({:.1}B~{:.1}B) | beat={}c | S2 think={} S4 think={}",
                    p.id,
                    p.name,
                    kind,
                    p.min_param_b,
                    p.max_param_b,
                    p.target_chars_per_beat,
                    stages.stage_2_synopsis.enable_thinking,
                    stages.stage_4_drafting.enable_thinking
                );
            }
        }
        ProfilesAction::Export {
            id,
            format,
            out_file,
        } => {
            let fmt = match format {
                ProfileShareFormatArg::Json => ProfileShareFormat::Json,
                ProfileShareFormatArg::Yaml => ProfileShareFormat::Yaml,
            };
            if let Some(path) = out_file {
                let (saved, _) = catalog.export_to_file(id.as_deref(), fmt, &path)?;
                println!("Exported model profiles -> {}", saved.display());
            } else {
                let text = catalog.export_to_string(id.as_deref(), fmt)?;
                println!("{text}");
            }
        }
        ProfilesAction::Import { file, format } => {
            let raw = std::fs::read_to_string(&file)
                .with_context(|| format!("failed to read profile file {}", file.display()))?;
            let hint = format.map(|f| match f {
                ProfileShareFormatArg::Json => ProfileShareFormat::Json,
                ProfileShareFormatArg::Yaml => ProfileShareFormat::Yaml,
            });
            let imported = catalog.import_from_str(&raw, hint)?;
            println!("Imported {} model profile(s):", imported.len());
            for p in imported {
                println!("- [{}] {}", p.id, p.name);
            }
        }
    }
    Ok(())
}

async fn cmd_settings(action: SettingsAction) -> anyhow::Result<()> {
    let mut settings = AppSettings::load_default();
    match action {
        SettingsAction::Show => {
            println!(
                "language                       : {}",
                settings.language.as_code()
            );
            println!(
                "ai_retry_count                 : {}",
                settings.ai_retry_count
            );
            println!(
                "ai_retry_backoff_ms            : {}",
                settings.ai_retry_backoff_ms
            );
            println!("github_repo                    : {}", settings.github_repo);
            println!(
                "default_workspace              : {}",
                settings.default_workspace_dir
            );
            println!(
                "auto_check_updates             : {}",
                settings.auto_check_updates
            );
            println!(
                "allow_edit_detected_model_info : {}",
                settings.allow_edit_detected_model_info
            );
        }
        SettingsAction::Set {
            language,
            retry_count,
            retry_backoff_ms,
            github_repo,
            workspace_dir,
            auto_check_updates,
            allow_edit_detected_model_info,
        } => {
            if let Some(lang) = language {
                settings.language = AppLanguage::from_code(&lang)?;
            }
            if let Some(rc) = retry_count {
                settings.ai_retry_count = rc;
            }
            if let Some(rb) = retry_backoff_ms {
                settings.ai_retry_backoff_ms = rb;
            }
            if let Some(repo) = github_repo {
                settings.github_repo = repo;
            }
            if let Some(ws) = workspace_dir {
                settings.default_workspace_dir = ws;
            }
            if let Some(ac) = auto_check_updates {
                settings.auto_check_updates = ac;
            }
            if let Some(allow) = allow_edit_detected_model_info {
                settings.allow_edit_detected_model_info = allow;
            }
            let path = settings.save_default()?;
            println!("Saved settings -> {}", path.display());
        }
        SettingsAction::CheckUpdate => {
            let check = check_for_update(&settings.github_repo).await?;
            println!(
                "Current: v{} | Latest: v{} | Update available: {}",
                check.current_version, check.latest_version, check.update_available
            );
            if !check.release_url.is_empty() {
                println!("Release URL: {}", check.release_url);
            }
            if let Some(asset) = check.asset_name {
                println!("Asset: {asset}");
            }
        }
        SettingsAction::Update => {
            let check = check_for_update(&settings.github_repo).await?;
            if !check.update_available {
                println!(
                    "Already on the latest version (v{}).",
                    check.current_version
                );
                return Ok(());
            }
            println!(
                "Downloading v{} ({})...",
                check.latest_version,
                check.asset_name.as_deref().unwrap_or("release archive")
            );
            let res = download_and_apply_update(&check).await?;
            println!("{}", res.message);
        }
    }
    Ok(())
}

async fn cmd_status(settings: &AppSettings, project_dir: &Path) -> anyhow::Result<()> {
    let (db, storage, project, _, _) = load_project(project_dir).await?;
    let chapters = db.list_chapters(project.id).await?;
    let threads = db.list_all_plot_threads(project.id).await?;
    let overlaps = db.list_overlap_reports(project.id).await?;

    if settings.language == AppLanguage::En {
        println!(
            "Project: {} (slug: {}, genre: {})",
            project.title,
            project.slug,
            if project.genre.is_empty() {
                "-"
            } else {
                &project.genre
            }
        );
        println!("Path   : {}", storage.root_dir().display());
        println!(
            "Stage  : {:?} | Chapters: {} | Chars/ep: {}~{}",
            project.current_stage,
            project.target_chapters,
            project.chapter_min_chars,
            project.chapter_max_chars
        );
        println!(
            "LLM    : {:?} @ {} (model={}, ctx={}, ko_ratio={:.2})",
            project.llm_provider,
            project.llm_base_url,
            project.llm_model,
            project.context_limit,
            project.ko_tokens_per_char
        );
        println!(
            "Episodes: {} | Plot threads: {} | Overlap reports: {}",
            chapters.len(),
            threads.len(),
            overlaps.len()
        );
    } else {
        println!(
            "작품: {} (slug: {}, 장르: {})",
            project.title,
            project.slug,
            if project.genre.is_empty() {
                "-"
            } else {
                &project.genre
            }
        );
        println!("경로: {}", storage.root_dir().display());
        println!(
            "현재 단계: {:?} | 목표 편수: {}편 | 회당 목표: {}~{}자",
            project.current_stage,
            project.target_chapters,
            project.chapter_min_chars,
            project.chapter_max_chars
        );
        println!(
            "LLM: {:?} @ {} (model={}, ctx={}, ko_ratio={:.2})",
            project.llm_provider,
            project.llm_base_url,
            project.llm_model,
            project.context_limit,
            project.ko_tokens_per_char
        );
        println!(
            "회차 현황 ({}편 등록) | 복선 {}건 | 중복 리포트 {}건",
            chapters.len(),
            threads.len(),
            overlaps.len()
        );
    }
    for ch in chapters {
        println!(
            "  - {:03} [{}] {:?} (draft {} / revised {})",
            ch.chapter_number, ch.title, ch.status, ch.draft_char_count, ch.revised_char_count
        );
    }
    Ok(())
}

async fn load_project(
    project_dir: &Path,
) -> anyhow::Result<(
    Database,
    ProjectStorage,
    narratide_core::db::models::Project,
    PromptEngine,
    EventBus,
)> {
    let storage = ProjectStorage::new(project_dir);
    let config = storage
        .read_project_toml()
        .with_context(|| format!("failed to read project.toml in {}", project_dir.display()))?;
    let db = Database::connect(&storage.db_path()).await?;
    let project = db.get_project_by_slug(&config.slug).await?;
    let override_prompts = project_dir.join("prompts");
    let prompts = PromptEngine::with_override_dir(override_prompts)?;
    let events = EventBus::default();
    Ok((db, storage, project, prompts, events))
}

fn read_inline_or_file(
    inline: Option<String>,
    file: Option<PathBuf>,
    label: &str,
) -> anyhow::Result<String> {
    match (inline, file) {
        (Some(text), _) => Ok(text),
        (None, Some(path)) => std::fs::read_to_string(&path)
            .with_context(|| format!("failed to read {label} file {}", path.display())),
        (None, None) => bail!("Either --{label} or --{label}-file must be provided."),
    }
}

fn spawn_event_printer(events: &EventBus, show_thinking: bool) -> tokio::task::JoinHandle<()> {
    let mut rx = events.subscribe();
    tokio::spawn(async move {
        loop {
            let ev = match rx.recv().await {
                Ok(ev) => ev,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            };
            match ev {
                PipelineEvent::StageStarted { message, .. } => {
                    println!("\n==> {message}");
                }
                PipelineEvent::StreamToken {
                    delta,
                    is_reasoning,
                    ..
                } => {
                    if !is_reasoning || show_thinking {
                        print!("{delta}");
                        let _ = std::io::stdout().flush();
                    }
                }
                PipelineEvent::RepetitionWarning {
                    chapter_number,
                    beat_order,
                    reason,
                    retry_attempt,
                } => {
                    eprintln!(
                        "\n[Repetition warning ep{chapter_number}-beat{beat_order}] (retry {retry_attempt}): {reason}"
                    );
                }
                PipelineEvent::ContinuationTriggered {
                    chapter_number,
                    beat_order,
                    reason,
                } => {
                    eprintln!("\n[Continuation ep{chapter_number}-beat{beat_order}] {reason}");
                }
                PipelineEvent::BeatCompleted {
                    chapter_number,
                    beat_order,
                    char_count,
                    target_chars,
                } => {
                    println!(
                        "\n[Beat completed ep{chapter_number}-{beat_order}] {char_count}/{target_chars} chars"
                    );
                }
                PipelineEvent::ChapterMerged {
                    chapter_number,
                    total_chars,
                    file_path,
                } => {
                    println!(
                        "[Draft merged ep{chapter_number}] {total_chars} chars -> {file_path}"
                    );
                }
                PipelineEvent::OverlapAuditResult {
                    check_mode,
                    chapter_range,
                    passed,
                    findings_count,
                } => {
                    println!(
                        "[Overlap audit {check_mode} (ep {chapter_range})] passed={passed}, findings={findings_count}"
                    );
                }
                PipelineEvent::ProofreadPatchEvaluated {
                    chapter_number,
                    applied_count,
                    rejected_count,
                    retention_ratio,
                } => {
                    println!(
                        "[Proofread ep{chapter_number}] applied={applied_count}, rejected={rejected_count}, retention={retention_ratio:.2}"
                    );
                }
                PipelineEvent::StageCompleted { stage, .. } => {
                    println!("<== Completed: {stage}");
                }
                PipelineEvent::StageSkipped { stage, reason, .. } => {
                    println!("==> Skipped: {stage} ({reason})");
                }
                PipelineEvent::Error {
                    stage,
                    recoverable,
                    message,
                } => {
                    eprintln!("[Error {stage} recoverable={recoverable}] {message}");
                }
            }
        }
    })
}

fn install_ctrl_c_cancel() -> CancellationToken {
    let token = CancellationToken::new();
    let clone = token.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            eprintln!("\nCancellation requested: stopping active task safely...");
            clone.cancel();
        }
    });
    token
}
