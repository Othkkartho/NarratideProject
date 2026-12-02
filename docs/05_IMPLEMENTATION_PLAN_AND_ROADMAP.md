# 05. 단계별 구현 계획(Plan) 및 로드맵

본 문서는 Narratide 프로젝트의 개발 우선순위, 단계별 구현 계획(Phase 0 ~ Phase 4), **LM Studio + Gemma 4 31B** 기반 검증 매트릭스, 리스크 대응 전략 및 개발 거버넌스 규칙을 정의합니다.

---

## 1. 플랫폼 개발 우선순위 원칙

1. **1순위 — 앱(App) 완전 개발 및 검증**
   - `crates/core` 순수 엔진 → `crates/cli` 검증 앱 → `crates/desktop` (Tauri v2 데스크톱 GUI 앱) 순으로 **로컬 애플리케이션을 완전히 개발하고 장편(20~50편) 실전 테스트까지 완료**합니다.
2. **2순위 — 웹(Web) 버전 개발 (일정 미정 / TBD)**
   - 웹 버전(`crates/web`)은 위 **앱 개발이 완전히 완료되고 안정화된 이후에 착수**하며, 현 시점 로드맵 상 **구체적 일정은 미정(TBD)**으로 관리합니다.

---

## 2. 로드맵 요약 (Roadmap)

```mermaid
flowchart LR
    P0["Phase 0: Git 및 CI 기반 셋업"] --> P1["Phase 1: Core 엔진 + CLI 앱 (Step 1~5)"]
    P1 --> P2["Phase 2: LM Studio + Gemma 4 31B 실전 장편 검증"]
    P2 --> P3["Phase 3: Tauri v2 데스크톱 GUI 앱 완성 (v1.0.0)"]
    P3 --> P4["Phase 4: 웹 버전 개발 (앱 완료 후 착수 - 일정 미정/TBD)"]
```

| Phase | 목표 | 산출물 | 상태 / 일정 |
| :--- | :--- | :--- | :--- |
| **Phase 0** | Git/브랜치/CI/CD 및 Workspace 기반 구축 | `.gitignore`, GitHub Actions CI/CD, 루트 `Cargo.toml` | **완료** |
| **Phase 1** | 순수 Rust 코어 엔진 및 CLI 앱 구현 (`.agents/GEMINI.md` Step 1~5) | `crates/core`, `crates/cli`, `prompts/*.j2`, 단위/통합 테스트 | **완료** |
| **Phase 2** | **LM Studio + Gemma 4 31B** 실전 집필·퇴고 검증 및 튜닝 | `06_PHASE2_GEMMA4_VERIFICATION_REPORT.md`,Thinking/Runaway/JSON 폴백 수정 | **완료** |
| **Phase 3** | **Tauri v2 데스크톱 앱** 개발 및 릴리즈 패키징 | `crates/desktop` (16개 IPC 커맨드 + 6단계 Studio UI), 릴리즈 워크플로우 | **완료** |
| **Phase 4** | **웹 버전 (`crates/web`)** 개발 (Axum API/SSE + Web UI) | 웹 백엔드 및 브라우저 클라이언트 | **일정 미정 (TBD, 앱 완전 개발 이후)** |

---

## 3. 단계별 상세 구현 계획 (Implementation Plan)

### Phase 0: 프로젝트 기반 및 Git/CI 셋업
- Git 저장소 초기화, `main` 브랜치 보호 기준 확립 (모든 개발은 `feat/*`, `fix/*`, `docs/*` 브랜치에서 진행 후 PR 병합).
- Rust 툴체인 통일 (`rustfmt.toml`, `clippy` 엄격 모드).
- GitHub Actions 워크플로우 구성:
  - **CI**: PR 생성/업데이트 시 `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --workspace` 자동 실행.
  - **CD (Phase 1/3 릴리즈 준비)**: 태그 푸시 시 Windows(`.zip`), macOS(`.tar.gz`/`.zip`), Linux(`.tar.gz`) 바이너리 아카이브 빌드 및 Release Assets 업로드.

### Phase 1: Core Engine & CLI 구현 (`.agents/GEMINI.md` Step 1~5 매핑)

#### Step 1: Workspace, SQLite 영속성 및 파일 저장소 (`db` + `storage`)
- 루트 `Cargo.toml` 및 `crates/core`, `crates/cli` 크레이트 골격 생성.
- `crates/core/migrations/0001_initial.sql` 작성 (`projects`, `characters`, `chapters`, `chapter_beats`, `arc_summaries`, `plot_threads`, `overlap_reports`, `revision_patches`, `generation_runs`).
- `config.rs`: 글자 수 상한(`<= 10,000`), 회차 수(`1..=100`), `ModelProfile` 검증 로직.
- `storage/`: 프로젝트 폴더(`00_prompts` ~ `06_export`) 생성, 원자적 `.txt` 파일 쓰기, SHA-256 해시 동기화.
- **검증(Unit Tests)**: 인메모리/임시 SQLite 마이그레이션, CRUD, 체크포인트 재개 상태 전이, 파일 해시 동기화 테스트.

#### Step 2: LLM 추상화, LM Studio / Ollama 어댑터 & Watchdog (`llm`)
- `LlmProvider` 트레이트 및 `ProsePreset` / `ExtractionPreset` / `ProofreadPreset` / `OutlinePreset` / `BackoffPreset` 구현.
- `OpenAiCompatProvider` (LM Studio SSE 파서, `finish_reason`, `usage`, `json_schema`) 및 `OllamaProvider` (`/api/chat`, `num_ctx`, NDJSON 파서) 구현.
- Thinking 토큰(`<think>`, `<thought>`, `reasoning_content`) 분리 파서.
- `generate_structured<T>()` JSON 복구(코드 펜스 제거) 및 최대 2회 에러 피드백 재시도.
- 실시간 스트리밍 반복 감시자(Streaming Repetition Watchdog) 및 `CancellationToken` 중단 로직.
- **검증(Unit Tests)**: 로컬 Mock HTTP 서버(`wiremock` 또는 `axum` 테스트 서버)로 SSE/NDJSON 스트리밍, `finish_reason="length"`, `<think>` 분리, 반복 루프 조기 중단, JSON 파싱 실패 후 재시도 성공 케이스 검증.

#### Step 3: 3-Tier 메모리, 한국어 토큰 버짓 & 프롬프트 템플릿 (`memory` + `prompt`)
- 한국어 음절 기반 보수적 토큰 추정기 및 `usage.prompt_tokens` 이동 평균 보정기.
- 5단계 계층적 자동 트리머(아크 축소 → 비등장 인물 제외 → 최근 요약 축소 → 복선 후순위 → Rolling Tail 축소) + 보호 코어 불변성 보장.
- `prompts/*.j2` 8종 한국어 소설 템플릿 작성 및 `minijinja` 로더 구현.
- **검증(Unit Tests)**: 예산 초과 시 트리밍 우선순위 검증, 보호 코어(System/Treatment/Beat) 절대 보존 단언 테스트, 템플릿 렌더링 스냅샷 테스트.

#### Step 4: 5단계 파이프라인 상태 머신 & 내보내기 (`pipeline` + `export`)
- **Stage 1~2 (`synopsis.rs`)**: 주제/시스템 프롬프트 기반 시놉시스 생성, `01_synopsis/synopsis.txt` 저장, 인물/복선/시점/문체 구조화 추출.
- **Stage 3 (`treatment.rs`)**: 아크 단위 청크(3~5편) 트리트먼트 생성, `02_treatments/` 저장, `chapter_beats` 자동 분할 및 YAML 임포트 지원.
- **Stage 4 (`drafting.rs`)**:
  - Beat 순차 집필, `finish_reason=="length"` + 문장 미완결 감지 시 접합부 중복 제거 이어쓰기, 70% 미만 시 Length Guard 1회 보강.
  - Beat 직후 5-gram Jaccard 유사도 게이트(>= 25% 시 재생성).
  - `03_drafts/ep_NNN.txt` 저장, 사후 추출(`PostChapterExtraction`), 5편 단위 `arc_summaries` 생성.
- **Stage 5A (`overlap.rs`)**:
  - 2~3편 슬라이딩 윈도우 묶음 검증 + 회차별 앞/중/끝(Head/Middle/Tail) 슬라이스 추출 및 교차 비교.
  - Rust 결정적 분석기(N-gram/SimHash/외국어 정규식/메타 기호) + LLM 의미적 중복 감사 + `04_reviews/overlap_report.txt` 저장.
- **Stage 5B (`proofread.rs`)**:
  - 1편씩 문단 ID 청크 분할 → Preserve-First 패치 목록 생성 → Rust 가드레일(정확 일치 + 원문 보존율 >= 75% + 외국어 잔존 재스캔) → `05_revised/ep_NNN.txt` & `04_reviews/diffs/ep_NNN_diff.txt` 저장.
- **Stage 6 (`export/`)**: 전체 완료 원고를 단일 `.txt` 및 `.md`로 병합.
- **검증(Integration Tests)**: Mock LLM을 연결한 5편 E2E 파이프라인(중단 후 Resume 포함), 10,000자 상한 분할 테스트, 과잉 퇴고 패치 거부 가드레일 테스트, 한자/영어/일본어 한글화 테스트.

#### Step 5: CLI 인터페이스 (`crates/cli`)
- 주요 명령어 체계:
  - `narratide init` (대화형 주제·시스템 프롬프트·편수·글자 수·모델 프로필 설정)
  - `narratide synopsis` (생성 / 편집 후 `sync` / 승인)
  - `narratide treatment` (아크 단위 생성 / YAML 임포트 / 확인)
  - `narratide draft [--chapter N | --all | --resume]` (실시간 토큰 스트리밍 출력 & 중단 재개)
  - `narratide audit-overlap [--mode batch|slice]` (2~3편 묶음 / 앞·중·끝 슬라이스 중복 검사)
  - `narratide proofread [--chapter N | --all]` (1편씩 최소 침습 퇴고 및 거부 패치 수동 검토)
  - `narratide export [--format txt|md]` (최종 합본 내보내기)
  - `narratide doctor` (LM Studio / Ollama 연결 및 모델 상태 점검)

---

### Phase 2: LM Studio + Gemma 4 31B 실전 검증 및 튜닝

CLI 완성 직후, 실제 **LM Studio + Gemma 4 31B**를 연결해 아래 5개 검증 시나리오를 통과해야 Phase 3로 진입합니다.

| 테스트 ID | 시나리오 | 목표 기준 |
| :--- | :--- | :--- |
| **G4-T1** | 연결 및 Structured Output 안정성 | `generate_structured` 20회 연속 호출 성공률 >= 95% (재시도 포함 100%) |
| **G4-T2** | 단기 풀 파이프라인 (5편 × 3,000자) | Stage 1→5B 전 과정 완주, `03_drafts` 및 `05_revised` `.txt` 파일 정상 생성 |
| **G4-T3** | 중장편 및 최대 분량 테스트 (20편 × 4,500자 + 1편 9,500자 상한 테스트) | 짤림/무한 반복 0건, 5편 단위 아크 요약 정상 작동, 인위적 서버 종료 후 `draft --resume`으로 무손실 재개 |
| **G4-T4** | 소형 컨텍스트 제한 테스트 (LM Studio `n_ctx = 8192`) | `Small` 프로필 적용 시 입력 토큰 초과 오류 0건, 5단계 트리머 정상 동작 |
| **G4-T5** | 최소 침습 퇴고 & 한글화 정밀도 | 한자·영어·일본어·비문이 의도적으로 섞인 샘플에서 정상 문장 보존율 >= 85%, 외국어 제거율 100% |

---

### Phase 3: 데스크톱 앱(Desktop GUI — Tauri v2) 개발 (`crates/desktop`)
- `crates/core`를 Tauri Rust 백엔드에 직접 임베딩하고 `PipelineEvent`를 Tauri Event로 프론트엔드에 실시간 전달.
- 핵심 UI 화면 구성:
  1. **프로젝트 위자드**: 주제 프롬프트, 고정 시스템 프롬프트, 분량(최대 10,000자)·편수(최대 100편) 슬라이더, LM Studio 연결 테스트(`doctor`).
  2. **시놉시스 & 캐릭터 보드**: `.txt` 에디터 연동, 등장인물 동적 상태/복선 카드 뷰.
  3. **트리트먼트 아크 보드**: 5편 아크별 회차 사건/핵심 대사 카드 편집기.
  4. **실시간 집필 스튜디오**: 비트(Beat) 진행률, 실시간 스트리밍 뷰어(Thinking 로그 토글 분리), 중단/재개 버튼.
  5. **중복 감사 & Diff 퇴고 리뷰어**: 2~3편 묶음/슬라이스 중복 하이라이트, 1편씩 문단별 Side-by-Side Diff 및 가드레일 거부 패치 수동 승인/거절 UI.
- Windows(`.zip`), macOS(`.tar.gz`/`.zip`), Linux(`.tar.gz`) 배포 아티팩트 생성.

---

### Phase 4: 웹 버전 개발 (`crates/web`) — **[일정 미정 / TBD]**
> [!NOTE]
> 본 단계는 **Phase 1~3(앱)의 완전한 개발 및 검증이 끝난 이후**에 별도로 착수합니다. 현재 일정은 미정(TBD)입니다.

- 예정 방향:
  - `crates/core`의 비동기 `PipelineEvent` 스트림을 그대로 재사용하는 `axum` 기반 REST + SSE/WebSocket 서버(`crates/web`).
  - Phase 3에서 구축한 프론트엔드 UI 컴포넌트를 웹 API 어댑터에 연결.
  - 다중 프로젝트 세션 관리, 작업 큐, 원격 LM Studio/Ollama 서버 보안 접근 제어 추가 검토.

---

## 4. 주요 리스크 및 완화 전략

| 리스크 | 발생 원인 | 구조적 완화 전략 |
| :--- | :--- | :--- |
| **Gemma 4 31B의 JSON 스키마 이탈** | 추론 태그(`<think>`) 혼입 또는 코드 펜스 출력 | 응답 Sanitizer(태그/펜스 제거) + 파싱 에러 피드백 포함 2회 자동 재시도 |
| **한국어 토큰 수 과소 추정으로 컨텍스트 초과** | 모델/양자화별 토크나이저 차이 | 초기 보수 계수(1.35 tok/char) 적용 + API `usage.prompt_tokens` 기반 실시간 이동 평균 보정 |
| **퇴고 시 LLM의 과잉 개작** | 전체 문단 재작성 시 멀쩡한 문체 훼손 | 문단 ID Search-Replace 패치 전용 + Rust 보존율(<75%) 가드레일 자동 차단 |
| **50~100편 트리트먼트 후반부 일관성 저하** | 단일 호출 출력 한계 및 앞부분 망각 | 3~5편 아크 단위 청크 생성 + 직전 아크 요약·미회수 복선 주입 |
| **집필 도중 LM Studio 크래시/OOM** | 장시간 GPU 부하 또는 사용자 중단 | Beat 완료 즉시 SQLite 커밋 + `.txt` 원자적 쓰기, 실패 비트부터 `--resume` 복구 |

---

## 5. 개발 거버넌스 및 규칙 준수

본 프로젝트의 모든 코드 작성과 협업은 `.agents/rules/gemini_antigravity_development_rules.md`를 따릅니다:
1. **코드 스타일**: Google Rust Style Guide 준수 (`cargo fmt`, `cargo clippy -- -D warnings` 통과 필수).
2. **Git / PR 워크플로우**:
   - `main` 직접 푸시 금지, 모든 작업은 Feature/Fix 브랜치에서 수행 후 PR로 병합.
   - 커밋 메시지는 **Conventional Commits 1.0.0** (`feat:`, `fix:`, `docs:`, `test:`, `refactor:`) 준수.
   - PR 제목 및 설명은 영어로 작성하며 `.github/pull_request_template.md` 양식을 따름.
3. **버전 관리**: **Semantic Versioning 2.0.0** (`0.1.0` 시작 → 앱 기능 추가 시 MINOR, 버그/리팩토링 시 PATCH, 사용자 승인 시 `1.0.0` 릴리즈).
4. **테스트 필수**: 모든 신규 기능·버그 수정 시 단위 테스트를 포함하며, PR 전 전체 테스트 통과를 검증합니다.
