//! End-to-end integration tests for the full 5-stage Narratide pipeline.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;

use async_trait::async_trait;
use narratide_core::config::{LlmProviderKind, ModelProfile, ProjectConfig};
use narratide_core::db::models::{
    BeatStatus, ChapterStatus, NewChapter, PatchStatus, ProjectStage,
};
use narratide_core::db::Database;
use narratide_core::error::{CoreError, CoreResult};
use narratide_core::events::{EventBus, PipelineEvent};
use narratide_core::export::{export_project, ExportFormat};
use narratide_core::llm::openai_compat::OpenAiCompatProvider;
use narratide_core::llm::{
    LlmProvider, LlmRequest, LlmResponseMeta, ModelInfo, ProviderHealth, StreamChunk, TokenUsage,
};
use narratide_core::pipeline::auto::{run_full_auto_pipeline, FullAutoConfig};
use narratide_core::pipeline::drafting::{draft_all_remaining, draft_chapter};
use narratide_core::pipeline::overlap::{audit_project_overlaps, OverlapAuditOptions};
use narratide_core::pipeline::proofread::{
    proofread_all_chapters, proofread_chapter, ProofreadConfig,
};
use narratide_core::pipeline::synopsis::{
    create_project_workspace, generate_synopsis, resolve_project_identity, sync_synopsis_from_file,
};
use narratide_core::pipeline::treatment::{generate_treatments, import_treatment_yaml};
use narratide_core::pipeline::PipelineContext;
use narratide_core::prompt::PromptEngine;
use narratide_core::storage::ProjectStorage;
use tempfile::tempdir;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct MockNovelLlm {
    beat_stream_calls: AtomicUsize,
    fail_second_beat_once: AtomicBool,
    recorded_prompts: Mutex<Vec<String>>,
}

impl MockNovelLlm {
    fn with_crash_on_second_beat() -> Self {
        Self {
            beat_stream_calls: AtomicUsize::new(0),
            fail_second_beat_once: AtomicBool::new(true),
            ..Default::default()
        }
    }
}

#[async_trait]
impl LlmProvider for MockNovelLlm {
    async fn generate_stream(
        &self,
        req: LlmRequest,
        tx: mpsc::Sender<StreamChunk>,
        _cancel: CancellationToken,
    ) -> CoreResult<LlmResponseMeta> {
        let user_prompt = req
            .messages
            .last()
            .map(|m| m.content.as_str())
            .unwrap_or("");
        self.recorded_prompts
            .lock()
            .unwrap()
            .push(user_prompt.to_string());

        // Stage 2 synopsis
        if user_prompt.contains("수석 스토리 아키텍트") {
            let syn = "1. 배경 설정: 만년설이 덮인 북부 변경.\n2. 인물 설정: 강민호, 이서연.\n3. 사건 설정: 고대 봉인.\n4. 시점(POV): 3인칭 제한.\n5. 문체 가이드: 간결체.";
            let _ = tx
                .send(StreamChunk {
                    delta: syn.to_string(),
                    is_reasoning: false,
                })
                .await;
            return Ok(meta_ok("stop", 100, 80));
        }

        // Stage 4 truncation continuation
        if user_prompt.contains("문장 완결 복구") {
            let _ = tx
                .send(StreamChunk {
                    delta: "열쇠를 들어 올렸다. 차가운 철제 표면에 희미한 문양이 떠올랐다."
                        .to_string(),
                    is_reasoning: false,
                })
                .await;
            return Ok(meta_ok("stop", 90, 40));
        }

        // Stage 4 length-guard expansion
        if user_prompt.contains("묘사 및 장면 보강") {
            let mut pad = String::new();
            for i in 1..=4 {
                pad.push_str(&format!(
                    "바람이 성벽 {i}번 틈새를 스치며 낡은 깃발을 흔들었다. 서연은 {i}번째 횃불을 낮추고 어둠 속 발자국을 살폈다. 돌바닥 {i}번 타일 위에 남은 흔적은 누군가 방금 지나갔음을 보여주었다. "
                ));
            }
            let _ = tx
                .send(StreamChunk {
                    delta: pad,
                    is_reasoning: false,
                })
                .await;
            return Ok(meta_ok("stop", 110, 140));
        }

        // Stage 4 beat drafting
        let call_idx = self.beat_stream_calls.fetch_add(1, Ordering::SeqCst);
        if call_idx == 1 && self.fail_second_beat_once.swap(false, Ordering::SeqCst) {
            return Err(CoreError::LlmApi {
                status: 503,
                body: "simulated LM Studio crash".to_string(),
            });
        }

        // Beat 1 (call 0) simulates truncation ("length") with overlap on continuation.
        if call_idx == 0 {
            let part =
                "강민호는 낡은 여관 문을 밀고 들어가 어두운 복도 끝에서 녹슨 열쇠를 들어 올렸";
            let _ = tx
                .send(StreamChunk {
                    delta: part.to_string(),
                    is_reasoning: false,
                })
                .await;
            return Ok(meta_ok("length", 200, 60));
        }

        // Beat 2 (call 1) returns intentionally short prose (< 70%) to exercise Length Guard.
        if call_idx == 1 {
            let short = "서연이 촛불을 밝혔다. 그의 記憶 속 regret와 さようなら가 스쳐 지나갔다.";
            let _ = tx
                .send(StreamChunk {
                    delta: short.to_string(),
                    is_reasoning: false,
                })
                .await;
            return Ok(meta_ok("stop", 210, 40));
        }

        // Subsequent beats generate distinct prose per call so overlap audit stays clean.
        let mut unique = format!(
            "제{call_idx}장면에서 강민호와 이서연은 붉은 탑의 {call_idx}번째 계단을 밟고 올랐다. 차가운 금속 냄새와 함께 먼지 쌓인 석판이 모습을 드러냈고, 두 사람은 서로 다른 단서를 손에 쥔 채 다음 층으로 향했다."
        );
        for s in 1..=10 {
            unique.push_str(&format!(
                " {call_idx}번 구간의 {s}번째 복도를 지나며 창문 밖 설원의 {call_idx}-{s}호 봉화가 차례로 흔들리는 광경이 펼쳐졌다."
            ));
        }
        let _ = tx
            .send(StreamChunk {
                delta: unique,
                is_reasoning: false,
            })
            .await;

        Ok(meta_ok("stop", 220, 260))
    }

    async fn generate_json_raw(
        &self,
        req: LlmRequest,
        schema_name: &str,
        _json_schema: serde_json::Value,
    ) -> CoreResult<(String, LlmResponseMeta)> {
        let user_prompt = req
            .messages
            .last()
            .map(|m| m.content.as_str())
            .unwrap_or("");

        let json_body = match schema_name {
            "GeneratedProjectIdentity" => serde_json::json!({
                "title": "백야의 관문",
                "slug": "white-night-gate"
            })
            .to_string(),
            "SynopsisExtraction" => {
                panic!("Stage 2 must parse synopsis deterministically without calling SynopsisExtraction");
            }
            "ArcTreatmentBatch" => {
                // Parse requested start/end from prompt line "X편 ~ Y편".
                let (start, end) = parse_arc_range(user_prompt).unwrap_or((1, 3));
                let chapters: Vec<_> = (start..=end)
                    .map(|n| {
                        serde_json::json!({
                            "chapter_number": n,
                            "title": format!("{n}화. 설원의 단서"),
                            "core_events": [
                                format!("{n}화 첫 사건 전개"),
                                format!("{n}화 갈등 심화"),
                                format!("{n}화 단서 발견")
                            ],
                            "key_dialogues": [format!("{n}화 핵심 대사")],
                            "appearing_characters": ["강민호", "이서연"],
                            "chapter_hook": format!("{n}화 엔딩 훅")
                        })
                    })
                    .collect();
                serde_json::json!({ "chapters": chapters }).to_string()
            }
            "PostChapterExtraction" => serde_json::json!({
                "summary_detailed": "강민호와 이서연은 새로운 단서를 확보하고 다음 목적지로 이동했다.",
                "summary_brief": "새로운 단서를 확보함.",
                "character_updates": [
                    {
                        "name": "강민호",
                        "location": "붉은 탑",
                        "condition": "경미한 피로",
                        "inventory_added": ["녹슨 열쇠"],
                        "inventory_removed": [],
                        "current_goal": "탑 정상 탐색"
                    }
                ],
                "new_plot_threads": [],
                "resolved_plot_threads": []
            })
            .to_string(),
            "ArcSummaryOutput" => serde_json::json!({
                "summary_text": "1~5편 동안 두 인물은 여관에서 출발해 붉은 탑의 열쇠 비밀에 다가섰다."
            })
            .to_string(),
            "LlmOverlapAuditResponse" => serde_json::json!({
                "has_issues": false,
                "findings": []
            })
            .to_string(),
            "ProofreadPatchList" => {
                let mut patches = Vec::new();
                if user_prompt.contains("記憶") {
                    // Extract the exact [P#] paragraph number containing 記憶.
                    let pid = extract_paragraph_id(user_prompt, "記憶").unwrap_or(2);
                    patches.push(serde_json::json!({
                        "paragraph_id": pid,
                        "original_span": "그의 記憶 속 regret와 さようなら가 스쳐 지나갔다.",
                        "revised_span": "그의 기억 속 후회와 작별 인사가 스쳐 지나갔다.",
                        "category": "FOREIGN_SCRIPT",
                        "reason": "한자/영문/일본어 표기를 한글로 순화"
                    }));
                } else if user_prompt.contains("제4장면에서") {
                    // Propose an aggressive full-rewrite patch that the guardrail MUST reject.
                    let pid = extract_paragraph_id(user_prompt, "제4장면에서").unwrap_or(1);
                    patches.push(serde_json::json!({
                        "paragraph_id": pid,
                        "original_span": "제4장면에서 강민호와 이서연은 붉은 탑의 4번째 계단을 밟고 올랐다.",
                        "revised_span": "완전히 새롭게 바뀐 짧은 문장.",
                        "category": "AWKWARD_STYLE",
                        "reason": "불필요한 전면 개작 테스트"
                    }));
                }
                serde_json::json!({ "patches": patches }).to_string()
            }
            other => panic!("unexpected schema_name: {other}"),
        };

        Ok((json_body, meta_ok("stop", 100, 80)))
    }

    async fn health_check(&self) -> CoreResult<ProviderHealth> {
        Ok(ProviderHealth {
            ok: true,
            provider: LlmProviderKind::OpenAiCompat,
            base_url: "mock://local".to_string(),
            available_models: vec!["mock-gemma4-31b".to_string()],
            models: vec![ModelInfo {
                id: "mock-gemma4-31b".to_string(),
                owned_by: Some("mock".to_string()),
                context_length: Some(24_576),
                parameter_billions: Some(31.0),
                parameter_source: None,
                state: Some("loaded".to_string()),
                is_loaded: true,
            }],
            detail: "mock ok".to_string(),
        })
    }

    async fn list_models(&self) -> CoreResult<Vec<ModelInfo>> {
        Ok(vec![ModelInfo {
            id: "mock-gemma4-31b".to_string(),
            owned_by: Some("mock".to_string()),
            context_length: Some(24_576),
            parameter_billions: Some(31.0),
            parameter_source: None,
            state: Some("loaded".to_string()),
            is_loaded: true,
        }])
    }
}

fn meta_ok(finish_reason: &str, prompt_tokens: u32, completion_tokens: u32) -> LlmResponseMeta {
    LlmResponseMeta {
        model: "mock-gemma4-31b".to_string(),
        finish_reason: finish_reason.to_string(),
        usage: Some(TokenUsage {
            prompt_tokens,
            completion_tokens,
            total_tokens: prompt_tokens + completion_tokens,
        }),
        elapsed_ms: 15,
        reasoning_text: String::new(),
    }
}

fn parse_arc_range(prompt: &str) -> Option<(i64, i64)> {
    for line in prompt.lines() {
        if let Some(idx) = line.find("편 ~ ") {
            let left = line[..idx]
                .trim()
                .rsplit_once(char::is_whitespace)
                .map_or(&line[..idx], |(_, n)| n);
            let rest = &line[idx + "편 ~ ".len()..];
            let right_end = rest.find("편")?;
            let start = left.trim().parse::<i64>().ok()?;
            let end = rest[..right_end].trim().parse::<i64>().ok()?;
            return Some((start, end));
        }
    }
    None
}

fn extract_paragraph_id(prompt: &str, needle: &str) -> Option<i64> {
    for line in prompt.lines() {
        if line.contains(needle) && line.starts_with("[P") {
            let end = line.find(']')?;
            return line[2..end].parse::<i64>().ok();
        }
    }
    None
}

#[tokio::test]
async fn full_five_stage_pipeline_e2e() {
    let tmp = tempdir().unwrap();
    let storage = ProjectStorage::new(tmp.path());
    let db = Database::connect(&storage.db_path()).await.unwrap();
    let prompts = PromptEngine::new();
    let events = EventBus::default();
    let mock = MockNovelLlm::default();

    let mut config = ProjectConfig::default_gemma4_31b("e2e-novel", "설원의 연대기");
    config.target_chapters = 6;
    config.chapter_min_chars = 2500;
    config.chapter_max_chars = 3500;
    config.model_profile = ModelProfile::small(); // treatment_batch_size = 3 -> 2 batches for 6 eps

    let project = create_project_workspace(
        &db,
        &storage,
        &config,
        "북부 변경의 봉인을 푸는 기사 이야기",
        "한국어 판타지 작가 시스템 규칙",
    )
    .await
    .unwrap();

    let ctx = PipelineContext {
        db: &db,
        storage: &storage,
        provider: &mock,
        prompts: &prompts,
        events: &events,
    };

    // Stage 2: Synopsis + manual file edit sync
    let after_syn = generate_synopsis(&ctx, project.id, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(after_syn.current_stage, ProjectStage::SynopsisReview);
    assert!(storage
        .root_dir()
        .join("01_synopsis/synopsis.txt")
        .is_file());

    std::fs::write(
        storage.root_dir().join("01_synopsis/synopsis.txt"),
        format!(
            "{}\n추가 설정: 여명 기사단의 비밀.",
            after_syn.synopsis_text
        ),
    )
    .unwrap();
    assert!(sync_synopsis_from_file(&ctx, project.id).await.unwrap());

    // Stage 3: Arc-chunked treatments (6 episodes across 2 batches)
    let chapters = generate_treatments(&ctx, project.id).await.unwrap();
    assert_eq!(chapters.len(), 6);
    assert!(storage
        .root_dir()
        .join("02_treatments/treatment_full.txt")
        .is_file());
    assert!(storage
        .root_dir()
        .join("02_treatments/ep_006_treatment.txt")
        .is_file());

    // Stage 4: Draft all 6 episodes (truncation recovery + length guard + 5-ep arc summary)
    let drafted = draft_all_remaining(&ctx, project.id, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(drafted.len(), 6);
    assert!(storage.root_dir().join("03_drafts/ep_001.txt").is_file());
    assert!(storage.root_dir().join("03_drafts/ep_006.txt").is_file());

    // Verify 5-chapter arc summary was created at chapter 5.
    let arcs = db.list_arc_summaries(project.id).await.unwrap();
    assert_eq!(arcs.len(), 1);
    assert_eq!(arcs[0].start_chapter, 1);
    assert_eq!(arcs[0].end_chapter, 5);

    // Stage 5A: Batch window (3 eps) + Slice compare overlap audit
    let overlap_summary = audit_project_overlaps(&ctx, project.id, &OverlapAuditOptions::default())
        .await
        .unwrap();
    assert_eq!(overlap_summary.total_findings, 0);
    assert!(overlap_summary.foreign_script_hits >= 3); // Hanja + English + Japanese in ep 1
    assert!(overlap_summary.report_path.is_file());

    // Stage 5B: Surgical proofreading across all chapters
    let proof_summaries = proofread_all_chapters(&ctx, project.id, &ProofreadConfig::default())
        .await
        .unwrap();
    assert_eq!(proof_summaries.len(), 6);

    // Ep 1 must apply the FOREIGN_SCRIPT patch and leave 0 remaining foreign scripts.
    assert_eq!(proof_summaries[0].applied_count, 1);
    assert_eq!(proof_summaries[0].remaining_foreign_hits, 0);
    let ep1_revised =
        std::fs::read_to_string(storage.root_dir().join("05_revised/ep_001.txt")).unwrap();
    assert!(ep1_revised.contains("기억 속 후회와 작별 인사"));
    assert!(!ep1_revised.contains("記憶"));

    // Ep 2 had the aggressive full-rewrite patch -> must be rejected by guardrail!
    assert_eq!(proof_summaries[1].rejected_count, 1);
    let ep2_patches = db.list_revision_patches(drafted[1].id).await.unwrap();
    assert_eq!(ep2_patches[0].status, PatchStatus::RejectedGuardrail);

    // Stage 6: Export to plain text (.txt)
    let txt_path = export_project(&db, &storage, project.id, ExportFormat::Txt)
        .await
        .unwrap();
    assert!(txt_path.is_file());
    let txt_body = std::fs::read_to_string(&txt_path).unwrap();
    assert!(txt_body.contains("설원의 연대기"));
    assert!(txt_body.contains("6화. 설원의 단서"));
    assert!(!txt_body.contains("# 설원의 연대기"));
    assert!(!txt_body.contains("## "));
    assert!(!txt_body.contains("**"));
}

#[tokio::test]
async fn crash_and_resume_drafting_e2e() {
    let tmp = tempdir().unwrap();
    let storage = ProjectStorage::new(tmp.path());
    let db = Database::connect(&storage.db_path()).await.unwrap();
    let prompts = PromptEngine::new();
    let events = EventBus::default();
    let mock = MockNovelLlm::with_crash_on_second_beat();

    let mut config = ProjectConfig::default_gemma4_31b("resume-test", "재개 테스트");
    config.target_chapters = 1;
    config.chapter_min_chars = 2500;
    config.chapter_max_chars = 3500;

    let project = create_project_workspace(&db, &storage, &config, "주제", "시스템")
        .await
        .unwrap();

    let ctx = PipelineContext {
        db: &db,
        storage: &storage,
        provider: &mock,
        prompts: &prompts,
        events: &events,
    };

    generate_synopsis(&ctx, project.id, CancellationToken::new())
        .await
        .unwrap();
    generate_treatments(&ctx, project.id).await.unwrap();

    // First run must fail on beat 2 while preserving beat 1 as COMPLETED.
    let err = draft_chapter(&ctx, project.id, 1, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(matches!(err, CoreError::LlmApi { status: 503, .. }));

    let ch = db.get_chapter(project.id, 1).await.unwrap();
    let beats_mid = db.list_chapter_beats(ch.id).await.unwrap();
    assert_eq!(beats_mid[0].status, BeatStatus::Completed);
    assert_eq!(beats_mid[1].status, BeatStatus::Failed);
    let calls_before_resume = mock.recorded_prompts.lock().unwrap().len();

    // Resume must skip beat 1 and complete beat 2 & beat 3.
    let resumed = draft_chapter(&ctx, project.id, 1, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(resumed.status, ChapterStatus::DraftReview);

    let beats_after = db.list_chapter_beats(ch.id).await.unwrap();
    assert!(beats_after
        .iter()
        .all(|b| b.status == BeatStatus::Completed));
    // Verify beat 1 was NOT re-invoked (beat 1 content preserved verbatim).
    assert_eq!(
        beats_after[0].generated_content,
        beats_mid[0].generated_content
    );
    assert!(mock.recorded_prompts.lock().unwrap().len() > calls_before_resume);
}

#[tokio::test]
async fn yaml_import_and_ten_thousand_char_subdivision() {
    let tmp = tempdir().unwrap();
    let storage = ProjectStorage::new(tmp.path());
    let db = Database::connect(&storage.db_path()).await.unwrap();
    let prompts = PromptEngine::new();
    let events = EventBus::default();
    let mock = MockNovelLlm::default();

    let mut config = ProjectConfig::default_gemma4_31b("yaml-10k", "만자 테스트");
    config.target_chapters = 2;
    config.chapter_min_chars = 5000;
    config.chapter_max_chars = 10_000;

    let project = create_project_workspace(&db, &storage, &config, "주제", "시스템")
        .await
        .unwrap();

    let ctx = PipelineContext {
        db: &db,
        storage: &storage,
        provider: &mock,
        prompts: &prompts,
        events: &events,
    };

    let valid_yaml = r#"
chapters:
  - chapter_number: 1
    title: "대서사"
    target_chars: 10000
    core_events:
      - "성문 집결"
      - "전초전"
      - "성벽 돌파"
    key_dialogues:
      - "모두 앞으로!"
    chapter_hook: "탑의 불빛이 꺼졌다."
"#;
    let chapters = import_treatment_yaml(&ctx, project.id, valid_yaml)
        .await
        .unwrap();
    assert_eq!(chapters.len(), 1);
    let beats = db.list_chapter_beats(chapters[0].id).await.unwrap();
    // Medium profile (1150 chars/beat) splits 10,000 chars into 9 beats.
    assert_eq!(beats.len(), 9);

    let invalid_yaml = r#"
chapters:
  - chapter_number: 2
    title: "한계 초과"
    target_chars: 10001
    core_events: ["초과"]
"#;
    assert!(import_treatment_yaml(&ctx, project.id, invalid_yaml)
        .await
        .is_err());
}

#[tokio::test]
async fn full_auto_with_auto_title_slug_e2e() {
    let ws = tempdir().unwrap();
    let prompts = PromptEngine::new();
    let events = EventBus::default();
    let mock = MockNovelLlm::default();

    let identity = resolve_project_identity(
        Some(&mock),
        &prompts,
        ws.path(),
        "mock-gemma4-31b",
        24_576,
        "만년설이 내리는 북부 관문에서 사라진 수비대의 비밀을 쫓는 이야기",
        None,
        None,
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(identity.title, "백야의 관문");
    assert_eq!(identity.slug, "white-night-gate");

    let mut config = ProjectConfig::default_gemma4_31b(identity.slug, identity.title);
    config.target_chapters = 3;
    config.chapter_min_chars = 2500;
    config.chapter_max_chars = 3500;
    config.model_profile = ModelProfile::small();

    let project_dir = ws.path().join(&config.slug);
    let storage = ProjectStorage::new(&project_dir);
    let db = Database::connect(&storage.db_path()).await.unwrap();
    let project = create_project_workspace(
        &db,
        &storage,
        &config,
        "만년설이 내리는 북부 관문에서 사라진 수비대의 비밀을 쫓는 이야기",
        "한국어 판타지 작가 시스템 규칙",
    )
    .await
    .unwrap();

    let ctx = PipelineContext {
        db: &db,
        storage: &storage,
        provider: &mock,
        prompts: &prompts,
        events: &events,
    };

    let auto_res = run_full_auto_pipeline(
        &ctx,
        project.id,
        &FullAutoConfig::default(),
        CancellationToken::new(),
    )
    .await
    .unwrap();

    assert_eq!(auto_res.title, "백야의 관문");
    assert_eq!(auto_res.slug, "white-night-gate");
    assert_eq!(auto_res.chapters_drafted, 3);
    assert_eq!(auto_res.chapters_proofread, 3);
    assert_eq!(auto_res.exported_paths.len(), 1);
    assert!(auto_res.exported_paths[0].ends_with(".txt"));

    let done_proj = db.get_project(project.id).await.unwrap();
    assert_eq!(done_proj.current_stage, ProjectStage::Completed);
    for p in &auto_res.exported_paths {
        assert!(std::path::Path::new(p).is_file());
    }
}

#[tokio::test]
async fn full_auto_respects_stage_range_and_skips_disabled_review_stages() {
    let ws = tempdir().unwrap();
    let prompts = PromptEngine::new();
    let events = EventBus::default();
    let mock = MockNovelLlm::default();

    let mut config = ProjectConfig::default_gemma4_31b("range-skip-test", "범위 테스트");
    config.target_chapters = 2;
    config.chapter_min_chars = 2500;
    config.chapter_max_chars = 3500;
    config.model_profile = ModelProfile::small();

    let project_dir = ws.path().join(&config.slug);
    let storage = ProjectStorage::new(&project_dir);
    let db = Database::connect(&storage.db_path()).await.unwrap();
    let project = create_project_workspace(&db, &storage, &config, "북부 성채 이야기", "작가 규칙")
        .await
        .unwrap();

    let ctx = PipelineContext {
        db: &db,
        storage: &storage,
        provider: &mock,
        prompts: &prompts,
        events: &events,
    };

    // Part A: Run Stages 2..=4 only (stop after drafting).
    let cfg_partial = FullAutoConfig {
        start_stage: 2,
        end_stage: 4,
        ..Default::default()
    };
    let res_partial =
        run_full_auto_pipeline(&ctx, project.id, &cfg_partial, CancellationToken::new())
            .await
            .unwrap();
    assert_eq!(res_partial.chapters_drafted, 2);
    assert_eq!(res_partial.chapters_proofread, 0);
    assert!(res_partial.exported_paths.is_empty());
    assert!(res_partial
        .skipped_stages
        .contains(&"overlap_audit".to_string()));
    assert!(res_partial
        .skipped_stages
        .contains(&"proofread".to_string()));
    assert!(res_partial.skipped_stages.contains(&"export".to_string()));

    // Part B: Run Stages 5..=6 with Stage 5 audit & proofread disabled -> exports drafts directly.
    let cfg_export_only = FullAutoConfig {
        start_stage: 5,
        end_stage: 6,
        include_overlap_audit: false,
        include_proofread: false,
        export_txt: true,
        ..Default::default()
    };
    let res_export =
        run_full_auto_pipeline(&ctx, project.id, &cfg_export_only, CancellationToken::new())
            .await
            .unwrap();
    assert_eq!(res_export.chapters_proofread, 0);
    assert_eq!(res_export.exported_paths.len(), 1);
    assert!(res_export
        .skipped_stages
        .contains(&"overlap_audit".to_string()));
    assert!(res_export.skipped_stages.contains(&"proofread".to_string()));
    assert_eq!(
        db.get_project(project.id).await.unwrap().current_stage,
        ProjectStage::Completed
    );
}

#[tokio::test]
#[ignore = "requires live LM Studio server with Gemma 4 31B loaded at http://127.0.0.1:1234/v1"]
async fn live_lm_studio_gemma4_31b_smoke() {
    let tmp = tempdir().unwrap();
    let storage = ProjectStorage::new(tmp.path());
    let db = Database::connect(&storage.db_path()).await.unwrap();
    let prompts = PromptEngine::new();
    let events = EventBus::default();
    let mut rx = events.subscribe();
    tokio::spawn(async move {
        while let Ok(ev) = rx.recv().await {
            match ev {
                PipelineEvent::StageStarted { message, .. } => eprintln!("[STAGE] {message}"),
                PipelineEvent::BeatCompleted {
                    chapter_number,
                    beat_order,
                    char_count,
                    ..
                } => eprintln!("[BEAT] {chapter_number}-{beat_order}: {char_count} chars"),
                PipelineEvent::StageCompleted { stage, .. } => eprintln!("[DONE] {stage}"),
                _ => {}
            }
        }
    });
    let provider = OpenAiCompatProvider::new("http://127.0.0.1:1234/v1", None).unwrap();

    let health = provider
        .health_check()
        .await
        .expect("LM Studio should be reachable");
    let model = health
        .available_models
        .first()
        .cloned()
        .unwrap_or_else(|| "gemma-4-31b".to_string());

    let mut config = ProjectConfig::default_gemma4_31b("gemma4-smoke", "겨울의 관문");
    config.target_chapters = 1;
    config.chapter_min_chars = 2500;
    config.chapter_max_chars = 3500;
    config.llm_model = model;

    let project = create_project_workspace(
        &db,
        &storage,
        &config,
        "만년설이 내리는 북부 관문에서 사라진 수비대의 흔적을 쫓는 판타지 미스터리",
        "당신은 한국어 장편 판타지 소설가입니다. 3인칭 제한 시점을 지키고 한자·영어·일본어를 섞지 마세요.",
    )
    .await
    .unwrap();

    let ctx = PipelineContext {
        db: &db,
        storage: &storage,
        provider: &provider,
        prompts: &prompts,
        events: &events,
    };

    generate_synopsis(&ctx, project.id, CancellationToken::new())
        .await
        .unwrap();
    generate_treatments(&ctx, project.id).await.unwrap();
    let drafted = draft_chapter(&ctx, project.id, 1, CancellationToken::new())
        .await
        .unwrap();
    assert!(drafted.draft_char_count >= 1_500);

    let proof = proofread_all_chapters(&ctx, project.id, &ProofreadConfig::default())
        .await
        .unwrap();
    assert_eq!(proof.len(), 1);
    let exported = export_project(&db, &storage, project.id, ExportFormat::Txt)
        .await
        .unwrap();
    assert!(exported.is_file());
}

#[tokio::test]
#[ignore = "requires live LM Studio server with Gemma 4 31B loaded at http://127.0.0.1:1234/v1"]
async fn live_gemma4_31b_proofread_precision() {
    let tmp = tempdir().unwrap();
    let storage = ProjectStorage::new(tmp.path());
    let db = Database::connect(&storage.db_path()).await.unwrap();
    let prompts = PromptEngine::new();
    let events = EventBus::default();
    let provider = OpenAiCompatProvider::new("http://127.0.0.1:1234/v1", None).unwrap();

    let health = provider
        .health_check()
        .await
        .expect("LM Studio should be reachable");
    let model = health
        .available_models
        .first()
        .cloned()
        .unwrap_or_else(|| "gemma-4-31b".to_string());

    let mut config = ProjectConfig::default_gemma4_31b("gemma4-proof-test", "퇴고 정밀도 검증");
    config.target_chapters = 1;
    config.llm_model = model;

    let mut project = create_project_workspace(
        &db,
        &storage,
        &config,
        "북부 관문 수비대 이야기",
        "3인칭 제한 시점의 간결한 한국어 소설",
    )
    .await
    .unwrap();
    project = db
        .update_project_synopsis(
            project.id,
            &narratide_core::db::models::SynopsisUpdate {
                genre: "판타지 미스터리".to_string(),
                pov: "3인칭 제한 시점".to_string(),
                style_guide: "간결하고 절제된 한국어 문체".to_string(),
                worldbuilding: "만년설이 내리는 북부 관문".to_string(),
                synopsis_text: "시놉시스".to_string(),
                synopsis_hash: "h".to_string(),
            },
        )
        .await
        .unwrap();

    let sample_draft = concat!(
        "차가운 바람이 성벽 위 낡은 깃발을 거칠게 흔들었다. 강민호는 장갑 낀 손으로 검자루를 고쳐 쥐며 어둠이 깔린 계곡 아래를 내려다보았다.\n\n",
        "그의 記憶 속에는 오래전 동료와 나눴던 약속과 지워지지 않는 regret가 무겁게 자리하고 있었다. 벽면에는 정체 모를 shadow가 길게 드리워져 있었고, 귓가에는 낯선 목소리의 さようなら가 메아리쳤다.\n\n",
        "이서연은 촛불을 조심스럽게 들어 올리며 석판 위의 문양을 손끝으로 짚었다. 눈보라 소리가 잦아든 고요 속에서 두 사람은 다음 발걸음을 내디뎠다."
    );

    let chapter = db
        .upsert_chapter(&NewChapter {
            project_id: project.id,
            chapter_number: 1,
            title: "1화. 잿빛 관문".to_string(),
            treatment_text: "성벽 경계와 단서 확인".to_string(),
            treatment_hash: "t1".to_string(),
            key_dialogues_json: "[]".to_string(),
            target_chars: 1000,
            status: ChapterStatus::OverlapChecked,
        })
        .await
        .unwrap();
    db.save_chapter_draft(
        chapter.id,
        sample_draft,
        sample_draft.chars().count() as i64,
        "두 사람은 다음 발걸음을 내디뎠다.",
        ChapterStatus::OverlapChecked,
    )
    .await
    .unwrap();

    let ctx = PipelineContext {
        db: &db,
        storage: &storage,
        provider: &provider,
        prompts: &prompts,
        events: &events,
    };

    let summary = proofread_chapter(&ctx, project.id, 1, &ProofreadConfig::default())
        .await
        .unwrap();
    let revised = std::fs::read_to_string(&summary.revised_path).unwrap();
    let diff = std::fs::read_to_string(&summary.diff_path).unwrap();

    println!("=== G4-T5 PROOFREAD SUMMARY ===");
    println!(
        "applied={}, rejected={}, retention={:.3}, remaining_foreign={}",
        summary.applied_count,
        summary.rejected_count,
        summary.overall_retention_ratio,
        summary.remaining_foreign_hits
    );
    println!("=== DIFF LOG ===\n{diff}");
    println!("=== REVISED TEXT ===\n{revised}");

    assert!(summary.applied_count >= 1);
    assert_eq!(summary.remaining_foreign_hits, 0);
    assert!(summary.overall_retention_ratio >= 0.80);
    // Clean paragraphs 1 and 3 must stay intact.
    assert!(revised.contains("차가운 바람이 성벽 위 낡은 깃발을 거칠게 흔들었다."));
    assert!(revised
        .contains("이서연은 촛불을 조심스럽게 들어 올리며 석판 위의 문양을 손끝으로 짚었다."));
}
