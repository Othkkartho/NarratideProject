//! Stage 3: Arc-chunked episode treatment generation, beat subdivision, and YAML import.

use std::fmt::Write as _;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::config::{ModelProfile, SamplingPreset, MAX_CHAPTER_CHARS, MIN_CHAPTER_CHARS};
use crate::db::models::{
    Chapter, ChapterStatus, Character, NewChapter, NewChapterBeat, NewGenerationRun, Project,
    ProjectStage,
};
use crate::error::{CoreError, CoreResult};
use crate::events::PipelineEvent;
use crate::genre::format_glossary_for_prompt;
use crate::llm::{ChatMessage, LlmProviderExt, LlmRequest};
use crate::pipeline::{deserialize_null_vec, strip_markdown_formatting, PipelineContext};

/// Structured JSON batch returned by `treatment_arc.j2`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ArcTreatmentBatch {
    #[serde(default, deserialize_with = "deserialize_null_vec")]
    pub chapters: Vec<EpisodeTreatmentSpec>,
}

/// Episode-level treatment centered on core plot events and key dialogues.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct EpisodeTreatmentSpec {
    pub chapter_number: i64,
    pub title: String,
    #[serde(default, deserialize_with = "deserialize_null_vec")]
    pub core_events: Vec<String>,
    #[serde(default, deserialize_with = "deserialize_null_vec")]
    pub key_dialogues: Vec<String>,
    #[serde(default, deserialize_with = "deserialize_null_vec")]
    pub appearing_characters: Vec<String>,
    #[serde(default)]
    pub chapter_hook: String,
}

/// YAML import schema supporting optional custom beat sequences per episode.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TreatmentYamlFile {
    pub chapters: Vec<YamlEpisodeSpec>,
}

/// Single episode entry in an imported YAML treatment file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct YamlEpisodeSpec {
    pub chapter_number: i64,
    pub title: String,
    #[serde(default)]
    pub target_chars: Option<i64>,
    #[serde(default)]
    pub core_events: Vec<String>,
    #[serde(default)]
    pub key_dialogues: Vec<String>,
    #[serde(default)]
    pub appearing_characters: Vec<String>,
    #[serde(default)]
    pub chapter_hook: String,
    #[serde(default)]
    pub beats: Vec<YamlBeatSpec>,
}

/// Explicit beat specification inside a YAML episode entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct YamlBeatSpec {
    pub instruction: String,
    #[serde(default)]
    pub target_chars: Option<i64>,
    #[serde(default)]
    pub characters: Vec<String>,
}

/// Stage 3: Generates episode treatments in arc-sized chunks (`ModelProfile.treatment_batch_size`)
/// to prevent output truncation across 20~100 episode novels.
pub async fn generate_treatments(
    ctx: &PipelineContext<'_>,
    project_id: i64,
) -> CoreResult<Vec<Chapter>> {
    generate_treatments_cancellable(ctx, project_id, CancellationToken::new()).await
}

/// Cancellable variant of [`generate_treatments`] used by Desktop/Full-Auto pipelines.
pub async fn generate_treatments_cancellable(
    ctx: &PipelineContext<'_>,
    project_id: i64,
    cancel: CancellationToken,
) -> CoreResult<Vec<Chapter>> {
    let project = ctx.db.get_project(project_id).await?;
    if project.synopsis_text.trim().is_empty() {
        return Err(CoreError::InvalidState(
            "cannot generate treatments before synopsis is created".to_string(),
        ));
    }

    let profile: ModelProfile = serde_json::from_str(&project.model_profile_json)?;
    let characters = ctx.db.list_characters(project.id).await?;
    let plot_threads = ctx.db.list_active_plot_threads(project.id).await?;

    ctx.db
        .update_project_stage(project.id, ProjectStage::TreatmentGen)
        .await?;
    ctx.events.emit(PipelineEvent::StageStarted {
        project_id: project.id,
        stage: "treatment".to_string(),
        message: format!(
            "총 {}편 트리트먼트 생성 시작 (아크 배치 크기: {})",
            project.target_chapters, profile.treatment_batch_size
        ),
    });

    let batch_size = i64::from(profile.treatment_batch_size.max(1));
    let default_target_chars = (project.chapter_min_chars + project.chapter_max_chars) / 2;
    let mut prev_arc_summary: Option<String> = None;
    let mut prev_ep_treatment: Option<String> = None;
    let mut full_treatment_doc = String::new();
    let mut saved_chapters = Vec::new();

    let raw_glossary = ctx.storage.read_glossary();
    let glossary_terms = format_glossary_for_prompt(&raw_glossary, 60);

    let mut start = 1_i64;
    while start <= project.target_chapters {
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled(format!(
                "cancelled before treatment arc starting at chapter {start}"
            )));
        }
        let end = (start + batch_size - 1).min(project.target_chapters);

        let prompt = ctx.prompts.render(
            "treatment_arc.j2",
            json!({
                "system_prompt": project.system_prompt,
                "title": project.title,
                "genre": project.genre,
                "pov": project.pov,
                "style_guide": project.style_guide,
                "worldbuilding": project.worldbuilding,
                "synopsis_text": project.synopsis_text,
                "glossary_terms": glossary_terms,
                "characters": characters.iter().map(|c| json!({
                    "name": c.name,
                    "role": c.role,
                    "static_profile": c.static_profile,
                })).collect::<Vec<_>>(),
                "previous_arc_summary": prev_arc_summary,
                "previous_episode_treatment": prev_ep_treatment,
                "open_plot_threads": plot_threads.iter().map(|p| json!({
                    "title": p.title,
                    "description": p.description,
                })).collect::<Vec<_>>(),
                "start_chapter": start,
                "end_chapter": end,
                "default_target_chars": default_target_chars,
            }),
        )?;

        let req = LlmRequest {
            model: project.llm_model.clone(),
            messages: vec![
                ChatMessage::system(project.system_prompt.clone()),
                ChatMessage::user(prompt),
            ],
            sampling: SamplingPreset::outline(
                profile
                    .safe_output_tokens
                    .max(2048)
                    .min((project.context_limit as u32) / 2),
            ),
            num_ctx: Some(project.context_limit as u32),
            stop: Vec::new(),
        };

        let (batch, meta) = ctx
            .provider
            .generate_structured_cancellable::<ArcTreatmentBatch>(
                req,
                "ArcTreatmentBatch",
                cancel.clone(),
            )
            .await?;

        let _ = ctx
            .db
            .record_generation_run(&NewGenerationRun {
                project_id: project.id,
                chapter_id: None,
                beat_id: None,
                stage: format!("treatment_{start}_{end}"),
                model_name: meta.model,
                prompt_tokens: meta.usage.map_or(0, |u| i64::from(u.prompt_tokens)),
                completion_tokens: meta.usage.map_or(0, |u| i64::from(u.completion_tokens)),
                elapsed_ms: meta.elapsed_ms as i64,
                finish_reason: meta.finish_reason,
                aborted_repetition: false,
                error_message: String::new(),
            })
            .await;

        let expected_count = (end - start + 1) as usize;
        if batch.chapters.is_empty() {
            return Err(CoreError::LlmStream(format!(
                "empty treatment batch returned for chapters {start}..={end}"
            )));
        }

        let mut arc_lines = Vec::new();
        for (offset, mut spec) in batch.chapters.into_iter().take(expected_count).enumerate() {
            spec.chapter_number = start + offset as i64;
            let (chapter, rendered_txt) = persist_episode_treatment(
                ctx,
                &project,
                &profile,
                &characters,
                &spec,
                default_target_chars,
                &[],
            )
            .await?;

            arc_lines.push(format!(
                "{}편({}): {}",
                chapter.chapter_number,
                chapter.title,
                spec.core_events.join(" / ")
            ));
            prev_ep_treatment = Some(rendered_txt.clone());
            full_treatment_doc.push_str(&rendered_txt);
            full_treatment_doc.push_str("\n\n");
            saved_chapters.push(chapter);
        }

        prev_arc_summary = Some(arc_lines.join("\n"));
        start = end + 1;
    }

    ctx.storage.write_full_treatment(&full_treatment_doc)?;
    ctx.db
        .update_project_stage(project.id, ProjectStage::TreatmentReview)
        .await?;
    ctx.events.emit(PipelineEvent::StageCompleted {
        project_id: project.id,
        stage: "treatment".to_string(),
    });

    Ok(saved_chapters)
}

/// Imports episode treatments and optional custom beats from a YAML document.
pub async fn import_treatment_yaml(
    ctx: &PipelineContext<'_>,
    project_id: i64,
    yaml_content: &str,
) -> CoreResult<Vec<Chapter>> {
    let project = ctx.db.get_project(project_id).await?;
    let profile: ModelProfile = serde_json::from_str(&project.model_profile_json)?;
    let characters = ctx.db.list_characters(project.id).await?;

    let parsed: TreatmentYamlFile = serde_yaml::from_str(yaml_content)?;
    if parsed.chapters.is_empty() {
        return Err(CoreError::Validation(
            "YAML treatment file contains zero chapters".to_string(),
        ));
    }

    let default_target_chars = (project.chapter_min_chars + project.chapter_max_chars) / 2;
    let mut full_doc = String::new();
    let mut saved = Vec::with_capacity(parsed.chapters.len());

    for ep in parsed.chapters {
        if ep.chapter_number < 1 || ep.chapter_number > project.target_chapters {
            return Err(CoreError::Validation(format!(
                "YAML chapter_number {} is outside project range 1..={}",
                ep.chapter_number, project.target_chapters
            )));
        }
        let target_chars = ep.target_chars.unwrap_or(default_target_chars);
        if !(i64::from(MIN_CHAPTER_CHARS)..=i64::from(MAX_CHAPTER_CHARS)).contains(&target_chars) {
            return Err(CoreError::Validation(format!(
                "chapter {} target_chars ({target_chars}) must be between {MIN_CHAPTER_CHARS} and {MAX_CHAPTER_CHARS}",
                ep.chapter_number
            )));
        }

        let spec = EpisodeTreatmentSpec {
            chapter_number: ep.chapter_number,
            title: ep.title,
            core_events: ep.core_events,
            key_dialogues: ep.key_dialogues,
            appearing_characters: ep.appearing_characters,
            chapter_hook: ep.chapter_hook,
        };

        let (chapter, rendered) = persist_episode_treatment(
            ctx,
            &project,
            &profile,
            &characters,
            &spec,
            target_chars,
            &ep.beats,
        )
        .await?;
        full_doc.push_str(&rendered);
        full_doc.push_str("\n\n");
        saved.push(chapter);
    }

    ctx.storage.write_full_treatment(&full_doc)?;
    ctx.db
        .update_project_stage(project.id, ProjectStage::TreatmentReview)
        .await?;

    Ok(saved)
}

async fn persist_episode_treatment(
    ctx: &PipelineContext<'_>,
    project: &Project,
    profile: &ModelProfile,
    characters: &[Character],
    spec: &EpisodeTreatmentSpec,
    target_chars: i64,
    custom_beats: &[YamlBeatSpec],
) -> CoreResult<(Chapter, String)> {
    let rendered = format_episode_treatment_text(spec, target_chars);
    let treatment_hash = ctx
        .storage
        .write_episode_treatment(spec.chapter_number as u32, &rendered)?;

    let chapter = ctx
        .db
        .upsert_chapter(&NewChapter {
            project_id: project.id,
            chapter_number: spec.chapter_number,
            title: spec.title.clone(),
            treatment_text: rendered.clone(),
            treatment_hash,
            key_dialogues_json: serde_json::to_string(&spec.key_dialogues)?,
            target_chars,
            status: ChapterStatus::TreatmentReady,
        })
        .await?;

    let beats = if custom_beats.is_empty() {
        subdivide_events_into_beats(spec, target_chars, profile, characters)
    } else {
        build_custom_beats(custom_beats, target_chars, characters)
    };

    ctx.db.replace_chapter_beats(chapter.id, &beats).await?;
    Ok((chapter, rendered))
}

fn format_episode_treatment_text(spec: &EpisodeTreatmentSpec, target_chars: i64) -> String {
    let mut out = String::new();
    let title = strip_markdown_formatting(&spec.title);
    let _ = writeln!(
        &mut out,
        "[{}편] {} (목표 약 {}자)",
        spec.chapter_number, title, target_chars
    );
    if !spec.appearing_characters.is_empty() {
        let _ = writeln!(
            &mut out,
            "등장인물: {}",
            spec.appearing_characters.join(", ")
        );
    }
    let _ = writeln!(&mut out, "핵심 사건:");
    for (idx, ev) in spec.core_events.iter().enumerate() {
        let _ = writeln!(&mut out, "  {}. {}", idx + 1, strip_markdown_formatting(ev));
    }
    if !spec.key_dialogues.is_empty() {
        let _ = writeln!(&mut out, "핵심 대사:");
        for d in &spec.key_dialogues {
            let _ = writeln!(&mut out, "  - \"{}\"", strip_markdown_formatting(d));
        }
    }
    if !spec.chapter_hook.trim().is_empty() {
        let _ = writeln!(
            &mut out,
            "엔딩 훅: {}",
            strip_markdown_formatting(&spec.chapter_hook)
        );
    }
    out.trim_end().to_string()
}

fn subdivide_events_into_beats(
    spec: &EpisodeTreatmentSpec,
    target_chars: i64,
    profile: &ModelProfile,
    characters: &[Character],
) -> Vec<NewChapterBeat> {
    let beat_count = profile.recommended_beat_count(target_chars as u32) as usize;
    let char_ids = resolve_character_ids(&spec.appearing_characters, characters);
    let char_ids_json = serde_json::to_string(&char_ids).unwrap_or_else(|_| "[]".to_string());
    let per_beat_chars = (target_chars / beat_count as i64).max(300);

    let mut events = spec.core_events.clone();
    if !spec.chapter_hook.trim().is_empty() {
        events.push(format!("회차 엔딩 훅: {}", spec.chapter_hook));
    }
    if events.is_empty() {
        events.push(format!("{}편 본문 전개", spec.title));
    }

    let mut beats = Vec::with_capacity(beat_count);
    for i in 0..beat_count {
        let instruction = if events.len() >= beat_count {
            // Distribute events proportionally across beats.
            let start = (i * events.len()) / beat_count;
            let end = (((i + 1) * events.len()) / beat_count).max(start + 1);
            events[start..end].join(" / ")
        } else {
            // More beats than events: map each beat to an event slice with phase guidance.
            let ev_idx = (i * events.len()) / beat_count;
            let phase = match (i * 3) / beat_count {
                0 => "도입 및 분위기 묘사",
                1 => "핵심 갈등 및 대사 전개",
                _ => "여운과 장면 전환 마무리",
            };
            format!("{} ({phase})", events[ev_idx])
        };

        beats.push(NewChapterBeat {
            beat_order: (i + 1) as i64,
            instruction,
            character_ids_json: char_ids_json.clone(),
            target_chars: per_beat_chars,
        });
    }
    beats
}

fn build_custom_beats(
    custom: &[YamlBeatSpec],
    chapter_target_chars: i64,
    characters: &[Character],
) -> Vec<NewChapterBeat> {
    let count = custom.len().max(1) as i64;
    let fallback_chars = (chapter_target_chars / count).max(300);
    custom
        .iter()
        .enumerate()
        .map(|(i, b)| {
            let ids = resolve_character_ids(&b.characters, characters);
            NewChapterBeat {
                beat_order: (i + 1) as i64,
                instruction: b.instruction.clone(),
                character_ids_json: serde_json::to_string(&ids)
                    .unwrap_or_else(|_| "[]".to_string()),
                target_chars: b.target_chars.unwrap_or(fallback_chars),
            }
        })
        .collect()
}

fn resolve_character_ids(names: &[String], all_chars: &[Character]) -> Vec<i64> {
    let mut ids = Vec::new();
    for name in names {
        if let Some(found) = all_chars.iter().find(|c| c.name == *name) {
            if !ids.contains(&found.id) {
                ids.push(found.id);
            }
        }
    }
    ids
}
