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
    pub overlap_options: OverlapAuditOptions,
    pub proofread_config: ProofreadConfig,
    pub export_txt: bool,
    pub export_md: bool,
}

impl Default for FullAutoConfig {
    fn default() -> Self {
        Self {
            overlap_options: OverlapAuditOptions::default(),
            proofread_config: ProofreadConfig::default(),
            export_txt: true,
            export_md: true,
        }
    }
}

/// Summary returned after [`run_full_auto_pipeline`] completes Stages 2 through 6.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FullAutoResult {
    pub project_id: i64,
    pub title: String,
    pub slug: String,
    pub chapters_drafted: usize,
    pub overlap_findings: usize,
    pub chapters_proofread: usize,
    pub exported_paths: Vec<String>,
}

/// Executes or resumes the complete novel authoring pipeline (Stages 2 → 6) automatically.
pub async fn run_full_auto_pipeline(
    ctx: &PipelineContext<'_>,
    project_id: i64,
    cfg: &FullAutoConfig,
    cancel: CancellationToken,
) -> CoreResult<FullAutoResult> {
    if cancel.is_cancelled() {
        return Err(CoreError::Cancelled(
            "full-auto pipeline cancelled before start".to_string(),
        ));
    }

    let project = ctx.db.get_project(project_id).await?;
    ctx.events.emit(PipelineEvent::StageStarted {
        project_id,
        stage: "full_auto".to_string(),
        message: format!(
            "Full-Auto 전체 집필 시작: {} (목표 {}편)",
            project.title, project.target_chapters
        ),
    });

    // Stage 2: Synopsis (generate if missing, otherwise sync manual edits if any).
    if project.synopsis_text.trim().is_empty() {
        generate_synopsis(ctx, project_id, cancel.clone()).await?;
    } else {
        let _ = sync_synopsis_from_file(ctx, project_id).await?;
    }

    if cancel.is_cancelled() {
        return Err(CoreError::Cancelled(
            "full-auto pipeline cancelled after synopsis".to_string(),
        ));
    }

    // Stage 3: Arc-chunked treatments (generate if chapters haven't reached target count).
    let existing_chapters = ctx.db.list_chapters(project_id).await?;
    if existing_chapters.len() < project.target_chapters as usize {
        generate_treatments_cancellable(ctx, project_id, cancel.clone()).await?;
    }

    if cancel.is_cancelled() {
        return Err(CoreError::Cancelled(
            "full-auto pipeline cancelled after treatment".to_string(),
        ));
    }

    // Stage 4: Beat-by-beat drafting for all remaining chapters.
    let drafted = draft_all_remaining(ctx, project_id, cancel.clone()).await?;

    if cancel.is_cancelled() {
        return Err(CoreError::Cancelled(
            "full-auto pipeline cancelled after drafting".to_string(),
        ));
    }

    // Stage 5A: Cross-episode overlap & foreign-script audit.
    let overlap_summary =
        audit_project_overlaps_cancellable(ctx, project_id, &cfg.overlap_options, cancel.clone())
            .await?;

    if cancel.is_cancelled() {
        return Err(CoreError::Cancelled(
            "full-auto pipeline cancelled after overlap audit".to_string(),
        ));
    }

    // Stage 5B: Surgical paragraph-level proofreading.
    let proof_summaries =
        proofread_all_chapters_cancellable(ctx, project_id, &cfg.proofread_config, cancel.clone())
            .await?;

    if cancel.is_cancelled() {
        return Err(CoreError::Cancelled(
            "full-auto pipeline cancelled before export".to_string(),
        ));
    }

    // Stage 6: Export final manuscript.
    ctx.events.emit(PipelineEvent::StageStarted {
        project_id,
        stage: "export".to_string(),
        message: "최종 원고 병합 내보내기 시작".to_string(),
    });

    let mut exported_paths = Vec::new();
    if cfg.export_txt {
        let path = export_project(ctx.db, ctx.storage, project_id, ExportFormat::Txt).await?;
        exported_paths.push(path.display().to_string());
    }
    if cfg.export_md {
        let path = export_project(ctx.db, ctx.storage, project_id, ExportFormat::Markdown).await?;
        exported_paths.push(path.display().to_string());
    }

    ctx.db
        .update_project_stage(project_id, ProjectStage::Completed)
        .await?;
    ctx.events.emit(PipelineEvent::StageCompleted {
        project_id,
        stage: "export".to_string(),
    });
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
        overlap_findings: overlap_summary.total_findings,
        chapters_proofread: proof_summaries.len(),
        exported_paths,
    })
}
