//! End-to-end Full-Auto pipeline orchestrator (Stages 1 through 6).

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::db::models::ProjectStage;
use crate::error::{CoreError, CoreResult};
use crate::events::PipelineEvent;
use crate::export::{export_project, ExportFormat};
use crate::pipeline::drafting::draft_all_remaining;
use crate::pipeline::overlap::{audit_project_overlaps_cancellable, OverlapAuditOptions};
use crate::pipeline::proofread::{proofread_all_chapters_cancellable, ProofreadConfig};
use crate::pipeline::synopsis::{generate_synopsis, sync_synopsis_from_file};
use crate::pipeline::treatment::generate_treatments_cancellable;
use crate::pipeline::PipelineContext;

/// Configuration options for [`run_full_auto_pipeline`].
#[derive(Debug, Clone)]
pub struct FullAutoConfig {
    /// First pipeline stage to run (`1..=6`, default `1`).
    pub start_stage: u8,
    /// Last pipeline stage to run (`1..=6`, default `6`).
    pub end_stage: u8,
    /// Whether Stage 5A (cross-episode overlap audit) is executed when Stage 5 is in range.
    pub include_overlap_audit: bool,
    /// Whether Stage 5B (surgical proofreading) is executed when Stage 5 is in range.
    pub include_proofread: bool,
    pub overlap_options: OverlapAuditOptions,
    pub proofread_config: ProofreadConfig,
    pub export_txt: bool,
}

impl Default for FullAutoConfig {
    fn default() -> Self {
        Self {
            start_stage: 1,
            end_stage: 6,
            include_overlap_audit: true,
            include_proofread: true,
            overlap_options: OverlapAuditOptions::default(),
            proofread_config: ProofreadConfig::default(),
            export_txt: true,
        }
    }
}

impl FullAutoConfig {
    /// Validates stage range bounds (`1 <= start_stage <= end_stage <= 6`).
    pub fn validate(&self) -> CoreResult<()> {
        if !(1..=6).contains(&self.start_stage) || !(1..=6).contains(&self.end_stage) {
            return Err(CoreError::Validation(format!(
                "Full-Auto stage range ({}..={}) must be within 1..=6",
                self.start_stage, self.end_stage
            )));
        }
        if self.start_stage > self.end_stage {
            return Err(CoreError::Validation(format!(
                "start_stage ({}) cannot exceed end_stage ({})",
                self.start_stage, self.end_stage
            )));
        }
        Ok(())
    }
}

/// Summary returned after [`run_full_auto_pipeline`] completes the configured stage range.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FullAutoResult {
    pub project_id: i64,
    pub title: String,
    pub slug: String,
    pub chapters_drafted: usize,
    pub overlap_findings: usize,
    pub chapters_proofread: usize,
    pub exported_paths: Vec<String>,
    #[serde(default)]
    pub skipped_stages: Vec<String>,
}

/// Executes or resumes the novel authoring pipeline across `cfg.start_stage..=cfg.end_stage`.
pub async fn run_full_auto_pipeline(
    ctx: &PipelineContext<'_>,
    project_id: i64,
    cfg: &FullAutoConfig,
    cancel: CancellationToken,
) -> CoreResult<FullAutoResult> {
    cfg.validate()?;
    if cancel.is_cancelled() {
        return Err(CoreError::Cancelled(
            "full-auto pipeline cancelled before start".to_string(),
        ));
    }

    let project = ctx.db.get_project(project_id).await?;
    let in_range = |stage: u8| stage >= cfg.start_stage && stage <= cfg.end_stage;
    let mut skipped_stages = Vec::new();

    ctx.events.emit(PipelineEvent::StageStarted {
        project_id,
        stage: "full_auto".to_string(),
        message: format!(
            "Full-Auto 실행 시작 ({}→{}단계): {} (목표 {}편)",
            cfg.start_stage, cfg.end_stage, project.title, project.target_chapters
        ),
    });

    // Stage 2: Synopsis (generate if missing, otherwise sync manual edits if any).
    if in_range(2) {
        if project.synopsis_text.trim().is_empty() {
            generate_synopsis(ctx, project_id, cancel.clone()).await?;
        } else {
            let _ = sync_synopsis_from_file(ctx, project_id).await?;
        }
    } else {
        skipped_stages.push("synopsis".to_string());
        ctx.events.emit(PipelineEvent::StageSkipped {
            project_id,
            stage: "synopsis".to_string(),
            reason: "stage_range_excluded".to_string(),
        });
    }

    if cancel.is_cancelled() {
        return Err(CoreError::Cancelled(
            "full-auto pipeline cancelled after synopsis".to_string(),
        ));
    }

    // Stage 3: Arc-chunked treatments (generate if chapters haven't reached target count).
    if in_range(3) {
        let refreshed_for_trt = ctx.db.get_project(project_id).await?;
        if refreshed_for_trt.synopsis_text.trim().is_empty() {
            return Err(CoreError::InvalidState(
                "cannot run Stage 3 (treatment) before synopsis exists".to_string(),
            ));
        }
        let existing_chapters = ctx.db.list_chapters(project_id).await?;
        if existing_chapters.len() < refreshed_for_trt.target_chapters as usize {
            generate_treatments_cancellable(ctx, project_id, cancel.clone()).await?;
        }
    } else {
        skipped_stages.push("treatment".to_string());
        ctx.events.emit(PipelineEvent::StageSkipped {
            project_id,
            stage: "treatment".to_string(),
            reason: "stage_range_excluded".to_string(),
        });
    }

    if cancel.is_cancelled() {
        return Err(CoreError::Cancelled(
            "full-auto pipeline cancelled after treatment".to_string(),
        ));
    }

    // Stage 4: Beat-by-beat drafting for all remaining chapters.
    let drafted = if in_range(4) {
        draft_all_remaining(ctx, project_id, cancel.clone()).await?
    } else {
        skipped_stages.push("drafting".to_string());
        ctx.events.emit(PipelineEvent::StageSkipped {
            project_id,
            stage: "drafting".to_string(),
            reason: "stage_range_excluded".to_string(),
        });
        Vec::new()
    };

    if cancel.is_cancelled() {
        return Err(CoreError::Cancelled(
            "full-auto pipeline cancelled after drafting".to_string(),
        ));
    }

    // Stage 5A: Cross-episode overlap & foreign-script audit.
    let overlap_findings = if in_range(5) && cfg.include_overlap_audit {
        let overlap_summary = audit_project_overlaps_cancellable(
            ctx,
            project_id,
            &cfg.overlap_options,
            cancel.clone(),
        )
        .await?;
        overlap_summary.total_findings
    } else {
        skipped_stages.push("overlap_audit".to_string());
        ctx.events.emit(PipelineEvent::StageSkipped {
            project_id,
            stage: "overlap_audit".to_string(),
            reason: if in_range(5) {
                "disabled_by_user".to_string()
            } else {
                "stage_range_excluded".to_string()
            },
        });
        0
    };

    if cancel.is_cancelled() {
        return Err(CoreError::Cancelled(
            "full-auto pipeline cancelled after overlap audit".to_string(),
        ));
    }

    // Stage 5B: Surgical paragraph-level proofreading.
    let chapters_proofread = if in_range(5) && cfg.include_proofread {
        let proof_summaries = proofread_all_chapters_cancellable(
            ctx,
            project_id,
            &cfg.proofread_config,
            cancel.clone(),
        )
        .await?;
        proof_summaries.len()
    } else {
        skipped_stages.push("proofread".to_string());
        ctx.events.emit(PipelineEvent::StageSkipped {
            project_id,
            stage: "proofread".to_string(),
            reason: if in_range(5) {
                "disabled_by_user".to_string()
            } else {
                "stage_range_excluded".to_string()
            },
        });
        0
    };

    if cancel.is_cancelled() {
        return Err(CoreError::Cancelled(
            "full-auto pipeline cancelled before export".to_string(),
        ));
    }

    // Stage 6: Export final manuscript.
    let mut exported_paths = Vec::new();
    if in_range(6) && cfg.export_txt {
        ctx.events.emit(PipelineEvent::StageStarted {
            project_id,
            stage: "export".to_string(),
            message: "최종 원고 병합 내보내기 시작".to_string(),
        });
        let path = export_project(ctx.db, ctx.storage, project_id, ExportFormat::Txt).await?;
        exported_paths.push(path.display().to_string());
        ctx.db
            .update_project_stage(project_id, ProjectStage::Completed)
            .await?;
        ctx.events.emit(PipelineEvent::StageCompleted {
            project_id,
            stage: "export".to_string(),
        });
    } else {
        skipped_stages.push("export".to_string());
        ctx.events.emit(PipelineEvent::StageSkipped {
            project_id,
            stage: "export".to_string(),
            reason: if in_range(6) {
                "disabled_by_user".to_string()
            } else {
                "stage_range_excluded".to_string()
            },
        });
    }

    ctx.events.emit(PipelineEvent::StageCompleted {
        project_id,
        stage: "full_auto".to_string(),
    });

    let refreshed = ctx.db.get_project(project_id).await?;
    Ok(FullAutoResult {
        project_id,
        title: refreshed.title,
        slug: refreshed.slug,
        chapters_drafted: drafted.len(),
        overlap_findings,
        chapters_proofread,
        exported_paths,
        skipped_stages,
    })
}
