//! Stage 1 & 2: Project workspace creation, auto title/slug resolution, synopsis generation, and file sync.

use std::path::Path;

use schemars::JsonSchema;
use serde::de::Deserializer;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::config::{validate_slug, ModelProfile, ProjectConfig, SamplingPreset};
use crate::db::models::{
    DynamicCharacterState, NewCharacter, NewGenerationRun, NewPlotThread, NewProject,
    PlotThreadStatus, Project, ProjectStage, SynopsisUpdate,
};
use crate::db::Database;
use crate::error::{CoreError, CoreResult};
use crate::events::PipelineEvent;
use crate::genre::format_glossary_for_prompt;
use crate::llm::watchdog::WatchdogConfig;
use crate::llm::{stream_with_watchdog, ChatMessage, LlmProvider, LlmProviderExt, LlmRequest};
use crate::pipeline::{parse_plot_thread_values, strip_markdown_formatting, PipelineContext};
use crate::prompt::PromptEngine;
use crate::storage::ProjectStorage;

/// Auto-generated novel title and filesystem slug returned by `title_slug.j2`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GeneratedProjectIdentity {
    pub title: String,
    pub slug: String,
}

/// Normalizes an arbitrary string into a safe lowercase ASCII slug (`a-z`, `0-9`, `-`, `_`).
pub fn sanitize_slug(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_sep = false;

    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_sep = false;
        } else if ch == '_' {
            if !out.is_empty() && !prev_sep {
                out.push('_');
                prev_sep = true;
            }
        } else if (ch.is_whitespace() || matches!(ch, '-' | '/' | '.' | ':' | ','))
            && !out.is_empty()
            && !prev_sep
        {
            out.push('-');
            prev_sep = true;
        }
    }

    let trimmed = out.trim_matches(|c| c == '-' || c == '_');
    let mut bounded: String = trimmed.chars().take(56).collect();
    while bounded.ends_with(['-', '_']) {
        bounded.pop();
    }
    bounded
}

/// Ensures `base_slug` does not collide with an existing directory inside `workspace_dir`.
pub fn ensure_unique_slug(workspace_dir: &Path, base_slug: &str) -> String {
    let clean = sanitize_slug(base_slug);
    let base = if clean.is_empty() {
        "novel-project".to_string()
    } else {
        clean
    };

    if !workspace_dir.join(&base).exists() {
        return base;
    }

    let prefix: String = base.chars().take(50).collect();
    let prefix = prefix.trim_end_matches(['-', '_']);
    let prefix = if prefix.is_empty() { "novel" } else { prefix };

    for idx in 2..=9999 {
        let candidate = format!("{prefix}-{idx}");
        if !workspace_dir.join(&candidate).exists() {
            return candidate;
        }
    }
    format!("{prefix}-{}", &ProjectStorage::sha256_hex(&base)[..6])
}

/// Deterministic fallback that derives a Korean title and ASCII slug directly from `topic_prompt`.
pub fn fallback_identity_from_topic(
    topic_prompt: &str,
    requested_title: Option<&str>,
    requested_slug: Option<&str>,
) -> GeneratedProjectIdentity {
    let title = match requested_title.map(str::trim).filter(|s| !s.is_empty()) {
        Some(t) => t.to_string(),
        None => {
            let first_clause = topic_prompt
                .split(['\n', '.', '!', '?'])
                .map(str::trim)
                .find(|s| !s.is_empty())
                .unwrap_or("");
            let shortened: String = first_clause.chars().take(24).collect();
            let shortened = shortened.trim();
            if shortened.is_empty() {
                "무제 소설".to_string()
            } else {
                shortened.to_string()
            }
        }
    };

    let slug = match requested_slug.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => {
            let clean = sanitize_slug(s);
            if clean.is_empty() {
                format!("novel-{}", &ProjectStorage::sha256_hex(topic_prompt)[..6])
            } else {
                clean
            }
        }
        None => {
            let ascii_slug = sanitize_slug(topic_prompt);
            if ascii_slug.len() >= 3 {
                ascii_slug
            } else {
                format!("novel-{}", &ProjectStorage::sha256_hex(topic_prompt)[..6])
            }
        }
    };

    GeneratedProjectIdentity { title, slug }
}

/// Resolves project `title` and `slug`: uses user-supplied values if both are provided,
/// or generates missing ones from `topic_prompt` via LLM (`title_slug.j2`) with deterministic fallback.
#[allow(clippy::too_many_arguments)]
pub async fn resolve_project_identity(
    provider: Option<&dyn LlmProvider>,
    prompts: &PromptEngine,
    workspace_dir: &Path,
    model: &str,
    context_limit: u32,
    topic_prompt: &str,
    requested_title: Option<&str>,
    requested_slug: Option<&str>,
    cancel: CancellationToken,
) -> CoreResult<GeneratedProjectIdentity> {
    resolve_project_identity_with_profile(
        provider,
        prompts,
        workspace_dir,
        model,
        context_limit,
        None,
        topic_prompt,
        requested_title,
        requested_slug,
        cancel,
    )
    .await
}

/// Variant of [`resolve_project_identity`] that applies Stage 1 hyperparameters from `profile`.
#[allow(clippy::too_many_arguments)]
pub async fn resolve_project_identity_with_profile(
    provider: Option<&dyn LlmProvider>,
    prompts: &PromptEngine,
    workspace_dir: &Path,
    model: &str,
    context_limit: u32,
    profile: Option<&ModelProfile>,
    topic_prompt: &str,
    requested_title: Option<&str>,
    requested_slug: Option<&str>,
    cancel: CancellationToken,
) -> CoreResult<GeneratedProjectIdentity> {
    let req_title = requested_title.map(str::trim).filter(|s| !s.is_empty());
    let req_slug = requested_slug.map(str::trim).filter(|s| !s.is_empty());

    if let (Some(title), Some(slug)) = (req_title, req_slug) {
        validate_slug(slug)?;
        return Ok(GeneratedProjectIdentity {
            title: title.to_string(),
            slug: slug.to_string(),
        });
    }

    if topic_prompt.trim().is_empty() {
        return Err(CoreError::Validation(
            "topic_prompt cannot be empty".to_string(),
        ));
    }
    if cancel.is_cancelled() {
        return Err(CoreError::Cancelled(
            "project identity generation cancelled".to_string(),
        ));
    }

    let mut llm_identity: Option<GeneratedProjectIdentity> = None;
    if let Some(prov) = provider {
        let prompt = prompts.render("title_slug.j2", json!({ "topic_prompt": topic_prompt }))?;
        let sampling = profile
            .map(|p| p.sampling_for_stage1(context_limit))
            .unwrap_or_else(|| SamplingPreset::extraction(256));
        let req = LlmRequest {
            model: model.to_string(),
            messages: vec![
                ChatMessage::system(
                    "당신은 한국어 소설 제목과 영문 슬러그를 JSON으로 생성하는 편집자입니다.",
                ),
                ChatMessage::user(prompt),
            ],
            sampling,
            num_ctx: Some(context_limit),
            stop: Vec::new(),
        };

        match prov
            .generate_structured_cancellable::<GeneratedProjectIdentity>(
                req,
                "GeneratedProjectIdentity",
                cancel,
            )
            .await
        {
            Ok((gen, _)) => llm_identity = Some(gen),
            Err(err @ CoreError::Cancelled(_)) => return Err(err),
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "auto title/slug LLM generation failed; using deterministic fallback"
                );
            }
        }
    }

    let fallback = fallback_identity_from_topic(topic_prompt, req_title, req_slug);

    let title = req_title
        .map(ToString::to_string)
        .or_else(|| {
            llm_identity
                .as_ref()
                .map(|g| {
                    g.title
                        .trim()
                        .trim_matches(['"', '\'', '“', '”'])
                        .to_string()
                })
                .filter(|t| !t.is_empty())
        })
        .unwrap_or(fallback.title);

    let slug = if let Some(explicit_slug) = req_slug {
        validate_slug(explicit_slug)?;
        explicit_slug.to_string()
    } else {
        let raw_slug = llm_identity
            .as_ref()
            .map(|g| sanitize_slug(&g.slug))
            .filter(|s| !s.is_empty())
            .unwrap_or(fallback.slug);
        ensure_unique_slug(workspace_dir, &raw_slug)
    };

    Ok(GeneratedProjectIdentity { title, slug })
}

fn deserialize_extracted_plot_threads<'de, D>(
    deserializer: D,
) -> Result<Vec<ExtractedPlotThread>, D::Error>
where
    D: Deserializer<'de>,
{
    let val = Option::<Value>::deserialize(deserializer)?;
    Ok(parse_plot_thread_values(val)
        .into_iter()
        .map(|(title, description)| ExtractedPlotThread { title, description })
        .collect())
}

/// Structured synopsis entity payload extracted via `synopsis_extract.j2`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SynopsisExtraction {
    pub genre: String,
    pub pov: String,
    pub style_guide: String,
    pub worldbuilding: String,
    pub characters: Vec<ExtractedCharacter>,
    #[serde(default, deserialize_with = "deserialize_extracted_plot_threads")]
    pub initial_plot_threads: Vec<ExtractedPlotThread>,
}

/// Character profile and initial state extracted from the synopsis.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ExtractedCharacter {
    pub name: String,
    pub role: String,
    pub static_profile: String,
    #[serde(default)]
    pub initial_location: String,
    #[serde(default)]
    pub initial_condition: String,
    #[serde(default)]
    pub initial_inventory: Vec<String>,
    #[serde(default)]
    pub initial_goal: String,
}

/// Initial foreshadowing/plot thread extracted from the synopsis.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ExtractedPlotThread {
    pub title: String,
    pub description: String,
}

/// Stage 1: Validates config, initializes `.txt` directory layout, and inserts the project into SQLite.
pub async fn create_project_workspace(
    db: &Database,
    storage: &ProjectStorage,
    config: &ProjectConfig,
    topic_prompt: &str,
    system_prompt: &str,
) -> CoreResult<Project> {
    create_project_workspace_with_glossary(db, storage, config, topic_prompt, system_prompt, None)
        .await
}

/// Stage 1 variant that also writes `00_prompts/glossary.txt` when `glossary_text` is provided.
pub async fn create_project_workspace_with_glossary(
    db: &Database,
    storage: &ProjectStorage,
    config: &ProjectConfig,
    topic_prompt: &str,
    system_prompt: &str,
    glossary_text: Option<&str>,
) -> CoreResult<Project> {
    config.validate()?;
    if topic_prompt.trim().is_empty() {
        return Err(CoreError::Validation(
            "topic_prompt cannot be empty".to_string(),
        ));
    }
    if system_prompt.trim().is_empty() {
        return Err(CoreError::Validation(
            "system_prompt cannot be empty".to_string(),
        ));
    }

    storage.init_layout()?;
    storage.write_project_toml(config)?;
    storage.write_prompts(topic_prompt, system_prompt)?;
    if let Some(glossary) = glossary_text.filter(|g| !g.trim().is_empty()) {
        storage.write_glossary(glossary)?;
    }

    let profile_json = serde_json::to_string(&config.model_profile)?;
    db.create_project(&NewProject {
        slug: config.slug.clone(),
        title: config.title.clone(),
        genre: config.genre.clone(),
        topic_prompt: topic_prompt.to_string(),
        system_prompt: system_prompt.to_string(),
        target_chapters: i64::from(config.target_chapters),
        chapter_min_chars: i64::from(config.chapter_min_chars),
        chapter_max_chars: i64::from(config.chapter_max_chars),
        llm_provider: config.llm_provider,
        llm_base_url: config.llm_base_url.clone(),
        llm_model: config.llm_model.clone(),
        model_profile_json: profile_json,
        context_limit: i64::from(config.context_limit),
    })
    .await
}

/// Stage 2: Generates the Korean synopsis prose, extracts characters/plot threads,
/// and saves `01_synopsis/synopsis.txt` + `synopsis_structured.json`.
pub async fn generate_synopsis(
    ctx: &PipelineContext<'_>,
    project_id: i64,
    cancel: CancellationToken,
) -> CoreResult<Project> {
    let project = ctx.db.get_project(project_id).await?;
    let profile: ModelProfile = serde_json::from_str(&project.model_profile_json)?;

    ctx.db
        .update_project_stage(project.id, ProjectStage::SynopsisGen)
        .await?;
    ctx.events.emit(PipelineEvent::StageStarted {
        project_id: project.id,
        stage: "synopsis".to_string(),
        message: format!("시놉시스 생성 시작: {}", project.title),
    });

    let raw_glossary = ctx.storage.read_glossary();
    let glossary_terms = format_glossary_for_prompt(&raw_glossary, 60);
    let prompt = ctx.prompts.render(
        "synopsis.j2",
        json!({
            "system_prompt": project.system_prompt,
            "title": project.title,
            "genre": project.genre,
            "target_chapters": project.target_chapters,
            "chapter_min_chars": project.chapter_min_chars,
            "chapter_max_chars": project.chapter_max_chars,
            "topic_prompt": project.topic_prompt,
            "glossary_terms": glossary_terms,
        }),
    )?;

    let mut sampling = profile.sampling_for_stage2(project.context_limit as u32);
    const MAX_SYNOPSIS_ATTEMPTS: u32 = 2;
    let mut active_prompt = prompt.clone();
    let mut best_fallback: Option<String> = None;
    let mut clean_synopsis = String::new();

    for attempt in 1..=MAX_SYNOPSIS_ATTEMPTS {
        let req = LlmRequest {
            model: project.llm_model.clone(),
            messages: vec![
                ChatMessage::system(project.system_prompt.clone()),
                ChatMessage::user(active_prompt.clone()),
            ],
            sampling: sampling.clone(),
            num_ctx: Some(project.context_limit as u32),
            stop: Vec::new(),
        };

        let events = ctx.events;
        let out = stream_with_watchdog(
            ctx.provider,
            req,
            WatchdogConfig::default(),
            cancel.clone(),
            |chunk| {
                events.emit(PipelineEvent::StreamToken {
                    chapter_number: None,
                    beat_order: None,
                    delta: chunk.delta.clone(),
                    is_reasoning: chunk.is_reasoning,
                });
            },
        )
        .await?;

        let _ = ctx
            .db
            .record_generation_run(&NewGenerationRun {
                project_id: project.id,
                chapter_id: None,
                beat_id: None,
                stage: "synopsis".to_string(),
                model_name: out.meta.model.clone(),
                prompt_tokens: out.meta.usage.map_or(0, |u| i64::from(u.prompt_tokens)),
                completion_tokens: out.meta.usage.map_or(0, |u| i64::from(u.completion_tokens)),
                elapsed_ms: out.meta.elapsed_ms as i64,
                finish_reason: out.meta.finish_reason.clone(),
                aborted_repetition: out.repetition_aborted,
                error_message: out.abort_reason.clone().unwrap_or_default(),
            })
            .await;

        let candidate = strip_markdown_formatting(&out.prose);
        if !candidate.trim().is_empty() {
            best_fallback = Some(candidate.clone());
        }

        if out.repetition_aborted {
            ctx.events.emit(PipelineEvent::RepetitionWarning {
                chapter_number: 0,
                beat_order: 0,
                reason: out
                    .abort_reason
                    .clone()
                    .unwrap_or_else(|| "streaming repetition watchdog triggered".to_string()),
                retry_attempt: attempt,
            });
        }

        if !out.repetition_aborted && !candidate.trim().is_empty() {
            clean_synopsis = candidate;
            break;
        }

        if attempt < MAX_SYNOPSIS_ATTEMPTS {
            tracing::warn!(
                attempt,
                repetition_aborted = out.repetition_aborted,
                empty_prose = candidate.trim().is_empty(),
                "synopsis attempt failed or produced empty prose; retrying without <think>"
            );
            sampling.enable_thinking = false;
            if out.repetition_aborted {
                sampling.frequency_penalty = (sampling.frequency_penalty + 0.15).min(1.0);
                sampling.repeat_penalty = (sampling.repeat_penalty + 0.05).min(1.25);
            }
            active_prompt = format!(
                "{prompt}\n\n[중요] 내부 추론(<think>) 블록을 작성하지 말고, 즉시 한국어 시놉시스 본문(1. 배경 설정 ~ 5. 핵심 복선)만 바로 작성하세요."
            );
            continue;
        }

        clean_synopsis = candidate;
    }

    if clean_synopsis.trim().is_empty() {
        if let Some(fallback) = best_fallback {
            clean_synopsis = fallback;
        }
    }

    // Persist plain-text synopsis immediately so it is never lost.
    let _ = ctx.storage.write_synopsis(&clean_synopsis, None)?;

    if clean_synopsis.trim().is_empty() {
        return Err(CoreError::LlmStream(
            "synopsis generation produced empty prose".to_string(),
        ));
    }

    // Parse and persist metadata deterministically without a secondary LLM JSON call,
    // preventing Stage 2 infinite JSON loops on local quantized models.
    let updated = persist_synopsis_text(ctx.db, ctx.storage, &project, &clean_synopsis).await?;
    ctx.db
        .update_project_stage(project.id, ProjectStage::SynopsisReview)
        .await?;
    ctx.events.emit(PipelineEvent::StageCompleted {
        project_id: project.id,
        stage: "synopsis".to_string(),
    });

    ctx.db.get_project(updated.id).await
}

/// Saves a user-edited synopsis directly to `01_synopsis/synopsis.txt` and updates SQLite
/// deterministically without calling an LLM.
pub async fn save_synopsis_direct(
    db: &Database,
    storage: &ProjectStorage,
    project_id: i64,
    synopsis_text: &str,
) -> CoreResult<Project> {
    let project = db.get_project(project_id).await?;
    let updated = persist_synopsis_text(db, storage, &project, synopsis_text).await?;
    if matches!(
        updated.current_stage,
        ProjectStage::TopicSetup | ProjectStage::SynopsisGen
    ) {
        db.update_project_stage(project.id, ProjectStage::SynopsisReview)
            .await?;
    }
    db.get_project(project.id).await
}

/// Checks if the user manually edited `01_synopsis/synopsis.txt`; if so, deterministically
/// parses metadata and updates SQLite. Returns `true` if changes were synced.
pub async fn sync_synopsis_from_file(
    ctx: &PipelineContext<'_>,
    project_id: i64,
) -> CoreResult<bool> {
    let project = ctx.db.get_project(project_id).await?;
    let Some((edited_text, _new_hash)) = ctx
        .storage
        .check_synopsis_modified(&project.synopsis_hash)?
    else {
        return Ok(false);
    };

    persist_synopsis_text(ctx.db, ctx.storage, &project, &edited_text).await?;
    Ok(true)
}

async fn persist_synopsis_text(
    db: &Database,
    storage: &ProjectStorage,
    project: &Project,
    synopsis_text: &str,
) -> CoreResult<Project> {
    let plain_synopsis = strip_markdown_formatting(synopsis_text);
    let mut extracted = parse_synopsis_markdown(&plain_synopsis);
    if !project.genre.trim().is_empty() {
        extracted.genre = project.genre.clone();
    }

    let structured_json = serde_json::to_string_pretty(&extracted)?;
    let synopsis_hash = storage.write_synopsis(&plain_synopsis, Some(&structured_json))?;

    let updated_project = db
        .update_project_synopsis(
            project.id,
            &SynopsisUpdate {
                genre: extracted.genre,
                pov: extracted.pov,
                style_guide: extracted.style_guide,
                worldbuilding: extracted.worldbuilding,
                synopsis_text: plain_synopsis,
                synopsis_hash,
            },
        )
        .await?;

    for ch in extracted.characters {
        let dyn_state = DynamicCharacterState {
            location: ch.initial_location,
            condition: ch.initial_condition,
            inventory: ch.initial_inventory,
            current_goal: ch.initial_goal,
            ..Default::default()
        };
        db.upsert_character(&NewCharacter {
            project_id: project.id,
            name: ch.name,
            role: ch.role,
            static_profile: ch.static_profile,
            dynamic_state_json: serde_json::to_string(&dyn_state)?,
            last_updated_chapter: 0,
        })
        .await?;
    }

    let existing_threads = db.list_all_plot_threads(project.id).await?;
    for thread in extracted.initial_plot_threads {
        if !existing_threads.iter().any(|t| t.title == thread.title) {
            db.create_plot_thread(&NewPlotThread {
                project_id: project.id,
                title: thread.title,
                description: thread.description,
                introduced_chapter: 0,
                status: PlotThreadStatus::Open,
            })
            .await?;
        }
    }

    Ok(updated_project)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SynopsisSection {
    None,
    Worldbuilding,
    Characters,
    Events,
    Pov,
    Style,
}

/// Deterministic markdown parser that extracts genre, POV, style guide, worldbuilding,
/// characters, and plot threads directly from a Korean synopsis document.
pub fn parse_synopsis_markdown(synopsis_text: &str) -> SynopsisExtraction {
    parse_synopsis_markdown_fallback(synopsis_text)
}

/// Deterministic markdown parser used to extract structured metadata from synopsis documents
/// without invoking a secondary LLM extraction loop.
pub fn parse_synopsis_markdown_fallback(synopsis_text: &str) -> SynopsisExtraction {
    let mut worldbuilding_lines = Vec::new();
    let mut character_lines = Vec::new();
    let mut plot_lines = Vec::new();
    let mut pov_lines = Vec::new();
    let mut style_lines = Vec::new();

    let mut current = SynopsisSection::None;
    for raw_line in synopsis_text.lines() {
        let clean = raw_line.replace("**", "");
        let trimmed = clean.trim();
        if trimmed.is_empty() || trimmed == "---" {
            continue;
        }

        if let Some(sec) = detect_synopsis_section(trimmed) {
            current = sec;
            if let Some(inline_val) = split_inline_section_value(trimmed) {
                match current {
                    SynopsisSection::Worldbuilding => worldbuilding_lines.push(inline_val),
                    SynopsisSection::Characters => character_lines.push(inline_val),
                    SynopsisSection::Events => plot_lines.push(inline_val),
                    SynopsisSection::Pov => pov_lines.push(inline_val),
                    SynopsisSection::Style => style_lines.push(inline_val),
                    SynopsisSection::None => {}
                }
            }
            continue;
        }

        match current {
            SynopsisSection::Worldbuilding => worldbuilding_lines.push(strip_bullet(trimmed)),
            SynopsisSection::Characters => character_lines.push(clean),
            SynopsisSection::Events => plot_lines.push(strip_bullet(trimmed)),
            SynopsisSection::Pov => pov_lines.push(strip_bullet(trimmed)),
            SynopsisSection::Style => style_lines.push(strip_bullet(trimmed)),
            SynopsisSection::None => {}
        }
    }

    let genre = infer_genre(synopsis_text);
    let pov = if pov_lines.is_empty() {
        "3인칭 제한 시점".to_string()
    } else {
        pov_lines.join(" ")
    };
    let style_guide = if style_lines.is_empty() {
        "간결하고 묘사 중심의 한국어 문체".to_string()
    } else {
        style_lines.join(" ")
    };
    let worldbuilding = if worldbuilding_lines.is_empty() {
        synopsis_text.chars().take(400).collect()
    } else {
        worldbuilding_lines.join(" ")
    };

    let characters = parse_character_bullets(&character_lines);
    let initial_plot_threads = parse_plot_threads(&plot_lines);

    SynopsisExtraction {
        genre,
        pov,
        style_guide,
        worldbuilding,
        characters,
        initial_plot_threads,
    }
}

fn detect_synopsis_section(trimmed: &str) -> Option<SynopsisSection> {
    let heading = trimmed.trim_start_matches('#').trim();
    if !(heading.starts_with("1.")
        || heading.starts_with("2.")
        || heading.starts_with("3.")
        || heading.starts_with("4.")
        || heading.starts_with("5.")
        || trimmed.starts_with('#'))
    {
        return None;
    }

    if heading.contains("배경") || heading.contains("세계관") {
        Some(SynopsisSection::Worldbuilding)
    } else if heading.contains("인물") {
        Some(SynopsisSection::Characters)
    } else if heading.contains("사건") || heading.contains("줄거리") {
        Some(SynopsisSection::Events)
    } else if heading.contains("시점") || heading.contains("POV") {
        Some(SynopsisSection::Pov)
    } else if heading.contains("문체") {
        Some(SynopsisSection::Style)
    } else {
        None
    }
}

fn split_inline_section_value(trimmed: &str) -> Option<String> {
    let (_, rest) = trimmed.split_once([':', '：'])?;
    let val = rest.trim();
    if val.is_empty() {
        None
    } else {
        Some(val.to_string())
    }
}

fn strip_bullet(trimmed: &str) -> String {
    trimmed
        .trim_start_matches(['*', '-', '•'])
        .trim()
        .to_string()
}

fn infer_genre(text: &str) -> String {
    for kw in [
        "판타지 미스터리",
        "다크 판타지",
        "판타지",
        "미스터리",
        "스릴러",
        "무협",
        "로맨스",
        "SF",
    ] {
        if text.contains(kw) {
            return kw.to_string();
        }
    }
    "장편 소설".to_string()
}

fn parse_character_bullets(lines: &[String]) -> Vec<ExtractedCharacter> {
    let mut chars: Vec<ExtractedCharacter> = Vec::new();

    for raw in lines {
        let indent = raw.chars().take_while(|c| c.is_whitespace()).count();
        let body = strip_bullet(raw.trim());
        if body.is_empty() {
            continue;
        }

        if indent < 2 {
            if let Some((name, role)) = parse_character_header(&body) {
                chars.push(ExtractedCharacter {
                    name,
                    role,
                    static_profile: String::new(),
                    initial_location: String::new(),
                    initial_condition: String::new(),
                    initial_inventory: Vec::new(),
                    initial_goal: String::new(),
                });
                continue;
            }
        }

        if let Some(last) = chars.last_mut() {
            if let Some(val) = body.strip_prefix("역할:") {
                let v = val.trim();
                if !v.is_empty() {
                    if last.role.is_empty() {
                        last.role = v.to_string();
                    } else {
                        last.static_profile.push_str(v);
                        last.static_profile.push(' ');
                    }
                }
            } else if let Some(val) = body.strip_prefix("상태:") {
                last.initial_condition = val.trim().to_string();
            } else {
                let cleaned = body.strip_prefix("성격/말투:").unwrap_or(&body).trim();
                if !last.static_profile.is_empty() {
                    last.static_profile.push(' ');
                }
                last.static_profile.push_str(cleaned);
            }
        }
    }

    for ch in &mut chars {
        ch.static_profile = ch.static_profile.trim().to_string();
        if ch.static_profile.is_empty() {
            ch.static_profile = ch.role.clone();
        }
    }

    if chars.is_empty() {
        for raw in lines {
            let trimmed = strip_bullet(raw.trim());
            let trimmed = trimmed.trim_end_matches('.');
            if trimmed.contains(':') || trimmed.contains('：') {
                continue;
            }
            for token in trimmed.split([',', '·']) {
                let name = token.trim();
                if !name.is_empty() && name.chars().count() <= 16 {
                    chars.push(ExtractedCharacter {
                        name: name.to_string(),
                        role: "주요 인물".to_string(),
                        static_profile: "주요 인물".to_string(),
                        initial_location: String::new(),
                        initial_condition: String::new(),
                        initial_inventory: Vec::new(),
                        initial_goal: String::new(),
                    });
                }
            }
        }
    }
    chars
}

fn parse_character_header(body: &str) -> Option<(String, String)> {
    // Pattern 1: "주인공: 이안 (조사관)" or "조력자: 세라 (생존 수비대원)"
    for prefix in ["주인공:", "조력자:", "적대자:", "조연:", "이름:"] {
        if let Some(rest) = body.strip_prefix(prefix) {
            let rest = rest.trim();
            if let Some(open) = rest.find('(') {
                let name = rest[..open].trim().to_string();
                let role_inner = rest[open + 1..].trim_end_matches(')').trim();
                let role_label = prefix.trim_end_matches(':');
                let role = if role_inner.is_empty() {
                    role_label.to_string()
                } else {
                    format!("{role_label} ({role_inner})")
                };
                if !name.is_empty() {
                    return Some((name, role));
                }
            } else if !rest.is_empty() {
                return Some((rest.to_string(), prefix.trim_end_matches(':').to_string()));
            }
        }
    }

    // Pattern 2: "강민호 (주인공): 설명..."
    if let Some(open) = body.find('(') {
        if let Some(close) = body[open..].find(')') {
            let name = body[..open].trim();
            let role = body[open + 1..open + close].trim();
            if !name.is_empty() && name.chars().count() <= 16 && !role.is_empty() {
                return Some((name.to_string(), role.to_string()));
            }
        }
    }

    None
}

fn parse_plot_threads(plot_lines: &[String]) -> Vec<ExtractedPlotThread> {
    let mut threads = Vec::new();
    for line in plot_lines.iter().take(4) {
        let (title, description) = if let Some((left, right)) = line.split_once(':') {
            let t = left.trim().chars().take(32).collect::<String>();
            let d = right.trim().to_string();
            (t, d)
        } else {
            let t: String = line.chars().take(24).collect();
            (t, line.clone())
        };
        if !title.is_empty() && !description.is_empty() {
            threads.push(ExtractedPlotThread { title, description });
        }
    }
    threads
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markdown_fallback_extracts_winter_gate_characters_and_sections() {
        let sample = r#"
### 1. 배경 설정
*   **공간적 배경**: 제국의 최북단, 만년설에 덮인 '백야 관문'.
*   **세계관 및 규칙**: 망각의 서리가 기억을 갉아먹는다.

### 2. 인물 설정
*   **주인공: 이안 (조사관)**
    *   **역할**: 사라진 수비대를 찾기 위해 중앙에서 파견된 기록관.
    *   **성격/말투**: 냉철하고 분석적이다.
    *   **상태**: 과거의 기억 일부를 잃은 상처가 있다.
*   **조력자: 세라 (생존 수비대원)**
    *   **역할**: 실종된 수비대 중 유일한 생존자.
    *   **성격/말투**: 불안감이 높고 경계심이 강하다.
*   **적대자: 설영 (종탑의 파수꾼)**
    *   **역할**: 관문을 통제하는 관리자.
    *   **상태**: 망각의 서리로 생명을 연장한다.

### 3. 사건 설정
*   **기 (1편 전반)**: 이안이 백야 관문에 도착해 세라를 발견한다.
*   **승 (1편 후반)**: 지워진 기록과 종탑의 진실에 다가간다.

### 4. 시점(POV) 규칙
*   **고정 시점**: 이안의 3인칭 단일 시점으로 고정한다.

### 5. 문체 가이드
*   **어조**: 건조하고 서늘한 문체를 유지한다.
"#;

        let extracted = parse_synopsis_markdown_fallback(sample);
        assert!(extracted.worldbuilding.contains("백야 관문"));
        assert!(extracted.pov.contains("3인칭 단일 시점"));
        assert!(extracted.style_guide.contains("건조하고 서늘한"));
        assert_eq!(extracted.characters.len(), 3);
        assert_eq!(extracted.characters[0].name, "이안");
        assert_eq!(extracted.characters[1].name, "세라");
        assert_eq!(extracted.characters[2].name, "설영");
        assert_eq!(extracted.initial_plot_threads.len(), 2);
    }

    #[test]
    fn markdown_parser_handles_inline_sections_and_comma_characters() {
        let inline = "1. 배경 설정: 만년설이 덮인 북부 변경.\n2. 인물 설정: 강민호, 이서연.\n3. 사건 설정: 고대 봉인.\n4. 시점(POV): 3인칭 제한.\n5. 문체 가이드: 간결체.";
        let parsed = parse_synopsis_markdown(inline);
        assert!(parsed.worldbuilding.contains("북부 변경"));
        assert_eq!(parsed.pov, "3인칭 제한.");
        assert_eq!(parsed.style_guide, "간결체.");
        assert_eq!(parsed.characters.len(), 2);
        assert_eq!(parsed.characters[0].name, "강민호");
        assert_eq!(parsed.characters[1].name, "이서연");
    }

    #[test]
    fn sanitizes_slug_and_generates_deterministic_fallback_identity() {
        assert_eq!(sanitize_slug("Winter Gate: 2026!"), "winter-gate-2026");
        assert_eq!(sanitize_slug("한글만 있는 제목"), "");

        let id = fallback_identity_from_topic(
            "만년설이 내리는 북부 관문에서 사라진 수비대의 비밀을 추적한다.",
            None,
            None,
        );
        assert!(id.title.contains("만년설이 내리는"));
        assert!(validate_slug(&id.slug).is_ok());
        assert!(id.slug.starts_with("novel-"));

        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("winter-gate")).unwrap();
        assert_eq!(
            ensure_unique_slug(tmp.path(), "winter-gate"),
            "winter-gate-2"
        );
    }

    #[tokio::test]
    async fn resolve_project_identity_uses_llm_and_avoids_call_when_explicit() {
        struct MockIdentityLlm(std::sync::atomic::AtomicUsize);

        #[async_trait::async_trait]
        impl LlmProvider for MockIdentityLlm {
            async fn generate_stream(
                &self,
                _req: LlmRequest,
                _tx: tokio::sync::mpsc::Sender<crate::llm::StreamChunk>,
                _cancel: CancellationToken,
            ) -> CoreResult<crate::llm::LlmResponseMeta> {
                unreachable!()
            }

            async fn generate_json_raw(
                &self,
                _req: LlmRequest,
                _schema_name: &str,
                _json_schema: serde_json::Value,
            ) -> CoreResult<(String, crate::llm::LlmResponseMeta)> {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok((
                    r#"{"title":"백야의 종탑","slug":"White Tower Night"}"#.to_string(),
                    crate::llm::LlmResponseMeta {
                        model: "mock".to_string(),
                        finish_reason: "stop".to_string(),
                        usage: None,
                        elapsed_ms: 5,
                        reasoning_text: String::new(),
                    },
                ))
            }

            async fn health_check(&self) -> CoreResult<crate::llm::ProviderHealth> {
                unreachable!()
            }

            async fn list_models(&self) -> CoreResult<Vec<crate::llm::ModelInfo>> {
                unreachable!()
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let prompts = PromptEngine::new();
        let mock = MockIdentityLlm(std::sync::atomic::AtomicUsize::new(0));

        // Explicit title & slug -> 0 LLM calls.
        let explicit = resolve_project_identity(
            Some(&mock),
            &prompts,
            tmp.path(),
            "mock",
            8192,
            "주제",
            Some("사용자 제목"),
            Some("custom-slug"),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(explicit.title, "사용자 제목");
        assert_eq!(explicit.slug, "custom-slug");
        assert_eq!(mock.0.load(std::sync::atomic::Ordering::SeqCst), 0);

        // Blank title & slug -> 1 LLM call + sanitized slug.
        let generated = resolve_project_identity(
            Some(&mock),
            &prompts,
            tmp.path(),
            "mock",
            8192,
            "북부 종탑 미스터리",
            None,
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(generated.title, "백야의 종탑");
        assert_eq!(generated.slug, "white-tower-night");
        assert_eq!(mock.0.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn save_synopsis_direct_preserves_explicit_stage1_genre() {
        let tmp = tempfile::tempdir().unwrap();
        let storage = ProjectStorage::new(tmp.path());
        let db = Database::connect_in_memory().await.unwrap();

        let mut cfg = ProjectConfig::default_gemma4_31b("wuxia-01", "강호야행");
        cfg.genre_id = "wuxia".to_string();
        cfg.genre = "무협지".to_string();

        let created = create_project_workspace_with_glossary(
            &db,
            &storage,
            &cfg,
            "몰락 문파 제자의 복수",
            "무협 작가",
            Some("내공: 단전의 기운"),
        )
        .await
        .unwrap();
        assert_eq!(created.genre, "무협지");
        assert!(storage.read_glossary().contains("내공"));

        let saved = save_synopsis_direct(
            &db,
            &storage,
            created.id,
            "1. 배경 설정: 중원 강호.\n2. 인물 설정: 진무.\n4. 시점(POV): 3인칭.\n5. 문체 가이드: 묵직함.",
        )
        .await
        .unwrap();
        assert_eq!(saved.genre, "무협지");
    }

    #[test]
    fn synopsis_extraction_tolerates_korean_sentence_plot_threads() {
        let sentence = "냉혹하게 변하는 서희의 심리적 변화가 가져올 향후 행동 양식";
        let raw = serde_json::json!({
            "genre": "현대 로맨스",
            "pov": "3인칭 제한",
            "style_guide": "건조한 심리 묘사",
            "worldbuilding": "서울 도심 대기업",
            "characters": [],
            "initial_plot_threads": [sentence, "~"]
        })
        .to_string();

        let parsed: SynopsisExtraction = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed.initial_plot_threads.len(), 1);
        assert_eq!(parsed.initial_plot_threads[0].description, sentence);
        assert!(parsed.initial_plot_threads[0].title.ends_with('…'));
    }

    #[tokio::test]
    async fn generate_synopsis_recovers_when_first_attempt_spends_budget_on_thinking() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::sync::mpsc;

        struct ThinkingExhaustionMock {
            calls: AtomicUsize,
        }

        #[async_trait::async_trait]
        impl LlmProvider for ThinkingExhaustionMock {
            async fn generate_stream(
                &self,
                req: LlmRequest,
                tx: mpsc::Sender<crate::llm::StreamChunk>,
                _cancel: CancellationToken,
            ) -> CoreResult<crate::llm::LlmResponseMeta> {
                let idx = self.calls.fetch_add(1, Ordering::SeqCst);
                if idx == 0 {
                    assert!(req.sampling.enable_thinking);
                    // Simulate reasoning exceeding ceiling without emitting any prose.
                    let _ = tx
                        .send(crate::llm::StreamChunk {
                            delta: "생각".repeat(20_000),
                            is_reasoning: true,
                        })
                        .await;
                } else {
                    assert!(!req.sampling.enable_thinking);
                    let _ = tx
                        .send(crate::llm::StreamChunk {
                            delta: "1. 배경 설정: 북부 성채.\n2. 인물 설정: 이안 - 수비대장\n3. 핵심 사건: 종탑 조사\n4. 시점(POV): 3인칭 제한\n5. 문체 가이드: 간결함\n6. 핵심 복선: 낡은 열쇠"
                                .to_string(),
                            is_reasoning: false,
                        })
                        .await;
                }
                Ok(crate::llm::LlmResponseMeta {
                    model: req.model,
                    finish_reason: "stop".to_string(),
                    usage: None,
                    elapsed_ms: 5,
                    reasoning_text: String::new(),
                })
            }

            async fn generate_json_raw(
                &self,
                _req: LlmRequest,
                _schema_name: &str,
                _json_schema: serde_json::Value,
            ) -> CoreResult<(String, crate::llm::LlmResponseMeta)> {
                unreachable!()
            }

            async fn health_check(&self) -> CoreResult<crate::llm::ProviderHealth> {
                unreachable!()
            }

            async fn list_models(&self) -> CoreResult<Vec<crate::llm::ModelInfo>> {
                unreachable!()
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let storage = ProjectStorage::new(tmp.path());
        let db = Database::connect_in_memory().await.unwrap();
        let prompts = PromptEngine::new();
        let events = crate::events::EventBus::default();

        let mut cfg = ProjectConfig::default_gemma4_31b("syn-recover", "시놉시스 복구");
        let mut stages = cfg.model_profile.resolved_stage_configs();
        stages.stage_2_synopsis.enable_thinking = true;
        cfg.model_profile.stage_configs = Some(stages);

        let project = create_project_workspace(&db, &storage, &cfg, "북부 성채", "한국어 소설")
            .await
            .unwrap();
        let mock = ThinkingExhaustionMock {
            calls: AtomicUsize::new(0),
        };
        let ctx = PipelineContext {
            db: &db,
            storage: &storage,
            provider: &mock,
            prompts: &prompts,
            events: &events,
        };

        let updated = generate_synopsis(&ctx, project.id, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(updated.current_stage, ProjectStage::SynopsisReview);
        assert!(updated.synopsis_text.contains("북부 성채"));
        assert_eq!(mock.calls.load(Ordering::SeqCst), 2);
    }
}
