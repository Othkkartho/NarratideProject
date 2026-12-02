# 04. 데이터 모델 및 이중 영속성(.txt + SQLite) 설계서

본 문서는 Narratide의 상태 관리, 중단 복구(Resume), 3-Tier 메모리 조회를 위한 SQLite 스키마와 사용자가 모든 단계의 산출물을 직접 확인·편집할 수 있는 `.txt` 파일 저장소 동기화 구조를 정의합니다.

---

## 1. 이중 영속성 아키텍처 (SQLite + Workspace `.txt`)

| 저장소 | 역할 | 기록 시점 |
| :--- | :--- | :--- |
| **SQLite (`narratide.db`)** | 파이프라인 상태 머신, 비트 체크포인트, 3-Tier 요약/동적 캐릭터 상태, 복선, 중복 감사 리포트, 패치 이력, 토큰 보정 로그 | 각 비트/단계 완료 즉시 트랜잭션 커밋 |
| **파일 시스템 (`.txt`, `.toml`, `.json`)** | 사용자가 메모장/에디터로 바로 읽고 수정할 수 있는 단계별 원고 및 최종 산출물 | 각 단계(주제·시놉시스·트리트먼트·초안·검증·퇴고·내보내기) 완료 즉시 원자적 쓰기 |

### 원자적 파일 쓰기 및 해시 기반 역동기화 (`sync`)
1. **Atomic Write**: 모든 `.txt` 파일은 임시 파일(`*.tmp`)에 UTF-8로 기록·플러시(`sync_all`)한 뒤 대상 경로로 `rename`하여 쓰기 도중 크래시가 나도 기존 파일이 깨지지 않게 보장합니다.
2. **SHA-256 해시 추적**: DB에 `synopsis_hash`, `treatment_hash` 등을 함께 저장합니다. 사용자가 외부 에디터로 `01_synopsis/synopsis.txt` 또는 `02_treatments/ep_001_treatment.txt`를 수정한 경우, 다음 단계 실행 시 해시 불일치를 감지하여 수정된 `.txt`를 기준으로 DB를 동기화할지 확인(또는 자동 반영)합니다.

---

## 2. 프로젝트 디렉토리 구조 표준

```text
projects/
└── <project_slug>/
    ├── narratide.db                     # SQLite 상태 및 메모리 DB
    ├── project.toml                     # 프로젝트 설정 및 ModelProfile 스냅샷
    ├── 00_prompts/
    │   ├── topic_prompt.txt             # Stage 1: 사용자 주제/아이디어 프롬프트
    │   └── system_prompt.txt            # Stage 1: 전 과정 유지용 시스템 프롬프트
    ├── 01_synopsis/
    │   ├── synopsis.txt                 # Stage 2: 배경/인물/사건/시점/문체 시놉시스
    │   └── synopsis_structured.json     # Stage 2: 추출된 캐릭터/복선 구조화 백업
    ├── 02_treatments/
    │   ├── treatment_full.txt           # Stage 3: 전체 편수 통합 트리트먼트
    │   ├── ep_001_treatment.txt         # Stage 3: 1편 사건 및 핵심 대사 트리트먼트
    │   └── ...
    ├── 03_drafts/
    │   ├── ep_001.txt                   # Stage 4: 1편 초안 본문 (2,500~10,000자)
    │   └── ...
    ├── 04_reviews/
    │   ├── overlap_report.txt           # Stage 5A: 2~3편 묶음 및 앞/중/끝 슬라이스 검증 리포트
    │   └── diffs/
    │       ├── ep_001_diff.txt          # Stage 5B: 1편 최소 침습 패치 내역 및 거부된 패치 로그
    │       └── ...
    ├── 05_revised/
    │   ├── ep_001.txt                   # Stage 5B: 퇴고 및 한글화 완료 본문
    │   └── ...
    └── 06_export/
        ├── <title>_complete.txt         # Stage 6: 최종 전편 합본 (.txt)
        └── <title>_complete.md          # Stage 6: 최종 전편 합본 (.md)
```

---

## 3. 엔티티 관계 다이어그램 (ER Diagram)

```mermaid
erDiagram
    PROJECTS ||--o{ CHARACTERS : "has"
    PROJECTS ||--o{ CHAPTERS : "contains"
    PROJECTS ||--o{ ARC_SUMMARIES : "summarizes"
    PROJECTS ||--o{ PLOT_THREADS : "tracks"
    PROJECTS ||--o{ OVERLAP_REPORTS : "audits"
    PROJECTS ||--o{ GENERATION_RUNS : "logs"
    CHAPTERS ||--o{ CHAPTER_BEATS : "splits_into"
    CHAPTERS ||--o{ REVISION_PATCHES : "revises"
    CHAPTER_BEATS ||--o{ GENERATION_RUNS : "records"

    PROJECTS {
        integer id PK
        text slug UK
        text title
        text topic_prompt
        text system_prompt
        integer target_chapters
        integer chapter_min_chars
        integer chapter_max_chars
        integer context_limit
        text current_stage
    }

    CHARACTERS {
        integer id PK
        integer project_id FK
        text name
        text role
        text static_profile
        text dynamic_state_json
        integer last_updated_chapter
    }

    CHAPTERS {
        integer id PK
        integer project_id FK
        integer chapter_number
        text title
        text treatment_text
        integer target_chars
        text status
        text draft_content
        text revised_content
        text summary_detailed
        text summary_brief
        text ending_tail
    }

    CHAPTER_BEATS {
        integer id PK
        integer chapter_id FK
        integer beat_order
        text instruction
        text character_ids_json
        integer target_chars
        text generated_content
        integer char_count
        text status
    }

    ARC_SUMMARIES {
        integer id PK
        integer project_id FK
        integer arc_index
        integer start_chapter
        integer end_chapter
        text summary_text
    }

    PLOT_THREADS {
        integer id PK
        integer project_id FK
        text title
        text description
        integer introduced_chapter
        integer resolved_chapter
        text status
    }

    OVERLAP_REPORTS {
        integer id PK
        integer project_id FK
        text check_mode
        text chapter_range
        real similarity_score
        text findings_json
        text status
    }

    REVISION_PATCHES {
        integer id PK
        integer chapter_id FK
        integer paragraph_index
        text original_span
        text revised_span
        text category
        real similarity_ratio
        text status
    }

    GENERATION_RUNS {
        integer id PK
        integer project_id FK
        integer chapter_id FK
        integer beat_id FK
        text stage
        integer prompt_tokens
        integer completion_tokens
        text finish_reason
        integer aborted_repetition
    }
```

---

## 4. SQLite 테이블 DDL 설계 (`crates/core/migrations/0001_initial.sql`)

```sql
PRAGMA foreign_keys = ON;
PRAGMA journal_mode = WAL;

CREATE TABLE projects (
    id                  INTEGER PRIMARY KEY AUTOINCREMENT,
    slug                TEXT NOT NULL UNIQUE,
    title               TEXT NOT NULL,
    topic_prompt        TEXT NOT NULL,
    system_prompt       TEXT NOT NULL,
    genre               TEXT NOT NULL DEFAULT '',
    pov                 TEXT NOT NULL DEFAULT '',
    style_guide         TEXT NOT NULL DEFAULT '',
    worldbuilding       TEXT NOT NULL DEFAULT '',
    synopsis_text       TEXT NOT NULL DEFAULT '',
    synopsis_hash       TEXT NOT NULL DEFAULT '',
    target_chapters     INTEGER NOT NULL DEFAULT 50 CHECK (target_chapters BETWEEN 1 AND 100),
    chapter_min_chars   INTEGER NOT NULL DEFAULT 2500 CHECK (chapter_min_chars >= 500),
    chapter_max_chars   INTEGER NOT NULL DEFAULT 5500 CHECK (chapter_max_chars BETWEEN chapter_min_chars AND 10000),
    llm_provider        TEXT NOT NULL DEFAULT 'openai_compat',
    llm_base_url        TEXT NOT NULL DEFAULT 'http://127.0.0.1:1234/v1',
    llm_model           TEXT NOT NULL DEFAULT 'gemma-4-31b',
    model_profile_json  TEXT NOT NULL,
    context_limit       INTEGER NOT NULL DEFAULT 24576 CHECK (context_limit >= 2048),
    ko_tokens_per_char  REAL NOT NULL DEFAULT 1.35,
    current_stage       TEXT NOT NULL DEFAULT 'TOPIC_SETUP',
    created_at          TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    updated_at          TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

CREATE TABLE characters (
    id                    INTEGER PRIMARY KEY AUTOINCREMENT,
    project_id            INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    name                  TEXT NOT NULL,
    role                  TEXT NOT NULL,
    static_profile        TEXT NOT NULL,
    dynamic_state_json    TEXT NOT NULL DEFAULT '{}',
    last_updated_chapter  INTEGER NOT NULL DEFAULT 0,
    UNIQUE(project_id, name)
);

CREATE TABLE chapters (
    id                  INTEGER PRIMARY KEY AUTOINCREMENT,
    project_id          INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    chapter_number      INTEGER NOT NULL CHECK (chapter_number >= 1),
    title               TEXT NOT NULL DEFAULT '',
    treatment_text      TEXT NOT NULL DEFAULT '',
    treatment_hash      TEXT NOT NULL DEFAULT '',
    key_dialogues_json  TEXT NOT NULL DEFAULT '[]',
    target_chars        INTEGER NOT NULL CHECK (target_chars BETWEEN 500 AND 10000),
    status              TEXT NOT NULL DEFAULT 'PENDING'
                        CHECK (status IN ('PENDING', 'TREATMENT_READY', 'DRAFTING', 'DRAFT_REVIEW', 'OVERLAP_CHECKED', 'REVISED', 'COMPLETED')),
    draft_content       TEXT NOT NULL DEFAULT '',
    draft_char_count    INTEGER NOT NULL DEFAULT 0,
    revised_content     TEXT NOT NULL DEFAULT '',
    revised_char_count  INTEGER NOT NULL DEFAULT 0,
    summary_detailed    TEXT NOT NULL DEFAULT '',
    summary_brief       TEXT NOT NULL DEFAULT '',
    ending_tail         TEXT NOT NULL DEFAULT '',
    updated_at          TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    UNIQUE(project_id, chapter_number)
);

CREATE TABLE chapter_beats (
    id                  INTEGER PRIMARY KEY AUTOINCREMENT,
    chapter_id          INTEGER NOT NULL REFERENCES chapters(id) ON DELETE CASCADE,
    beat_order          INTEGER NOT NULL CHECK (beat_order >= 1),
    instruction         TEXT NOT NULL,
    character_ids_json  TEXT NOT NULL DEFAULT '[]',
    target_chars        INTEGER NOT NULL,
    generated_content   TEXT NOT NULL DEFAULT '',
    char_count          INTEGER NOT NULL DEFAULT 0,
    status              TEXT NOT NULL DEFAULT 'PENDING'
                        CHECK (status IN ('PENDING', 'GENERATING', 'COMPLETED', 'FAILED')),
    retry_count         INTEGER NOT NULL DEFAULT 0,
    finish_reason       TEXT NOT NULL DEFAULT '',
    updated_at          TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    UNIQUE(chapter_id, beat_order)
);

CREATE TABLE arc_summaries (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    project_id     INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    arc_index      INTEGER NOT NULL CHECK (arc_index >= 1),
    start_chapter  INTEGER NOT NULL,
    end_chapter    INTEGER NOT NULL,
    summary_text   TEXT NOT NULL,
    created_at     TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    UNIQUE(project_id, arc_index)
);

CREATE TABLE plot_threads (
    id                  INTEGER PRIMARY KEY AUTOINCREMENT,
    project_id          INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    title               TEXT NOT NULL,
    description         TEXT NOT NULL,
    introduced_chapter  INTEGER NOT NULL DEFAULT 0,
    resolved_chapter    INTEGER,
    status              TEXT NOT NULL DEFAULT 'OPEN'
                        CHECK (status IN ('OPEN', 'DEVELOPING', 'RESOLVED'))
);

CREATE TABLE overlap_reports (
    id                INTEGER PRIMARY KEY AUTOINCREMENT,
    project_id        INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    check_mode        TEXT NOT NULL CHECK (check_mode IN ('BATCH_WINDOW', 'SLICE_COMPARE')),
    chapter_range     TEXT NOT NULL,
    similarity_score  REAL NOT NULL DEFAULT 0.0,
    findings_json     TEXT NOT NULL DEFAULT '[]',
    status            TEXT NOT NULL DEFAULT 'OPEN'
                      CHECK (status IN ('OPEN', 'RESOLVED', 'PASSED')),
    created_at        TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

CREATE TABLE revision_patches (
    id                INTEGER PRIMARY KEY AUTOINCREMENT,
    chapter_id        INTEGER NOT NULL REFERENCES chapters(id) ON DELETE CASCADE,
    paragraph_index   INTEGER NOT NULL,
    original_span     TEXT NOT NULL,
    revised_span      TEXT NOT NULL,
    category          TEXT NOT NULL
                      CHECK (category IN ('FOREIGN_SCRIPT', 'AWKWARD_STYLE', 'TYPO_WORDING', 'REPETITION', 'CONTINUITY')),
    reason            TEXT NOT NULL,
    similarity_ratio  REAL NOT NULL,
    status            TEXT NOT NULL
                      CHECK (status IN ('APPLIED', 'REJECTED_GUARDRAIL', 'USER_OVERRIDDEN')),
    created_at        TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

CREATE TABLE generation_runs (
    id                  INTEGER PRIMARY KEY AUTOINCREMENT,
    project_id          INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    chapter_id          INTEGER REFERENCES chapters(id) ON DELETE SET NULL,
    beat_id             INTEGER REFERENCES chapter_beats(id) ON DELETE SET NULL,
    stage               TEXT NOT NULL,
    model_name          TEXT NOT NULL,
    prompt_tokens       INTEGER NOT NULL DEFAULT 0,
    completion_tokens   INTEGER NOT NULL DEFAULT 0,
    elapsed_ms          INTEGER NOT NULL DEFAULT 0,
    finish_reason       TEXT NOT NULL DEFAULT '',
    aborted_repetition  INTEGER NOT NULL DEFAULT 0,
    error_message       TEXT NOT NULL DEFAULT '',
    created_at          TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

CREATE INDEX idx_chapters_project_num ON chapters(project_id, chapter_number);
CREATE INDEX idx_beats_chapter_order ON chapter_beats(chapter_id, beat_order);
CREATE INDEX idx_plot_threads_status ON plot_threads(project_id, status);
CREATE INDEX idx_patches_chapter ON revision_patches(chapter_id, paragraph_index);
CREATE INDEX idx_runs_project_stage ON generation_runs(project_id, stage);
```

---

## 5. 핵심 JSON 구조체 계약 (Structured Output Contracts)

### 5.1. `DynamicCharacterState`
```json
{
  "location": "북부 관문 낡은 여관 2층",
  "condition": "왼팔 경상, 피로 누적",
  "inventory": ["무명 검", "봉인된 편지"],
  "relationships": {
    "이서연": "경계에서 신뢰로 이동 중"
  },
  "current_goal": "새벽 전까지 성문을 빠져나갈 단서 확보"
}
```

### 5.2. `PostChapterExtraction` (Stage 4 회차 종료 후 추출)
```json
{
  "summary_detailed": "400~600자 상세 요약",
  "summary_brief": "120~200자 압축 요약",
  "character_updates": [
    {
      "name": "강민호",
      "location": "폐기된 종탑",
      "condition": "우측 어깨 타박상",
      "inventory_added": ["녹슨 열쇠"],
      "inventory_removed": [],
      "relationship_notes": {}
    }
  ],
  "new_plot_threads": [
    { "title": "열쇠의 문양", "description": "종탑 바닥에 새겨진 가문 인장과 일치" }
  ],
  "resolved_plot_threads": ["야간 순찰대의 배신자 추적"]
}
```

### 5.3. `ProofreadPatchList` (Stage 5B 최소 침습 퇴고)
```json
{
  "patches": [
    {
      "paragraph_id": 4,
      "original_span": "그의 머릿속에는 수많은 記憶과 regret가 엉켜 있었다.",
      "revised_span": "그의 머릿속에는 수많은 기억과 후회가 엉켜 있었다.",
      "category": "FOREIGN_SCRIPT",
      "reason": "한자 '記憶'과 영문 'regret'을 자연스러운 한글 '기억'과 '후회'로 순화"
    }
  ]
}
```
