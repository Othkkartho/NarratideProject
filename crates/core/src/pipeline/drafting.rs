//! Stage 4: Beat-by-beat chapter drafting, truncation recovery, length guard,
//! post-chapter extraction, and 5-chapter arc summaries.

use std::collections::HashSet;

use schemars::JsonSchema;
use serde::de::Deserializer;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::config::ModelProfile;
use crate::db::models::{
    BeatStatus, Chapter, ChapterStatus, DynamicCharacterState, NewArcSummary, NewGenerationRun,
    NewPlotThread, PlotThreadStatus, ProjectStage,
};
use crate::error::{CoreError, CoreResult};
use crate::events::PipelineEvent;
use crate::genre::format_glossary_for_prompt;
use crate::llm::watchdog::WatchdogConfig;
use crate::llm::{stream_with_watchdog, ChatMessage, LlmProviderExt, LlmRequest};
use crate::memory::budget::TokenEstimator;
use crate::memory::MemoryBuilder;
use crate::pipeline::{
    compute_ngram_jaccard, is_placeholder_text, is_sentence_incomplete, parse_plot_thread_values,
    strip_markdown_formatting, strip_markdown_prose, strip_overlap_prefix, tail_chars,
    PipelineContext,
};

const MAX_BEAT_ATTEMPTS: u32 = 3;
const MAX_TRUNCATION_CONTINUATIONS: u32 = 2;
const POST_BEAT_SIMILARITY_THRESHOLD: f64 = 0.25;

fn deserialize_string_or_null<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let val = Option::<Value>::deserialize(deserializer)?;
    Ok(match val {
        Some(Value::String(s)) => s,
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    })
}

fn deserialize_opt_string_or_placeholder<'de, D>(
    deserializer: D,
) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let val = Option::<Value>::deserialize(deserializer)?;
    Ok(match val {
        Some(Value::String(s)) => {
            let stripped = strip_markdown_formatting(&s);
            let t = stripped.trim();
            if is_placeholder_text(t) {
                None
            } else {
                Some(t.to_string())
            }
        }
        _ => None,
    })
}

fn deserialize_string_vec_or_null<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let val = Option::<Value>::deserialize(deserializer)?;
    let mut out = Vec::new();
    match val {
        Some(Value::Array(items)) => {
            for item in items {
                if let Some(s) = item.as_str() {
                    let stripped = strip_markdown_formatting(s);
                    let t = stripped.trim();
                    if !is_placeholder_text(t) {
                        out.push(t.to_string());
                    }
                }
            }
        }
        Some(Value::String(s)) => {
            let stripped = strip_markdown_formatting(&s);
            let t = stripped.trim();
            if !is_placeholder_text(t) {
                out.push(t.to_string());
            }
        }
        _ => {}
    }
    Ok(out)
}

fn deserialize_plot_thread_specs<'de, D>(
    deserializer: D,
) -> Result<Vec<NewPlotThreadSpec>, D::Error>
where
    D: Deserializer<'de>,
{
    let val = Option::<Value>::deserialize(deserializer)?;
    Ok(parse_plot_thread_values(val)
        .into_iter()
        .map(|(title, description)| NewPlotThreadSpec { title, description })
        .collect())
}

fn deserialize_character_deltas<'de, D>(
    deserializer: D,
) -> Result<Vec<CharacterStateDelta>, D::Error>
where
    D: Deserializer<'de>,
{
    let val = Option::<Value>::deserialize(deserializer)?;
    let mut out = Vec::new();
    let items = match val {
        Some(Value::Array(arr)) => arr,
        Some(obj @ Value::Object(_)) => vec![obj],
        _ => return Ok(out),
    };

    for item in items {
        if item.is_object() {
            if let Ok(delta) = serde_json::from_value::<CharacterStateDelta>(item) {
                if !is_placeholder_text(&delta.name) {
                    out.push(delta);
                }
            }
        }
    }
    Ok(out)
}

fn deserialize_resolved_titles<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let val = Option::<Value>::deserialize(deserializer)?;
    let mut out = Vec::new();
    let items = match val {
        Some(Value::Array(arr)) => arr,
        Some(other @ (Value::String(_) | Value::Object(_))) => vec![other],
        _ => return Ok(out),
    };

    for item in items {
        match item {
            Value::String(s) => {
                let stripped = strip_markdown_formatting(&s);
                let t = stripped.trim();
                if !is_placeholder_text(t) {
                    out.push(t.to_string());
                }
            }
            Value::Object(map) => {
                if let Some(t) = map
                    .get("title")
                    .or_else(|| map.get("name"))
                    .and_then(|v| v.as_str())
                {
                    let stripped = strip_markdown_formatting(t);
                    let trimmed = stripped.trim();
                    if !is_placeholder_text(trimmed) {
                        out.push(trimmed.to_string());
                    }
                }
            }
            _ => {}
        }
    }
    Ok(out)
}

/// Structured metadata extracted after completing a chapter (`post_extract.j2`).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PostChapterExtraction {
    #[serde(default, deserialize_with = "deserialize_string_or_null")]
    pub summary_detailed: String,
    #[serde(default, deserialize_with = "deserialize_string_or_null")]
    pub summary_brief: String,
    #[serde(default, deserialize_with = "deserialize_character_deltas")]
    pub character_updates: Vec<CharacterStateDelta>,
    #[serde(default, deserialize_with = "deserialize_plot_thread_specs")]
    pub new_plot_threads: Vec<NewPlotThreadSpec>,
    #[serde(default, deserialize_with = "deserialize_resolved_titles")]
    pub resolved_plot_threads: Vec<String>,
}

/// Dynamic state delta for an appearing character after a chapter finishes.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct CharacterStateDelta {
    #[serde(default, deserialize_with = "deserialize_string_or_null")]
    pub name: String,
    #[serde(default, deserialize_with = "deserialize_opt_string_or_placeholder")]
    pub location: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_string_or_placeholder")]
    pub condition: Option<String>,
    #[serde(default, deserialize_with = "deserialize_string_vec_or_null")]
    pub inventory_added: Vec<String>,
    #[serde(default, deserialize_with = "deserialize_string_vec_or_null")]
    pub inventory_removed: Vec<String>,
    #[serde(default, deserialize_with = "deserialize_opt_string_or_placeholder")]
    pub current_goal: Option<String>,
}

/// Newly introduced plot thread extracted from a completed chapter.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct NewPlotThreadSpec {
    pub title: String,
    #[serde(default, deserialize_with = "deserialize_string_or_null")]
    pub description: String,
}

/// Structured 5-chapter arc compression output (`arc_summary.j2`).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ArcSummaryOutput {
    #[serde(default, deserialize_with = "deserialize_string_or_null")]
    pub summary_text: String,
}

/// Stage 4: Drafts (or resumes) a single chapter beat-by-beat, writes `03_drafts/ep_NNN.txt`,
/// and runs post-chapter extraction + 5-chapter arc summarization.
pub async fn draft_chapter(
    ctx: &PipelineContext<'_>,
    project_id: i64,
    chapter_number: i64,
    cancel: CancellationToken,
) -> CoreResult<Chapter> {
    let _ = ctx.db.reset_stale_generating_beats(project_id).await?;
    let mut project = ctx.db.get_project(project_id).await?;
    let profile: ModelProfile = serde_json::from_str(&project.model_profile_json)?;
    let chapter = ctx.db.get_chapter(project_id, chapter_number).await?;
    let beats = ctx.db.list_chapter_beats(chapter.id).await?;
    if beats.is_empty() {
        return Err(CoreError::InvalidState(format!(
            "chapter {chapter_number} has no beats; run Stage 3 treatment first"
        )));
    }

    ctx.db
        .update_project_stage(project.id, ProjectStage::Drafting)
        .await?;
    ctx.db
        .update_chapter_status(chapter.id, ChapterStatus::Drafting)
        .await?;
    ctx.events.emit(PipelineEvent::StageStarted {
        project_id: project.id,
        stage: format!("draft_ep_{chapter_number}"),
        message: format!("{}편 ({}) 집필 시작", chapter_number, chapter.title),
    });

    let total_beats = beats.len();
    let mut completed_texts: Vec<String> = Vec::with_capacity(total_beats);

    for (idx, beat) in beats.iter().enumerate() {
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled(format!(
                "cancelled before chapter {chapter_number} beat {}",
                beat.beat_order
            )));
        }

        if beat.status == BeatStatus::Completed && !beat.generated_content.trim().is_empty() {
            completed_texts.push(beat.generated_content.clone());
            continue;
        }

        project = ctx.db.get_project(project_id).await?;
        let raw_glossary = ctx.storage.read_glossary();
        let glossary_terms = format_glossary_for_prompt(&raw_glossary, 50);
        let prev_tail = completed_texts.last().map(String::as_str).unwrap_or("");
        let next_preview = beats.get(idx + 1).map(|b| b.instruction.clone());

        ctx.db.mark_beat_generating(beat.id).await?;
        let assembled = MemoryBuilder::assemble_for_beat_with_glossary(
            ctx.db,
            &project,
            &profile,
            &chapter,
            beat,
            total_beats,
            prev_tail,
            next_preview.clone(),
            &glossary_terms,
        )
        .await?;

        let mut anti_rep_hint: Option<String> = None;
        let mut disable_thinking_on_retry = false;
        let mut accepted_prose = String::new();
        let mut accepted_finish_reason = String::from("stop");

        for attempt in 1..=MAX_BEAT_ATTEMPTS {
            let mut prompt_val = serde_json::to_value(&assembled)?;
            if let Some(obj) = prompt_val.as_object_mut() {
                obj.insert("anti_repetition_hint".to_string(), json!(anti_rep_hint));
            }
            let prompt = ctx.prompts.render("beat_draft.j2", prompt_val)?;
            let prompt_chars = TokenEstimator::count_chars(&prompt);

            let mut sampling =
                profile.sampling_for_stage4_prose(project.context_limit as u32, attempt > 1);
            if disable_thinking_on_retry {
                sampling.enable_thinking = false;
            }

            let req = LlmRequest {
                model: project.llm_model.clone(),
                messages: vec![
                    ChatMessage::system(project.system_prompt.clone()),
                    ChatMessage::user(prompt),
                ],
                sampling,
                num_ctx: Some(project.context_limit as u32),
                stop: Vec::new(),
            };

            let events = ctx.events;
            let ch_u32 = chapter_number as u32;
            let beat_u32 = beat.beat_order as u32;
            let out = match stream_with_watchdog(
                ctx.provider,
                req,
                WatchdogConfig::default(),
                cancel.clone(),
                |chunk| {
                    events.emit(PipelineEvent::StreamToken {
                        chapter_number: Some(ch_u32),
                        beat_order: Some(beat_u32),
                        delta: chunk.delta.clone(),
                        is_reasoning: chunk.is_reasoning,
                    });
                },
            )
            .await
            {
                Ok(res) => res,
                Err(err) => {
                    let _ = ctx.db.fail_beat(beat.id, "error").await;
                    return Err(err);
                }
            };

            let _ = ctx
                .db
                .record_generation_run(&NewGenerationRun {
                    project_id: project.id,
                    chapter_id: Some(chapter.id),
                    beat_id: Some(beat.id),
                    stage: "beat_draft".to_string(),
                    model_name: out.meta.model.clone(),
                    prompt_tokens: out.meta.usage.map_or(0, |u| i64::from(u.prompt_tokens)),
                    completion_tokens: out.meta.usage.map_or(0, |u| i64::from(u.completion_tokens)),
                    elapsed_ms: out.meta.elapsed_ms as i64,
                    finish_reason: out.meta.finish_reason.clone(),
                    aborted_repetition: out.repetition_aborted,
                    error_message: out.abort_reason.clone().unwrap_or_default(),
                })
                .await;

            if let Some(usage) = out.meta.usage {
                if usage.prompt_tokens > 0 {
                    let calibrated = TokenEstimator::calibrate_ratio(
                        project.ko_tokens_per_char,
                        prompt_chars,
                        usage.prompt_tokens,
                    );
                    let _ = ctx
                        .db
                        .update_project_ko_tokens_per_char(project.id, calibrated)
                        .await;
                }
            }

            if out.repetition_aborted {
                let reason = out
                    .abort_reason
                    .clone()
                    .unwrap_or_else(|| "streaming repetition watchdog triggered".to_string());
                ctx.events.emit(PipelineEvent::RepetitionWarning {
                    chapter_number: ch_u32,
                    beat_order: beat_u32,
                    reason: reason.clone(),
                    retry_attempt: attempt,
                });
                if attempt < MAX_BEAT_ATTEMPTS {
                    if reason.contains("reasoning") || out.prose.trim().is_empty() {
                        disable_thinking_on_retry = true;
                        anti_rep_hint = Some(format!(
                            "직전 생성의 내부 추론 단계에서 중단({reason})되어 본문이 완성되지 않았습니다. 내부 사고 과정(<think>)을 생략하고 곧바로 이 시퀀스의 한국어 소설 본문만 자연스럽게 작성하세요."
                        ));
                    } else {
                        anti_rep_hint = Some(format!(
                            "직전 생성에서 반복 루프({reason})가 감지되어 중단되었습니다. 같은 문장이나 구절을 되풀이하지 말고 새로운 사건 전개로 서술하세요."
                        ));
                    }
                    continue;
                }
            }

            let mut prose = out.prose.trim().to_string();
            let mut finish_reason = out.meta.finish_reason.clone();

            if prose.is_empty() && attempt < MAX_BEAT_ATTEMPTS {
                disable_thinking_on_retry = true;
                let reason = format!(
                    "empty prose returned (finish_reason={}, reasoning_chars={})",
                    finish_reason,
                    out.reasoning.chars().count()
                );
                ctx.events.emit(PipelineEvent::RepetitionWarning {
                    chapter_number: ch_u32,
                    beat_order: beat_u32,
                    reason,
                    retry_attempt: attempt,
                });
                anti_rep_hint = Some(
                    "직전 생성에서 본문이 비어 있었습니다. 내부 사고 과정(<think>)을 생략하고 곧바로 이 시퀀스의 한국어 소설 본문만 작성하세요."
                        .to_string(),
                );
                continue;
            }

            // 1. Anti-truncation seamless continuation loop (up to 2 attempts).
            let mut trunc_retries = 0_u32;
            while !out.repetition_aborted
                && trunc_retries < MAX_TRUNCATION_CONTINUATIONS
                && (finish_reason == "length" || is_sentence_incomplete(&prose))
            {
                trunc_retries += 1;
                ctx.events.emit(PipelineEvent::ContinuationTriggered {
                    chapter_number: ch_u32,
                    beat_order: beat_u32,
                    reason: "finish_reason_length".to_string(),
                });

                let cont_prompt = ctx.prompts.render(
                    "beat_continue.j2",
                    json!({
                        "system_prompt": project.system_prompt,
                        "genre": project.genre,
                        "chapter_number": chapter_number,
                        "beat_order": beat.beat_order,
                        "current_beat_instruction": beat.instruction,
                        "next_beat_preview": next_preview,
                        "tail_excerpt": tail_chars(&prose, 550),
                        "mode": "truncation",
                        "current_chars": TokenEstimator::count_chars(&prose),
                        "target_chars": beat.target_chars,
                        "needed_chars": 250,
                    }),
                )?;

                let mut cont_sampling =
                    profile.sampling_for_stage4_prose(project.context_limit as u32, false);
                if disable_thinking_on_retry {
                    cont_sampling.enable_thinking = false;
                }

                let cont_req = LlmRequest {
                    model: project.llm_model.clone(),
                    messages: vec![
                        ChatMessage::system(project.system_prompt.clone()),
                        ChatMessage::user(cont_prompt),
                    ],
                    sampling: cont_sampling,
                    num_ctx: Some(project.context_limit as u32),
                    stop: Vec::new(),
                };

                let cont = stream_with_watchdog(
                    ctx.provider,
                    cont_req,
                    WatchdogConfig::default(),
                    cancel.clone(),
                    |chunk| {
                        events.emit(PipelineEvent::StreamToken {
                            chapter_number: Some(ch_u32),
                            beat_order: Some(beat_u32),
                            delta: chunk.delta.clone(),
                            is_reasoning: chunk.is_reasoning,
                        });
                    },
                )
                .await?;

                let stitched = strip_overlap_prefix(&prose, cont.prose.trim());
                if stitched.trim().is_empty() {
                    break;
                }
                append_clean_continuation(&mut prose, stitched);
                finish_reason = cont.meta.finish_reason;
                if cont.repetition_aborted {
                    break;
                }
            }

            // 2. Length Guard: if natural finish is < 70% of target_chars, run 1 expansion pass.
            let current_chars = TokenEstimator::count_chars(&prose);
            let min_threshold = (beat.target_chars.max(0) as usize * 70) / 100;
            if !out.repetition_aborted && current_chars < min_threshold {
                let needed = (beat.target_chars as usize).saturating_sub(current_chars);
                ctx.events.emit(PipelineEvent::ContinuationTriggered {
                    chapter_number: ch_u32,
                    beat_order: beat_u32,
                    reason: "length_guard_under_70pct".to_string(),
                });

                let exp_prompt = ctx.prompts.render(
                    "beat_continue.j2",
                    json!({
                        "system_prompt": project.system_prompt,
                        "genre": project.genre,
                        "chapter_number": chapter_number,
                        "beat_order": beat.beat_order,
                        "current_beat_instruction": beat.instruction,
                        "next_beat_preview": next_preview,
                        "tail_excerpt": tail_chars(&prose, 550),
                        "mode": "expand",
                        "current_chars": current_chars,
                        "target_chars": beat.target_chars,
                        "needed_chars": needed.max(200),
                    }),
                )?;

                let mut exp_sampling =
                    profile.sampling_for_stage4_prose(project.context_limit as u32, false);
                if disable_thinking_on_retry {
                    exp_sampling.enable_thinking = false;
                }

                let exp_req = LlmRequest {
                    model: project.llm_model.clone(),
                    messages: vec![
                        ChatMessage::system(project.system_prompt.clone()),
                        ChatMessage::user(exp_prompt),
                    ],
                    sampling: exp_sampling,
                    num_ctx: Some(project.context_limit as u32),
                    stop: Vec::new(),
                };

                let exp = stream_with_watchdog(
                    ctx.provider,
                    exp_req,
                    WatchdogConfig::default(),
                    cancel.clone(),
                    |chunk| {
                        events.emit(PipelineEvent::StreamToken {
                            chapter_number: Some(ch_u32),
                            beat_order: Some(beat_u32),
                            delta: chunk.delta.clone(),
                            is_reasoning: chunk.is_reasoning,
                        });
                    },
                )
                .await?;

                if !exp.repetition_aborted {
                    let stitched = strip_overlap_prefix(&prose, exp.prose.trim());
                    if TokenEstimator::count_chars(stitched) >= 80
                        && compute_ngram_jaccard(&prose, stitched, 5)
                            < POST_BEAT_SIMILARITY_THRESHOLD
                    {
                        append_clean_continuation(&mut prose, stitched);
                    }
                }
            }

            // 3. Post-beat deterministic similarity gate against prior beats in the same chapter.
            let max_sim = completed_texts
                .iter()
                .map(|prev| compute_ngram_jaccard(prev, &prose, 5))
                .fold(0.0_f64, f64::max);

            if max_sim >= POST_BEAT_SIMILARITY_THRESHOLD && attempt < MAX_BEAT_ATTEMPTS {
                let reason = format!(
                    "5-gram Jaccard similarity {max_sim:.2} exceeded {POST_BEAT_SIMILARITY_THRESHOLD:.2}"
                );
                ctx.events.emit(PipelineEvent::RepetitionWarning {
                    chapter_number: ch_u32,
                    beat_order: beat_u32,
                    reason: reason.clone(),
                    retry_attempt: attempt,
                });
                anti_rep_hint = Some(format!(
                    "이전 시퀀스 본문과 문장 유사도가 너무 높습니다({reason}). 앞선 시퀀스에서 이미 쓴 묘사를 반복하지 말고 다음 순간부터 진행하세요."
                ));
                continue;
            }

            accepted_prose = prose;
            accepted_finish_reason = finish_reason;
            break;
        }

        accepted_prose = strip_markdown_prose(&accepted_prose);
        if accepted_prose.trim().is_empty() {
            ctx.db.fail_beat(beat.id, &accepted_finish_reason).await?;
            return Err(CoreError::LlmStream(format!(
                "beat {} of chapter {} produced empty prose after {MAX_BEAT_ATTEMPTS} attempts",
                beat.beat_order, chapter_number
            )));
        }

        let char_count = TokenEstimator::count_chars(&accepted_prose) as i64;
        ctx.db
            .complete_beat(
                beat.id,
                &accepted_prose,
                char_count,
                &accepted_finish_reason,
            )
            .await?;

        ctx.events.emit(PipelineEvent::BeatCompleted {
            chapter_number: chapter_number as u32,
            beat_order: beat.beat_order as u32,
            char_count: char_count as usize,
            target_chars: beat.target_chars as usize,
        });

        completed_texts.push(accepted_prose);
    }

    let draft_content = strip_markdown_prose(&completed_texts.join("\n\n"));
    let draft_chars = TokenEstimator::count_chars(&draft_content) as i64;
    let ending_tail = tail_chars(&draft_content, 700);

    let draft_path = ctx
        .storage
        .write_draft(chapter_number as u32, &draft_content)?;
    ctx.db
        .save_chapter_draft(
            chapter.id,
            &draft_content,
            draft_chars,
            &ending_tail,
            ChapterStatus::DraftReview,
        )
        .await?;

    ctx.events.emit(PipelineEvent::ChapterMerged {
        chapter_number: chapter_number as u32,
        total_chars: draft_chars as usize,
        file_path: draft_path.display().to_string(),
    });

    if let Err(err) =
        extract_post_chapter_cancellable(ctx, project_id, chapter_number, cancel.clone()).await
    {
        if matches!(err, CoreError::Cancelled(_)) {
            return Err(err);
        }
        tracing::warn!(
            chapter_number,
            error = %err,
            "post-chapter structured extraction failed; saving deterministic fallback summary"
        );
        ctx.events.emit(PipelineEvent::Error {
            stage: format!("post_extract_ep_{chapter_number}"),
            recoverable: true,
            message: format!(
                "{chapter_number}편 사후 요약 추출 실패(폴백 요약 저장 후 계속 진행): {err}"
            ),
        });
        let (detailed, brief) = fallback_chapter_summaries(&draft_content);
        let _ = ctx
            .db
            .save_chapter_summaries(chapter.id, &detailed, &brief)
            .await;
    }

    if chapter_number % 5 == 0 {
        if let Err(err) =
            generate_arc_summary_cancellable(ctx, project_id, chapter_number, cancel.clone()).await
        {
            if matches!(err, CoreError::Cancelled(_)) {
                return Err(err);
            }
            tracing::warn!(
                chapter_number,
                error = %err,
                "5-chapter arc summary generation failed; saving deterministic fallback arc summary"
            );
            ctx.events.emit(PipelineEvent::Error {
                stage: format!("arc_summary_ep_{chapter_number}"),
                recoverable: true,
                message: format!(
                    "{chapter_number}편 아크 요약 실패(폴백 요약 저장 후 계속 진행): {err}"
                ),
            });
            let _ = save_fallback_arc_summary(ctx, project_id, chapter_number).await;
        }
    }

    ctx.events.emit(PipelineEvent::StageCompleted {
        project_id,
        stage: format!("draft_ep_{chapter_number}"),
    });

    ctx.db.get_chapter(project_id, chapter_number).await
}

/// Sequentially drafts all chapters whose status has not yet reached `DraftReview` or beyond.
pub async fn draft_all_remaining(
    ctx: &PipelineContext<'_>,
    project_id: i64,
    cancel: CancellationToken,
) -> CoreResult<Vec<Chapter>> {
    let chapters = ctx.db.list_chapters(project_id).await?;
    if chapters.is_empty() {
        return Err(CoreError::InvalidState(
            "no chapters found; run Stage 3 treatment first".to_string(),
        ));
    }

    let mut drafted = Vec::new();
    for ch in chapters {
        if matches!(
            ch.status,
            ChapterStatus::Pending | ChapterStatus::TreatmentReady | ChapterStatus::Drafting
        ) {
            let done = draft_chapter(ctx, project_id, ch.chapter_number, cancel.clone()).await?;
            drafted.push(done);
        }
    }
    Ok(drafted)
}

/// Extracts summaries, dynamic character updates, and plot thread updates after a chapter is drafted.
pub async fn extract_post_chapter(
    ctx: &PipelineContext<'_>,
    project_id: i64,
    chapter_number: i64,
) -> CoreResult<()> {
    extract_post_chapter_cancellable(ctx, project_id, chapter_number, CancellationToken::new())
        .await
}

/// Cancellable variant of [`extract_post_chapter`].
pub async fn extract_post_chapter_cancellable(
    ctx: &PipelineContext<'_>,
    project_id: i64,
    chapter_number: i64,
    cancel: CancellationToken,
) -> CoreResult<()> {
    let project = ctx.db.get_project(project_id).await?;
    let profile: ModelProfile = serde_json::from_str(&project.model_profile_json)?;
    let chapter = ctx.db.get_chapter(project_id, chapter_number).await?;
    let characters = ctx.db.list_characters(project_id).await?;
    let active_threads = ctx.db.list_active_plot_threads(project_id).await?;

    let prompt = ctx.prompts.render(
        "post_extract.j2",
        json!({
            "chapter_number": chapter.chapter_number,
            "chapter_title": chapter.title,
            "chapter_text": chapter.draft_content,
            "existing_characters": characters.iter().map(|c| json!({
                "name": c.name,
                "role": c.role,
                "dynamic_state_json": c.dynamic_state_json,
            })).collect::<Vec<_>>(),
            "active_plot_threads": active_threads.iter().map(|p| json!({
                "title": p.title,
                "description": p.description,
            })).collect::<Vec<_>>(),
        }),
    )?;

    let req = LlmRequest {
        model: project.llm_model.clone(),
        messages: vec![
            ChatMessage::system(
                "당신은 한국어 소설 회차 원고에서 요약, 인물 상태, 복선 변동을 JSON으로 추출하는 분석기입니다.",
            ),
            ChatMessage::user(prompt),
        ],
        sampling: profile.sampling_for_stage4_extract(project.context_limit as u32),
        num_ctx: Some(project.context_limit as u32),
        stop: Vec::new(),
    };

    let (extracted, _) = ctx
        .provider
        .generate_structured_cancellable::<PostChapterExtraction>(
            req,
            "PostChapterExtraction",
            cancel,
        )
        .await?;

    let (fallback_detailed, fallback_brief) = fallback_chapter_summaries(&chapter.draft_content);
    let summary_detailed = {
        let cleaned = strip_markdown_formatting(&extracted.summary_detailed);
        if is_placeholder_text(&cleaned) {
            fallback_detailed
        } else {
            cleaned
        }
    };
    let summary_brief = {
        let cleaned = strip_markdown_formatting(&extracted.summary_brief);
        if is_placeholder_text(&cleaned) {
            fallback_brief
        } else {
            cleaned
        }
    };

    ctx.db
        .save_chapter_summaries(chapter.id, &summary_detailed, &summary_brief)
        .await?;

    for delta in extracted.character_updates {
        if let Some(ch_row) = characters.iter().find(|c| c.name == delta.name) {
            let mut state: DynamicCharacterState =
                serde_json::from_str(&ch_row.dynamic_state_json).unwrap_or_default();
            if let Some(loc) = delta.location {
                if !loc.trim().is_empty() {
                    state.location = loc;
                }
            }
            if let Some(cond) = delta.condition {
                if !cond.trim().is_empty() {
                    state.condition = cond;
                }
            }
            for item in delta.inventory_added {
                if !item.trim().is_empty() && !state.inventory.contains(&item) {
                    state.inventory.push(item);
                }
            }
            if !delta.inventory_removed.is_empty() {
                state
                    .inventory
                    .retain(|item| !delta.inventory_removed.contains(item));
            }
            if let Some(goal) = delta.current_goal {
                if !goal.trim().is_empty() {
                    state.current_goal = goal;
                }
            }
            let updated_json = serde_json::to_string(&state)?;
            ctx.db
                .update_character_dynamic_state(ch_row.id, &updated_json, chapter_number)
                .await?;
        }
    }

    let all_threads = ctx.db.list_all_plot_threads(project_id).await?;
    let mut seen_titles: HashSet<String> = all_threads.iter().map(|t| t.title.clone()).collect();
    for new_t in extracted.new_plot_threads {
        let clean_title = strip_markdown_formatting(&new_t.title).trim().to_string();
        let clean_desc = strip_markdown_formatting(&new_t.description)
            .trim()
            .to_string();
        if !is_placeholder_text(&clean_title) && seen_titles.insert(clean_title.clone()) {
            ctx.db
                .create_plot_thread(&NewPlotThread {
                    project_id,
                    title: clean_title,
                    description: clean_desc,
                    introduced_chapter: chapter_number,
                    status: PlotThreadStatus::Open,
                })
                .await?;
        }
    }

    for resolved_title in extracted.resolved_plot_threads {
        let resolved_clean = strip_markdown_formatting(&resolved_title)
            .trim()
            .to_string();
        if is_placeholder_text(&resolved_clean) {
            continue;
        }
        if let Some(found) = all_threads
            .iter()
            .find(|t| t.title == resolved_clean || t.description == resolved_clean)
        {
            ctx.db
                .update_plot_thread_status(
                    found.id,
                    PlotThreadStatus::Resolved,
                    Some(chapter_number),
                )
                .await?;
        }
    }

    Ok(())
}

/// Compresses chapters `end_chapter - 4 ..= end_chapter` into a single `arc_summaries` entry.
pub async fn generate_arc_summary(
    ctx: &PipelineContext<'_>,
    project_id: i64,
    end_chapter: i64,
) -> CoreResult<()> {
    generate_arc_summary_cancellable(ctx, project_id, end_chapter, CancellationToken::new()).await
}

/// Cancellable variant of [`generate_arc_summary`].
pub async fn generate_arc_summary_cancellable(
    ctx: &PipelineContext<'_>,
    project_id: i64,
    end_chapter: i64,
    cancel: CancellationToken,
) -> CoreResult<()> {
    let start_chapter = (end_chapter - 4).max(1);
    let arc_index = ((end_chapter - 1) / 5) + 1;
    let project = ctx.db.get_project(project_id).await?;
    let profile: ModelProfile = serde_json::from_str(&project.model_profile_json)?;

    let chapters: Vec<_> = ctx
        .db
        .list_chapters(project_id)
        .await?
        .into_iter()
        .filter(|c| c.chapter_number >= start_chapter && c.chapter_number <= end_chapter)
        .collect();

    if chapters.is_empty() {
        return Ok(());
    }

    let prompt = ctx.prompts.render(
        "arc_summary.j2",
        json!({
            "genre": project.genre,
            "start_chapter": start_chapter,
            "end_chapter": end_chapter,
            "arc_index": arc_index,
            "chapters": chapters.iter().map(|c| json!({
                "chapter_number": c.chapter_number,
                "title": c.title,
                "summary_detailed": if c.summary_detailed.is_empty() { &c.summary_brief } else { &c.summary_detailed },
            })).collect::<Vec<_>>(),
        }),
    )?;

    let req = LlmRequest {
        model: project.llm_model.clone(),
        messages: vec![
            ChatMessage::system(
                "당신은 한국어 장편 소설의 5화 단위 서사를 압축 요약하는 편집자입니다.",
            ),
            ChatMessage::user(prompt),
        ],
        sampling: profile.sampling_for_stage4_extract(project.context_limit as u32),
        num_ctx: Some(project.context_limit as u32),
        stop: Vec::new(),
    };

    let (arc_out, _) = ctx
        .provider
        .generate_structured_cancellable::<ArcSummaryOutput>(req, "ArcSummaryOutput", cancel)
        .await?;

    let summary_text = strip_markdown_formatting(&arc_out.summary_text);
    ctx.db
        .upsert_arc_summary(&NewArcSummary {
            project_id,
            arc_index,
            start_chapter,
            end_chapter,
            summary_text,
        })
        .await?;

    Ok(())
}

fn fallback_chapter_summaries(draft_content: &str) -> (String, String) {
    let cleaned = strip_markdown_prose(draft_content);
    let detailed: String = cleaned.chars().take(500).collect();
    let brief: String = cleaned.chars().take(180).collect();
    (detailed, brief)
}

async fn save_fallback_arc_summary(
    ctx: &PipelineContext<'_>,
    project_id: i64,
    end_chapter: i64,
) -> CoreResult<()> {
    let start_chapter = (end_chapter - 4).max(1);
    let arc_index = ((end_chapter - 1) / 5) + 1;
    let chapters: Vec<_> = ctx
        .db
        .list_chapters(project_id)
        .await?
        .into_iter()
        .filter(|c| c.chapter_number >= start_chapter && c.chapter_number <= end_chapter)
        .collect();
    if chapters.is_empty() {
        return Ok(());
    }
    let summary_text = chapters
        .iter()
        .map(|c| {
            let body = if !c.summary_brief.trim().is_empty() {
                c.summary_brief.trim().to_string()
            } else {
                c.draft_content.chars().take(120).collect()
            };
            format!("{}화({}): {}", c.chapter_number, c.title, body)
        })
        .collect::<Vec<_>>()
        .join(" / ");
    ctx.db
        .upsert_arc_summary(&NewArcSummary {
            project_id,
            arc_index,
            start_chapter,
            end_chapter,
            summary_text: strip_markdown_formatting(&summary_text),
        })
        .await?;
    Ok(())
}

fn append_clean_continuation(prose: &mut String, stitched: &str) {
    let needs_space = prose
        .chars()
        .next_back()
        .is_some_and(|c| matches!(c, '.' | '!' | '?' | '…' | '"' | '”' | '’'))
        && stitched.chars().next().is_some_and(|c| !c.is_whitespace());

    if needs_space {
        prose.push(' ');
    }
    prose.push_str(stitched);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn post_chapter_extraction_tolerates_placeholder_strings_and_mixed_plot_threads() {
        let _schema = schemars::schema_for!(PostChapterExtraction);

        let raw = serde_json::json!({
            "summary_detailed": "## 상세 요약\n**이안**이 단서를 찾았다.",
            "summary_brief": "이안이 단서를 찾았다.",
            "character_updates": [
                "없음",
                "~",
                {
                    "name": "이안",
                    "location": "~",
                    "condition": "양호",
                    "inventory_added": null,
                    "inventory_removed": [],
                    "current_goal": "종탑 조사"
                }
            ],
            "new_plot_threads": [
                "~",
                "붉은 열쇠: 봉인을 여는 단서",
                { "title": "종탑의 비밀" }
            ],
            "resolved_plot_threads": [
                "~",
                { "title": "실종 사건" }
            ]
        })
        .to_string();

        let parsed: PostChapterExtraction = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed.character_updates.len(), 1);
        assert_eq!(parsed.character_updates[0].name, "이안");
        assert_eq!(parsed.character_updates[0].location, None);
        assert_eq!(
            parsed.character_updates[0].condition.as_deref(),
            Some("양호")
        );
        assert_eq!(parsed.new_plot_threads.len(), 2);
        assert_eq!(parsed.new_plot_threads[0].title, "붉은 열쇠");
        assert_eq!(parsed.new_plot_threads[0].description, "봉인을 여는 단서");
        assert_eq!(parsed.new_plot_threads[1].title, "종탑의 비밀");
        assert_eq!(parsed.new_plot_threads[1].description, "종탑의 비밀");
        assert_eq!(parsed.resolved_plot_threads, vec!["실종 사건".to_string()]);
    }

    #[test]
    fn post_chapter_extraction_converts_korean_sentence_plot_threads_cleanly() {
        let sentence = "분노와 배신감으로 변하는 서희의 심리적 변화가 가져올 향후 행동 양식";
        let md_sentence = "**서희의 변화**로 변하는 서희의 심리적 변화가 가져올 향후 행동 양식";

        let raw = serde_json::json!({
            "summary_detailed": "서희가 진실을 알게 된 뒤 감정이 급격히 냉각되었다.",
            "summary_brief": "서희의 태도가 급변했다.",
            "character_updates": [],
            "new_plot_threads": [sentence, md_sentence],
            "resolved_plot_threads": []
        })
        .to_string();

        let parsed: PostChapterExtraction = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed.new_plot_threads.len(), 2);

        let first = &parsed.new_plot_threads[0];
        assert_eq!(first.description, sentence);
        assert!(first.title.ends_with('…'));
        assert!(!first.title.contains("**"));
        // Verify word-boundary truncation did not slice a word mid-syllable inside 32 chars.
        let prefix = first.title.trim_end_matches('…');
        assert!(sentence.starts_with(prefix));
        assert!(sentence[prefix.len()..].starts_with(' '));

        let second = &parsed.new_plot_threads[1];
        assert_eq!(
            second.description,
            "서희의 변화로 변하는 서희의 심리적 변화가 가져올 향후 행동 양식"
        );
        assert!(!second.title.contains('*'));
        assert!(!second.description.contains('*'));
    }

    #[tokio::test]
    async fn extract_post_chapter_persists_string_valued_plot_threads() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use async_trait::async_trait;
        use tokio::sync::mpsc;

        use crate::config::ProjectConfig;
        use crate::db::models::NewChapter;
        use crate::db::Database;
        use crate::events::EventBus;
        use crate::llm::{LlmProvider, LlmResponseMeta, ModelInfo, ProviderHealth, StreamChunk};
        use crate::pipeline::synopsis::create_project_workspace;
        use crate::prompt::PromptEngine;
        use crate::storage::ProjectStorage;

        struct MockExtractLlm {
            calls: AtomicUsize,
        }

        #[async_trait]
        impl LlmProvider for MockExtractLlm {
            async fn generate_stream(
                &self,
                _req: LlmRequest,
                _tx: mpsc::Sender<StreamChunk>,
                _cancel: CancellationToken,
            ) -> CoreResult<LlmResponseMeta> {
                unreachable!()
            }

            async fn generate_json_raw(
                &self,
                _req: LlmRequest,
                _schema_name: &str,
                _json_schema: serde_json::Value,
            ) -> CoreResult<(String, LlmResponseMeta)> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                let payload = serde_json::json!({
                    "summary_detailed": "서희가 배신의 정황을 포착하고 냉혹하게 결심했다.",
                    "summary_brief": "서희의 심리적 변화가 시작되었다.",
                    "character_updates": [],
                    "new_plot_threads": [
                        "냉혹하게 변하는 서희의 심리적 변화가 가져올 향후 행동 양식"
                    ],
                    "resolved_plot_threads": []
                })
                .to_string();
                Ok((
                    payload,
                    LlmResponseMeta {
                        model: "mock-gemma".to_string(),
                        finish_reason: "stop".to_string(),
                        usage: None,
                        elapsed_ms: 10,
                        reasoning_text: String::new(),
                    },
                ))
            }

            async fn health_check(&self) -> CoreResult<ProviderHealth> {
                unreachable!()
            }

            async fn list_models(&self) -> CoreResult<Vec<ModelInfo>> {
                unreachable!()
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let storage = ProjectStorage::new(tmp.path());
        let db = Database::connect_in_memory().await.unwrap();
        let cfg = ProjectConfig::default_gemma4_31b("seohee-test", "서희의 서사");
        let project = create_project_workspace(&db, &storage, &cfg, "서희의 복수", "한국어 소설")
            .await
            .unwrap();

        let ch = db
            .upsert_chapter(&NewChapter {
                project_id: project.id,
                chapter_number: 1,
                title: "1화. 균열".to_string(),
                treatment_text: "서희가 진실을 접한다.".to_string(),
                treatment_hash: "hash-ep1".to_string(),
                key_dialogues_json: "[]".to_string(),
                target_chars: 3000,
                status: ChapterStatus::Drafting,
            })
            .await
            .unwrap();
        db.save_chapter_draft(
            ch.id,
            "서희는 창밖의 빗소리를 들으며 조용히 주먹을 쥐었다.",
            28,
            "조용히 주먹을 쥐었다.",
            ChapterStatus::DraftReview,
        )
        .await
        .unwrap();

        let provider = MockExtractLlm {
            calls: AtomicUsize::new(0),
        };
        let prompts = PromptEngine::new();
        let events = EventBus::new(16);
        let ctx = PipelineContext {
            db: &db,
            storage: &storage,
            provider: &provider,
            prompts: &prompts,
            events: &events,
        };

        extract_post_chapter_cancellable(&ctx, project.id, 1, CancellationToken::new())
            .await
            .unwrap();

        assert_eq!(provider.calls.load(Ordering::SeqCst), 1);

        let threads = db.list_all_plot_threads(project.id).await.unwrap();
        assert_eq!(threads.len(), 1);
        assert_eq!(
            threads[0].description,
            "냉혹하게 변하는 서희의 심리적 변화가 가져올 향후 행동 양식"
        );
        assert!(threads[0].title.ends_with('…'));
    }

    #[tokio::test]
    async fn draft_chapter_disables_thinking_and_recovers_after_reasoning_abort() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Mutex;

        use async_trait::async_trait;
        use tokio::sync::mpsc;

        use crate::config::ProjectConfig;
        use crate::db::models::{NewChapter, NewChapterBeat};
        use crate::db::Database;
        use crate::events::EventBus;
        use crate::llm::{LlmProvider, LlmResponseMeta, ModelInfo, ProviderHealth, StreamChunk};
        use crate::pipeline::synopsis::create_project_workspace;
        use crate::prompt::PromptEngine;
        use crate::storage::ProjectStorage;

        struct MockRecoveryLlm {
            stream_calls: AtomicUsize,
            thinking_flags: Mutex<Vec<bool>>,
        }

        #[async_trait]
        impl LlmProvider for MockRecoveryLlm {
            async fn generate_stream(
                &self,
                req: LlmRequest,
                tx: mpsc::Sender<StreamChunk>,
                cancel: CancellationToken,
            ) -> CoreResult<LlmResponseMeta> {
                let idx = self.stream_calls.fetch_add(1, Ordering::SeqCst);
                self.thinking_flags
                    .lock()
                    .unwrap()
                    .push(req.sampling.enable_thinking);

                if idx == 0 {
                    for _ in 0..100 {
                        if cancel.is_cancelled() {
                            break;
                        }
                        if tx
                            .send(StreamChunk {
                                delta: "반복되는 내부 추론 문장입니다. ".to_string(),
                                is_reasoning: true,
                            })
                            .await
                            .is_err()
                        {
                            break;
                        }
                        tokio::task::yield_now().await;
                    }
                    return Ok(LlmResponseMeta {
                        model: "mock-thinking".to_string(),
                        finish_reason: "stop".to_string(),
                        usage: None,
                        elapsed_ms: 5,
                        reasoning_text: String::new(),
                    });
                }

                let prose = concat!(
                    "비행기에서 내린 지 두 시간도 채 지나지 않았지만 유나의 검은 정장은 여전히 흐트러짐 없이 단정했다. ",
                    "공항 청사를 빠져나오자 습한 밤공기가 목덜미를 감쌌고, 젖은 아스팔트 위로 네온사인의 붉은 빛이 길게 번졌다. ",
                    "유나는 코트 주머니에서 차가운 열쇠를 만지작거리며 대기 중이던 검은 세단의 뒷문을 열었다."
                );
                let _ = tx
                    .send(StreamChunk {
                        delta: prose.to_string(),
                        is_reasoning: false,
                    })
                    .await;

                Ok(LlmResponseMeta {
                    model: "mock-thinking".to_string(),
                    finish_reason: "stop".to_string(),
                    usage: None,
                    elapsed_ms: 12,
                    reasoning_text: String::new(),
                })
            }

            async fn generate_json_raw(
                &self,
                _req: LlmRequest,
                _schema_name: &str,
                _json_schema: serde_json::Value,
            ) -> CoreResult<(String, LlmResponseMeta)> {
                let payload = serde_json::json!({
                    "summary_detailed": "유나가 공항에 도착해 대기 중이던 세단에 올라탔다.",
                    "summary_brief": "유나가 도시에 도착했다.",
                    "character_updates": [],
                    "new_plot_threads": [],
                    "resolved_plot_threads": []
                })
                .to_string();
                Ok((
                    payload,
                    LlmResponseMeta {
                        model: "mock-thinking".to_string(),
                        finish_reason: "stop".to_string(),
                        usage: None,
                        elapsed_ms: 5,
                        reasoning_text: String::new(),
                    },
                ))
            }

            async fn health_check(&self) -> CoreResult<ProviderHealth> {
                unreachable!()
            }

            async fn list_models(&self) -> CoreResult<Vec<ModelInfo>> {
                unreachable!()
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let storage = ProjectStorage::new(tmp.path());
        let db = Database::connect_in_memory().await.unwrap();
        let mut cfg =
            ProjectConfig::default_gemma4_31b("stage4-recover-test", "Stage 4 복구 테스트");
        let mut stages = cfg.model_profile.resolved_stage_configs();
        stages.stage_4_drafting.enable_thinking = true;
        cfg.model_profile.stage_configs = Some(stages);

        let project = create_project_workspace(&db, &storage, &cfg, "도시의 밤", "한국어 소설")
            .await
            .unwrap();

        let ch = db
            .upsert_chapter(&NewChapter {
                project_id: project.id,
                chapter_number: 1,
                title: "1화. 귀환".to_string(),
                treatment_text: "유나가 공항에 도착해 이동한다.".to_string(),
                treatment_hash: "hash-ep1-recover".to_string(),
                key_dialogues_json: "[]".to_string(),
                target_chars: 500,
                status: ChapterStatus::Drafting,
            })
            .await
            .unwrap();

        db.replace_chapter_beats(
            ch.id,
            &[NewChapterBeat {
                beat_order: 1,
                instruction: "유나가 공항을 빠져나와 검은 세단에 오른다.".to_string(),
                character_ids_json: "[]".to_string(),
                target_chars: 200,
            }],
        )
        .await
        .unwrap();

        let provider = MockRecoveryLlm {
            stream_calls: AtomicUsize::new(0),
            thinking_flags: Mutex::new(Vec::new()),
        };
        let prompts = PromptEngine::new();
        let events = EventBus::new(16);
        let ctx = PipelineContext {
            db: &db,
            storage: &storage,
            provider: &provider,
            prompts: &prompts,
            events: &events,
        };

        let chapter = draft_chapter(&ctx, project.id, 1, CancellationToken::new())
            .await
            .unwrap();

        assert_eq!(chapter.status, ChapterStatus::DraftReview);
        let flags = provider.thinking_flags.lock().unwrap().clone();
        assert_eq!(flags, vec![true, false]);

        let beats = db.list_chapter_beats(chapter.id).await.unwrap();
        assert_eq!(beats.len(), 1);
        assert_eq!(beats[0].status, BeatStatus::Completed);
        assert!(beats[0].generated_content.contains("유나의 검은 정장"));
    }
}
