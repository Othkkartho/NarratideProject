//! `minijinja` prompt template loader and renderer with embedded Korean defaults
//! and optional filesystem override directory.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use minijinja::Environment;
use serde::Serialize;

use crate::error::{CoreError, CoreResult};

const BUILTIN_TEMPLATES: &[(&str, &str)] = &[
    (
        "title_slug.j2",
        include_str!("../../../../prompts/title_slug.j2"),
    ),
    (
        "synopsis.j2",
        include_str!("../../../../prompts/synopsis.j2"),
    ),
    (
        "synopsis_extract.j2",
        include_str!("../../../../prompts/synopsis_extract.j2"),
    ),
    (
        "treatment_arc.j2",
        include_str!("../../../../prompts/treatment_arc.j2"),
    ),
    (
        "beat_draft.j2",
        include_str!("../../../../prompts/beat_draft.j2"),
    ),
    (
        "beat_continue.j2",
        include_str!("../../../../prompts/beat_continue.j2"),
    ),
    (
        "post_extract.j2",
        include_str!("../../../../prompts/post_extract.j2"),
    ),
    (
        "arc_summary.j2",
        include_str!("../../../../prompts/arc_summary.j2"),
    ),
    (
        "overlap_audit.j2",
        include_str!("../../../../prompts/overlap_audit.j2"),
    ),
    (
        "proofread_patch.j2",
        include_str!("../../../../prompts/proofread_patch.j2"),
    ),
];

/// Renders external `.j2` novel-writing prompt templates via `minijinja`.
#[derive(Debug, Clone)]
pub struct PromptEngine {
    templates: HashMap<String, String>,
    override_dir: Option<PathBuf>,
}

impl Default for PromptEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl PromptEngine {
    /// Creates a `PromptEngine` preloaded with all 9 built-in Korean novel templates.
    pub fn new() -> Self {
        let mut templates = HashMap::with_capacity(BUILTIN_TEMPLATES.len());
        for &(name, src) in BUILTIN_TEMPLATES {
            templates.insert(name.to_string(), src.to_string());
        }
        Self {
            templates,
            override_dir: None,
        }
    }

    /// Creates a `PromptEngine` that overrides built-in templates with matching files
    /// found under `dir` (if `dir` exists).
    pub fn with_override_dir(dir: impl AsRef<Path>) -> CoreResult<Self> {
        let mut engine = Self::new();
        let dir_path = dir.as_ref();
        engine.override_dir = Some(dir_path.to_path_buf());

        if dir_path.is_dir() {
            for &(name, _) in BUILTIN_TEMPLATES {
                let candidate = dir_path.join(name);
                if candidate.is_file() {
                    let custom = fs::read_to_string(&candidate)?;
                    engine.templates.insert(name.to_string(), custom);
                }
            }
        }
        Ok(engine)
    }

    /// Lists all registered template names.
    pub fn template_names(&self) -> Vec<&str> {
        let mut names: Vec<&str> = self.templates.keys().map(String::as_str).collect();
        names.sort_unstable();
        names
    }

    /// Renders `template_name` with the serializable context `ctx`.
    pub fn render<C: Serialize>(&self, template_name: &str, ctx: C) -> CoreResult<String> {
        let source = self
            .templates
            .get(template_name)
            .ok_or_else(|| CoreError::NotFound(format!("prompt template '{template_name}'")))?;

        let mut env = Environment::new();
        env.add_template(template_name, source)?;
        let tmpl = env.get_template(template_name)?;
        let rendered = tmpl.render(ctx)?;
        Ok(rendered)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn renders_all_ten_builtin_templates() {
        let engine = PromptEngine::new();
        assert_eq!(engine.template_names().len(), 10);

        let ts = engine
            .render(
                "title_slug.j2",
                json!({ "topic_prompt": "북부 관문의 비밀을 쫓는 판타지 미스터리" }),
            )
            .unwrap();
        assert!(ts.contains("slug"));

        let syn = engine
            .render(
                "synopsis.j2",
                json!({
                    "system_prompt": "한국어 판타지 작가",
                    "title": "설원의 밤",
                    "target_chapters": 50,
                    "chapter_min_chars": 2500,
                    "chapter_max_chars": 5500,
                    "topic_prompt": "몰락한 기사의 귀환"
                }),
            )
            .unwrap();
        assert!(syn.contains("배경 설정"));
        assert!(syn.contains("문체 가이드"));

        let syn_ext = engine
            .render("synopsis_extract.j2", json!({ "synopsis_text": "원문" }))
            .unwrap();
        assert!(syn_ext.contains("initial_plot_threads"));

        let trt = engine
            .render(
                "treatment_arc.j2",
                json!({
                    "system_prompt": "규칙",
                    "title": "설원의 밤",
                    "genre": "판타지",
                    "pov": "3인칭",
                    "style_guide": "건조체",
                    "worldbuilding": "설원",
                    "synopsis_text": "시놉시스",
                    "characters": [{ "name": "민호", "role": "주인공", "static_profile": "기사" }],
                    "previous_arc_summary": null,
                    "previous_episode_treatment": null,
                    "open_plot_threads": [],
                    "start_chapter": 1,
                    "end_chapter": 5,
                    "default_target_chars": 3500
                }),
            )
            .unwrap();
        assert!(trt.contains("1편 ~ 5편"));
        assert!(trt.contains("핵심 대사"));

        let draft = engine
            .render(
                "beat_draft.j2",
                json!({
                    "system_prompt": "규칙",
                    "pov": "3인칭 제한",
                    "style_guide": "간결체",
                    "worldbuilding": "북부",
                    "characters": [],
                    "arc_summaries": [],
                    "recent_brief_summaries": [],
                    "prev_chapter_detailed": null,
                    "prev_chapter_ending_tail": "",
                    "active_plot_threads": [],
                    "chapter_number": 1,
                    "chapter_title": "1화",
                    "current_treatment": "트리트먼트",
                    "key_dialogues": ["가자."],
                    "beat_order": 1,
                    "total_beats": 4,
                    "rolling_tail": "",
                    "beat_target_chars": 1000,
                    "current_beat_instruction": "여관 도착",
                    "next_beat_preview": "기습",
                    "anti_repetition_hint": null
                }),
            )
            .unwrap();
        assert!(draft.contains("Show, Don't Tell"));
        assert!(draft.contains("경계 엄수"));

        let cont_trunc = engine
            .render(
                "beat_continue.j2",
                json!({
                    "system_prompt": "규칙",
                    "chapter_number": 1,
                    "beat_order": 1,
                    "current_beat_instruction": "도착",
                    "next_beat_preview": null,
                    "tail_excerpt": "바람이 불어왔",
                    "mode": "truncation",
                    "current_chars": 500,
                    "target_chars": 1000,
                    "needed_chars": 500
                }),
            )
            .unwrap();
        assert!(cont_trunc.contains("문장 완결 복구"));

        let cont_exp = engine
            .render(
                "beat_continue.j2",
                json!({
                    "system_prompt": "규칙",
                    "chapter_number": 1,
                    "beat_order": 1,
                    "current_beat_instruction": "도착",
                    "next_beat_preview": null,
                    "tail_excerpt": "그는 문을 열었다.",
                    "mode": "expand",
                    "current_chars": 500,
                    "target_chars": 1000,
                    "needed_chars": 500
                }),
            )
            .unwrap();
        assert!(cont_exp.contains("묘사 및 장면 보강"));

        let post = engine
            .render(
                "post_extract.j2",
                json!({
                    "chapter_number": 1,
                    "chapter_title": "1화",
                    "chapter_text": "본문",
                    "existing_characters": [],
                    "active_plot_threads": []
                }),
            )
            .unwrap();
        assert!(post.contains("resolved_plot_threads"));

        let arc = engine
            .render(
                "arc_summary.j2",
                json!({
                    "start_chapter": 1,
                    "end_chapter": 5,
                    "arc_index": 1,
                    "chapters": [{ "chapter_number": 1, "title": "1화", "summary_detailed": "요약" }]
                }),
            )
            .unwrap();
        assert!(arc.contains("아크 1"));

        let ovl = engine
            .render(
                "overlap_audit.j2",
                json!({
                    "check_mode": "SLICE_COMPARE",
                    "chapter_range": "1-3",
                    "segments": [{ "label": "1편 앞부분", "text": "본문" }]
                }),
            )
            .unwrap();
        assert!(ovl.contains("SLICE_COMPARE"));

        let proof = engine
            .render(
                "proofread_patch.j2",
                json!({
                    "pov": "3인칭",
                    "style_guide": "간결체",
                    "context_before": null,
                    "overlap_findings": ["1편 <-> 2편 (유사도 0.42): 중복 서술"],
                    "chapter_number": 1,
                    "paragraphs": [{ "index": 1, "text": "그의 regret.", "hints": "영문 포함" }],
                    "context_after": null
                }),
            )
            .unwrap();
        assert!(proof.contains("Preserve-First"));
        assert!(proof.contains("FOREIGN_SCRIPT"));
        assert!(proof.contains("5단계 사전 중복·반복 검증 알림"));
    }

    #[test]
    fn supports_external_override_directory() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("synopsis.j2"), "커스텀 템플릿: {{ title }}").unwrap();

        let engine = PromptEngine::with_override_dir(dir.path()).unwrap();
        let out = engine
            .render("synopsis.j2", json!({ "title": "테스트" }))
            .unwrap();
        assert_eq!(out, "커스텀 템플릿: 테스트");
    }

    #[test]
    fn renders_custom_genre_and_glossary_terms() {
        let engine = PromptEngine::new();
        let syn = engine
            .render(
                "synopsis.j2",
                json!({
                    "system_prompt": "무협 규칙",
                    "title": "검풍록",
                    "genre": "무협지",
                    "target_chapters": 30,
                    "chapter_min_chars": 2500,
                    "chapter_max_chars": 5500,
                    "topic_prompt": "천마신교와의 대결",
                    "glossary_terms": "- 내공: 단전의 기운\n- 경공: 보법"
                }),
            )
            .unwrap();
        assert!(syn.contains("무협지"));
        assert!(syn.contains("- 내공: 단전의 기운"));

        let draft = engine
            .render(
                "beat_draft.j2",
                json!({
                    "system_prompt": "규칙",
                    "genre": "무협지",
                    "glossary_terms": "- 진기: 경맥의 기운",
                    "pov": "3인칭",
                    "style_guide": "묵직한 호흡",
                    "worldbuilding": "중원",
                    "characters": [],
                    "arc_summaries": [],
                    "recent_brief_summaries": [],
                    "prev_chapter_detailed": null,
                    "prev_chapter_ending_tail": "",
                    "active_plot_threads": [],
                    "chapter_number": 1,
                    "chapter_title": "1화",
                    "current_treatment": "비무",
                    "key_dialogues": [],
                    "beat_order": 1,
                    "total_beats": 3,
                    "rolling_tail": "",
                    "beat_target_chars": 1000,
                    "current_beat_instruction": "초식 전개",
                    "next_beat_preview": null,
                    "anti_repetition_hint": null
                }),
            )
            .unwrap();
        assert!(draft.contains("[무협지 집필 절대 원칙]"));
        assert!(draft.contains("- 진기: 경맥의 기운"));
    }
}
