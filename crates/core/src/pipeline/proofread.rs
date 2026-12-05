//! Stage 5B: Episode-by-episode surgical proofreading with Preserve-First guardrails
//! and mandatory foreign-script (Hanja/English/Japanese) Koreanization checks.

use std::fmt::Write as _;
use std::path::PathBuf;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::config::{ModelProfile, SamplingPreset};
use crate::db::models::{
    ChapterStatus, NewRevisionPatch, PatchCategory, PatchStatus, ProjectStage,
};
use crate::error::{CoreError, CoreResult};
use crate::events::PipelineEvent;
use crate::genre::format_glossary_for_prompt;
use crate::llm::{ChatMessage, LlmProviderExt, LlmRequest};
use crate::memory::budget::TokenEstimator;
use crate::pipeline::{
    compute_char_retention_ratio, deserialize_null_vec, scan_foreign_scripts, scan_meta_artifacts,
    strip_markdown_prose, PipelineContext,
};

/// Guardrail thresholds governing Stage 5B surgical proofreading.
#[derive(Debug, Clone)]
pub struct ProofreadConfig {
    /// Minimum character LCS retention ratio allowed for non-foreign/non-repetition edits (`0.75`).
    pub min_retention_ratio: f64,
    /// Maximum allowed fractional length shrinkage per paragraph (`0.30`).
    pub max_shrink_ratio: f64,
    /// Optional whitelist of terms permitted to remain in non-Korean scripts.
    pub foreign_whitelist: Vec<String>,
}

impl Default for ProofreadConfig {
    fn default() -> Self {
        Self {
            min_retention_ratio: 0.75,
            max_shrink_ratio: 0.30,
            foreign_whitelist: Vec::new(),
        }
    }
}

/// Structured patch list returned by `proofread_patch.j2`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ProofreadPatchList {
    #[serde(default, deserialize_with = "deserialize_null_vec")]
    pub patches: Vec<ProposedPatch>,
}

/// Single search-replace edit targeting one paragraph.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ProposedPatch {
    pub paragraph_id: i64,
    pub original_span: String,
    pub revised_span: String,
    pub category: PatchCategory,
    pub reason: String,
}

/// Outcome summary after proofreading a single chapter.
#[derive(Debug, Clone, PartialEq)]
pub struct ProofreadChapterSummary {
    pub chapter_number: i64,
    pub applied_count: usize,
    pub rejected_count: usize,
    pub overall_retention_ratio: f64,
    pub remaining_foreign_hits: usize,
    pub revised_path: PathBuf,
    pub diff_path: PathBuf,
}

/// Stage 5B: Performs surgical paragraph-level proofreading on a single episode,
/// saving `05_revised/ep_NNN.txt` and `04_reviews/diffs/ep_NNN_diff.txt`.
pub async fn proofread_chapter(
    ctx: &PipelineContext<'_>,
    project_id: i64,
    chapter_number: i64,
    cfg: &ProofreadConfig,
) -> CoreResult<ProofreadChapterSummary> {
    proofread_chapter_cancellable(
        ctx,
        project_id,
        chapter_number,
        cfg,
        CancellationToken::new(),
    )
    .await
}

/// Cancellable variant of [`proofread_chapter`].
pub async fn proofread_chapter_cancellable(
    ctx: &PipelineContext<'_>,
    project_id: i64,
    chapter_number: i64,
    cfg: &ProofreadConfig,
    cancel: CancellationToken,
) -> CoreResult<ProofreadChapterSummary> {
    let project = ctx.db.get_project(project_id).await?;
    let profile: ModelProfile = serde_json::from_str(&project.model_profile_json)?;
    let chapter = ctx.db.get_chapter(project_id, chapter_number).await?;
    if chapter.draft_content.trim().is_empty() {
        return Err(CoreError::InvalidState(format!(
            "chapter {chapter_number} has empty draft_content"
        )));
    }

    ctx.db
        .update_project_stage(project_id, ProjectStage::Proofread)
        .await?;
    ctx.events.emit(PipelineEvent::StageStarted {
        project_id,
        stage: format!("proofread_ep_{chapter_number}"),
        message: format!(
            "{}편 ({}) 최소 침습 퇴고 시작",
            chapter_number, chapter.title
        ),
    });

    let paragraphs = split_paragraphs(&chapter.draft_content);
    let mut working_paragraphs = paragraphs.clone();
    let chunks = chunk_paragraph_indices(&paragraphs, profile.proofread_chunk_chars as usize);

    let mut patch_records = Vec::new();
    let mut diff_log = String::new();
    let _ = writeln!(
        &mut diff_log,
        "=== {}편 ({}) 최소 침습 퇴고 내역 ===",
        chapter_number, chapter.title
    );

    let mut applied_count = 0_usize;
    let mut rejected_count = 0_usize;

    let raw_glossary = ctx.storage.read_glossary();
    let glossary_terms = format_glossary_for_prompt(&raw_glossary, 50);

    for chunk_range in chunks {
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled(format!(
                "proofread cancelled during chapter {chapter_number}"
            )));
        }
        let start_idx = chunk_range.0;
        let end_idx = chunk_range.1;

        let context_before = start_idx.checked_sub(1).map(|i| paragraphs[i].as_str());
        let context_after = paragraphs.get(end_idx).map(String::as_str);

        let para_payload: Vec<_> = (start_idx..end_idx)
            .map(|idx| {
                let text = &working_paragraphs[idx];
                let hints = build_paragraph_hints(text, &cfg.foreign_whitelist);
                json!({
                    "index": idx + 1,
                    "text": text,
                    "hints": hints,
                })
            })
            .collect();

        let prompt = ctx.prompts.render(
            "proofread_patch.j2",
            json!({
                "pov": project.pov,
                "style_guide": project.style_guide,
                "glossary_terms": glossary_terms,
                "context_before": context_before,
                "chapter_number": chapter_number,
                "paragraphs": para_payload,
                "context_after": context_after,
            }),
        )?;

        let req = LlmRequest {
            model: project.llm_model.clone(),
            messages: vec![
                ChatMessage::system(
                    "당신은 원문을 최대한 보존하면서 명백한 결함과 외국어 표기만 최소 패치로 교정하는 한국어 교열가입니다.",
                ),
                ChatMessage::user(prompt),
            ],
            sampling: SamplingPreset::proofread(profile.safe_output_tokens.min(2048)),
            num_ctx: Some(project.context_limit as u32),
            stop: Vec::new(),
        };

        let (patch_list, _) = ctx
            .provider
            .generate_structured_cancellable::<ProofreadPatchList>(
                req,
                "ProofreadPatchList",
                cancel.clone(),
            )
            .await?;

        for patch in patch_list.patches {
            let p_idx_1 = patch.paragraph_id;
            if p_idx_1 < 1 {
                tracing::warn!(
                    paragraph_id = p_idx_1,
                    "skipping proofread patch with paragraph_id < 1"
                );
                continue;
            }
            let zero_idx = (p_idx_1 - 1) as usize;
            if zero_idx < start_idx || zero_idx >= end_idx {
                tracing::warn!(
                    paragraph_id = p_idx_1,
                    start_idx,
                    end_idx,
                    "skipping proofread patch outside active chunk"
                );
                continue;
            }

            let cur_para = &working_paragraphs[zero_idx];
            if patch.original_span.is_empty() || patch.original_span == patch.revised_span {
                tracing::warn!(
                    paragraph_id = p_idx_1,
                    "skipping no-op or empty proofread patch"
                );
                continue;
            }

            let match_count = cur_para.matches(&patch.original_span).count();
            if match_count != 1 {
                rejected_count += 1;
                let reason = format!(
                    "{} [거부: 원문 문단 내 original_span 일치 횟수 {match_count}회]",
                    patch.reason
                );
                let _ = writeln!(
                    &mut diff_log,
                    "[REJECTED P{p_idx_1} {:?}] '{}' -> '{}' ({reason})",
                    patch.category, patch.original_span, patch.revised_span
                );
                patch_records.push(NewRevisionPatch {
                    chapter_id: chapter.id,
                    paragraph_index: p_idx_1,
                    original_span: patch.original_span,
                    revised_span: patch.revised_span,
                    category: patch.category,
                    reason,
                    similarity_ratio: 0.0,
                    status: PatchStatus::RejectedGuardrail,
                });
                continue;
            }

            let candidate_para = cur_para.replacen(&patch.original_span, &patch.revised_span, 1);
            let para_retention = compute_char_retention_ratio(cur_para, &candidate_para);
            let orig_chars = TokenEstimator::count_chars(cur_para);
            let new_chars = TokenEstimator::count_chars(&candidate_para);
            let para_shrink = if orig_chars == 0 {
                0.0
            } else {
                (orig_chars.saturating_sub(new_chars)) as f64 / orig_chars as f64
            };

            let orig_span_chars = TokenEstimator::count_chars(&patch.original_span);
            let (retention, shrink_ratio) = if orig_span_chars >= 15 {
                let span_retention =
                    compute_char_retention_ratio(&patch.original_span, &patch.revised_span);
                let rev_span_chars = TokenEstimator::count_chars(&patch.revised_span);
                let span_shrink = (orig_span_chars.saturating_sub(rev_span_chars)) as f64
                    / orig_span_chars as f64;
                (
                    para_retention.min(span_retention),
                    para_shrink.max(span_shrink),
                )
            } else {
                (para_retention, para_shrink)
            };

            let guardrail_ok = evaluate_guardrail(patch.category, retention, shrink_ratio, cfg);

            if guardrail_ok {
                applied_count += 1;
                working_paragraphs[zero_idx] = candidate_para;
                let _ = writeln!(
                    &mut diff_log,
                    "[APPLIED P{p_idx_1} {:?} 보존율:{:.2}] '{}' => '{}' ({})",
                    patch.category,
                    retention,
                    patch.original_span,
                    patch.revised_span,
                    patch.reason
                );
                patch_records.push(NewRevisionPatch {
                    chapter_id: chapter.id,
                    paragraph_index: p_idx_1,
                    original_span: patch.original_span,
                    revised_span: patch.revised_span,
                    category: patch.category,
                    reason: patch.reason,
                    similarity_ratio: retention,
                    status: PatchStatus::Applied,
                });
            } else {
                rejected_count += 1;
                let reason = format!(
                    "{} [가드레일 차단: 보존율 {:.2} < {:.2} 또는 축소율 {:.2} > {:.2}]",
                    patch.reason,
                    retention,
                    cfg.min_retention_ratio,
                    shrink_ratio,
                    cfg.max_shrink_ratio
                );
                let _ = writeln!(
                    &mut diff_log,
                    "[REJECTED P{p_idx_1} {:?} 보존율:{:.2}] '{}' => '{}' ({reason})",
                    patch.category, retention, patch.original_span, patch.revised_span
                );
                patch_records.push(NewRevisionPatch {
                    chapter_id: chapter.id,
                    paragraph_index: p_idx_1,
                    original_span: patch.original_span,
                    revised_span: patch.revised_span,
                    category: patch.category,
                    reason,
                    similarity_ratio: retention,
                    status: PatchStatus::RejectedGuardrail,
                });
            }
        }
    }

    let revised_content = strip_markdown_prose(&working_paragraphs.join("\n\n"));
    let revised_chars = TokenEstimator::count_chars(&revised_content) as i64;
    let overall_retention = compute_char_retention_ratio(&chapter.draft_content, &revised_content);
    let remaining_foreign = scan_foreign_scripts(&revised_content, &cfg.foreign_whitelist);

    let _ = writeln!(
        &mut diff_log,
        "\n--- 요약: 적용 {applied_count}건 / 가드레일 거부 {rejected_count}건 / 전체 보존율 {:.3} / 잔여 외국어 {}건 ---",
        overall_retention,
        remaining_foreign.len()
    );
    if !remaining_foreign.is_empty() {
        let tokens: Vec<String> = remaining_foreign
            .iter()
            .take(15)
            .map(|h| h.text.clone())
            .collect();
        let _ = writeln!(&mut diff_log, "잔여 외국어 토큰: {:?}", tokens);
    }

    ctx.db.insert_revision_patches(&patch_records).await?;
    ctx.db
        .save_chapter_revised(
            chapter.id,
            &revised_content,
            revised_chars,
            ChapterStatus::Revised,
        )
        .await?;

    let revised_path = ctx
        .storage
        .write_revised(chapter_number as u32, &revised_content)?;
    let diff_path = ctx
        .storage
        .write_revision_diff(chapter_number as u32, &diff_log)?;

    ctx.events.emit(PipelineEvent::ProofreadPatchEvaluated {
        chapter_number: chapter_number as u32,
        applied_count,
        rejected_count,
        retention_ratio: overall_retention as f32,
    });
    ctx.events.emit(PipelineEvent::StageCompleted {
        project_id,
        stage: format!("proofread_ep_{chapter_number}"),
    });

    Ok(ProofreadChapterSummary {
        chapter_number,
        applied_count,
        rejected_count,
        overall_retention_ratio: overall_retention,
        remaining_foreign_hits: remaining_foreign.len(),
        revised_path,
        diff_path,
    })
}

/// Runs surgical proofreading sequentially across all drafted episodes (1 episode at a time).
pub async fn proofread_all_chapters(
    ctx: &PipelineContext<'_>,
    project_id: i64,
    cfg: &ProofreadConfig,
) -> CoreResult<Vec<ProofreadChapterSummary>> {
    proofread_all_chapters_cancellable(ctx, project_id, cfg, CancellationToken::new()).await
}

/// Cancellable variant of [`proofread_all_chapters`].
pub async fn proofread_all_chapters_cancellable(
    ctx: &PipelineContext<'_>,
    project_id: i64,
    cfg: &ProofreadConfig,
    cancel: CancellationToken,
) -> CoreResult<Vec<ProofreadChapterSummary>> {
    let chapters = ctx.db.list_chapters(project_id).await?;
    let mut results = Vec::new();
    for ch in chapters {
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled(format!(
                "proofread cancelled before chapter {}",
                ch.chapter_number
            )));
        }
        if !ch.draft_content.trim().is_empty() {
            let summary = proofread_chapter_cancellable(
                ctx,
                project_id,
                ch.chapter_number,
                cfg,
                cancel.clone(),
            )
            .await?;
            results.push(summary);
        }
    }
    if results.is_empty() {
        return Err(CoreError::InvalidState(
            "no drafted chapters found to proofread".to_string(),
        ));
    }
    Ok(results)
}

fn split_paragraphs(text: &str) -> Vec<String> {
    let double: Vec<String> = text
        .split("\n\n")
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(ToString::to_string)
        .collect();
    if double.len() > 1 {
        return double;
    }
    text.lines()
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(ToString::to_string)
        .collect()
}

fn chunk_paragraph_indices(paragraphs: &[String], max_chunk_chars: usize) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut start = 0_usize;
    let mut acc_chars = 0_usize;

    for (idx, p) in paragraphs.iter().enumerate() {
        let len = TokenEstimator::count_chars(p);
        if idx > start && acc_chars + len > max_chunk_chars {
            ranges.push((start, idx));
            start = idx;
            acc_chars = 0;
        }
        acc_chars += len;
    }

    if start < paragraphs.len() {
        ranges.push((start, paragraphs.len()));
    }
    ranges
}

fn build_paragraph_hints(text: &str, whitelist: &[String]) -> Option<String> {
    let mut parts = Vec::new();
    let foreign = scan_foreign_scripts(text, whitelist);
    if !foreign.is_empty() {
        let tokens: Vec<&str> = foreign.iter().take(6).map(|h| h.text.as_str()).collect();
        parts.push(format!("외국어 한글화 필요: {}", tokens.join(", ")));
    }
    let meta = scan_meta_artifacts(text);
    if !meta.is_empty() {
        parts.push(format!("메타 기호 제거 필요: {}", meta.join(", ")));
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" | "))
    }
}

fn evaluate_guardrail(
    category: PatchCategory,
    retention: f64,
    shrink_ratio: f64,
    cfg: &ProofreadConfig,
) -> bool {
    match category {
        PatchCategory::ForeignScript | PatchCategory::Repetition => {
            // Allow replacing longer foreign phrases or removing duplicated clauses,
            // while still blocking catastrophic paragraph deletion.
            retention >= 0.45
        }
        PatchCategory::AwkwardStyle | PatchCategory::TypoWording | PatchCategory::Continuity => {
            retention >= cfg.min_retention_ratio && shrink_ratio <= cfg.max_shrink_ratio
        }
    }
}
