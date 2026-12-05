//! Dual-persistence filesystem storage for human-readable `.txt`, `.md`, and `.toml` artifacts.

use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::config::ProjectConfig;
use crate::error::{CoreError, CoreResult};

const SUBDIRS: &[&str] = &[
    "00_prompts",
    "01_synopsis",
    "02_treatments",
    "03_drafts",
    "04_reviews",
    "04_reviews/diffs",
    "05_revised",
    "06_export",
];

/// Manages a project's on-disk directory layout and atomic `.txt` artifact synchronization.
#[derive(Debug, Clone)]
pub struct ProjectStorage {
    root_dir: PathBuf,
}

impl ProjectStorage {
    /// Creates a `ProjectStorage` rooted at `root_dir`.
    pub fn new(root_dir: impl Into<PathBuf>) -> Self {
        Self {
            root_dir: root_dir.into(),
        }
    }

    /// Returns the root directory of the project workspace.
    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    /// Returns the expected path to the SQLite database file inside the project directory.
    pub fn db_path(&self) -> PathBuf {
        self.root_dir.join("narratide.db")
    }

    /// Initializes the standard `00_prompts` through `06_export` directory hierarchy.
    pub fn init_layout(&self) -> CoreResult<()> {
        fs::create_dir_all(&self.root_dir)?;
        for sub in SUBDIRS {
            fs::create_dir_all(self.root_dir.join(sub))?;
        }
        Ok(())
    }

    /// Computes lowercase hexadecimal SHA-256 digest for UTF-8 content.
    pub fn sha256_hex(content: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(content.as_bytes());
        let bytes = hasher.finalize();
        let mut out = String::with_capacity(bytes.len() * 2);
        for b in bytes {
            let _ = write!(&mut out, "{b:02x}");
        }
        out
    }

    /// Atomically writes UTF-8 text to `path` (temp file + `sync_all` + `rename`) and returns its SHA-256 hash.
    pub fn atomic_write_text(path: &Path, content: &str) -> CoreResult<String> {
        let parent = path.parent().ok_or_else(|| {
            CoreError::Validation(format!("path '{}' has no parent directory", path.display()))
        })?;
        fs::create_dir_all(parent)?;

        let file_name = path.file_name().and_then(|s| s.to_str()).ok_or_else(|| {
            CoreError::Validation(format!("invalid file name: {}", path.display()))
        })?;

        let tmp_path = parent.join(format!(".{file_name}.{}.tmp", std::process::id()));
        {
            let mut file = File::create(&tmp_path)?;
            file.write_all(content.as_bytes())?;
            file.sync_all()?;
        }

        if let Err(err) = fs::rename(&tmp_path, path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(CoreError::Io(err));
        }

        Ok(Self::sha256_hex(content))
    }

    /// Writes `project.toml` after validating constraints.
    pub fn write_project_toml(&self, config: &ProjectConfig) -> CoreResult<PathBuf> {
        config.validate()?;
        let path = self.root_dir.join("project.toml");
        let serialized = toml::to_string_pretty(config)?;
        Self::atomic_write_text(&path, &serialized)?;
        Ok(path)
    }

    /// Reads and validates `project.toml`.
    pub fn read_project_toml(&self) -> CoreResult<ProjectConfig> {
        let path = self.root_dir.join("project.toml");
        let raw = fs::read_to_string(&path)?;
        let config: ProjectConfig = toml::from_str(&raw)?;
        config.validate()?;
        Ok(config)
    }

    /// Writes `00_prompts/topic_prompt.txt` and `00_prompts/system_prompt.txt`.
    pub fn write_prompts(&self, topic_prompt: &str, system_prompt: &str) -> CoreResult<()> {
        let topic_path = self.root_dir.join("00_prompts/topic_prompt.txt");
        let system_path = self.root_dir.join("00_prompts/system_prompt.txt");
        Self::atomic_write_text(&topic_path, topic_prompt)?;
        Self::atomic_write_text(&system_path, system_prompt)?;
        Ok(())
    }

    /// Writes `00_prompts/glossary.txt` for genre-specific terminology consistency.
    pub fn write_glossary(&self, content: &str) -> CoreResult<PathBuf> {
        let path = self.root_dir.join("00_prompts/glossary.txt");
        Self::atomic_write_text(&path, content)?;
        Ok(path)
    }

    /// Reads `00_prompts/glossary.txt` if present, returning an empty string otherwise.
    pub fn read_glossary(&self) -> String {
        let path = self.root_dir.join("00_prompts/glossary.txt");
        fs::read_to_string(path).unwrap_or_default()
    }

    /// Writes `01_synopsis/synopsis.txt` and optional structured JSON, returning the synopsis SHA-256 hash.
    pub fn write_synopsis(
        &self,
        synopsis_text: &str,
        structured_json: Option<&str>,
    ) -> CoreResult<String> {
        let txt_path = self.root_dir.join("01_synopsis/synopsis.txt");
        let hash = Self::atomic_write_text(&txt_path, synopsis_text)?;
        if let Some(json) = structured_json {
            let json_path = self.root_dir.join("01_synopsis/synopsis_structured.json");
            Self::atomic_write_text(&json_path, json)?;
        }
        Ok(hash)
    }

    /// Checks whether `01_synopsis/synopsis.txt` was externally edited compared to `recorded_hash`.
    /// Returns `Ok(Some((new_text, new_hash)))` if modified, or `Ok(None)` if unchanged.
    pub fn check_synopsis_modified(
        &self,
        recorded_hash: &str,
    ) -> CoreResult<Option<(String, String)>> {
        let txt_path = self.root_dir.join("01_synopsis/synopsis.txt");
        if !txt_path.exists() {
            return Ok(None);
        }
        let current = fs::read_to_string(&txt_path)?;
        let current_hash = Self::sha256_hex(&current);
        if current_hash != recorded_hash {
            Ok(Some((current, current_hash)))
        } else {
            Ok(None)
        }
    }

    /// Writes `02_treatments/ep_NNN_treatment.txt` and returns its SHA-256 hash.
    pub fn write_episode_treatment(
        &self,
        chapter_number: u32,
        content: &str,
    ) -> CoreResult<String> {
        let path = self.root_dir.join(format!(
            "02_treatments/ep_{chapter_number:03}_treatment.txt"
        ));
        Self::atomic_write_text(&path, content)
    }

    /// Writes `02_treatments/treatment_full.txt` and returns its SHA-256 hash.
    pub fn write_full_treatment(&self, content: &str) -> CoreResult<String> {
        let path = self.root_dir.join("02_treatments/treatment_full.txt");
        Self::atomic_write_text(&path, content)
    }

    /// Checks whether `02_treatments/ep_NNN_treatment.txt` was modified compared to `recorded_hash`.
    pub fn check_treatment_modified(
        &self,
        chapter_number: u32,
        recorded_hash: &str,
    ) -> CoreResult<Option<(String, String)>> {
        let path = self.root_dir.join(format!(
            "02_treatments/ep_{chapter_number:03}_treatment.txt"
        ));
        if !path.exists() {
            return Ok(None);
        }
        let current = fs::read_to_string(&path)?;
        let current_hash = Self::sha256_hex(&current);
        if current_hash != recorded_hash {
            Ok(Some((current, current_hash)))
        } else {
            Ok(None)
        }
    }

    /// Writes `03_drafts/ep_NNN.txt` and returns the written file path.
    pub fn write_draft(&self, chapter_number: u32, content: &str) -> CoreResult<PathBuf> {
        let path = self
            .root_dir
            .join(format!("03_drafts/ep_{chapter_number:03}.txt"));
        Self::atomic_write_text(&path, content)?;
        Ok(path)
    }

    /// Writes `04_reviews/overlap_report.txt` and returns the written file path.
    pub fn write_overlap_report(&self, content: &str) -> CoreResult<PathBuf> {
        let path = self.root_dir.join("04_reviews/overlap_report.txt");
        Self::atomic_write_text(&path, content)?;
        Ok(path)
    }

    /// Writes `04_reviews/diffs/ep_NNN_diff.txt` and returns the written file path.
    pub fn write_revision_diff(&self, chapter_number: u32, content: &str) -> CoreResult<PathBuf> {
        let path = self
            .root_dir
            .join(format!("04_reviews/diffs/ep_{chapter_number:03}_diff.txt"));
        Self::atomic_write_text(&path, content)?;
        Ok(path)
    }

    /// Writes `05_revised/ep_NNN.txt` and returns the written file path.
    pub fn write_revised(&self, chapter_number: u32, content: &str) -> CoreResult<PathBuf> {
        let path = self
            .root_dir
            .join(format!("05_revised/ep_{chapter_number:03}.txt"));
        Self::atomic_write_text(&path, content)?;
        Ok(path)
    }

    /// Writes a final exported manuscript into `06_export/` after sanitizing the filename.
    pub fn write_export(&self, file_name: &str, content: &str) -> CoreResult<PathBuf> {
        let safe_name = sanitize_file_name(file_name)?;
        let path = self.root_dir.join("06_export").join(safe_name);
        Self::atomic_write_text(&path, content)?;
        Ok(path)
    }
}

/// Strips directory separators and traversal sequences so exports stay inside `06_export/`.
fn sanitize_file_name(raw: &str) -> CoreResult<String> {
    let base = Path::new(raw)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .trim();

    let cleaned: String = base
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            other => other,
        })
        .collect();

    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        return Err(CoreError::Validation(format!(
            "invalid export file name '{raw}'"
        )));
    }
    Ok(cleaned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn init_layout_creates_all_stage_directories() {
        let tmp = tempdir().unwrap();
        let storage = ProjectStorage::new(tmp.path().join("my_novel"));
        storage.init_layout().unwrap();

        for sub in SUBDIRS {
            assert!(storage.root_dir().join(sub).is_dir(), "missing {sub}");
        }
    }

    #[test]
    fn atomic_write_creates_and_overwrites_with_matching_sha256() {
        let tmp = tempdir().unwrap();
        let storage = ProjectStorage::new(tmp.path());
        storage.init_layout().unwrap();

        let draft_path = storage.write_draft(1, "첫 번째 초안 내용").unwrap();
        assert_eq!(
            fs::read_to_string(&draft_path).unwrap(),
            "첫 번째 초안 내용"
        );

        // Overwrite existing file atomically (important to verify on Windows).
        let new_hash = ProjectStorage::atomic_write_text(&draft_path, "수정된 초안 내용").unwrap();
        let disk_content = fs::read_to_string(&draft_path).unwrap();
        assert_eq!(disk_content, "수정된 초안 내용");
        assert_eq!(new_hash, ProjectStorage::sha256_hex("수정된 초안 내용"));
    }

    #[test]
    fn detects_external_edits_to_synopsis_and_treatment() {
        let tmp = tempdir().unwrap();
        let storage = ProjectStorage::new(tmp.path());
        storage.init_layout().unwrap();

        let orig_syn_hash = storage.write_synopsis("원본 시놉시스", Some("{}")).unwrap();
        assert!(storage
            .check_synopsis_modified(&orig_syn_hash)
            .unwrap()
            .is_none());

        fs::write(
            storage.root_dir().join("01_synopsis/synopsis.txt"),
            "사용자가 직접 고친 시놉시스",
        )
        .unwrap();
        let modified = storage
            .check_synopsis_modified(&orig_syn_hash)
            .unwrap()
            .expect("should detect external synopsis edit");
        assert_eq!(modified.0, "사용자가 직접 고친 시놉시스");
        assert_ne!(modified.1, orig_syn_hash);

        let orig_trt_hash = storage
            .write_episode_treatment(3, "3화 트리트먼트")
            .unwrap();
        assert!(storage
            .check_treatment_modified(3, &orig_trt_hash)
            .unwrap()
            .is_none());
        fs::write(
            storage
                .root_dir()
                .join("02_treatments/ep_003_treatment.txt"),
            "3화 수정 트리트먼트",
        )
        .unwrap();
        assert!(storage
            .check_treatment_modified(3, &orig_trt_hash)
            .unwrap()
            .is_some());
    }

    #[test]
    fn project_toml_roundtrip_and_export_sanitization() {
        let tmp = tempdir().unwrap();
        let storage = ProjectStorage::new(tmp.path());
        storage.init_layout().unwrap();

        let cfg = ProjectConfig::default_gemma4_31b("gemma-test", "북부 연대기");
        storage.write_project_toml(&cfg).unwrap();
        let loaded = storage.read_project_toml().unwrap();
        assert_eq!(loaded, cfg);

        let exported = storage
            .write_export("../../evil:novel.txt", "본문")
            .unwrap();
        assert_eq!(
            exported.parent().unwrap(),
            storage.root_dir().join("06_export")
        );
        assert_eq!(
            exported.file_name().unwrap().to_str().unwrap(),
            "evil_novel.txt"
        );
        assert!(storage.write_export("..", "bad").is_err());
    }
}
