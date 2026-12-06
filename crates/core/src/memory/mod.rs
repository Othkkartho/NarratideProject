//! 3-Tier Hierarchical Memory builder and 5-step budget trimmer.

pub mod budget;

use serde::{Deserialize, Serialize};

use crate::config::ModelProfile;
use crate::db::models::{Chapter, ChapterBeat, PlotThreadStatus, Project};
use crate::db::Database;
use crate::error::CoreResult;
use crate::memory::budget::{TokenBudget, TokenEstimator};

const MIN_PROTECTED_ROLLING_TAIL_CHARS: usize = 350;

/// Character entry included in Tier 1 Story Bible memory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryCharacter {
    pub id: i64,
    pub name: String,
    pub role: String,
    pub static_profile: String,
    pub dynamic_state_json: String,
    pub appearing_in_chapter: bool,
}

/// Compressed summary for recent chapters (`N-2` ~ `N-W`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentChapterSummary {
    pub chapter_number: i64,
    pub title: String,
    pub summary_brief: String,
}

/// Five-chapter compressed arc summary for long-term memory (`1` ~ `N-W-1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArcSummaryItem {
    pub arc_index: i64,
    pub start_chapter: i64,
    pub end_chapter: i64,
    pub summary_text: String,
}

/// Unresolved plot thread / foreshadowing entry for Tier 3 memory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlotThreadItem {
    pub id: i64,
    pub title: String,
    pub description: String,
    pub introduced_chapter: i64,
    pub status: PlotThreadStatus,
}

/// Budget-fitted 3-Tier context ready to render into `beat_draft.j2`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssembledContext {
    // --- Protected Core (never trimmed) ---
    pub system_prompt: String,
    pub genre: String,
    pub pov: String,
    pub style_guide: String,
    pub worldbuilding: String,
    pub chapter_number: i64,
    pub chapter_title: String,
    pub current_treatment: String,
    pub key_dialogues: Vec<String>,
    pub beat_order: i64,
    pub total_beats: usize,
    pub current_beat_instruction: String,
    pub beat_target_chars: i64,
    pub next_beat_preview: Option<String>,

    // --- Trimmable 3-Tier Memory ---
    pub glossary_terms: String,
    pub characters: Vec<MemoryCharacter>,
    pub prev_chapter_detailed: Option<String>,
    pub prev_chapter_ending_tail: String,
    pub recent_brief_summaries: Vec<RecentChapterSummary>,
    pub arc_summaries: Vec<ArcSummaryItem>,
    pub active_plot_threads: Vec<PlotThreadItem>,
    pub rolling_tail: String,

    // --- Budget Diagnostics ---
    pub estimated_tokens: u32,
    pub input_budget: u32,
    pub applied_trims: Vec<String>,
}

/// Builds 3-Tier hierarchical memory for beat drafting and enforces token budgets.
pub struct MemoryBuilder;

impl MemoryBuilder {
    /// Assembles Tier 1/2/3 memory from SQLite for `chapter` + `beat` and trims to budget.
    #[allow(clippy::too_many_arguments)]
    pub async fn assemble_for_beat(
        db: &Database,
        project: &Project,
        profile: &ModelProfile,
        chapter: &Chapter,
        beat: &ChapterBeat,
        total_beats: usize,
        prev_beat_tail: &str,
        next_beat_preview: Option<String>,
    ) -> CoreResult<AssembledContext> {
        Self::assemble_for_beat_with_glossary(
            db,
            project,
            profile,
            chapter,
            beat,
            total_beats,
            prev_beat_tail,
            next_beat_preview,
            "",
        )
        .await
    }

    /// Assembles Tier 1/2/3 memory including formatted genre glossary terms.
    #[allow(clippy::too_many_arguments)]
    pub async fn assemble_for_beat_with_glossary(
        db: &Database,
        project: &Project,
        profile: &ModelProfile,
        chapter: &Chapter,
        beat: &ChapterBeat,
        total_beats: usize,
        prev_beat_tail: &str,
        next_beat_preview: Option<String>,
        glossary_terms: &str,
    ) -> CoreResult<AssembledContext> {
        let all_characters = db.list_characters(project.id).await?;
        let beat_char_ids: Vec<i64> =
            serde_json::from_str(&beat.character_ids_json).unwrap_or_default();

        let characters: Vec<MemoryCharacter> = all_characters
            .into_iter()
            .map(|c| {
                let appearing = beat_char_ids.contains(&c.id)
                    || chapter.treatment_text.contains(&c.name)
                    || beat.instruction.contains(&c.name);
                MemoryCharacter {
                    id: c.id,
                    name: c.name,
                    role: c.role,
                    static_profile: c.static_profile,
                    dynamic_state_json: c.dynamic_state_json,
                    appearing_in_chapter: appearing,
                }
            })
            .collect();

        let chapters = db.list_chapters(project.id).await?;
        let window = i64::from(profile.summary_tier2_window.max(1));
        let cur_num = chapter.chapter_number;

        let mut prev_chapter_detailed = None;
        let mut prev_chapter_ending_tail = String::new();
        let mut recent_brief_summaries = Vec::new();

        for ch in chapters {
            if ch.chapter_number >= cur_num {
                continue;
            }
            if ch.chapter_number == cur_num - 1 {
                if !ch.summary_detailed.trim().is_empty() {
                    prev_chapter_detailed = Some(ch.summary_detailed);
                } else if !ch.summary_brief.trim().is_empty() {
                    prev_chapter_detailed = Some(ch.summary_brief);
                }
                prev_chapter_ending_tail =
                    tail_chars(&ch.ending_tail, profile.rolling_tail_chars as usize);
            } else if ch.chapter_number >= cur_num - window && !ch.summary_brief.trim().is_empty() {
                recent_brief_summaries.push(RecentChapterSummary {
                    chapter_number: ch.chapter_number,
                    title: ch.title,
                    summary_brief: ch.summary_brief,
                });
            }
        }

        // Only inject arc summaries covering chapters older than the Tier 2 window.
        let tier2_oldest = (cur_num - window).max(1);
        let arc_summaries: Vec<ArcSummaryItem> = db
            .list_arc_summaries(project.id)
            .await?
            .into_iter()
            .filter(|a| a.end_chapter < tier2_oldest || cur_num > 5 && a.end_chapter < cur_num)
            .map(|a| ArcSummaryItem {
                arc_index: a.arc_index,
                start_chapter: a.start_chapter,
                end_chapter: a.end_chapter,
                summary_text: a.summary_text,
            })
            .collect();

        let active_plot_threads: Vec<PlotThreadItem> = db
            .list_active_plot_threads(project.id)
            .await?
            .into_iter()
            .map(|p| PlotThreadItem {
                id: p.id,
                title: p.title,
                description: p.description,
                introduced_chapter: p.introduced_chapter,
                status: p.status,
            })
            .collect();

        let key_dialogues: Vec<String> =
            serde_json::from_str(&chapter.key_dialogues_json).unwrap_or_default();

        let reserved_out = profile
            .sampling_for_stage4_prose(project.context_limit as u32, false)
            .max_tokens;
        let budget = TokenBudget::new(project.context_limit as u32, reserved_out);
        let estimator = TokenEstimator::new(project.ko_tokens_per_char);

        let mut ctx = AssembledContext {
            system_prompt: project.system_prompt.clone(),
            genre: project.genre.clone(),
            pov: project.pov.clone(),
            style_guide: project.style_guide.clone(),
            worldbuilding: project.worldbuilding.clone(),
            chapter_number: chapter.chapter_number,
            chapter_title: chapter.title.clone(),
            current_treatment: chapter.treatment_text.clone(),
            key_dialogues,
            beat_order: beat.beat_order,
            total_beats,
            current_beat_instruction: beat.instruction.clone(),
            beat_target_chars: beat.target_chars,
            next_beat_preview,
            glossary_terms: glossary_terms.to_string(),
            characters,
            prev_chapter_detailed,
            prev_chapter_ending_tail,
            recent_brief_summaries,
            arc_summaries,
            active_plot_threads,
            rolling_tail: tail_chars(prev_beat_tail, profile.rolling_tail_chars as usize),
            estimated_tokens: 0,
            input_budget: budget.input_budget(),
            applied_trims: Vec::new(),
        };

        Self::fit_to_budget(&mut ctx, &estimator);
        Ok(ctx)
    }

    /// Applies the 5-step hierarchical trimming policy until `estimated_tokens <= input_budget`
    /// or no non-protected field can be trimmed further.
    pub fn fit_to_budget(ctx: &mut AssembledContext, estimator: &TokenEstimator) {
        ctx.estimated_tokens = estimate_context_tokens(ctx, estimator);

        while ctx.estimated_tokens > ctx.input_budget {
            // 1. Trim oldest arc summaries.
            if !ctx.arc_summaries.is_empty() {
                ctx.arc_summaries.remove(0);
                ctx.applied_trims
                    .push("trimmed_oldest_arc_summary".to_string());
            }
            // 2. Drop characters not appearing in the current chapter.
            else if ctx.characters.iter().any(|c| !c.appearing_in_chapter) {
                ctx.characters.retain(|c| c.appearing_in_chapter);
                ctx.applied_trims
                    .push("dropped_non_appearing_characters".to_string());
            }
            // 3. Trim oldest recent brief summary (keeping N-1 detailed summary).
            else if !ctx.recent_brief_summaries.is_empty() {
                ctx.recent_brief_summaries.remove(0);
                ctx.applied_trims
                    .push("trimmed_oldest_recent_summary".to_string());
            }
            // 4. Drop oldest OPEN plot thread first, preserving DEVELOPING/recent threads.
            else if let Some(idx) = ctx
                .active_plot_threads
                .iter()
                .position(|p| p.status == PlotThreadStatus::Open)
            {
                ctx.active_plot_threads.remove(idx);
                ctx.applied_trims
                    .push("trimmed_oldest_open_plot_thread".to_string());
            } else if !ctx.active_plot_threads.is_empty() {
                ctx.active_plot_threads.remove(0);
                ctx.applied_trims
                    .push("trimmed_oldest_developing_plot_thread".to_string());
            }
            // 5. Shrink prev_chapter_ending_tail and rolling_tail (protecting >= 350 chars of rolling_tail).
            else if shrink_tail_step(
                &mut ctx.prev_chapter_ending_tail,
                &mut ctx.rolling_tail,
                &mut ctx.applied_trims,
            ) {
                // Trimmed a tail slice.
            } else if !ctx.glossary_terms.is_empty() {
                ctx.glossary_terms.clear();
                ctx.applied_trims.push("dropped_glossary_terms".to_string());
            } else {
                break;
            }

            ctx.estimated_tokens = estimate_context_tokens(ctx, estimator);
        }
    }
}

fn shrink_tail_step(
    prev_chapter_tail: &mut String,
    rolling_tail: &mut String,
    trims: &mut Vec<String>,
) -> bool {
    let prev_chars = prev_chapter_tail.chars().count();
    if prev_chars > 400 {
        *prev_chapter_tail = tail_chars(prev_chapter_tail, 400);
        trims.push("shrunk_prev_chapter_tail_400".to_string());
        return true;
    }
    if prev_chars > 0 {
        prev_chapter_tail.clear();
        trims.push("dropped_prev_chapter_tail".to_string());
        return true;
    }

    let roll_chars = rolling_tail.chars().count();
    for target in [600_usize, 400, MIN_PROTECTED_ROLLING_TAIL_CHARS] {
        if roll_chars > target {
            *rolling_tail = tail_chars(rolling_tail, target);
            trims.push(format!("shrunk_rolling_tail_{target}"));
            return true;
        }
    }
    false
}

fn estimate_context_tokens(ctx: &AssembledContext, estimator: &TokenEstimator) -> u32 {
    let mut sum = 0_u32;
    sum += estimator.estimate_tokens(&ctx.system_prompt);
    sum += estimator.estimate_tokens(&ctx.genre);
    sum += estimator.estimate_tokens(&ctx.pov);
    sum += estimator.estimate_tokens(&ctx.style_guide);
    sum += estimator.estimate_tokens(&ctx.worldbuilding);
    sum += estimator.estimate_tokens(&ctx.glossary_terms);
    sum += estimator.estimate_tokens(&ctx.chapter_title);
    sum += estimator.estimate_tokens(&ctx.current_treatment);
    for d in &ctx.key_dialogues {
        sum += estimator.estimate_tokens(d);
    }
    sum += estimator.estimate_tokens(&ctx.current_beat_instruction);
    if let Some(next) = &ctx.next_beat_preview {
        sum += estimator.estimate_tokens(next);
    }
    for ch in &ctx.characters {
        sum += estimator.estimate_tokens(&ch.name);
        sum += estimator.estimate_tokens(&ch.role);
        sum += estimator.estimate_tokens(&ch.static_profile);
        sum += estimator.estimate_tokens(&ch.dynamic_state_json);
    }
    if let Some(prev) = &ctx.prev_chapter_detailed {
        sum += estimator.estimate_tokens(prev);
    }
    sum += estimator.estimate_tokens(&ctx.prev_chapter_ending_tail);
    for r in &ctx.recent_brief_summaries {
        sum += estimator.estimate_tokens(&r.title);
        sum += estimator.estimate_tokens(&r.summary_brief);
    }
    for a in &ctx.arc_summaries {
        sum += estimator.estimate_tokens(&a.summary_text);
    }
    for p in &ctx.active_plot_threads {
        sum += estimator.estimate_tokens(&p.title);
        sum += estimator.estimate_tokens(&p.description);
    }
    sum += estimator.estimate_tokens(&ctx.rolling_tail);
    // Account for template labels/structural headers overhead (~180 tokens).
    sum + 180
}

/// Extracts the trailing `max_chars` Unicode characters safely at a UTF-8 char boundary.
pub fn tail_chars(text: &str, max_chars: usize) -> String {
    if max_chars == 0 || text.is_empty() {
        return String::new();
    }
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_string();
    }
    let skip = total - max_chars;
    match text.char_indices().nth(skip) {
        Some((idx, _)) => text[idx..].to_string(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_context(input_budget: u32) -> AssembledContext {
        let long_hangul = "가".repeat(400);
        AssembledContext {
            system_prompt: "고정 시스템 프롬프트".to_string(),
            genre: "판타지".to_string(),
            pov: "3인칭 제한 시점".to_string(),
            style_guide: "간결한 문체".to_string(),
            worldbuilding: "북부 설원".to_string(),
            chapter_number: 12,
            chapter_title: "12화. 성문".to_string(),
            current_treatment: "현재 화 트리트먼트 핵심 사건".to_string(),
            key_dialogues: vec!["물러서지 않는다.".to_string()],
            beat_order: 2,
            total_beats: 4,
            current_beat_instruction: "현재 비트 지시사항".to_string(),
            beat_target_chars: 1100,
            next_beat_preview: Some("다음 비트 예고".to_string()),
            glossary_terms: String::new(),
            characters: vec![
                MemoryCharacter {
                    id: 1,
                    name: "강민호".to_string(),
                    role: "주인공".to_string(),
                    static_profile: "기사".to_string(),
                    dynamic_state_json: "{}".to_string(),
                    appearing_in_chapter: true,
                },
                MemoryCharacter {
                    id: 2,
                    name: "비등장인물".to_string(),
                    role: "조연".to_string(),
                    static_profile: long_hangul.clone(),
                    dynamic_state_json: "{}".to_string(),
                    appearing_in_chapter: false,
                },
            ],
            prev_chapter_detailed: Some("직전 화 상세 요약".to_string()),
            prev_chapter_ending_tail: "직전".repeat(250), // 500 chars
            recent_brief_summaries: vec![RecentChapterSummary {
                chapter_number: 10,
                title: "10화".to_string(),
                summary_brief: long_hangul.clone(),
            }],
            arc_summaries: vec![ArcSummaryItem {
                arc_index: 1,
                start_chapter: 1,
                end_chapter: 5,
                summary_text: long_hangul,
            }],
            active_plot_threads: vec![
                PlotThreadItem {
                    id: 1,
                    title: "오래된 복선".to_string(),
                    description: "열쇠 ".repeat(80),
                    introduced_chapter: 1,
                    status: PlotThreadStatus::Open,
                },
                PlotThreadItem {
                    id: 2,
                    title: "진행 복선".to_string(),
                    description: "반역 ".repeat(80),
                    introduced_chapter: 8,
                    status: PlotThreadStatus::Developing,
                },
            ],
            rolling_tail: "직전비트".repeat(200), // 800 chars
            estimated_tokens: 0,
            input_budget,
            applied_trims: Vec::new(),
        }
    }

    #[test]
    fn trims_tiers_in_strict_priority_and_preserves_protected_core() {
        let est = TokenEstimator::default();
        // Force tight budget so all 5 trimming layers trigger down to protected rolling tail.
        let mut ctx = sample_context(750);
        MemoryBuilder::fit_to_budget(&mut ctx, &est);

        assert_eq!(ctx.system_prompt, "고정 시스템 프롬프트");
        assert_eq!(ctx.current_treatment, "현재 화 트리트먼트 핵심 사건");
        assert_eq!(ctx.current_beat_instruction, "현재 비트 지시사항");
        assert_eq!(ctx.next_beat_preview.as_deref(), Some("다음 비트 예고"));

        // Verify trimming order: arc -> non-appearing chars -> recent brief -> open thread -> developing -> tail
        let idx_arc = ctx
            .applied_trims
            .iter()
            .position(|s| s == "trimmed_oldest_arc_summary")
            .unwrap();
        let idx_char = ctx
            .applied_trims
            .iter()
            .position(|s| s == "dropped_non_appearing_characters")
            .unwrap();
        let idx_recent = ctx
            .applied_trims
            .iter()
            .position(|s| s == "trimmed_oldest_recent_summary")
            .unwrap();
        let idx_open = ctx
            .applied_trims
            .iter()
            .position(|s| s == "trimmed_oldest_open_plot_thread")
            .unwrap();
        let idx_tail = ctx
            .applied_trims
            .iter()
            .position(|s| s.starts_with("shrunk_"))
            .unwrap();

        assert!(idx_arc < idx_char);
        assert!(idx_char < idx_recent);
        assert!(idx_recent < idx_open);
        assert!(idx_open < idx_tail);

        // Appearing character and minimum 350-char rolling tail survive.
        assert_eq!(ctx.characters.len(), 1);
        assert_eq!(ctx.characters[0].name, "강민호");
        assert!(ctx.rolling_tail.chars().count() >= MIN_PROTECTED_ROLLING_TAIL_CHARS);
    }
}
