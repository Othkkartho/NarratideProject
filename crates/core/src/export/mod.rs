//! Stage 6: Manuscript export into a unified plain-text (`.txt`) file.

use std::fmt::Write as _;
use std::path::PathBuf;

use crate::db::Database;
use crate::error::{CoreError, CoreResult};
use crate::pipeline::strip_markdown_prose;
use crate::storage::ProjectStorage;

/// Output file format for full-manuscript export (plain text only).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ExportFormat {
    #[default]
    Txt,
}

/// Merges all available episodes (preferring revised text, falling back to draft)
/// into `06_export/<slug>_complete.txt` without any Markdown formatting.
pub async fn export_project(
    db: &Database,
    storage: &ProjectStorage,
    project_id: i64,
    _format: ExportFormat,
) -> CoreResult<PathBuf> {
    let project = db.get_project(project_id).await?;
    let chapters = db.list_chapters(project_id).await?;
    if chapters.is_empty() {
        return Err(CoreError::InvalidState(
            "cannot export project with zero chapters".to_string(),
        ));
    }

    let mut out = String::new();
    let _ = writeln!(&mut out, "{}", project.title);
    let _ = writeln!(&mut out, "========================================");
    if !project.genre.is_empty() || !project.pov.is_empty() {
        let _ = writeln!(
            &mut out,
            "장르: {} | 시점: {}",
            if project.genre.is_empty() {
                "-"
            } else {
                &project.genre
            },
            if project.pov.is_empty() {
                "-"
            } else {
                &project.pov
            }
        );
    }
    out.push('\n');

    let mut chapter_count = 0_usize;
    for ch in &chapters {
        let raw_body = select_chapter_body(ch);
        if raw_body.is_empty() {
            continue;
        }
        let body = strip_markdown_prose(raw_body);
        if body.is_empty() {
            continue;
        }
        chapter_count += 1;
        let heading = format_chapter_heading(ch.chapter_number, &ch.title);
        let _ = writeln!(&mut out, "{heading}\n");
        out.push_str(&body);
        out.push_str("\n\n----------------------------------------\n\n");
    }

    if chapter_count == 0 {
        return Err(CoreError::InvalidState(
            "no drafted or revised chapter text available to export".to_string(),
        ));
    }

    let file_name = format!("{}_complete.txt", project.slug);
    storage.write_export(&file_name, &out)
}

fn select_chapter_body(ch: &crate::db::models::Chapter) -> &str {
    if !ch.revised_content.trim().is_empty() {
        ch.revised_content.trim()
    } else {
        ch.draft_content.trim()
    }
}

fn format_chapter_heading(chapter_number: i64, title: &str) -> String {
    let trimmed = title.trim();
    if trimmed.is_empty() {
        format!("{chapter_number}화")
    } else if trimmed.starts_with(&format!("{chapter_number}화"))
        || trimmed.starts_with(&format!("{chapter_number}편"))
    {
        trimmed.to_string()
    } else {
        format!("{chapter_number}화. {trimmed}")
    }
}
