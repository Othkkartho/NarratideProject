# 01. 시스템 아키텍처 및 Rust Workspace 설계서

본 문서는 Narratide의 전체 소프트웨어 아키텍처, 크레이트(Crate) 경계, 비동기 이벤트 스트림 설계 및 핵심 기술 스택을 정의합니다.

---

## 1. 핵심 아키텍처 원칙

1. **Strict API-Only (외부 추론 서버 위임)**
   - 애플리케이션 바이너리 내부에 `llama.cpp`, GGML, Candle 등 로컬 모델 추론 엔진을 직접 내장하거나 모델을 로드하지 않습니다.
   - 오직 외부에서 실행 중인 **LM Studio (OpenAI Compatible HTTP API)** 및 **Ollama Native API (`/api/chat`)**와 HTTP(SSE/NDJSON 스트리밍)로 통신합니다.
2. **UI 비종속 순수 코어 (`crates/core`)**
   - LLM 통신, 3-Tier 메모리 조립, 토큰 버짓 관리, 5단계 집필·퇴고 파이프라인, SQLite 영속성 및 `.txt` 파일 저장 로직은 모두 `crates/core`에 캡슐화합니다.
   - `crates/core`는 CLI 입출력(`stdin`/`stdout`)이나 GUI 프레임워크에 일절 의존하지 않으며, 모든 진행 상태와 토큰 스트림을 **`PipelineEvent` 비동기 채널**로 발행합니다.
3. **앱 우선(App-First) 점진적 확장 구조**
   - 1차로 `crates/core` + `crates/cli`를 완성해 LM Studio + Gemma 4 31B 환경에서 장편 집필 파이프라인을 검증하고, 이어서 `crates/desktop`(Tauri v2)으로 데스크톱 앱을 완성합니다.
   - 웹 버전(`crates/web`)은 데스크톱 앱이 완전히 개발 완료된 이후 착수합니다(**일정 미정 / TBD**).
4. **이중 영속성 및 무중단 재개 (Crash-Safe Resume)**
   - 모든 비트(Beat)와 회차·퇴고 결과는 생성 직후 SQLite 트랜잭션으로 커밋하고, 동시에 사용자 가독성이 보장된 `.txt` 파일로 원자적 저장(Atomic Write)합니다.
   - 로컬 LLM 서버 중단, OOM, 네트워크 타임아웃 발생 시 완료된 비트/단계는 보존하고 실패 지점부터 즉시 재개할 수 있습니다.
5. **모델 탄력성 (Parameter & Context Agnostic)**
   - 작은 파라미터/컨텍스트 한계를 가진 모델부터 대형 모델까지 동일한 파이프라인 코드 위에서 설정(`ModelProfile`)만으로 안전하게 동작합니다.

---

## 2. Rust Workspace 구조

```text
NarratideProject/
├── Cargo.toml                  # Workspace 루트 매니페스트 (resolver = "2")
├── Cargo.lock
├── docs/                       # 설계서 및 로드맵 문서
├── prompts/                    # minijinja 기반 외부 한국어 소설 프롬프트 템플릿 (.j2)
│   ├── synopsis.j2
│   ├── treatment_arc.j2
│   ├── beat_draft.j2
│   ├── beat_continue.j2
│   ├── post_extract.j2
│   ├── arc_summary.j2
│   ├── overlap_audit.j2
│   └── proofread_patch.j2
└── crates/
    ├── core/                   # [Phase 1] 순수 집필 엔진 라이브러리 (narratide-core)
    │   ├── migrations/         # sqlx SQLite 마이그레이션 SQL
    │   └── src/
    │       ├── lib.rs
    │       ├── config.rs       # 프로젝트 설정, ModelProfile, 상한 검증(<=10,000자, <=100편)
    │       ├── error.rs        # thiserror 기반 구조화 에러 타입
    │       ├── events.rs       # PipelineEvent 채널/스트림 정의
    │       ├── llm/            # LlmProvider 트레이트, OpenAI-Compat, Ollama, Watchdog
    │       ├── db/             # sqlx 풀, 도메인 모델, 리포지토리 계층
    │       ├── storage/        # 프로젝트 디렉토리(.txt/.json/.toml) 원자적 동기화
    │       ├── memory/         # 3-Tier 메모리 빌더, 한국어 토큰 추정기, 5단계 트리머
    │       ├── prompt/         # minijinja 템플릿 로더 및 컨텍스트 바인딩
    │       ├── pipeline/       # Stage 1~5 상태 머신
    │       │   ├── mod.rs
    │       │   ├── synopsis.rs     # Stage 2: 시놉시스 생성 & 엔티티 추출
    │       │   ├── treatment.rs    # Stage 3: 아크 청크 트리트먼트 & 비트 분해
    │       │   ├── drafting.rs     # Stage 4: 비트 집필, 짤림 이어쓰기, Length Guard, 사후 추출
    │       │   ├── overlap.rs      # Stage 5A: 2~3편 묶음 & 앞/중/끝 슬라이스 중복 검사
    │       │   └── proofread.rs    # Stage 5B: 문단 패치 퇴고, 보존율/한글화 가드레일
    │       └── export/         # Stage 6: 최종 .txt / .md 병합 내보내기
    ├── cli/                    # [Phase 1] 핵심 파이프라인 실행·검증용 CLI (narratide-cli)
    ├── desktop/                # [Phase 3] Tauri v2 데스크톱 GUI 앱 (narratide-desktop)
    └── web/                    # [Phase 4 - 일정 미정/TBD] Axum REST/SSE 웹 백엔드
```

---

## 3. 컴포넌트 아키텍처

```mermaid
flowchart TD
    subgraph Clients["클라이언트 계층 (UI / 인터랙션)"]
        CLI["crates/cli (터미널 제어 및 검증)"]
        DESK["crates/desktop (Tauri v2 앱 - Phase 3)"]
        WEB["crates/web (Axum 웹 서버 - 일정 미정/TBD)"]
    end

    subgraph Core["crates/core (UI 비종속 순수 엔진)"]
        EVT["PipelineEvent Broadcast Channel"]
        PIPE["Pipeline Orchestrator (Stage 1 ~ Stage 5)"]
        MEM["3-Tier Memory & Token Budget Manager"]
        PRM["Prompt Engine (minijinja)"]
        LLM["LLM Abstraction & Watchdog (SSE / NDJSON)"]
        DB["SQLite Repository (sqlx)"]
        FS["Workspace .txt Storage & Export"]
    end

    subgraph External["외부 프로세스 및 저장소"]
        LMS["LM Studio Server (OpenAI Compat API)"]
        OLL["Ollama Server (/api/chat)"]
        SQLITE[("narratide.db")]
        TXTFILES[("00_prompts ~ 06_export (.txt)")]
    end

    CLI <-->|"Command / PipelineEvent"| PIPE
    DESK <-->|"Tauri IPC / PipelineEvent"| PIPE
    WEB -.->|"HTTP & SSE (TBD)"| PIPE

    PIPE --> EVT
    EVT --> CLI
    EVT --> DESK
    EVT -.-> WEB

    PIPE --> MEM
    PIPE --> PRM
    PIPE --> LLM
    PIPE --> DB
    PIPE --> FS

    MEM --> DB
    LLM -->|"HTTP Stream / JSON Schema"| LMS
    LLM -->|"HTTP Stream / JSON Format"| OLL
    DB <--> SQLITE
    FS <--> TXTFILES
```

---

## 4. 비동기 이벤트 스트림 설계 (`events.rs`)

CLI, 향후 Tauri Desktop, 추후 Web SSE가 별도 폴링 없이 실시간으로 토큰 생성과 상태 변화를 구독할 수 있도록 `tokio::sync::broadcast::Sender<PipelineEvent>`를 사용합니다.

```rust
#[derive(Debug, Clone, serde::Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PipelineEvent {
    StageStarted {
        project_id: i64,
        stage: String,
        message: String,
    },
    StreamToken {
        chapter_number: Option<u32>,
        beat_order: Option<u32>,
        delta: String,
        is_reasoning: bool, // <think> 등 추론 채널 분리 표시용
    },
    RepetitionWarning {
        chapter_number: u32,
        beat_order: u32,
        reason: String,
        retry_attempt: u32,
    },
    ContinuationTriggered {
        chapter_number: u32,
        beat_order: u32,
        reason: String, // "finish_reason_length" | "length_guard_under_70pct"
    },
    BeatCompleted {
        chapter_number: u32,
        beat_order: u32,
        char_count: usize,
        target_chars: usize,
    },
    ChapterMerged {
        chapter_number: u32,
        total_chars: usize,
        file_path: String,
    },
    OverlapAuditResult {
        check_mode: String, // "batch_window" | "slice_compare"
        chapter_range: String,
        passed: bool,
        findings_count: usize,
    },
    ProofreadPatchEvaluated {
        chapter_number: u32,
        applied_count: usize,
        rejected_count: usize,
        retention_ratio: f32,
    },
    StageCompleted {
        project_id: i64,
        stage: String,
    },
    Error {
        stage: String,
        recoverable: bool,
        message: String,
    },
}
```

---

## 5. 핵심 기술 스택 선정

| 영역 | 크레이트 / 기술 | 선정 이유 |
| :--- | :--- | :--- |
| **비동기 런타임** | `tokio` (`full`) | HTTP 스트리밍, 백그라운드 파이프라인 실행, `broadcast`/`mpsc` 이벤트 채널 |
| **HTTP 클라이언트** | `reqwest` (`json`, `stream`, `rustls-tls`) | LM Studio / Ollama SSE·NDJSON 스트리밍 수신 및 타임아웃 제어 |
| **데이터베이스** | `sqlx` (`sqlite`, `runtime-tokio`, `macros`) | 컴파일 타임 SQL 검증 지원, 마이그레이션 내장, 순수 Rust 연동 용이 |
| **템플릿 엔진** | `minijinja` | Jinja2 호환 문법으로 외부 `.j2` 한국어 소설 프롬프트를 코드 수정 없이 관리 |
| **직렬화 / 설정** | `serde`, `serde_json`, `toml`, `serde_yaml` | Structured Output JSON 파싱, `project.toml`, 시놉시스/트리트먼트 YAML 임포트 |
| **텍스트 / 유사도 분석** | `unicode-segmentation`, `regex`, `sha2` | 한국어 자모/음절·어절 단위 정확한 길이 계산, 외국어 정규식 탐지, 해시 동기화 |
| **에러 / 로깅** | `thiserror`, `anyhow`, `tracing`, `tracing-subscriber` | 코어 라이브러리는 `thiserror`, 바이너리는 `anyhow` + 구조화 로그 추적 |
| **CLI** | `clap` (`derive`), `dialoguer` / `indicatif` | 서브커맨드 + 대화형 프롬프트 입력 및 스트리밍 진행률 표시 |
| **데스크톱 GUI (Phase 3)** | `tauri` v2 | 경량 WebView + Rust 코어 직접 임베딩, 크로스 플랫폼 배포(`.zip`, `.tar.gz`) |
| **웹 백엔드 (Phase 4, TBD)** | `axum` | 앱 완전 개발 완료 후 코어의 `PipelineEvent`를 SSE/WebSocket으로 노출 예정 |

---

## 6. 크레이트 간 의존성 규칙

- `crates/core`는 `crates/cli`, `crates/desktop`, `crates/web`을 절대 참조하지 않습니다(단방향 의존).
- 모든 외부 입력 검증(예: 회차당 글자 수 `<= 10,000`, 총 회차 수 `1..=100`, 파일 경로 트래버설 방지)은 UI가 아니라 `crates/core/src/config.rs` 및 도메인 생성자에서 강제합니다.
- 모든 코딩 스타일은 Google Rust Style Guide 및 `rustfmt` / `clippy` 기준을 따릅니다.
