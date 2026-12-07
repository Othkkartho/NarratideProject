//! Stage 5: Unified proofreading & minimal-invasive revision pipeline.
//!
//! Combines cross-episode & intra-episode duplication/repetition verification,
//! foreign-script (Hanja/English/Japanese) Koreanization checks, and surgical
//! Preserve-First paragraph patching into a single Stage 5 pass.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::PathBuf;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::config::ModelProfile;
use crate::db::models::{
    ChapterStatus, NewRevisionPatch, OverlapFinding, PatchCategory, PatchStatus, ProjectStage,
};
use crate::error::{CoreError, CoreResult};
use crate::events::PipelineEvent;
use crate::genre::format_glossary_for_prompt;
use crate::llm::{ChatMessage, LlmProviderExt, LlmRequest};
use crate::memory::budget::TokenEstimator;
use crate::pipeline::overlap::{
    audit_chapter_overlaps_cancellable, audit_project_overlaps_cancellable, OverlapAuditOptions,
    OverlapAuditSummary,
};
use crate::pipeline::{
    compute_char_retention_ratio, compute_ngram_jaccard, deserialize_null_vec,
    scan_foreign_scripts, scan_meta_artifacts, strip_markdown_prose, PipelineContext,
};

/// Guardrail thresholds and integrated pre-check options governing Stage 5 proofreading.
#[derive(Debug, Clone)]
pub struct ProofreadConfig {
    /// Minimum character LCS retention ratio allowed for non-foreign/non-repetition edits (`0.75`).
    pub min_retention_ratio: f64,
    /// Maximum allowed fractional length shrinkage per paragraph (`0.30`).
    pub max_shrink_ratio: f64,
    /// Optional whitelist of terms permitted to remain in non-Korean scripts.
    pub foreign_whitelist: Vec<String>,
    /// Whether Stage 5 executes cross-episode & intra-episode overlap/repetition checks first.
    pub run_overlap_audit: bool,
    /// Options controlling the integrated overlap/repetition verification step.
    pub overlap_options: OverlapAuditOptions,
}

impl Default for ProofreadConfig {
    fn default() -> Self {
        Self {
            min_retention_ratio: 0.75,
            max_shrink_ratio: 0.30,
            foreign_whitelist: Vec::new(),
            run_overlap_audit: true,
            overlap_options: OverlapAuditOptions::default(),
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

/// Outcome summary after proofreading a single chapter in Stage 5.
#[derive(Debug, Clone, PartialEq)]
pub struct ProofreadChapterSummary {
    pub chapter_number: i64,
    pub applied_count: usize,
    pub rejected_count: usize,
    pub overall_retention_ratio: f64,
    pub remaining_foreign_hits: usize,
    pub overlap_findings_count: usize,
    pub intra_repetition_hints: usize,
    pub revised_path: PathBuf,
    pub diff_path: PathBuf,
    pub overlap_report_path: Option<PathBuf>,
}

/// Combined summary returned by [`proofread_all_chapters_with_audit_cancellable`].
#[derive(Debug, Clone, PartialEq)]
pub struct ProofreadAllSummary {
    pub chapters: Vec<ProofreadChapterSummary>,
    pub overlap_summary: Option<OverlapAuditSummary>,
}

/// Stage 5: Runs integrated duplication/repetition verification and minimal-invasive
/// proofreading on a single episode, saving `05_revised/ep_NNN.txt` and `04_reviews/diffs/ep_NNN_diff.txt`.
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
    let (overlap_findings, overlap_report_path) = if cfg.run_overlap_audit {
        let audit = audit_chapter_overlaps_cancellable(
            ctx,
            project_id,
            chapter_number,
            &cfg.overlap_options,
            cancel.clone(),
        )
        .await?;
        (audit.findings, Some(audit.report_path))
    } else {
        (Vec::new(), None)
    };

    proofread_chapter_inner(
        ctx,
        project_id,
        chapter_number,
        cfg,
        &overlap_findings,
        overlap_report_path,
        cancel,
    )
    .await
}

async fn proofread_chapter_inner(
    ctx: &PipelineContext<'_>,
    project_id: i64,
    chapter_number: i64,
    cfg: &ProofreadConfig,
    overlap_findings: &[OverlapFinding],
    overlap_report_path: Option<PathBuf>,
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
            "{}편 ({}) 5단계 퇴고 시작 (중복·반복 검증, 한글화, 문체 교정)",
            chapter_number, chapter.title
        ),
    });

    let paragraphs = split_paragraphs(&chapter.draft_content);
    let mut working_paragraphs = paragraphs.clone();
    let intra_hints =
        detect_intra_chapter_repetition_hints(&paragraphs, cfg.overlap_options.jaccard_threshold);
    let intra_repetition_hints = intra_hints.iter().filter(|h| h.is_some()).count();

    let chapter_overlap_findings: Vec<&OverlapFinding> = overlap_findings
        .iter()
        .filter(|f| f.source_chapter == chapter_number || f.target_chapter == chapter_number)
        .collect();
    let overlap_finding_lines: Vec<String> = chapter_overlap_findings
        .iter()
        .map(|f| {
            format!(
                "{}편 <-> {}편 (유사도 {:.2}): {} [발췌: {}]",
                f.source_chapter, f.target_chapter, f.similarity, f.reason, f.excerpt
            )
        })
        .collect();

    let chunks = chunk_paragraph_indices(&paragraphs, profile.proofread_chunk_chars as usize);

    let mut patch_records = Vec::new();
    let mut diff_log = String::new();
    let _ = writeln!(
        &mut diff_log,
        "=== {}편 ({}) 5단계 퇴고 내역 ===",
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
                let intra = intra_hints.get(idx).and_then(|o| o.as_deref());
                let hints = build_paragraph_hints(
                    text,
                    &cfg.foreign_whitelist,
                    intra,
                    &chapter_overlap_findings,
                );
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
                "overlap_findings": overlap_finding_lines,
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
            sampling: profile.sampling_for_stage5_proofread(project.context_limit as u32),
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
        overlap_findings_count: chapter_overlap_findings.len(),
        intra_repetition_hints,
        revised_path,
        diff_path,
        overlap_report_path,
    })
}

/// Runs integrated Stage 5 proofreading (project-wide overlap/repetition check +
/// sequential per-episode revision) across all drafted episodes.
pub async fn proofread_all_chapters_with_audit_cancellable(
    ctx: &PipelineContext<'_>,
    project_id: i64,
    cfg: &ProofreadConfig,
    cancel: CancellationToken,
) -> CoreResult<ProofreadAllSummary> {
    let chapters = ctx.db.list_chapters(project_id).await?;
    let drafted: Vec<_> = chapters
        .into_iter()
        .filter(|c| !c.draft_content.trim().is_empty())
        .collect();
    if drafted.is_empty() {
        return Err(CoreError::InvalidState(
            "no drafted chapters found to proofread".to_string(),
        ));
    }

    let overlap_summary = if cfg.run_overlap_audit {
        Some(
            audit_project_overlaps_cancellable(
                ctx,
                project_id,
                &cfg.overlap_options,
                cancel.clone(),
            )
            .await?,
        )
    } else {
        None
    };

    let findings = overlap_summary
        .as_ref()
        .map(|s| s.findings.as_slice())
        .unwrap_or(&[]);
    let report_path = overlap_summary.as_ref().map(|s| s.report_path.clone());

    let mut results = Vec::with_capacity(drafted.len());
    for ch in drafted {
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled(format!(
                "proofread cancelled before chapter {}",
                ch.chapter_number
            )));
        }
        let summary = proofread_chapter_inner(
            ctx,
            project_id,
            ch.chapter_number,
            cfg,
            findings,
            report_path.clone(),
            cancel.clone(),
        )
        .await?;
        results.push(summary);
    }

    Ok(ProofreadAllSummary {
        chapters: results,
        overlap_summary,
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
    proofread_all_chapters_with_audit_cancellable(ctx, project_id, cfg, cancel)
        .await
        .map(|all| all.chapters)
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

fn detect_intra_chapter_repetition_hints(
    paragraphs: &[String],
    threshold: f64,
) -> Vec<Option<String>> {
    let mut hints = vec![None; paragraphs.len()];
    let norm_threshold = threshold.clamp(0.15, 0.90);

    for j in 0..paragraphs.len() {
        let mut notes = Vec::new();
        let chars_j = TokenEstimator::count_chars(&paragraphs[j]);

        if chars_j >= 40 {
            let mut best_match: Option<(usize, f64)> = None;
            for (i, para_i) in paragraphs.iter().enumerate().take(j) {
                if TokenEstimator::count_chars(para_i) < 40 {
                    continue;
                }
                let sim = compute_ngram_jaccard(para_i, &paragraphs[j], 5);
                if sim >= norm_threshold && best_match.is_none_or(|(_, best)| sim > best) {
                    best_match = Some((i + 1, sim));
                }
            }
            if let Some((prev_idx, sim)) = best_match {
                notes.push(format!(
                    "동일 회차 [P{prev_idx}] 문단과 표현 중복 의심 (유사도 {sim:.2})"
                ));
            }
        }

        let mut sentence_counts: HashMap<String, usize> = HashMap::new();
        for raw_sent in paragraphs[j].split(['.', '!', '?', '…']) {
            let norm = raw_sent
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .trim_matches(|c: char| matches!(c, '"' | '\'' | '“' | '”' | '‘' | '’' | ' '))
                .to_string();
            if norm.chars().count() >= 15 {
                *sentence_counts.entry(norm).or_insert(0) += 1;
            }
        }
        if sentence_counts.values().any(|&cnt| cnt >= 2) {
            notes.push("문단 내 동일 문장 반복 의심".to_string());
        }

        if !notes.is_empty() {
            hints[j] = Some(notes.join("; "));
        }
    }

    hints
}

fn build_paragraph_hints(
    text: &str,
    whitelist: &[String],
    intra_repetition_hint: Option<&str>,
    chapter_overlap_findings: &[&OverlapFinding],
) -> Option<String> {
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
    if let Some(rep) = intra_repetition_hint {
        parts.push(rep.to_string());
    }
    for finding in chapter_overlap_findings {
        let excerpt = finding.excerpt.trim();
        if !excerpt.is_empty()
            && (text.contains(excerpt) || compute_ngram_jaccard(text, excerpt, 4) >= 0.25)
        {
            parts.push(format!(
                "중복 검증 알림({}편<->{}편): {}",
                finding.source_chapter, finding.target_chapter, finding.reason
            ));
            break;
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_intra_chapter_repetition_hints_flags_duplicate_paragraphs_and_repeated_sentences() {
        let p1 =
            "차가운 밤공기 속에서 민호는 낡은 철문을 힘껏 밀어 열고 어두운 지하 계단으로 내려갔다.";
        let p2 = "어두운 복도 끝에 희미한 등불이 켜져 있었고 바깥에서는 거센 빗소리가 들려왔다.";
        let p3 =
            "차가운 밤공기 속에서 민호는 낡은 철문을 힘껏 밀어 열고 어두운 지하 계단으로 내려갔다.";
        let p4 = "문 앞의 그림자가 천천히 고개를 돌려 계단 위를 노려보았다. 문 앞의 그림자가 천천히 고개를 돌려 계단 위를 노려보았다.";

        let hints = detect_intra_chapter_repetition_hints(
            &[
                p1.to_string(),
                p2.to_string(),
                p3.to_string(),
                p4.to_string(),
            ],
            0.25,
        );

        assert!(hints[0].is_none());
        assert!(hints[1].is_none());
        assert!(hints[2]
            .as_deref()
            .unwrap_or("")
            .contains("[P1] 문단과 표현 중복 의심"));
        assert!(hints[3]
            .as_deref()
            .unwrap_or("")
            .contains("문단 내 동일 문장 반복 의심"));
    }

    #[tokio::test]
    async fn proofread_chapter_runs_integrated_overlap_check_and_passes_findings_to_prompt() {
        use std::sync::Mutex;

        use async_trait::async_trait;
        use tokio::sync::mpsc;

        use crate::config::ProjectConfig;
        use crate::db::models::NewChapter;
        use crate::db::Database;
        use crate::events::EventBus;
        use crate::llm::{
            ChatRole, LlmProvider, LlmResponseMeta, ModelInfo, ProviderHealth, StreamChunk,
        };
        use crate::pipeline::synopsis::create_project_workspace;
        use crate::prompt::PromptEngine;
        use crate::storage::ProjectStorage;

        struct MockStage5Llm {
            proof_prompts: Mutex<Vec<String>>,
        }

        #[async_trait]
        impl LlmProvider for MockStage5Llm {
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
                req: LlmRequest,
                schema_name: &str,
                _json_schema: serde_json::Value,
            ) -> CoreResult<(String, LlmResponseMeta)> {
                let user_prompt = req
                    .messages
                    .iter()
                    .rfind(|m| m.role == ChatRole::User)
                    .map(|m| m.content.as_str())
                    .unwrap_or("");
                let body = match schema_name {
                    "LlmOverlapAuditResponse" => serde_json::json!({
                        "has_issues": false,
                        "findings": []
                    })
                    .to_string(),
                    "ProofreadPatchList" => {
                        self.proof_prompts
                            .lock()
                            .unwrap()
                            .push(user_prompt.to_string());
                        serde_json::json!({
                            "patches": [
                                {
                                    "paragraph_id": 1,
                                    "original_span": "민호는 낡은 철문을 힘껏 밀어 열고 어두운 지하 계단으로 천천히 내려갔다.",
                                    "revised_span": "민호는 녹슨 철문 틈새를 살핀 뒤 조심스럽게 지하로 발을 들였다.",
                                    "category": "REPETITION",
                                    "reason": "타 회차와 중복된 표현 수정"
                                },
                                {
                                    "paragraph_id": 2,
                                    "original_span": "그 순간의 regret를 떠올렸고",
                                    "revised_span": "그 순간의 후회를 떠올렸고",
                                    "category": "FOREIGN_SCRIPT",
                                    "reason": "영문 표기 한글화"
                                }
                            ]
                        })
                        .to_string()
                    }
                    other => panic!("unexpected schema: {other}"),
                };

                Ok((
                    body,
                    LlmResponseMeta {
                        model: "mock".to_string(),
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
        let cfg = ProjectConfig::default_gemma4_31b("stage5-unified", "통합 퇴고 테스트");
        let project = create_project_workspace(&db, &storage, &cfg, "지하 계단의 비밀", "한국어")
            .await
            .unwrap();

        let shared_para =
            "차가운 밤공기 속에서 민호는 낡은 철문을 힘껏 밀어 열고 어두운 지하 계단으로 천천히 내려갔다.";
        let ep1_draft = format!(
            "{shared_para}\n\n그는 젖은 옷깃을 여미며 그 순간의 regret를 떠올렸고 어두운 복도 끝을 바라보았다."
        );
        let ep2_draft = format!(
            "{shared_para}\n\n아침 햇살이 창문을 비추자 서연은 차가운 탁자 위의 낡은 지도를 다시 펼쳤다."
        );

        let ch1 = db
            .upsert_chapter(&NewChapter {
                project_id: project.id,
                chapter_number: 1,
                title: "1화. 지하실".to_string(),
                treatment_text: "지하실로 들어간다.".to_string(),
                treatment_hash: "h1".to_string(),
                key_dialogues_json: "[]".to_string(),
                target_chars: 500,
                status: ChapterStatus::DraftReview,
            })
            .await
            .unwrap();
        db.save_chapter_draft(
            ch1.id,
            &ep1_draft,
            ep1_draft.chars().count() as i64,
            "내려갔다.",
            ChapterStatus::DraftReview,
        )
        .await
        .unwrap();

        let ch2 = db
            .upsert_chapter(&NewChapter {
                project_id: project.id,
                chapter_number: 2,
                title: "2화. 다음 날".to_string(),
                treatment_text: "다시 내려간다.".to_string(),
                treatment_hash: "h2".to_string(),
                key_dialogues_json: "[]".to_string(),
                target_chars: 500,
                status: ChapterStatus::DraftReview,
            })
            .await
            .unwrap();
        db.save_chapter_draft(
            ch2.id,
            &ep2_draft,
            ep2_draft.chars().count() as i64,
            "펼쳤다.",
            ChapterStatus::DraftReview,
        )
        .await
        .unwrap();

        let provider = MockStage5Llm {
            proof_prompts: Mutex::new(Vec::new()),
        };
        let prompts = PromptEngine::new();
        let events = EventBus::new(32);
        let ctx = PipelineContext {
            db: &db,
            storage: &storage,
            provider: &provider,
            prompts: &prompts,
            events: &events,
        };

        let summary = proofread_chapter_cancellable(
            &ctx,
            project.id,
            1,
            &ProofreadConfig::default(),
            CancellationToken::new(),
        )
        .await
        .unwrap();

        assert!(summary.overlap_findings_count >= 1);
        assert_eq!(summary.applied_count, 2);
        assert_eq!(summary.remaining_foreign_hits, 0);
        assert!(summary
            .overlap_report_path
            .as_ref()
            .is_some_and(|p| p.is_file()));

        let rendered = provider.proof_prompts.lock().unwrap();
        assert_eq!(rendered.len(), 1);
        assert!(rendered[0].contains("[5단계 사전 중복·반복 검증 알림"));
        assert!(rendered[0].contains("중복 검증 알림"));
        assert!(rendered[0].contains("외국어 한글화 필요: regret"));

        let revised_ep1 = std::fs::read_to_string(&summary.revised_path).unwrap();
        assert!(revised_ep1.contains("후회를 떠올렸고"));
        assert!(!revised_ep1.contains("regret"));
        assert!(revised_ep1.contains("조심스럽게 지하로 발을 들였다"));
    }
}
