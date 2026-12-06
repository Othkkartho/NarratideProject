//! Repository methods for all 9 SQLite domain tables.

use sqlx::QueryBuilder;

use crate::db::models::{
    ArcSummary, Chapter, ChapterBeat, ChapterStatus, Character, GenerationRun, NewArcSummary,
    NewChapter, NewChapterBeat, NewCharacter, NewGenerationRun, NewOverlapReport, NewPlotThread,
    NewProject, NewRevisionPatch, OverlapReport, OverlapStatus, PatchStatus, PlotThread,
    PlotThreadStatus, Project, ProjectStage, RevisionPatch, SynopsisUpdate,
};
use crate::db::Database;
use crate::error::{CoreError, CoreResult};

impl Database {
    // -------------------------------------------------------------------------
    // Projects
    // -------------------------------------------------------------------------

    /// Inserts a new novel project and returns the persisted row.
    pub async fn create_project(&self, input: &NewProject) -> CoreResult<Project> {
        let row = sqlx::query_as::<_, Project>(
            r#"
            INSERT INTO projects (
                slug, title, genre, topic_prompt, system_prompt,
                target_chapters, chapter_min_chars, chapter_max_chars,
                llm_provider, llm_base_url, llm_model,
                model_profile_json, context_limit
            )
            VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            RETURNING *
            "#,
        )
        .bind(&input.slug)
        .bind(&input.title)
        .bind(&input.genre)
        .bind(&input.topic_prompt)
        .bind(&input.system_prompt)
        .bind(input.target_chapters)
        .bind(input.chapter_min_chars)
        .bind(input.chapter_max_chars)
        .bind(input.llm_provider)
        .bind(&input.llm_base_url)
        .bind(&input.llm_model)
        .bind(&input.model_profile_json)
        .bind(input.context_limit)
        .fetch_one(&self.pool)
        .await?;

        Ok(row)
    }

    /// Fetches a project by primary key.
    pub async fn get_project(&self, project_id: i64) -> CoreResult<Project> {
        sqlx::query_as::<_, Project>("SELECT * FROM projects WHERE id = ?")
            .bind(project_id)
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| CoreError::NotFound(format!("project id {project_id}")))
    }

    /// Fetches a project by its unique slug.
    pub async fn get_project_by_slug(&self, slug: &str) -> CoreResult<Project> {
        sqlx::query_as::<_, Project>("SELECT * FROM projects WHERE slug = ?")
            .bind(slug)
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| CoreError::NotFound(format!("project slug '{slug}'")))
    }

    /// Lists all projects ordered by most recently updated first.
    pub async fn list_projects(&self) -> CoreResult<Vec<Project>> {
        let rows = sqlx::query_as::<_, Project>(
            "SELECT * FROM projects ORDER BY updated_at DESC, id DESC",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// Updates synopsis text, hash, and extracted metadata for a project.
    pub async fn update_project_synopsis(
        &self,
        project_id: i64,
        update: &SynopsisUpdate,
    ) -> CoreResult<Project> {
        let row = sqlx::query_as::<_, Project>(
            r#"
            UPDATE projects
            SET genre = ?,
                pov = ?,
                style_guide = ?,
                worldbuilding = ?,
                synopsis_text = ?,
                synopsis_hash = ?,
                updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
            WHERE id = ?
            RETURNING *
            "#,
        )
        .bind(&update.genre)
        .bind(&update.pov)
        .bind(&update.style_guide)
        .bind(&update.worldbuilding)
        .bind(&update.synopsis_text)
        .bind(&update.synopsis_hash)
        .bind(project_id)
        .fetch_optional(&self.pool)
        .await?
        .ok_or_else(|| CoreError::NotFound(format!("project id {project_id}")))?;

        Ok(row)
    }

    /// Advances or updates the current pipeline stage of a project.
    pub async fn update_project_stage(
        &self,
        project_id: i64,
        stage: ProjectStage,
    ) -> CoreResult<()> {
        let result = sqlx::query(
            r#"
            UPDATE projects
            SET current_stage = ?,
                updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
            WHERE id = ?
            "#,
        )
        .bind(stage)
        .bind(project_id)
        .execute(&self.pool)
        .await?;

        if result.rows_affected() == 0 {
            return Err(CoreError::NotFound(format!("project id {project_id}")));
        }
        Ok(())
    }

    /// Updates the calibrated Korean tokens-per-character ratio for a project.
    pub async fn update_project_ko_tokens_per_char(
        &self,
        project_id: i64,
        ratio: f64,
    ) -> CoreResult<()> {
        if !(0.2..=5.0).contains(&ratio) {
            return Err(CoreError::Validation(format!(
                "ko_tokens_per_char ({ratio}) must be within 0.2..=5.0"
            )));
        }
        let result = sqlx::query(
            r#"
            UPDATE projects
            SET ko_tokens_per_char = ?,
                updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
            WHERE id = ?
            "#,
        )
        .bind(ratio)
        .bind(project_id)
        .execute(&self.pool)
        .await?;

        if result.rows_affected() == 0 {
            return Err(CoreError::NotFound(format!("project id {project_id}")));
        }
        Ok(())
    }

    /// Updates the persisted `model_profile_json` snapshot for a project.
    pub async fn update_project_model_profile(
        &self,
        project_id: i64,
        model_profile_json: &str,
    ) -> CoreResult<()> {
        let result = sqlx::query(
            r#"
            UPDATE projects
            SET model_profile_json = ?,
                updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
            WHERE id = ?
            "#,
        )
        .bind(model_profile_json)
        .bind(project_id)
        .execute(&self.pool)
        .await?;

        if result.rows_affected() == 0 {
            return Err(CoreError::NotFound(format!("project id {project_id}")));
        }
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Characters
    // -------------------------------------------------------------------------

    /// Inserts or updates a character identified by `(project_id, name)`.
    pub async fn upsert_character(&self, input: &NewCharacter) -> CoreResult<Character> {
        let row = sqlx::query_as::<_, Character>(
            r#"
            INSERT INTO characters (
                project_id, name, role, static_profile, dynamic_state_json, last_updated_chapter
            )
            VALUES (?, ?, ?, ?, ?, ?)
            ON CONFLICT(project_id, name) DO UPDATE SET
                role = excluded.role,
                static_profile = excluded.static_profile,
                dynamic_state_json = excluded.dynamic_state_json,
                last_updated_chapter = excluded.last_updated_chapter
            RETURNING *
            "#,
        )
        .bind(input.project_id)
        .bind(&input.name)
        .bind(&input.role)
        .bind(&input.static_profile)
        .bind(&input.dynamic_state_json)
        .bind(input.last_updated_chapter)
        .fetch_one(&self.pool)
        .await?;

        Ok(row)
    }

    /// Lists all characters in a project ordered by ID.
    pub async fn list_characters(&self, project_id: i64) -> CoreResult<Vec<Character>> {
        let rows = sqlx::query_as::<_, Character>(
            "SELECT * FROM characters WHERE project_id = ? ORDER BY id ASC",
        )
        .bind(project_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// Fetches a specific subset of characters in a project by ID.
    pub async fn list_characters_by_ids(
        &self,
        project_id: i64,
        ids: &[i64],
    ) -> CoreResult<Vec<Character>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }

        let mut qb = QueryBuilder::new("SELECT * FROM characters WHERE project_id = ");
        qb.push_bind(project_id);
        qb.push(" AND id IN (");
        let mut separated = qb.separated(", ");
        for id in ids {
            separated.push_bind(id);
        }
        separated.push_unseparated(") ORDER BY id ASC");

        let rows = qb
            .build_query_as::<Character>()
            .fetch_all(&self.pool)
            .await?;
        Ok(rows)
    }

    /// Updates the dynamic JSON state and chapter watermark of a character.
    pub async fn update_character_dynamic_state(
        &self,
        character_id: i64,
        dynamic_state_json: &str,
        chapter_number: i64,
    ) -> CoreResult<()> {
        let result = sqlx::query(
            r#"
            UPDATE characters
            SET dynamic_state_json = ?,
                last_updated_chapter = ?
            WHERE id = ?
            "#,
        )
        .bind(dynamic_state_json)
        .bind(chapter_number)
        .bind(character_id)
        .execute(&self.pool)
        .await?;

        if result.rows_affected() == 0 {
            return Err(CoreError::NotFound(format!("character id {character_id}")));
        }
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Chapters
    // -------------------------------------------------------------------------

    /// Inserts or updates a chapter's treatment and target parameters.
    pub async fn upsert_chapter(&self, input: &NewChapter) -> CoreResult<Chapter> {
        let row = sqlx::query_as::<_, Chapter>(
            r#"
            INSERT INTO chapters (
                project_id, chapter_number, title, treatment_text, treatment_hash,
                key_dialogues_json, target_chars, status
            )
            VALUES (?, ?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(project_id, chapter_number) DO UPDATE SET
                title = excluded.title,
                treatment_text = excluded.treatment_text,
                treatment_hash = excluded.treatment_hash,
                key_dialogues_json = excluded.key_dialogues_json,
                target_chars = excluded.target_chars,
                status = excluded.status,
                updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
            RETURNING *
            "#,
        )
        .bind(input.project_id)
        .bind(input.chapter_number)
        .bind(&input.title)
        .bind(&input.treatment_text)
        .bind(&input.treatment_hash)
        .bind(&input.key_dialogues_json)
        .bind(input.target_chars)
        .bind(input.status)
        .fetch_one(&self.pool)
        .await?;

        Ok(row)
    }

    /// Fetches a chapter by `(project_id, chapter_number)`.
    pub async fn get_chapter(&self, project_id: i64, chapter_number: i64) -> CoreResult<Chapter> {
        sqlx::query_as::<_, Chapter>(
            "SELECT * FROM chapters WHERE project_id = ? AND chapter_number = ?",
        )
        .bind(project_id)
        .bind(chapter_number)
        .fetch_optional(&self.pool)
        .await?
        .ok_or_else(|| {
            CoreError::NotFound(format!("chapter {chapter_number} in project {project_id}"))
        })
    }

    /// Fetches a chapter by primary key.
    pub async fn get_chapter_by_id(&self, chapter_id: i64) -> CoreResult<Chapter> {
        sqlx::query_as::<_, Chapter>("SELECT * FROM chapters WHERE id = ?")
            .bind(chapter_id)
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| CoreError::NotFound(format!("chapter id {chapter_id}")))
    }

    /// Lists all chapters for a project in ascending episode order.
    pub async fn list_chapters(&self, project_id: i64) -> CoreResult<Vec<Chapter>> {
        let rows = sqlx::query_as::<_, Chapter>(
            "SELECT * FROM chapters WHERE project_id = ? ORDER BY chapter_number ASC",
        )
        .bind(project_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// Updates a chapter's status.
    pub async fn update_chapter_status(
        &self,
        chapter_id: i64,
        status: ChapterStatus,
    ) -> CoreResult<()> {
        let result = sqlx::query(
            r#"
            UPDATE chapters
            SET status = ?,
                updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
            WHERE id = ?
            "#,
        )
        .bind(status)
        .bind(chapter_id)
        .execute(&self.pool)
        .await?;

        if result.rows_affected() == 0 {
            return Err(CoreError::NotFound(format!("chapter id {chapter_id}")));
        }
        Ok(())
    }

    /// Persists the merged chapter draft, character count, and ending tail.
    pub async fn save_chapter_draft(
        &self,
        chapter_id: i64,
        draft_content: &str,
        draft_char_count: i64,
        ending_tail: &str,
        status: ChapterStatus,
    ) -> CoreResult<()> {
        let result = sqlx::query(
            r#"
            UPDATE chapters
            SET draft_content = ?,
                draft_char_count = ?,
                ending_tail = ?,
                status = ?,
                updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
            WHERE id = ?
            "#,
        )
        .bind(draft_content)
        .bind(draft_char_count)
        .bind(ending_tail)
        .bind(status)
        .bind(chapter_id)
        .execute(&self.pool)
        .await?;

        if result.rows_affected() == 0 {
            return Err(CoreError::NotFound(format!("chapter id {chapter_id}")));
        }
        Ok(())
    }

    /// Persists detailed and brief summaries extracted after chapter completion.
    pub async fn save_chapter_summaries(
        &self,
        chapter_id: i64,
        summary_detailed: &str,
        summary_brief: &str,
    ) -> CoreResult<()> {
        let result = sqlx::query(
            r#"
            UPDATE chapters
            SET summary_detailed = ?,
                summary_brief = ?,
                updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
            WHERE id = ?
            "#,
        )
        .bind(summary_detailed)
        .bind(summary_brief)
        .bind(chapter_id)
        .execute(&self.pool)
        .await?;

        if result.rows_affected() == 0 {
            return Err(CoreError::NotFound(format!("chapter id {chapter_id}")));
        }
        Ok(())
    }

    /// Persists the final revised text after surgical proofreading.
    pub async fn save_chapter_revised(
        &self,
        chapter_id: i64,
        revised_content: &str,
        revised_char_count: i64,
        status: ChapterStatus,
    ) -> CoreResult<()> {
        let result = sqlx::query(
            r#"
            UPDATE chapters
            SET revised_content = ?,
                revised_char_count = ?,
                status = ?,
                updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
            WHERE id = ?
            "#,
        )
        .bind(revised_content)
        .bind(revised_char_count)
        .bind(status)
        .bind(chapter_id)
        .execute(&self.pool)
        .await?;

        if result.rows_affected() == 0 {
            return Err(CoreError::NotFound(format!("chapter id {chapter_id}")));
        }
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Chapter Beats (Checkpoint & Resume)
    // -------------------------------------------------------------------------

    /// Atomically replaces all beats belonging to a chapter.
    pub async fn replace_chapter_beats(
        &self,
        chapter_id: i64,
        beats: &[NewChapterBeat],
    ) -> CoreResult<Vec<ChapterBeat>> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("DELETE FROM chapter_beats WHERE chapter_id = ?")
            .bind(chapter_id)
            .execute(&mut *tx)
            .await?;

        let mut inserted = Vec::with_capacity(beats.len());
        for beat in beats {
            let row = sqlx::query_as::<_, ChapterBeat>(
                r#"
                INSERT INTO chapter_beats (
                    chapter_id, beat_order, instruction, character_ids_json, target_chars
                )
                VALUES (?, ?, ?, ?, ?)
                RETURNING *
                "#,
            )
            .bind(chapter_id)
            .bind(beat.beat_order)
            .bind(&beat.instruction)
            .bind(&beat.character_ids_json)
            .bind(beat.target_chars)
            .fetch_one(&mut *tx)
            .await?;
            inserted.push(row);
        }

        tx.commit().await?;
        Ok(inserted)
    }

    /// Lists all beats for a chapter ordered by `beat_order`.
    pub async fn list_chapter_beats(&self, chapter_id: i64) -> CoreResult<Vec<ChapterBeat>> {
        let rows = sqlx::query_as::<_, ChapterBeat>(
            "SELECT * FROM chapter_beats WHERE chapter_id = ? ORDER BY beat_order ASC",
        )
        .bind(chapter_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// Lists incomplete beats (`PENDING`, `GENERATING`, `FAILED`) in execution order for resume.
    pub async fn list_incomplete_beats(&self, chapter_id: i64) -> CoreResult<Vec<ChapterBeat>> {
        let rows = sqlx::query_as::<_, ChapterBeat>(
            r#"
            SELECT * FROM chapter_beats
            WHERE chapter_id = ? AND status != 'COMPLETED'
            ORDER BY beat_order ASC
            "#,
        )
        .bind(chapter_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// Marks a beat as `GENERATING` before issuing an LLM request.
    pub async fn mark_beat_generating(&self, beat_id: i64) -> CoreResult<()> {
        let result = sqlx::query(
            r#"
            UPDATE chapter_beats
            SET status = 'GENERATING',
                updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
            WHERE id = ?
            "#,
        )
        .bind(beat_id)
        .execute(&self.pool)
        .await?;

        if result.rows_affected() == 0 {
            return Err(CoreError::NotFound(format!("beat id {beat_id}")));
        }
        Ok(())
    }

    /// Saves generated beat prose and transitions status to `COMPLETED`.
    pub async fn complete_beat(
        &self,
        beat_id: i64,
        generated_content: &str,
        char_count: i64,
        finish_reason: &str,
    ) -> CoreResult<()> {
        let result = sqlx::query(
            r#"
            UPDATE chapter_beats
            SET generated_content = ?,
                char_count = ?,
                status = 'COMPLETED',
                finish_reason = ?,
                updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
            WHERE id = ?
            "#,
        )
        .bind(generated_content)
        .bind(char_count)
        .bind(finish_reason)
        .bind(beat_id)
        .execute(&self.pool)
        .await?;

        if result.rows_affected() == 0 {
            return Err(CoreError::NotFound(format!("beat id {beat_id}")));
        }
        Ok(())
    }

    /// Marks a beat as `FAILED` and increments `retry_count`.
    pub async fn fail_beat(&self, beat_id: i64, finish_reason: &str) -> CoreResult<()> {
        let result = sqlx::query(
            r#"
            UPDATE chapter_beats
            SET status = 'FAILED',
                retry_count = retry_count + 1,
                finish_reason = ?,
                updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
            WHERE id = ?
            "#,
        )
        .bind(finish_reason)
        .bind(beat_id)
        .execute(&self.pool)
        .await?;

        if result.rows_affected() == 0 {
            return Err(CoreError::NotFound(format!("beat id {beat_id}")));
        }
        Ok(())
    }

    /// Resets beats stuck in `GENERATING` back to `PENDING` after an unexpected process crash.
    pub async fn reset_stale_generating_beats(&self, project_id: i64) -> CoreResult<u64> {
        let result = sqlx::query(
            r#"
            UPDATE chapter_beats
            SET status = 'PENDING',
                updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
            WHERE status = 'GENERATING'
              AND chapter_id IN (SELECT id FROM chapters WHERE project_id = ?)
            "#,
        )
        .bind(project_id)
        .execute(&self.pool)
        .await?;

        Ok(result.rows_affected())
    }

    // -------------------------------------------------------------------------
    // Arc Summaries
    // -------------------------------------------------------------------------

    /// Inserts or updates a 5-chapter arc summary.
    pub async fn upsert_arc_summary(&self, input: &NewArcSummary) -> CoreResult<ArcSummary> {
        let row = sqlx::query_as::<_, ArcSummary>(
            r#"
            INSERT INTO arc_summaries (
                project_id, arc_index, start_chapter, end_chapter, summary_text
            )
            VALUES (?, ?, ?, ?, ?)
            ON CONFLICT(project_id, arc_index) DO UPDATE SET
                start_chapter = excluded.start_chapter,
                end_chapter = excluded.end_chapter,
                summary_text = excluded.summary_text
            RETURNING *
            "#,
        )
        .bind(input.project_id)
        .bind(input.arc_index)
        .bind(input.start_chapter)
        .bind(input.end_chapter)
        .bind(&input.summary_text)
        .fetch_one(&self.pool)
        .await?;

        Ok(row)
    }

    /// Lists all arc summaries for a project ordered by `arc_index`.
    pub async fn list_arc_summaries(&self, project_id: i64) -> CoreResult<Vec<ArcSummary>> {
        let rows = sqlx::query_as::<_, ArcSummary>(
            "SELECT * FROM arc_summaries WHERE project_id = ? ORDER BY arc_index ASC",
        )
        .bind(project_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    // -------------------------------------------------------------------------
    // Plot Threads
    // -------------------------------------------------------------------------

    /// Inserts a new foreshadowing / plot thread.
    pub async fn create_plot_thread(&self, input: &NewPlotThread) -> CoreResult<PlotThread> {
        let row = sqlx::query_as::<_, PlotThread>(
            r#"
            INSERT INTO plot_threads (
                project_id, title, description, introduced_chapter, status
            )
            VALUES (?, ?, ?, ?, ?)
            RETURNING *
            "#,
        )
        .bind(input.project_id)
        .bind(&input.title)
        .bind(&input.description)
        .bind(input.introduced_chapter)
        .bind(input.status)
        .fetch_one(&self.pool)
        .await?;

        Ok(row)
    }

    /// Lists active (`OPEN` or `DEVELOPING`) plot threads for Tier 3 context injection.
    pub async fn list_active_plot_threads(&self, project_id: i64) -> CoreResult<Vec<PlotThread>> {
        let rows = sqlx::query_as::<_, PlotThread>(
            r#"
            SELECT * FROM plot_threads
            WHERE project_id = ? AND status IN ('OPEN', 'DEVELOPING')
            ORDER BY introduced_chapter ASC, id ASC
            "#,
        )
        .bind(project_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// Lists all plot threads in a project regardless of status.
    pub async fn list_all_plot_threads(&self, project_id: i64) -> CoreResult<Vec<PlotThread>> {
        let rows = sqlx::query_as::<_, PlotThread>(
            "SELECT * FROM plot_threads WHERE project_id = ? ORDER BY introduced_chapter ASC, id ASC",
        )
        .bind(project_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// Updates a plot thread's resolution status and optional resolved chapter number.
    pub async fn update_plot_thread_status(
        &self,
        thread_id: i64,
        status: PlotThreadStatus,
        resolved_chapter: Option<i64>,
    ) -> CoreResult<()> {
        let result = sqlx::query(
            r#"
            UPDATE plot_threads
            SET status = ?,
                resolved_chapter = ?
            WHERE id = ?
            "#,
        )
        .bind(status)
        .bind(resolved_chapter)
        .bind(thread_id)
        .execute(&self.pool)
        .await?;

        if result.rows_affected() == 0 {
            return Err(CoreError::NotFound(format!("plot_thread id {thread_id}")));
        }
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Overlap Reports (Stage 5A)
    // -------------------------------------------------------------------------

    /// Persists an overlap audit finding report.
    pub async fn create_overlap_report(
        &self,
        input: &NewOverlapReport,
    ) -> CoreResult<OverlapReport> {
        let row = sqlx::query_as::<_, OverlapReport>(
            r#"
            INSERT INTO overlap_reports (
                project_id, check_mode, chapter_range, similarity_score, findings_json, status
            )
            VALUES (?, ?, ?, ?, ?, ?)
            RETURNING *
            "#,
        )
        .bind(input.project_id)
        .bind(input.check_mode)
        .bind(&input.chapter_range)
        .bind(input.similarity_score)
        .bind(&input.findings_json)
        .bind(input.status)
        .fetch_one(&self.pool)
        .await?;

        Ok(row)
    }

    /// Lists all overlap audit reports for a project.
    pub async fn list_overlap_reports(&self, project_id: i64) -> CoreResult<Vec<OverlapReport>> {
        let rows = sqlx::query_as::<_, OverlapReport>(
            "SELECT * FROM overlap_reports WHERE project_id = ? ORDER BY id ASC",
        )
        .bind(project_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// Updates the status of an overlap report (`OPEN`, `RESOLVED`, `PASSED`).
    pub async fn update_overlap_report_status(
        &self,
        report_id: i64,
        status: OverlapStatus,
    ) -> CoreResult<()> {
        let result = sqlx::query("UPDATE overlap_reports SET status = ? WHERE id = ?")
            .bind(status)
            .bind(report_id)
            .execute(&self.pool)
            .await?;

        if result.rows_affected() == 0 {
            return Err(CoreError::NotFound(format!(
                "overlap_report id {report_id}"
            )));
        }
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Revision Patches (Stage 5B)
    // -------------------------------------------------------------------------

    /// Inserts a batch of proofreading patches inside a single transaction.
    pub async fn insert_revision_patches(
        &self,
        patches: &[NewRevisionPatch],
    ) -> CoreResult<Vec<RevisionPatch>> {
        if patches.is_empty() {
            return Ok(Vec::new());
        }

        let mut tx = self.pool.begin().await?;
        let mut inserted = Vec::with_capacity(patches.len());

        for patch in patches {
            let row = sqlx::query_as::<_, RevisionPatch>(
                r#"
                INSERT INTO revision_patches (
                    chapter_id, paragraph_index, original_span, revised_span,
                    category, reason, similarity_ratio, status
                )
                VALUES (?, ?, ?, ?, ?, ?, ?, ?)
                RETURNING *
                "#,
            )
            .bind(patch.chapter_id)
            .bind(patch.paragraph_index)
            .bind(&patch.original_span)
            .bind(&patch.revised_span)
            .bind(patch.category)
            .bind(&patch.reason)
            .bind(patch.similarity_ratio)
            .bind(patch.status)
            .fetch_one(&mut *tx)
            .await?;
            inserted.push(row);
        }

        tx.commit().await?;
        Ok(inserted)
    }

    /// Lists all proofreading patches recorded for a chapter.
    pub async fn list_revision_patches(&self, chapter_id: i64) -> CoreResult<Vec<RevisionPatch>> {
        let rows = sqlx::query_as::<_, RevisionPatch>(
            "SELECT * FROM revision_patches WHERE chapter_id = ? ORDER BY paragraph_index ASC, id ASC",
        )
        .bind(chapter_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// Updates a patch status (e.g., when a user overrides a guardrail-rejected patch).
    pub async fn update_revision_patch_status(
        &self,
        patch_id: i64,
        status: PatchStatus,
    ) -> CoreResult<()> {
        let result = sqlx::query("UPDATE revision_patches SET status = ? WHERE id = ?")
            .bind(status)
            .bind(patch_id)
            .execute(&self.pool)
            .await?;

        if result.rows_affected() == 0 {
            return Err(CoreError::NotFound(format!("revision_patch id {patch_id}")));
        }
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Generation Runs (Telemetry & Token Calibration)
    // -------------------------------------------------------------------------

    /// Records a single LLM execution telemetry row.
    pub async fn record_generation_run(&self, input: &NewGenerationRun) -> CoreResult<i64> {
        let id = sqlx::query_scalar::<_, i64>(
            r#"
            INSERT INTO generation_runs (
                project_id, chapter_id, beat_id, stage, model_name,
                prompt_tokens, completion_tokens, elapsed_ms,
                finish_reason, aborted_repetition, error_message
            )
            VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            RETURNING id
            "#,
        )
        .bind(input.project_id)
        .bind(input.chapter_id)
        .bind(input.beat_id)
        .bind(&input.stage)
        .bind(&input.model_name)
        .bind(input.prompt_tokens)
        .bind(input.completion_tokens)
        .bind(input.elapsed_ms)
        .bind(&input.finish_reason)
        .bind(i64::from(input.aborted_repetition))
        .bind(&input.error_message)
        .fetch_one(&self.pool)
        .await?;

        Ok(id)
    }

    /// Lists the most recent `limit` generation runs for a project.
    pub async fn list_recent_generation_runs(
        &self,
        project_id: i64,
        limit: i64,
    ) -> CoreResult<Vec<GenerationRun>> {
        let rows = sqlx::query_as::<_, GenerationRun>(
            r#"
            SELECT * FROM generation_runs
            WHERE project_id = ?
            ORDER BY id DESC
            LIMIT ?
            "#,
        )
        .bind(project_id)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{LlmProviderKind, ModelProfile};
    use crate::db::models::{BeatStatus, DynamicCharacterState, OverlapCheckMode, PatchCategory};

    async fn setup_project(db: &Database) -> Project {
        let profile_json = serde_json::to_string(&ModelProfile::medium_gemma4_31b()).unwrap();
        db.create_project(&NewProject {
            slug: "chronicles-01".to_string(),
            title: "연대기 테스트".to_string(),
            genre: String::new(),
            topic_prompt: "북부 변경의 기사 이야기".to_string(),
            system_prompt: "한국어 판타지 소설 작가".to_string(),
            target_chapters: 50,
            chapter_min_chars: 2500,
            chapter_max_chars: 5500,
            llm_provider: LlmProviderKind::OpenAiCompat,
            llm_base_url: "http://127.0.0.1:1234/v1".to_string(),
            llm_model: "gemma-4-31b".to_string(),
            model_profile_json: profile_json,
            context_limit: 24_576,
        })
        .await
        .expect("project should be created")
    }

    #[tokio::test]
    async fn project_crud_and_sqlite_check_constraints() {
        let db = Database::connect_in_memory().await.unwrap();
        let proj = setup_project(&db).await;

        assert_eq!(proj.current_stage, ProjectStage::TopicSetup);
        assert_eq!(proj.target_chapters, 50);

        let fetched = db.get_project_by_slug("chronicles-01").await.unwrap();
        assert_eq!(fetched.id, proj.id);

        db.update_project_stage(proj.id, ProjectStage::SynopsisReview)
            .await
            .unwrap();
        let updated = db
            .update_project_synopsis(
                proj.id,
                &SynopsisUpdate {
                    genre: "다크 판타지".to_string(),
                    pov: "3인칭 제한 시점".to_string(),
                    style_guide: "간결하고 냉정한 문체".to_string(),
                    worldbuilding: "겨울이 끝나지 않는 북부".to_string(),
                    synopsis_text: "시놉시스 본문".to_string(),
                    synopsis_hash: "abc123".to_string(),
                },
            )
            .await
            .unwrap();
        assert_eq!(updated.current_stage, ProjectStage::SynopsisReview);
        assert_eq!(updated.pov, "3인칭 제한 시점");

        // Verify SQLite CHECK constraint rejects chapter_max_chars > 10000
        let profile_json = serde_json::to_string(&ModelProfile::medium_gemma4_31b()).unwrap();
        let invalid = db
            .create_project(&NewProject {
                slug: "too-long".to_string(),
                title: "실패".to_string(),
                genre: String::new(),
                topic_prompt: "주제".to_string(),
                system_prompt: "시스템".to_string(),
                target_chapters: 20,
                chapter_min_chars: 2500,
                chapter_max_chars: 10_001,
                llm_provider: LlmProviderKind::OpenAiCompat,
                llm_base_url: "http://127.0.0.1:1234/v1".to_string(),
                llm_model: "gemma-4-31b".to_string(),
                model_profile_json: profile_json,
                context_limit: 24_576,
            })
            .await;
        assert!(invalid.is_err());
    }

    #[tokio::test]
    async fn characters_upsert_and_dynamic_state_update() {
        let db = Database::connect_in_memory().await.unwrap();
        let proj = setup_project(&db).await;

        let state = DynamicCharacterState {
            location: "여관".to_string(),
            condition: "양호".to_string(),
            inventory: vec!["강철 검".to_string()],
            ..Default::default()
        };
        let char_a = db
            .upsert_character(&NewCharacter {
                project_id: proj.id,
                name: "강민호".to_string(),
                role: "주인공".to_string(),
                static_profile: "말수가 적은 전직 기사".to_string(),
                dynamic_state_json: serde_json::to_string(&state).unwrap(),
                last_updated_chapter: 0,
            })
            .await
            .unwrap();

        let char_b = db
            .upsert_character(&NewCharacter {
                project_id: proj.id,
                name: "이서연".to_string(),
                role: "조력자".to_string(),
                static_profile: "북부 기록관".to_string(),
                dynamic_state_json: "{}".to_string(),
                last_updated_chapter: 0,
            })
            .await
            .unwrap();

        db.update_character_dynamic_state(char_a.id, r#"{"location":"성문"}"#, 3)
            .await
            .unwrap();

        let subset = db
            .list_characters_by_ids(proj.id, &[char_a.id])
            .await
            .unwrap();
        assert_eq!(subset.len(), 1);
        assert_eq!(subset[0].last_updated_chapter, 3);
        assert!(subset[0].dynamic_state_json.contains("성문"));

        let all = db.list_characters(proj.id).await.unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[1].id, char_b.id);
    }

    #[tokio::test]
    async fn chapter_beats_crash_and_resume_flow() {
        let db = Database::connect_in_memory().await.unwrap();
        let proj = setup_project(&db).await;

        let chapter = db
            .upsert_chapter(&NewChapter {
                project_id: proj.id,
                chapter_number: 1,
                title: "1화. 잿빛 눈".to_string(),
                treatment_text: "사건1 -> 사건2 -> 사건3".to_string(),
                treatment_hash: "hash1".to_string(),
                key_dialogues_json: r#"["돌아갈 곳은 없다."]"#.to_string(),
                target_chars: 3600,
                status: ChapterStatus::TreatmentReady,
            })
            .await
            .unwrap();

        let beats = db
            .replace_chapter_beats(
                chapter.id,
                &[
                    NewChapterBeat {
                        beat_order: 1,
                        instruction: "도입부 정찰".to_string(),
                        character_ids_json: "[1]".to_string(),
                        target_chars: 1200,
                    },
                    NewChapterBeat {
                        beat_order: 2,
                        instruction: "기습과 대치".to_string(),
                        character_ids_json: "[1,2]".to_string(),
                        target_chars: 1200,
                    },
                    NewChapterBeat {
                        beat_order: 3,
                        instruction: "결말 훅".to_string(),
                        character_ids_json: "[1]".to_string(),
                        target_chars: 1200,
                    },
                ],
            )
            .await
            .unwrap();
        assert_eq!(beats.len(), 3);

        // Beat 1 completes, Beat 2 starts generating and crashes before completion.
        db.mark_beat_generating(beats[0].id).await.unwrap();
        db.complete_beat(beats[0].id, "첫 비트 본문", 1180, "stop")
            .await
            .unwrap();
        db.mark_beat_generating(beats[1].id).await.unwrap();

        let reset_count = db.reset_stale_generating_beats(proj.id).await.unwrap();
        assert_eq!(reset_count, 1);

        let incomplete = db.list_incomplete_beats(chapter.id).await.unwrap();
        assert_eq!(incomplete.len(), 2);
        assert_eq!(incomplete[0].beat_order, 2);
        assert_eq!(incomplete[0].status, BeatStatus::Pending);
        assert_eq!(incomplete[1].beat_order, 3);

        db.save_chapter_draft(
            chapter.id,
            "전체 초안",
            3500,
            "마지막 문단",
            ChapterStatus::DraftReview,
        )
        .await
        .unwrap();
        db.save_chapter_summaries(chapter.id, "상세 요약", "압축 요약")
            .await
            .unwrap();

        let saved = db.get_chapter(proj.id, 1).await.unwrap();
        assert_eq!(saved.status, ChapterStatus::DraftReview);
        assert_eq!(saved.summary_brief, "압축 요약");
    }

    #[tokio::test]
    async fn arcs_threads_overlap_patches_and_runs_roundtrip() {
        let db = Database::connect_in_memory().await.unwrap();
        let proj = setup_project(&db).await;
        let chapter = db
            .upsert_chapter(&NewChapter {
                project_id: proj.id,
                chapter_number: 1,
                title: "1화".to_string(),
                treatment_text: "트리트먼트".to_string(),
                treatment_hash: "h".to_string(),
                key_dialogues_json: "[]".to_string(),
                target_chars: 3000,
                status: ChapterStatus::DraftReview,
            })
            .await
            .unwrap();

        let arc = db
            .upsert_arc_summary(&NewArcSummary {
                project_id: proj.id,
                arc_index: 1,
                start_chapter: 1,
                end_chapter: 5,
                summary_text: "1~5화 아크 요약".to_string(),
            })
            .await
            .unwrap();
        assert_eq!(arc.arc_index, 1);
        assert_eq!(db.list_arc_summaries(proj.id).await.unwrap().len(), 1);

        let thread = db
            .create_plot_thread(&NewPlotThread {
                project_id: proj.id,
                title: "녹슨 열쇠".to_string(),
                description: "종탑 아래 문과 연결됨".to_string(),
                introduced_chapter: 1,
                status: PlotThreadStatus::Open,
            })
            .await
            .unwrap();
        assert_eq!(db.list_active_plot_threads(proj.id).await.unwrap().len(), 1);

        db.update_plot_thread_status(thread.id, PlotThreadStatus::Resolved, Some(12))
            .await
            .unwrap();
        assert!(db
            .list_active_plot_threads(proj.id)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(db.list_all_plot_threads(proj.id).await.unwrap().len(), 1);

        let report = db
            .create_overlap_report(&NewOverlapReport {
                project_id: proj.id,
                check_mode: OverlapCheckMode::SliceCompare,
                chapter_range: "1-3".to_string(),
                similarity_score: 0.08,
                findings_json: "[]".to_string(),
                status: OverlapStatus::Passed,
            })
            .await
            .unwrap();
        db.update_overlap_report_status(report.id, OverlapStatus::Resolved)
            .await
            .unwrap();
        assert_eq!(
            db.list_overlap_reports(proj.id).await.unwrap()[0].status,
            OverlapStatus::Resolved
        );

        let patches = db
            .insert_revision_patches(&[NewRevisionPatch {
                chapter_id: chapter.id,
                paragraph_index: 2,
                original_span: "그의 regret".to_string(),
                revised_span: "그의 후회".to_string(),
                category: PatchCategory::ForeignScript,
                reason: "영문 제거".to_string(),
                similarity_ratio: 0.85,
                status: PatchStatus::Applied,
            }])
            .await
            .unwrap();
        assert_eq!(patches.len(), 1);
        db.update_revision_patch_status(patches[0].id, PatchStatus::UserOverridden)
            .await
            .unwrap();
        assert_eq!(
            db.list_revision_patches(chapter.id).await.unwrap()[0].status,
            PatchStatus::UserOverridden
        );

        let run_id = db
            .record_generation_run(&NewGenerationRun {
                project_id: proj.id,
                chapter_id: Some(chapter.id),
                beat_id: None,
                stage: "drafting".to_string(),
                model_name: "gemma-4-31b".to_string(),
                prompt_tokens: 1800,
                completion_tokens: 950,
                elapsed_ms: 4200,
                finish_reason: "stop".to_string(),
                aborted_repetition: false,
                error_message: String::new(),
            })
            .await
            .unwrap();
        assert!(run_id > 0);
        let runs = db.list_recent_generation_runs(proj.id, 10).await.unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].prompt_tokens, 1800);
    }
}
