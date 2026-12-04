//! Narratide CLI: full 5-stage local-LLM long-form Korean novel writing workflow.

use std::io::Write as _;
use std::path::{Path, PathBuf};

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
use narratide_core::llm::create_provider;
use narratide_core::pipeline::auto::{run_full_auto_pipeline, FullAutoConfig};
use narratide_core::pipeline::drafting::{draft_all_remaining, draft_chapter};
use narratide_core::pipeline::overlap::{audit_project_overlaps_cancellable, OverlapAuditOptions};
use narratide_core::pipeline::proofread::{
    proofread_all_chapters_cancellable, proofread_chapter_cancellable, ProofreadConfig,
};
use narratide_core::pipeline::synopsis::{
    create_project_workspace, generate_synopsis, resolve_project_identity, sync_synopsis_from_file,
};
use narratide_core::pipeline::treatment::{generate_treatments_cancellable, import_treatment_yaml};
use narratide_core::pipeline::PipelineContext;
use narratide_core::prompt::PromptEngine;
use narratide_core::storage::ProjectStorage;
use tokio_util::sync::CancellationToken;

const DEFAULT_SYSTEM_PROMPT: &str = "당신은 일관성 있는 세계관, 생동감 있는 인물, 절제된 한국어 문장을 구사하는 장편 소설가입니다. 시점을 일관되게 유지하고, 번역투와 설명조를 피하며, 장면과 행동으로 서술하세요.";

#[derive(Debug, Parser)]
#[command(
    name = "narratide",
    version,
    about = "Local-LLM long-form Korean novel writing engine (LM Studio / Ollama)"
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
enum ProfileArg {
    Small,
    Medium,
    Large,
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
    Md,
    Both,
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

    /// Stage 1: Create a new novel project workspace with topic & persistent system prompt.
    Init {
        #[arg(long)]
        slug: Option<String>,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        topic: Option<String>,
        #[arg(long)]
        topic_file: Option<PathBuf>,
        #[arg(long)]
        system: Option<String>,
        #[arg(long)]
        system_file: Option<PathBuf>,
        #[arg(long, default_value_t = RECOMMENDED_CHAPTERS)]
        chapters: u32,
        #[arg(long, default_value_t = DEFAULT_CHAPTER_MIN_CHARS)]
        min_chars: u32,
        #[arg(long, default_value_t = DEFAULT_CHAPTER_MAX_CHARS)]
        max_chars: u32,
        #[arg(long, value_enum, default_value = "medium")]
        profile: ProfileArg,
        #[arg(long, value_enum, default_value = "openai-compat")]
        provider: ProviderArg,
        #[arg(long, default_value = "http://127.0.0.1:1234/v1")]
        base_url: String,
        #[arg(long, default_value = "gemma-4-31b")]
        model: String,
        #[arg(long, default_value_t = 24_576)]
        context_limit: u32,
        #[arg(long, default_value = "./projects")]
        workspace_dir: PathBuf,
        #[arg(long)]
        api_key: Option<String>,
        /// Automatically run Stages 1 through 6 end-to-end after initialization.
        #[arg(long)]
        full_auto: bool,
    },

    /// Run or resume Full-Auto pipeline (Stages 2 → 6) on an existing project.
    Auto {
        #[arg(long)]
        project_dir: PathBuf,
        #[arg(long)]
        api_key: Option<String>,
        #[arg(long)]
        show_thinking: bool,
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

    /// Stage 5A: Run cross-episode batch (2-3 episodes) and Head/Middle/Tail slice overlap audit.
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

    /// Stage 5B: Run episode-by-episode surgical proofreading & Koreanization guardrails.
    Proofread {
        #[arg(long)]
        project_dir: PathBuf,
        #[arg(long, conflicts_with = "all")]
        chapter: Option<i64>,
        #[arg(long)]
        all: bool,
        #[arg(long, default_value_t = 0.75)]
        min_retention: f64,
        #[arg(long)]
        api_key: Option<String>,
    },

    /// Stage 6: Export complete novel manuscript into `06_export/`.
    Export {
        #[arg(long)]
        project_dir: PathBuf,
        #[arg(long, value_enum, default_value = "both")]
        format: ExportFormatArg,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .init();

    let cli = Cli::parse();

    match cli.command {
        Commands::Info => cmd_info(),
        Commands::Doctor {
            provider,
            base_url,
            api_key,
        } => cmd_doctor(provider.into(), &base_url, api_key).await?,
        Commands::Init {
            slug,
            title,
            topic,
            topic_file,
            system,
            system_file,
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
        } => {
            let topic_prompt = read_inline_or_file(topic, topic_file, "topic")?;
            let system_prompt = match (system, system_file) {
                (None, None) => DEFAULT_SYSTEM_PROMPT.to_string(),
                (s, f) => read_inline_or_file(s, f, "system")?,
            };
            let model_profile = match profile {
                ProfileArg::Small => ModelProfile::small(),
                ProfileArg::Medium => ModelProfile::medium_gemma4_31b(),
                ProfileArg::Large => ModelProfile::large(),
            };
            let provider_kind: LlmProviderKind = provider.into();
            let prompts = PromptEngine::new();
            let cancel = install_ctrl_c_cancel();
            let llm_provider = if title.as_deref().map(str::trim).unwrap_or("").is_empty()
                || slug.as_deref().map(str::trim).unwrap_or("").is_empty()
                || full_auto
            {
                Some(create_provider(provider_kind, &base_url, api_key.clone())?)
            } else {
                None
            };

            let identity = resolve_project_identity(
                llm_provider.as_deref(),
                &prompts,
                &workspace_dir,
                &model,
                context_limit,
                &topic_prompt,
                title.as_deref(),
                slug.as_deref(),
                cancel.clone(),
            )
            .await?;

            let config = ProjectConfig {
                slug: identity.slug.clone(),
                title: identity.title,
                target_chapters: chapters,
                chapter_min_chars: min_chars,
                chapter_max_chars: max_chars,
                llm_provider: provider_kind,
                llm_base_url: base_url,
                llm_model: model,
                context_limit,
                model_profile,
            };
            let project_dir = workspace_dir.join(&identity.slug);
            let storage = ProjectStorage::new(&project_dir);
            let db = Database::connect(&storage.db_path()).await?;
            let project =
                create_project_workspace(&db, &storage, &config, &topic_prompt, &system_prompt)
                    .await?;
            println!(
                "프로젝트 생성 완료: {} (slug={}, id={})",
                project.title, project.slug, project.id
            );
            println!("작업 경로: {}", project_dir.display());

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
                let summary =
                    run_full_auto_pipeline(&ctx, project.id, &FullAutoConfig::default(), cancel)
                        .await?;
                println!(
                    "\nFull-Auto 완결: {} ({}편 집필, 퇴고 {}편, 내보내기 {:?})",
                    summary.title,
                    summary.chapters_drafted,
                    summary.chapters_proofread,
                    summary.exported_paths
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
        } => {
            let (db, storage, project, prompts, events) = load_project(&project_dir).await?;
            let provider = create_provider(project.llm_provider, &project.llm_base_url, api_key)?;
            let _printer = spawn_event_printer(&events, show_thinking);
            let cancel = install_ctrl_c_cancel();
            let ctx = PipelineContext {
                db: &db,
                storage: &storage,
                provider: provider.as_ref(),
                prompts: &prompts,
                events: &events,
            };
            let summary =
                run_full_auto_pipeline(&ctx, project.id, &FullAutoConfig::default(), cancel)
                    .await?;
            println!(
                "\nFull-Auto 완결: {} ({}편 집필, 퇴고 {}편, 내보내기 {:?})",
                summary.title,
                summary.chapters_drafted,
                summary.chapters_proofread,
                summary.exported_paths
            );
        }
        Commands::Status { project_dir } => cmd_status(&project_dir).await?,
        Commands::Synopsis {
            project_dir,
            sync,
            api_key,
            show_thinking,
        } => {
            let (db, storage, project, prompts, events) = load_project(&project_dir).await?;
            let provider = create_provider(project.llm_provider, &project.llm_base_url, api_key)?;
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
                        "수정된 synopsis.txt를 DB에 동기화했습니다."
                    } else {
                        "synopsis.txt 변경 사항이 없습니다."
                    }
                );
            } else {
                let updated = generate_synopsis(&ctx, project.id, cancel).await?;
                println!(
                    "\n시놉시스 생성 완료 (장르: {}, 시점: {}) -> {}",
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
            let provider = create_provider(project.llm_provider, &project.llm_base_url, api_key)?;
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
                "트리트먼트 {}편 저장 완료 -> {}",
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
            let provider = create_provider(project.llm_provider, &project.llm_base_url, api_key)?;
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
                    "\n{}편 집필 완료 ({}자)",
                    done.chapter_number, done.draft_char_count
                );
            } else if all {
                let done = draft_all_remaining(&ctx, project.id, cancel).await?;
                println!("\n총 {}편 집필 완료", done.len());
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
                    .context(
                        "집필 대기 중인 회차가 없습니다. --chapter N 또는 --all 을 확인하세요.",
                    )?;
                let done = draft_chapter(&ctx, project.id, next.chapter_number, cancel).await?;
                println!(
                    "\n{}편 집필 완료 ({}자)",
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
            let provider = create_provider(project.llm_provider, &project.llm_base_url, api_key)?;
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
                "중복 검증 완료: 리포트 {}건, 중복 발견 {}건, 외국어 {}건, 메타기호 {}건\n리포트: {}",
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
            api_key,
        } => {
            let (db, storage, project, prompts, events) = load_project(&project_dir).await?;
            let provider = create_provider(project.llm_provider, &project.llm_base_url, api_key)?;
            let _printer = spawn_event_printer(&events, false);
            let ctx = PipelineContext {
                db: &db,
                storage: &storage,
                provider: provider.as_ref(),
                prompts: &prompts,
                events: &events,
            };
            let cfg = ProofreadConfig {
                min_retention_ratio: min_retention,
                ..Default::default()
            };
            let cancel = install_ctrl_c_cancel();
            if let Some(ch_num) = chapter {
                let s =
                    proofread_chapter_cancellable(&ctx, project.id, ch_num, &cfg, cancel).await?;
                println!(
                    "{}편 퇴고 완료: 적용 {}건 / 가드레일 거부 {}건 / 보존율 {:.2} / 잔여 외국어 {}건\n저장: {}",
                    s.chapter_number,
                    s.applied_count,
                    s.rejected_count,
                    s.overall_retention_ratio,
                    s.remaining_foreign_hits,
                    s.revised_path.display()
                );
            } else if all {
                let list =
                    proofread_all_chapters_cancellable(&ctx, project.id, &cfg, cancel).await?;
                println!("총 {}편 퇴고 완료", list.len());
            } else {
                bail!("--chapter N 또는 --all 중 하나를 지정하세요.");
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
                    println!("내보내기 완료: {}", p.display());
                }
                ExportFormatArg::Md => {
                    let p =
                        export_project(&db, &storage, project.id, ExportFormat::Markdown).await?;
                    println!("내보내기 완료: {}", p.display());
                }
                ExportFormatArg::Both => {
                    let txt = export_project(&db, &storage, project.id, ExportFormat::Txt).await?;
                    let md =
                        export_project(&db, &storage, project.id, ExportFormat::Markdown).await?;
                    println!("내보내기 완료:\n- {}\n- {}", txt.display(), md.display());
                }
            }
        }
    }

    Ok(())
}

fn cmd_info() {
    let default_cfg = ProjectConfig::default_gemma4_31b("example-novel", "Example Novel");
    let small = ModelProfile::small();
    let medium = ModelProfile::medium_gemma4_31b();
    let large = ModelProfile::large();

    println!("Narratide Core v{}", env!("CARGO_PKG_VERSION"));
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
        "Profiles (chars/beat): Small={}, Medium(Gemma4-31B)={}, Large={}",
        small.target_chars_per_beat, medium.target_chars_per_beat, large.target_chars_per_beat
    );
}

async fn cmd_doctor(
    kind: LlmProviderKind,
    base_url: &str,
    api_key: Option<String>,
) -> anyhow::Result<()> {
    let provider = create_provider(kind, base_url, api_key)?;
    let health = provider.health_check().await?;
    println!(
        "연결 상태 : {}",
        if health.ok { "정상 (OK)" } else { "실패" }
    );
    println!("프로바이더: {:?} ({})", health.provider, health.base_url);
    println!("세부 정보 : {}", health.detail);
    println!("모델 목록 : {:?}", health.available_models);
    Ok(())
}

async fn cmd_status(project_dir: &Path) -> anyhow::Result<()> {
    let (db, storage, project, _, _) = load_project(project_dir).await?;
    let chapters = db.list_chapters(project.id).await?;
    let threads = db.list_all_plot_threads(project.id).await?;
    let overlaps = db.list_overlap_reports(project.id).await?;

    println!("작품: {} (slug: {})", project.title, project.slug);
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
    for ch in chapters {
        println!(
            "  - {:03}편 [{}] {:?} (초안 {}자 / 퇴고 {}자)",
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
        (None, None) => bail!("--{label} 또는 --{label}-file 중 하나를 입력해야 합니다."),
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
                        "\n[반복 경고 {chapter_number}편-{beat_order}] (재시도 {retry_attempt}): {reason}"
                    );
                }
                PipelineEvent::ContinuationTriggered {
                    chapter_number,
                    beat_order,
                    reason,
                } => {
                    eprintln!("\n[이어쓰기 {chapter_number}편-{beat_order}] 사유: {reason}");
                }
                PipelineEvent::BeatCompleted {
                    chapter_number,
                    beat_order,
                    char_count,
                    target_chars,
                } => {
                    println!(
                        "\n[비트 완료 {chapter_number}편-{beat_order}] {char_count}자 / 목표 {target_chars}자"
                    );
                }
                PipelineEvent::ChapterMerged {
                    chapter_number,
                    total_chars,
                    file_path,
                } => {
                    println!("[초안 병합 {chapter_number}편] 총 {total_chars}자 -> {file_path}");
                }
                PipelineEvent::OverlapAuditResult {
                    check_mode,
                    chapter_range,
                    passed,
                    findings_count,
                } => {
                    println!(
                        "[중복 감사 {check_mode} ({chapter_range}편)] 통과={passed}, 발견={findings_count}건"
                    );
                }
                PipelineEvent::ProofreadPatchEvaluated {
                    chapter_number,
                    applied_count,
                    rejected_count,
                    retention_ratio,
                } => {
                    println!(
                        "[퇴고 완료 {chapter_number}편] 적용={applied_count}건, 가드레일거부={rejected_count}건, 보존율={retention_ratio:.2}"
                    );
                }
                PipelineEvent::StageCompleted { stage, .. } => {
                    println!("<== 완료: {stage}");
                }
                PipelineEvent::Error {
                    stage,
                    recoverable,
                    message,
                } => {
                    eprintln!("[오류 {stage} recoverable={recoverable}] {message}");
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
            eprintln!("\n중단 신호 수신: 현재 작업을 안전하게 중단합니다...");
            clone.cancel();
        }
    });
    token
}
