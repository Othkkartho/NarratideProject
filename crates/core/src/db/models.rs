//! Domain models, SQLite row mappings, and input DTOs.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sqlx::FromRow;

use crate::config::LlmProviderKind;

/// Overall project progression stage matching `projects.current_stage`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, sqlx::Type)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[sqlx(type_name = "TEXT", rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ProjectStage {
    TopicSetup,
    SynopsisGen,
    SynopsisReview,
    TreatmentGen,
    TreatmentReview,
    Drafting,
    OverlapAudit,
    Proofread,
    Completed,
}

/// Lifecycle status for each chapter/episode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, sqlx::Type)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[sqlx(type_name = "TEXT", rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ChapterStatus {
    Pending,
    TreatmentReady,
    Drafting,
    DraftReview,
    OverlapChecked,
    Revised,
    Completed,
}

/// Execution status for a single beat inside a chapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, sqlx::Type)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[sqlx(type_name = "TEXT", rename_all = "SCREAMING_SNAKE_CASE")]
pub enum BeatStatus {
    Pending,
    Generating,
    Completed,
    Failed,
}

/// Resolution status for foreshadowing/plot threads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, sqlx::Type)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[sqlx(type_name = "TEXT", rename_all = "SCREAMING_SNAKE_CASE")]
pub enum PlotThreadStatus {
    Open,
    Developing,
    Resolved,
}

/// Overlap audit mode (sliding batch of 2-3 episodes vs head/middle/tail slice comparison).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, sqlx::Type)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[sqlx(type_name = "TEXT", rename_all = "SCREAMING_SNAKE_CASE")]
pub enum OverlapCheckMode {
    BatchWindow,
    SliceCompare,
}

/// Resolution status of an overlap audit report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, sqlx::Type)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[sqlx(type_name = "TEXT", rename_all = "SCREAMING_SNAKE_CASE")]
pub enum OverlapStatus {
    Open,
    Resolved,
    Passed,
}

/// Classification of surgical proofreading edits.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema, sqlx::Type,
)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[sqlx(type_name = "TEXT", rename_all = "SCREAMING_SNAKE_CASE")]
pub enum PatchCategory {
    ForeignScript,
    AwkwardStyle,
    TypoWording,
    Repetition,
    Continuity,
}

/// Application outcome of a proofreading patch after guardrail verification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, sqlx::Type)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[sqlx(type_name = "TEXT", rename_all = "SCREAMING_SNAKE_CASE")]
pub enum PatchStatus {
    Applied,
    RejectedGuardrail,
    UserOverridden,
}

/// Mutable character state serialized into `characters.dynamic_state_json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DynamicCharacterState {
    pub location: String,
    pub condition: String,
    pub inventory: Vec<String>,
    pub relationships: BTreeMap<String, String>,
    pub current_goal: String,
}

/// Single overlap finding stored inside `overlap_reports.findings_json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct OverlapFinding {
    pub source_chapter: i64,
    pub target_chapter: i64,
    pub excerpt: String,
    pub reason: String,
    pub similarity: f64,
}

/// Row representation for `projects`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, FromRow)]
pub struct Project {
    pub id: i64,
    pub slug: String,
    pub title: String,
    pub topic_prompt: String,
    pub system_prompt: String,
    pub genre: String,
    pub pov: String,
    pub style_guide: String,
    pub worldbuilding: String,
    pub synopsis_text: String,
    pub synopsis_hash: String,
    pub target_chapters: i64,
    pub chapter_min_chars: i64,
    pub chapter_max_chars: i64,
    pub llm_provider: LlmProviderKind,
    pub llm_base_url: String,
    pub llm_model: String,
    pub model_profile_json: String,
    pub context_limit: i64,
    pub ko_tokens_per_char: f64,
    pub current_stage: ProjectStage,
    pub created_at: String,
    pub updated_at: String,
}

/// Input payload for creating a new project.
#[derive(Debug, Clone)]
pub struct NewProject {
    pub slug: String,
    pub title: String,
    pub genre: String,
    pub topic_prompt: String,
    pub system_prompt: String,
    pub target_chapters: i64,
    pub chapter_min_chars: i64,
    pub chapter_max_chars: i64,
    pub llm_provider: LlmProviderKind,
    pub llm_base_url: String,
    pub llm_model: String,
    pub model_profile_json: String,
    pub context_limit: i64,
}

/// Input payload for updating synopsis metadata extracted in Stage 2.
#[derive(Debug, Clone)]
pub struct SynopsisUpdate {
    pub genre: String,
    pub pov: String,
    pub style_guide: String,
    pub worldbuilding: String,
    pub synopsis_text: String,
    pub synopsis_hash: String,
}

/// Row representation for `characters`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, FromRow)]
pub struct Character {
    pub id: i64,
    pub project_id: i64,
    pub name: String,
    pub role: String,
    pub static_profile: String,
    pub dynamic_state_json: String,
    pub last_updated_chapter: i64,
}

/// Input payload for upserting a character.
#[derive(Debug, Clone)]
pub struct NewCharacter {
    pub project_id: i64,
    pub name: String,
    pub role: String,
    pub static_profile: String,
    pub dynamic_state_json: String,
    pub last_updated_chapter: i64,
}

/// Row representation for `chapters`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, FromRow)]
pub struct Chapter {
    pub id: i64,
    pub project_id: i64,
    pub chapter_number: i64,
    pub title: String,
    pub treatment_text: String,
    pub treatment_hash: String,
    pub key_dialogues_json: String,
    pub target_chars: i64,
    pub status: ChapterStatus,
    pub draft_content: String,
    pub draft_char_count: i64,
    pub revised_content: String,
    pub revised_char_count: i64,
    pub summary_detailed: String,
    pub summary_brief: String,
    pub ending_tail: String,
    pub updated_at: String,
}

/// Input payload for upserting a chapter treatment.
#[derive(Debug, Clone)]
pub struct NewChapter {
    pub project_id: i64,
    pub chapter_number: i64,
    pub title: String,
    pub treatment_text: String,
    pub treatment_hash: String,
    pub key_dialogues_json: String,
    pub target_chars: i64,
    pub status: ChapterStatus,
}

/// Row representation for `chapter_beats`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, FromRow)]
pub struct ChapterBeat {
    pub id: i64,
    pub chapter_id: i64,
    pub beat_order: i64,
    pub instruction: String,
    pub character_ids_json: String,
    pub target_chars: i64,
    pub generated_content: String,
    pub char_count: i64,
    pub status: BeatStatus,
    pub retry_count: i64,
    pub finish_reason: String,
    pub updated_at: String,
}

/// Input payload for inserting a beat into a chapter.
#[derive(Debug, Clone)]
pub struct NewChapterBeat {
    pub beat_order: i64,
    pub instruction: String,
    pub character_ids_json: String,
    pub target_chars: i64,
}

/// Row representation for `arc_summaries`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, FromRow)]
pub struct ArcSummary {
    pub id: i64,
    pub project_id: i64,
    pub arc_index: i64,
    pub start_chapter: i64,
    pub end_chapter: i64,
    pub summary_text: String,
    pub created_at: String,
}

/// Input payload for upserting a 5-chapter arc summary.
#[derive(Debug, Clone)]
pub struct NewArcSummary {
    pub project_id: i64,
    pub arc_index: i64,
    pub start_chapter: i64,
    pub end_chapter: i64,
    pub summary_text: String,
}

/// Row representation for `plot_threads`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, FromRow)]
pub struct PlotThread {
    pub id: i64,
    pub project_id: i64,
    pub title: String,
    pub description: String,
    pub introduced_chapter: i64,
    pub resolved_chapter: Option<i64>,
    pub status: PlotThreadStatus,
}

/// Input payload for creating a plot thread / foreshadowing entry.
#[derive(Debug, Clone)]
pub struct NewPlotThread {
    pub project_id: i64,
    pub title: String,
    pub description: String,
    pub introduced_chapter: i64,
    pub status: PlotThreadStatus,
}

/// Row representation for `overlap_reports`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, FromRow)]
pub struct OverlapReport {
    pub id: i64,
    pub project_id: i64,
    pub check_mode: OverlapCheckMode,
    pub chapter_range: String,
    pub similarity_score: f64,
    pub findings_json: String,
    pub status: OverlapStatus,
    pub created_at: String,
}

/// Input payload for recording an overlap audit report.
#[derive(Debug, Clone)]
pub struct NewOverlapReport {
    pub project_id: i64,
    pub check_mode: OverlapCheckMode,
    pub chapter_range: String,
    pub similarity_score: f64,
    pub findings_json: String,
    pub status: OverlapStatus,
}

/// Row representation for `revision_patches`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, FromRow)]
pub struct RevisionPatch {
    pub id: i64,
    pub chapter_id: i64,
    pub paragraph_index: i64,
    pub original_span: String,
    pub revised_span: String,
    pub category: PatchCategory,
    pub reason: String,
    pub similarity_ratio: f64,
    pub status: PatchStatus,
    pub created_at: String,
}

/// Input payload for recording a surgical proofreading patch.
#[derive(Debug, Clone)]
pub struct NewRevisionPatch {
    pub chapter_id: i64,
    pub paragraph_index: i64,
    pub original_span: String,
    pub revised_span: String,
    pub category: PatchCategory,
    pub reason: String,
    pub similarity_ratio: f64,
    pub status: PatchStatus,
}

/// Row representation for `generation_runs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, FromRow)]
pub struct GenerationRun {
    pub id: i64,
    pub project_id: i64,
    pub chapter_id: Option<i64>,
    pub beat_id: Option<i64>,
    pub stage: String,
    pub model_name: String,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub elapsed_ms: i64,
    pub finish_reason: String,
    pub aborted_repetition: i64,
    pub error_message: String,
    pub created_at: String,
}

/// Input payload for logging an LLM generation run.
#[derive(Debug, Clone)]
pub struct NewGenerationRun {
    pub project_id: i64,
    pub chapter_id: Option<i64>,
    pub beat_id: Option<i64>,
    pub stage: String,
    pub model_name: String,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub elapsed_ms: i64,
    pub finish_reason: String,
    pub aborted_repetition: bool,
    pub error_message: String,
}
