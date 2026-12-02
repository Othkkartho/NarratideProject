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
    current_stage       TEXT NOT NULL DEFAULT 'TOPIC_SETUP'
                        CHECK (current_stage IN (
                            'TOPIC_SETUP',
                            'SYNOPSIS_GEN',
                            'SYNOPSIS_REVIEW',
                            'TREATMENT_GEN',
                            'TREATMENT_REVIEW',
                            'DRAFTING',
                            'OVERLAP_AUDIT',
                            'PROOFREAD',
                            'COMPLETED'
                        )),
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
                        CHECK (status IN (
                            'PENDING',
                            'TREATMENT_READY',
                            'DRAFTING',
                            'DRAFT_REVIEW',
                            'OVERLAP_CHECKED',
                            'REVISED',
                            'COMPLETED'
                        )),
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
                      CHECK (category IN (
                          'FOREIGN_SCRIPT',
                          'AWKWARD_STYLE',
                          'TYPO_WORDING',
                          'REPETITION',
                          'CONTINUITY'
                      )),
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
