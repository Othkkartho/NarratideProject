//! Stage 5 (Pre-Proofread Audit): Hybrid deterministic + semantic overlap/duplication audit.
//!
//! Supports both:
//! 1. Sliding 2~3 episode batch comparison (`BATCH_WINDOW`)
//! 2. Head/Middle/Tail slice extraction and cross-comparison (`SLICE_COMPARE`)

use std::fmt::Write as _;
use std::path::PathBuf;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::config::ModelProfile;
use crate::db::models::{
    Chapter, ChapterStatus, NewOverlapReport, OverlapCheckMode, OverlapFinding, OverlapStatus,
    ProjectStage,
};
use crate::error::{CoreError, CoreResult};
use crate::events::PipelineEvent;
use crate::llm::{ChatMessage, LlmProviderExt, LlmRequest};
use crate::pipeline::{
    compute_ngram_jaccard, deserialize_null_vec, head_chars, middle_chars, scan_foreign_scripts,
    scan_meta_artifacts, tail_chars, PipelineContext,
};

/// Options controlling Stage 5 integrated overlap auditing.
#[derive(Debug, Clone)]
pub struct OverlapAuditOptions {
    pub run_batch_window: bool,
    pub run_slice_compare: bool,
    /// Number of episodes per sliding batch (2 or 3).
    pub window_size: usize,
    /// Whether to invoke LLM semantic overlap auditing in addition to Rust N-gram checks.
    pub use_llm_semantic: bool,
    pub jaccard_threshold: f64,
    /// Character length for Head/Middle/Tail slices.
    pub slice_chars: usize,
}

impl Default for OverlapAuditOptions {
    fn default() -> Self {
        Self {
            run_batch_window: true,
            run_slice_compare: true,
            window_size: 3,
            use_llm_semantic: true,
            jaccard_threshold: 0.25,
            slice_chars: 700,
        }
    }
}

/// Summary returned after completing Stage 5 overlap auditing.
#[derive(Debug, Clone, PartialEq)]
pub struct OverlapAuditSummary {
    pub reports_created: usize,
    pub total_findings: usize,
    pub foreign_script_hits: usize,
    pub meta_artifact_hits: usize,
    pub report_path: PathBuf,
    pub findings: Vec<OverlapFinding>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
struct LlmOverlapAuditResponse {
    #[serde(default)]
    has_issues: bool,
    #[serde(default, deserialize_with = "deserialize_null_vec")]
    findings: Vec<OverlapFinding>,
}

/// Runs Stage 5 cross-episode overlap and pre-proofread defect auditing across drafted episodes.
pub async fn audit_project_overlaps(
    ctx: &PipelineContext<'_>,
    project_id: i64,
    opts: &OverlapAuditOptions,
) -> CoreResult<OverlapAuditSummary> {
    audit_project_overlaps_cancellable(ctx, project_id, opts, CancellationToken::new()).await
}

/// Cancellable variant of [`audit_project_overlaps`].
pub async fn audit_project_overlaps_cancellable(
    ctx: &PipelineContext<'_>,
    project_id: i64,
    opts: &OverlapAuditOptions,
    cancel: CancellationToken,
) -> CoreResult<OverlapAuditSummary> {
    audit_overlaps_inner(ctx, project_id, None, opts, cancel).await
}

/// Runs Stage 5 overlap/repetition pre-proofread auditing scoped to a single target episode
/// (comparing it against neighboring chapters and its own Head/Middle/Tail slices).
pub async fn audit_chapter_overlaps_cancellable(
    ctx: &PipelineContext<'_>,
    project_id: i64,
    chapter_number: i64,
    opts: &OverlapAuditOptions,
    cancel: CancellationToken,
) -> CoreResult<OverlapAuditSummary> {
    audit_overlaps_inner(ctx, project_id, Some(chapter_number), opts, cancel).await
}

async fn audit_overlaps_inner(
    ctx: &PipelineContext<'_>,
    project_id: i64,
    target_chapter: Option<i64>,
    opts: &OverlapAuditOptions,
    cancel: CancellationToken,
) -> CoreResult<OverlapAuditSummary> {
    let project = ctx.db.get_project(project_id).await?;
    let profile: ModelProfile = serde_json::from_str(&project.model_profile_json)?;
    let chapters: Vec<Chapter> = ctx
        .db
        .list_chapters(project_id)
        .await?
        .into_iter()
        .filter(|c| !c.draft_content.trim().is_empty())
        .collect();

    if chapters.is_empty() {
        return Err(CoreError::InvalidState(
            "no drafted chapters available for overlap auditing".to_string(),
        ));
    }
    if let Some(target_ch) = target_chapter {
        if !chapters.iter().any(|c| c.chapter_number == target_ch) {
            return Err(CoreError::InvalidState(format!(
                "chapter {target_ch} has empty draft_content"
            )));
        }
    }

    ctx.db
        .update_project_stage(project_id, ProjectStage::Proofread)
        .await?;
    let start_msg = match target_chapter {
        Some(ch) => format!("{ch}편 5단계 퇴고 사전 검증: 중복·반복·외국어 검사 시작"),
        None => format!(
            "5단계 퇴고 사전 검증: {}개 회차 중복·반복·외국어 검사 시작",
            chapters.len()
        ),
    };
    ctx.events.emit(PipelineEvent::StageStarted {
        project_id,
        stage: "overlap_audit".to_string(),
        message: start_msg,
    });

    let mut report_text = String::new();
    let _ = writeln!(
        &mut report_text,
        "=== Narratide 5단계 퇴고 사전 검증 리포트 (중복·반복·외국어) ==="
    );
    let _ = writeln!(
        &mut report_text,
        "작품: {} ({}편 기준{})\n",
        project.title,
        chapters.len(),
        target_chapter
            .map(|ch| format!(", {ch}편 중심 검사"))
            .unwrap_or_default()
    );

    let mut reports_created = 0_usize;
    let mut total_findings = 0_usize;
    let mut all_findings: Vec<OverlapFinding> = Vec::new();
    let mut dirty_chapters = std::collections::HashSet::<i64>::new();

    // 1. Deterministic foreign-script and meta-artifact pre-scan across each chapter.
    let mut foreign_script_hits = 0_usize;
    let mut meta_artifact_hits = 0_usize;
    let _ = writeln!(&mut report_text, "[1] 회차별 외국어·메타 기호 사전 스캔");
    for ch in chapters
        .iter()
        .filter(|c| target_chapter.is_none_or(|t| c.chapter_number == t))
    {
        let f_hits = scan_foreign_scripts(&ch.draft_content, &[]);
        let m_hits = scan_meta_artifacts(&ch.draft_content);
        foreign_script_hits += f_hits.len();
        meta_artifact_hits += m_hits.len();
        if !f_hits.is_empty() || !m_hits.is_empty() {
            let sample: Vec<String> = f_hits.iter().take(6).map(|h| h.text.clone()).collect();
            let _ = writeln!(
                &mut report_text,
                "- {}편({}): 외국어 {}건 {:?}, 메타 기호 {}건",
                ch.chapter_number,
                ch.title,
                f_hits.len(),
                sample,
                m_hits.len()
            );
        }
    }
    report_text.push('\n');

    // 2. Mode A: 2~3 episode sliding window batch audit.
    if opts.run_batch_window && chapters.len() >= 2 {
        let win = opts.window_size.clamp(2, 3).min(chapters.len());
        let _ = writeln!(
            &mut report_text,
            "[2] {win}편 묶음 교차 중복 검증 (BATCH_WINDOW)"
        );

        for group in chapters.windows(win) {
            if let Some(target_ch) = target_chapter {
                if !group.iter().any(|c| c.chapter_number == target_ch) {
                    continue;
                }
            }
            if cancel.is_cancelled() {
                return Err(CoreError::Cancelled(
                    "overlap audit cancelled during batch window".to_string(),
                ));
            }
            let range_label = format!(
                "{}-{}",
                group.first().unwrap().chapter_number,
                group.last().unwrap().chapter_number
            );
            let (mut findings, max_sim) = compare_batch_paragraphs(group, opts.jaccard_threshold);

            if opts.use_llm_semantic {
                let segments: Vec<_> = group
                    .iter()
                    .map(|c| {
                        let excerpt = if c.draft_content.chars().count() > 1_800 {
                            format!(
                                "{}\n...\n{}",
                                head_chars(&c.draft_content, 900),
                                tail_chars(&c.draft_content, 900)
                            )
                        } else {
                            c.draft_content.clone()
                        };
                        json!({
                            "label": format!("{}편 ({})", c.chapter_number, c.title),
                            "text": excerpt,
                        })
                    })
                    .collect();

                let semantic = run_llm_overlap_check(
                    ctx,
                    &project.llm_model,
                    project.context_limit as u32,
                    &profile,
                    "BATCH_WINDOW",
                    &range_label,
                    &segments,
                    cancel.clone(),
                )
                .await?;
                findings.extend(semantic);
            }

            let status = if findings.is_empty() {
                OverlapStatus::Passed
            } else {
                for f in &findings {
                    dirty_chapters.insert(f.source_chapter);
                    dirty_chapters.insert(f.target_chapter);
                }
                OverlapStatus::Open
            };

            total_findings += findings.len();
            reports_created += 1;

            ctx.db
                .create_overlap_report(&NewOverlapReport {
                    project_id,
                    check_mode: OverlapCheckMode::BatchWindow,
                    chapter_range: range_label.clone(),
                    similarity_score: max_sim,
                    findings_json: serde_json::to_string(&findings)?,
                    status,
                })
                .await?;

            ctx.events.emit(PipelineEvent::OverlapAuditResult {
                check_mode: "batch_window".to_string(),
                chapter_range: range_label.clone(),
                passed: findings.is_empty(),
                findings_count: findings.len(),
            });

            let _ = writeln!(
                &mut report_text,
                "- 범위 {range_label}편: 최대 5-gram 유사도 {max_sim:.3}, 발견 {}건",
                findings.len()
            );
            for f in &findings {
                let _ = writeln!(
                    &mut report_text,
                    "  * {}편 <-> {}편 ({:.2}): {}",
                    f.source_chapter, f.target_chapter, f.similarity, f.reason
                );
            }
            all_findings.extend(findings);
        }
        report_text.push('\n');
    }

    // 3. Mode B: Head / Middle / Tail slice comparison across all episodes.
    if opts.run_slice_compare {
        let _ = writeln!(
            &mut report_text,
            "[3] 앞·중·끝 구간 슬라이싱 교차 비교 (SLICE_COMPARE, 구간당 {}자)",
            opts.slice_chars
        );

        let slices: Vec<EpisodeSlices> = chapters
            .iter()
            .map(|ch| {
                let total_chars = ch.draft_content.chars().count();
                let third = (total_chars / 3).min(opts.slice_chars);
                let chars: Vec<char> = ch.draft_content.chars().collect();
                let (intra_head, intra_middle, intra_tail) = if third >= 60 {
                    (
                        chars[..third].iter().collect(),
                        chars[third..(third * 2)].iter().collect(),
                        chars[chars.len() - third..].iter().collect(),
                    )
                } else {
                    (String::new(), String::new(), String::new())
                };
                EpisodeSlices {
                    chapter_number: ch.chapter_number,
                    head: head_chars(&ch.draft_content, opts.slice_chars),
                    middle: middle_chars(&ch.draft_content, opts.slice_chars),
                    tail: tail_chars(&ch.draft_content, opts.slice_chars),
                    intra_head,
                    intra_middle,
                    intra_tail,
                }
            })
            .collect();

        let (mut findings, max_sim) =
            compare_episode_slices_for(&slices, target_chapter, opts.jaccard_threshold);

        if opts.use_llm_semantic {
            for batch in slices.chunks(4) {
                if let Some(target_ch) = target_chapter {
                    if !batch.iter().any(|s| s.chapter_number == target_ch) {
                        continue;
                    }
                }
                if cancel.is_cancelled() {
                    return Err(CoreError::Cancelled(
                        "overlap audit cancelled during slice comparison".to_string(),
                    ));
                }
                let range_label = format!(
                    "{}-{}",
                    batch.first().unwrap().chapter_number,
                    batch.last().unwrap().chapter_number
                );
                let mut segments = Vec::with_capacity(batch.len() * 3);
                for s in batch {
                    segments.push(json!({
                        "label": format!("{}편 앞부분(Head)", s.chapter_number),
                        "text": s.head,
                    }));
                    segments.push(json!({
                        "label": format!("{}편 중간(Middle)", s.chapter_number),
                        "text": s.middle,
                    }));
                    segments.push(json!({
                        "label": format!("{}편 마지막(Tail)", s.chapter_number),
                        "text": s.tail,
                    }));
                }

                let semantic = run_llm_overlap_check(
                    ctx,
                    &project.llm_model,
                    project.context_limit as u32,
                    &profile,
                    "SLICE_COMPARE",
                    &range_label,
                    &segments,
                    cancel.clone(),
                )
                .await?;
                findings.extend(semantic);
            }
        }

        let range_all = match target_chapter {
            Some(ch) => format!("{ch}-{ch}"),
            None => format!(
                "{}-{}",
                chapters.first().unwrap().chapter_number,
                chapters.last().unwrap().chapter_number
            ),
        };
        let status = if findings.is_empty() {
            OverlapStatus::Passed
        } else {
            for f in &findings {
                dirty_chapters.insert(f.source_chapter);
                dirty_chapters.insert(f.target_chapter);
            }
            OverlapStatus::Open
        };

        total_findings += findings.len();
        reports_created += 1;

        ctx.db
            .create_overlap_report(&NewOverlapReport {
                project_id,
                check_mode: OverlapCheckMode::SliceCompare,
                chapter_range: range_all.clone(),
                similarity_score: max_sim,
                findings_json: serde_json::to_string(&findings)?,
                status,
            })
            .await?;

        ctx.events.emit(PipelineEvent::OverlapAuditResult {
            check_mode: "slice_compare".to_string(),
            chapter_range: range_all.clone(),
            passed: findings.is_empty(),
            findings_count: findings.len(),
        });

        let _ = writeln!(
            &mut report_text,
            "- 전체 슬라이스 비교({range_all}편): 최대 5-gram 유사도 {max_sim:.3}, 발견 {}건",
            findings.len()
        );
        for f in &findings {
            let _ = writeln!(
                &mut report_text,
                "  * {}편 <-> {}편 ({:.2}): {}",
                f.source_chapter, f.target_chapter, f.similarity, f.reason
            );
        }
        all_findings.extend(findings);
    }

    for ch in &chapters {
        if target_chapter.is_none_or(|t| ch.chapter_number == t)
            && !dirty_chapters.contains(&ch.chapter_number)
            && matches!(
                ch.status,
                ChapterStatus::DraftReview | ChapterStatus::Drafting
            )
        {
            ctx.db
                .update_chapter_status(ch.id, ChapterStatus::OverlapChecked)
                .await?;
        }
    }

    let report_path = ctx.storage.write_overlap_report(&report_text)?;
    ctx.events.emit(PipelineEvent::StageCompleted {
        project_id,
        stage: "overlap_audit".to_string(),
    });

    Ok(OverlapAuditSummary {
        reports_created,
        total_findings,
        foreign_script_hits,
        meta_artifact_hits,
        report_path,
        findings: all_findings,
    })
}

struct EpisodeSlices {
    chapter_number: i64,
    head: String,
    middle: String,
    tail: String,
    intra_head: String,
    intra_middle: String,
    intra_tail: String,
}

fn compare_batch_paragraphs(group: &[Chapter], threshold: f64) -> (Vec<OverlapFinding>, f64) {
    let mut findings = Vec::new();
    let mut max_sim = 0.0_f64;

    for i in 0..group.len() {
        let paras_a: Vec<&str> = group[i]
            .draft_content
            .split("\n\n")
            .filter(|p| p.chars().count() >= 40)
            .collect();

        for j in (i + 1)..group.len() {
            let paras_b: Vec<&str> = group[j]
                .draft_content
                .split("\n\n")
                .filter(|p| p.chars().count() >= 40)
                .collect();

            for pa in &paras_a {
                for pb in &paras_b {
                    let sim = compute_ngram_jaccard(pa, pb, 5);
                    max_sim = max_sim.max(sim);
                    if sim >= threshold {
                        findings.push(OverlapFinding {
                            source_chapter: group[i].chapter_number,
                            target_chapter: group[j].chapter_number,
                            excerpt: head_chars(pa, 80),
                            reason: format!("연속 회차 문단 5-gram 유사도 {sim:.2} 초과"),
                            similarity: sim,
                        });
                    }
                }
            }
        }
    }

    (findings, max_sim)
}

fn compare_episode_slices_for(
    slices: &[EpisodeSlices],
    target_chapter: Option<i64>,
    threshold: f64,
) -> (Vec<OverlapFinding>, f64) {
    let mut findings = Vec::new();
    let mut max_sim = 0.0_f64;

    for (idx, s) in slices.iter().enumerate() {
        // 1) Disjoint intra-episode slice comparison (Head vs Middle vs Tail)
        if target_chapter.is_none_or(|t| s.chapter_number == t) {
            let intra_pairs = [
                ("앞부분-중간", &s.intra_head, &s.intra_middle),
                ("중간-마지막", &s.intra_middle, &s.intra_tail),
                ("앞부분-마지막", &s.intra_head, &s.intra_tail),
            ];
            for (label, a, b) in intra_pairs {
                if a.is_empty() || b.is_empty() {
                    continue;
                }
                let sim = compute_ngram_jaccard(a, b, 5);
                max_sim = max_sim.max(sim);
                if sim >= threshold {
                    findings.push(OverlapFinding {
                        source_chapter: s.chapter_number,
                        target_chapter: s.chapter_number,
                        excerpt: head_chars(a, 80),
                        reason: format!("동일 회차 내 {label} 슬라이스 중복 (유사도 {sim:.2})"),
                        similarity: sim,
                    });
                }
            }
        }

        // 2) Cross-episode slice comparison
        for other in slices.iter().skip(idx + 1) {
            if target_chapter.is_some_and(|t| s.chapter_number != t && other.chapter_number != t) {
                continue;
            }
            let pairs = [
                ("앞부분", &s.head, &other.head),
                ("중간", &s.middle, &other.middle),
                ("마지막", &s.tail, &other.tail),
                ("직전끝-다음앞", &s.tail, &other.head),
            ];
            for (label, a, b) in pairs {
                let sim = compute_ngram_jaccard(a, b, 5);
                max_sim = max_sim.max(sim);
                if sim >= threshold {
                    findings.push(OverlapFinding {
                        source_chapter: s.chapter_number,
                        target_chapter: other.chapter_number,
                        excerpt: head_chars(a, 80),
                        reason: format!("타 회차 {label} 슬라이스 교차 중복 (유사도 {sim:.2})"),
                        similarity: sim,
                    });
                }
            }
        }
    }

    (findings, max_sim)
}

#[allow(clippy::too_many_arguments)]
async fn run_llm_overlap_check(
    ctx: &PipelineContext<'_>,
    model: &str,
    context_limit: u32,
    profile: &ModelProfile,
    check_mode: &str,
    chapter_range: &str,
    segments: &[serde_json::Value],
    cancel: CancellationToken,
) -> CoreResult<Vec<OverlapFinding>> {
    let prompt = ctx.prompts.render(
        "overlap_audit.j2",
        json!({
            "check_mode": check_mode,
            "chapter_range": chapter_range,
            "segments": segments,
        }),
    )?;

    let req = LlmRequest {
        model: model.to_string(),
        messages: vec![
            ChatMessage::system(
                "당신은 한국어 장편 소설의 중복 서술을 찾아내는 정밀 편집 감사기입니다.",
            ),
            ChatMessage::user(prompt),
        ],
        sampling: profile.sampling_for_stage5_audit(context_limit),
        num_ctx: Some(context_limit),
        stop: Vec::new(),
    };

    let (resp, _) = ctx
        .provider
        .generate_structured_cancellable::<LlmOverlapAuditResponse>(
            req,
            "LlmOverlapAuditResponse",
            cancel,
        )
        .await?;

    if resp.has_issues {
        Ok(resp.findings)
    } else {
        Ok(Vec::new())
    }
}
