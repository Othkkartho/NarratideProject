//! Stage 1 & 2: Project workspace creation, synopsis generation, and file sync.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::config::{ModelProfile, ProjectConfig, SamplingPreset};
use crate::db::models::{
    DynamicCharacterState, NewCharacter, NewGenerationRun, NewPlotThread, NewProject,
    PlotThreadStatus, Project, ProjectStage, SynopsisUpdate,
};
use crate::db::Database;
use crate::error::{CoreError, CoreResult};
use crate::events::PipelineEvent;
use crate::llm::watchdog::WatchdogConfig;
use crate::llm::{stream_with_watchdog, ChatMessage, LlmProviderExt, LlmRequest};
use crate::pipeline::PipelineContext;
use crate::storage::ProjectStorage;

/// Structured synopsis entity payload extracted via `synopsis_extract.j2`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SynopsisExtraction {
    pub genre: String,
    pub pov: String,
    pub style_guide: String,
    pub worldbuilding: String,
    pub characters: Vec<ExtractedCharacter>,
    #[serde(default)]
    pub initial_plot_threads: Vec<ExtractedPlotThread>,
}

/// Character profile and initial state extracted from the synopsis.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ExtractedCharacter {
    pub name: String,
    pub role: String,
    pub static_profile: String,
    #[serde(default)]
    pub initial_location: String,
    #[serde(default)]
    pub initial_condition: String,
    #[serde(default)]
    pub initial_inventory: Vec<String>,
    #[serde(default)]
    pub initial_goal: String,
}

/// Initial foreshadowing/plot thread extracted from the synopsis.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ExtractedPlotThread {
    pub title: String,
    pub description: String,
}

/// Stage 1: Validates config, initializes `.txt` directory layout, and inserts the project into SQLite.
pub async fn create_project_workspace(
    db: &Database,
    storage: &ProjectStorage,
    config: &ProjectConfig,
    topic_prompt: &str,
    system_prompt: &str,
) -> CoreResult<Project> {
    config.validate()?;
    if topic_prompt.trim().is_empty() {
        return Err(CoreError::Validation(
            "topic_prompt cannot be empty".to_string(),
        ));
    }
    if system_prompt.trim().is_empty() {
        return Err(CoreError::Validation(
            "system_prompt cannot be empty".to_string(),
        ));
    }

    storage.init_layout()?;
    storage.write_project_toml(config)?;
    storage.write_prompts(topic_prompt, system_prompt)?;

    let profile_json = serde_json::to_string(&config.model_profile)?;
    db.create_project(&NewProject {
        slug: config.slug.clone(),
        title: config.title.clone(),
        topic_prompt: topic_prompt.to_string(),
        system_prompt: system_prompt.to_string(),
        target_chapters: i64::from(config.target_chapters),
        chapter_min_chars: i64::from(config.chapter_min_chars),
        chapter_max_chars: i64::from(config.chapter_max_chars),
        llm_provider: config.llm_provider,
        llm_base_url: config.llm_base_url.clone(),
        llm_model: config.llm_model.clone(),
        model_profile_json: profile_json,
        context_limit: i64::from(config.context_limit),
    })
    .await
}

/// Stage 2: Generates the Korean synopsis prose, extracts characters/plot threads,
/// and saves `01_synopsis/synopsis.txt` + `synopsis_structured.json`.
pub async fn generate_synopsis(
    ctx: &PipelineContext<'_>,
    project_id: i64,
    cancel: CancellationToken,
) -> CoreResult<Project> {
    let project = ctx.db.get_project(project_id).await?;
    let profile: ModelProfile = serde_json::from_str(&project.model_profile_json)?;

    ctx.db
        .update_project_stage(project.id, ProjectStage::SynopsisGen)
        .await?;
    ctx.events.emit(PipelineEvent::StageStarted {
        project_id: project.id,
        stage: "synopsis".to_string(),
        message: format!("시놉시스 생성 시작: {}", project.title),
    });

    let prompt = ctx.prompts.render(
        "synopsis.j2",
        json!({
            "system_prompt": project.system_prompt,
            "title": project.title,
            "target_chapters": project.target_chapters,
            "chapter_min_chars": project.chapter_min_chars,
            "chapter_max_chars": project.chapter_max_chars,
            "topic_prompt": project.topic_prompt,
        }),
    )?;

    let max_out = profile
        .safe_output_tokens
        .max(1_800)
        .min((project.context_limit as u32) / 2);

    let req = LlmRequest {
        model: project.llm_model.clone(),
        messages: vec![
            ChatMessage::system(project.system_prompt.clone()),
            ChatMessage::user(prompt),
        ],
        sampling: SamplingPreset::outline(max_out),
        num_ctx: Some(project.context_limit as u32),
        stop: Vec::new(),
    };

    let events = ctx.events;
    let out = stream_with_watchdog(
        ctx.provider,
        req,
        WatchdogConfig::default(),
        cancel,
        |chunk| {
            events.emit(PipelineEvent::StreamToken {
                chapter_number: None,
                beat_order: None,
                delta: chunk.delta.clone(),
                is_reasoning: chunk.is_reasoning,
            });
        },
    )
    .await?;

    let _ = ctx
        .db
        .record_generation_run(&NewGenerationRun {
            project_id: project.id,
            chapter_id: None,
            beat_id: None,
            stage: "synopsis".to_string(),
            model_name: out.meta.model.clone(),
            prompt_tokens: out.meta.usage.map_or(0, |u| i64::from(u.prompt_tokens)),
            completion_tokens: out.meta.usage.map_or(0, |u| i64::from(u.completion_tokens)),
            elapsed_ms: out.meta.elapsed_ms as i64,
            finish_reason: out.meta.finish_reason.clone(),
            aborted_repetition: out.repetition_aborted,
            error_message: out.abort_reason.unwrap_or_default(),
        })
        .await;

    // Persist the raw synopsis text immediately so it is never lost if extraction fails.
    let _ = ctx.storage.write_synopsis(&out.prose, None)?;

    let updated = extract_and_persist_synopsis(ctx, &project, &out.prose).await?;
    ctx.db
        .update_project_stage(project.id, ProjectStage::SynopsisReview)
        .await?;
    ctx.events.emit(PipelineEvent::StageCompleted {
        project_id: project.id,
        stage: "synopsis".to_string(),
    });

    ctx.db.get_project(updated.id).await
}

/// Checks if the user manually edited `01_synopsis/synopsis.txt`; if so, re-extracts
/// structured entities and updates SQLite. Returns `true` if changes were synced.
pub async fn sync_synopsis_from_file(
    ctx: &PipelineContext<'_>,
    project_id: i64,
) -> CoreResult<bool> {
    let project = ctx.db.get_project(project_id).await?;
    let Some((edited_text, _new_hash)) = ctx
        .storage
        .check_synopsis_modified(&project.synopsis_hash)?
    else {
        return Ok(false);
    };

    extract_and_persist_synopsis(ctx, &project, &edited_text).await?;
    Ok(true)
}

async fn extract_and_persist_synopsis(
    ctx: &PipelineContext<'_>,
    project: &Project,
    synopsis_text: &str,
) -> CoreResult<Project> {
    let profile: ModelProfile = serde_json::from_str(&project.model_profile_json)?;
    let extract_prompt = ctx.prompts.render(
        "synopsis_extract.j2",
        json!({ "synopsis_text": synopsis_text }),
    )?;

    let req = LlmRequest {
        model: project.llm_model.clone(),
        messages: vec![
            ChatMessage::system(
                "당신은 한국어 소설 설정에서 정확한 JSON 구조만 추출하는 분석기입니다.",
            ),
            ChatMessage::user(extract_prompt),
        ],
        sampling: SamplingPreset::extraction(profile.safe_output_tokens.min(2048)),
        num_ctx: Some(project.context_limit as u32),
        stop: Vec::new(),
    };

    let extracted = match ctx
        .provider
        .generate_structured::<SynopsisExtraction>(req, "SynopsisExtraction")
        .await
    {
        Ok((ext, _)) => ext,
        Err(
            CoreError::StructuredParseFailed { last_error, .. } | CoreError::LlmStream(last_error),
        ) => {
            tracing::warn!(
                error = %last_error,
                "LLM structured synopsis extraction failed; falling back to deterministic markdown parser"
            );
            parse_synopsis_markdown_fallback(synopsis_text)
        }
        Err(err) => return Err(err),
    };

    let structured_json = serde_json::to_string_pretty(&extracted)?;
    let synopsis_hash = ctx
        .storage
        .write_synopsis(synopsis_text, Some(&structured_json))?;

    let updated_project = ctx
        .db
        .update_project_synopsis(
            project.id,
            &SynopsisUpdate {
                genre: extracted.genre,
                pov: extracted.pov,
                style_guide: extracted.style_guide,
                worldbuilding: extracted.worldbuilding,
                synopsis_text: synopsis_text.to_string(),
                synopsis_hash,
            },
        )
        .await?;

    for ch in extracted.characters {
        let dyn_state = DynamicCharacterState {
            location: ch.initial_location,
            condition: ch.initial_condition,
            inventory: ch.initial_inventory,
            current_goal: ch.initial_goal,
            ..Default::default()
        };
        ctx.db
            .upsert_character(&NewCharacter {
                project_id: project.id,
                name: ch.name,
                role: ch.role,
                static_profile: ch.static_profile,
                dynamic_state_json: serde_json::to_string(&dyn_state)?,
                last_updated_chapter: 0,
            })
            .await?;
    }

    let existing_threads = ctx.db.list_all_plot_threads(project.id).await?;
    for thread in extracted.initial_plot_threads {
        if !existing_threads.iter().any(|t| t.title == thread.title) {
            ctx.db
                .create_plot_thread(&NewPlotThread {
                    project_id: project.id,
                    title: thread.title,
                    description: thread.description,
                    introduced_chapter: 0,
                    status: PlotThreadStatus::Open,
                })
                .await?;
        }
    }

    Ok(updated_project)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SynopsisSection {
    None,
    Worldbuilding,
    Characters,
    Events,
    Pov,
    Style,
}

/// Deterministic markdown parser used as a resilience fallback when quantized local models
/// fail structured JSON extraction on long synopsis documents.
pub fn parse_synopsis_markdown_fallback(synopsis_text: &str) -> SynopsisExtraction {
    let mut worldbuilding_lines = Vec::new();
    let mut character_lines = Vec::new();
    let mut plot_lines = Vec::new();
    let mut pov_lines = Vec::new();
    let mut style_lines = Vec::new();

    let mut current = SynopsisSection::None;
    for raw_line in synopsis_text.lines() {
        let clean = raw_line.replace("**", "");
        let trimmed = clean.trim();
        if trimmed.is_empty() || trimmed == "---" {
            continue;
        }

        if let Some(sec) = detect_synopsis_section(trimmed) {
            current = sec;
            continue;
        }

        match current {
            SynopsisSection::Worldbuilding => worldbuilding_lines.push(strip_bullet(trimmed)),
            SynopsisSection::Characters => character_lines.push(clean),
            SynopsisSection::Events => plot_lines.push(strip_bullet(trimmed)),
            SynopsisSection::Pov => pov_lines.push(strip_bullet(trimmed)),
            SynopsisSection::Style => style_lines.push(strip_bullet(trimmed)),
            SynopsisSection::None => {}
        }
    }

    let genre = infer_genre(synopsis_text);
    let pov = if pov_lines.is_empty() {
        "3인칭 제한 시점".to_string()
    } else {
        pov_lines.join(" ")
    };
    let style_guide = if style_lines.is_empty() {
        "간결하고 묘사 중심의 한국어 문체".to_string()
    } else {
        style_lines.join(" ")
    };
    let worldbuilding = if worldbuilding_lines.is_empty() {
        synopsis_text.chars().take(400).collect()
    } else {
        worldbuilding_lines.join(" ")
    };

    let characters = parse_character_bullets(&character_lines);
    let initial_plot_threads = parse_plot_threads(&plot_lines);

    SynopsisExtraction {
        genre,
        pov,
        style_guide,
        worldbuilding,
        characters,
        initial_plot_threads,
    }
}

fn detect_synopsis_section(trimmed: &str) -> Option<SynopsisSection> {
    let heading = trimmed.trim_start_matches('#').trim();
    if !(heading.starts_with("1.")
        || heading.starts_with("2.")
        || heading.starts_with("3.")
        || heading.starts_with("4.")
        || heading.starts_with("5.")
        || trimmed.starts_with('#'))
    {
        return None;
    }

    if heading.contains("배경") || heading.contains("세계관") {
        Some(SynopsisSection::Worldbuilding)
    } else if heading.contains("인물") {
        Some(SynopsisSection::Characters)
    } else if heading.contains("사건") || heading.contains("줄거리") {
        Some(SynopsisSection::Events)
    } else if heading.contains("시점") || heading.contains("POV") {
        Some(SynopsisSection::Pov)
    } else if heading.contains("문체") {
        Some(SynopsisSection::Style)
    } else {
        None
    }
}

fn strip_bullet(trimmed: &str) -> String {
    trimmed
        .trim_start_matches(['*', '-', '•'])
        .trim()
        .to_string()
}

fn infer_genre(text: &str) -> String {
    for kw in [
        "판타지 미스터리",
        "다크 판타지",
        "판타지",
        "미스터리",
        "스릴러",
        "무협",
        "로맨스",
        "SF",
    ] {
        if text.contains(kw) {
            return kw.to_string();
        }
    }
    "장편 소설".to_string()
}

fn parse_character_bullets(lines: &[String]) -> Vec<ExtractedCharacter> {
    let mut chars: Vec<ExtractedCharacter> = Vec::new();

    for raw in lines {
        let indent = raw.chars().take_while(|c| c.is_whitespace()).count();
        let body = strip_bullet(raw.trim());
        if body.is_empty() {
            continue;
        }

        if indent < 2 {
            if let Some((name, role)) = parse_character_header(&body) {
                chars.push(ExtractedCharacter {
                    name,
                    role,
                    static_profile: String::new(),
                    initial_location: String::new(),
                    initial_condition: String::new(),
                    initial_inventory: Vec::new(),
                    initial_goal: String::new(),
                });
                continue;
            }
        }

        if let Some(last) = chars.last_mut() {
            if let Some(val) = body.strip_prefix("역할:") {
                let v = val.trim();
                if !v.is_empty() {
                    if last.role.is_empty() {
                        last.role = v.to_string();
                    } else {
                        last.static_profile.push_str(v);
                        last.static_profile.push(' ');
                    }
                }
            } else if let Some(val) = body.strip_prefix("상태:") {
                last.initial_condition = val.trim().to_string();
            } else {
                let cleaned = body.strip_prefix("성격/말투:").unwrap_or(&body).trim();
                if !last.static_profile.is_empty() {
                    last.static_profile.push(' ');
                }
                last.static_profile.push_str(cleaned);
            }
        }
    }

    for ch in &mut chars {
        ch.static_profile = ch.static_profile.trim().to_string();
        if ch.static_profile.is_empty() {
            ch.static_profile = ch.role.clone();
        }
    }
    chars
}

fn parse_character_header(body: &str) -> Option<(String, String)> {
    // Pattern 1: "주인공: 이안 (조사관)" or "조력자: 세라 (생존 수비대원)"
    for prefix in ["주인공:", "조력자:", "적대자:", "조연:", "이름:"] {
        if let Some(rest) = body.strip_prefix(prefix) {
            let rest = rest.trim();
            if let Some(open) = rest.find('(') {
                let name = rest[..open].trim().to_string();
                let role_inner = rest[open + 1..].trim_end_matches(')').trim();
                let role_label = prefix.trim_end_matches(':');
                let role = if role_inner.is_empty() {
                    role_label.to_string()
                } else {
                    format!("{role_label} ({role_inner})")
                };
                if !name.is_empty() {
                    return Some((name, role));
                }
            } else if !rest.is_empty() {
                return Some((rest.to_string(), prefix.trim_end_matches(':').to_string()));
            }
        }
    }

    // Pattern 2: "강민호 (주인공): 설명..."
    if let Some(open) = body.find('(') {
        if let Some(close) = body[open..].find(')') {
            let name = body[..open].trim();
            let role = body[open + 1..open + close].trim();
            if !name.is_empty() && name.chars().count() <= 16 && !role.is_empty() {
                return Some((name.to_string(), role.to_string()));
            }
        }
    }

    None
}

fn parse_plot_threads(plot_lines: &[String]) -> Vec<ExtractedPlotThread> {
    let mut threads = Vec::new();
    for line in plot_lines.iter().take(4) {
        let (title, description) = if let Some((left, right)) = line.split_once(':') {
            let t = left.trim().chars().take(32).collect::<String>();
            let d = right.trim().to_string();
            (t, d)
        } else {
            let t: String = line.chars().take(24).collect();
            (t, line.clone())
        };
        if !title.is_empty() && !description.is_empty() {
            threads.push(ExtractedPlotThread { title, description });
        }
    }
    threads
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markdown_fallback_extracts_winter_gate_characters_and_sections() {
        let sample = r#"
### 1. 배경 설정
*   **공간적 배경**: 제국의 최북단, 만년설에 덮인 '백야 관문'.
*   **세계관 및 규칙**: 망각의 서리가 기억을 갉아먹는다.

### 2. 인물 설정
*   **주인공: 이안 (조사관)**
    *   **역할**: 사라진 수비대를 찾기 위해 중앙에서 파견된 기록관.
    *   **성격/말투**: 냉철하고 분석적이다.
    *   **상태**: 과거의 기억 일부를 잃은 상처가 있다.
*   **조력자: 세라 (생존 수비대원)**
    *   **역할**: 실종된 수비대 중 유일한 생존자.
    *   **성격/말투**: 불안감이 높고 경계심이 강하다.
*   **적대자: 설영 (종탑의 파수꾼)**
    *   **역할**: 관문을 통제하는 관리자.
    *   **상태**: 망각의 서리로 생명을 연장한다.

### 3. 사건 설정
*   **기 (1편 전반)**: 이안이 백야 관문에 도착해 세라를 발견한다.
*   **승 (1편 후반)**: 지워진 기록과 종탑의 진실에 다가간다.

### 4. 시점(POV) 규칙
*   **고정 시점**: 이안의 3인칭 단일 시점으로 고정한다.

### 5. 문체 가이드
*   **어조**: 건조하고 서늘한 문체를 유지한다.
"#;

        let extracted = parse_synopsis_markdown_fallback(sample);
        assert!(extracted.worldbuilding.contains("백야 관문"));
        assert!(extracted.pov.contains("3인칭 단일 시점"));
        assert!(extracted.style_guide.contains("건조하고 서늘한"));
        assert_eq!(extracted.characters.len(), 3);
        assert_eq!(extracted.characters[0].name, "이안");
        assert_eq!(extracted.characters[1].name, "세라");
        assert_eq!(extracted.characters[2].name, "설영");
        assert_eq!(extracted.initial_plot_threads.len(), 2);
    }
}
