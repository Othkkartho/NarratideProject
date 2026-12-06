//! Persistent application settings stored under `./config/settings.toml`.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{CoreError, CoreResult};
use crate::storage::ProjectStorage;

/// Default GitHub repository (`owner/repo`) used for release update checks.
pub const DEFAULT_GITHUB_REPO: &str = "Othkkartho/NarratideProject";

/// Default maximum retry attempts when an AI/LLM request fails with a transient error.
pub const DEFAULT_AI_RETRY_COUNT: u32 = 3;

/// Upper bound for configurable AI retry count.
pub const MAX_AI_RETRY_COUNT: u32 = 10;

/// Default initial exponential backoff delay in milliseconds before retrying an AI call.
pub const DEFAULT_AI_RETRY_BACKOFF_MS: u64 = 1_500;

/// Supported UI/CLI languages (English is the default).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AppLanguage {
    #[default]
    En,
    Ko,
}

impl AppLanguage {
    /// Returns the short BCP-47 language code (`"en"` or `"ko"`).
    pub fn as_code(self) -> &'static str {
        match self {
            AppLanguage::En => "en",
            AppLanguage::Ko => "ko",
        }
    }

    /// Parses `"en"` or `"ko"` (case-insensitive).
    pub fn from_code(raw: &str) -> CoreResult<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "en" | "english" => Ok(AppLanguage::En),
            "ko" | "kr" | "korean" | "한국어" => Ok(AppLanguage::Ko),
            other => Err(CoreError::Validation(format!(
                "unsupported language '{other}' (expected 'en' or 'ko')"
            ))),
        }
    }
}

fn default_workspace_dir() -> String {
    "./projects".to_string()
}

fn default_github_repo() -> String {
    DEFAULT_GITHUB_REPO.to_string()
}

fn default_ai_retry_count() -> u32 {
    DEFAULT_AI_RETRY_COUNT
}

fn default_ai_retry_backoff_ms() -> u64 {
    DEFAULT_AI_RETRY_BACKOFF_MS
}

/// Global application settings shared across CLI and Desktop UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppSettings {
    #[serde(default)]
    pub language: AppLanguage,
    #[serde(default = "default_ai_retry_count")]
    pub ai_retry_count: u32,
    #[serde(default = "default_ai_retry_backoff_ms")]
    pub ai_retry_backoff_ms: u64,
    #[serde(default = "default_github_repo")]
    pub github_repo: String,
    #[serde(default = "default_workspace_dir")]
    pub default_workspace_dir: String,
    #[serde(default)]
    pub auto_check_updates: bool,
    #[serde(default)]
    pub allow_edit_detected_model_info: bool,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            language: AppLanguage::En,
            ai_retry_count: DEFAULT_AI_RETRY_COUNT,
            ai_retry_backoff_ms: DEFAULT_AI_RETRY_BACKOFF_MS,
            github_repo: DEFAULT_GITHUB_REPO.to_string(),
            default_workspace_dir: "./projects".to_string(),
            auto_check_updates: false,
            allow_edit_detected_model_info: false,
        }
    }
}

fn is_unwritable_bundle_cwd(cwd: &Path) -> bool {
    let raw = cwd.to_string_lossy();
    raw == "/" || raw.starts_with("/Volumes/") || raw.contains(".app/Contents")
}

fn platform_user_data_dir() -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(home).join("Library/Application Support/Narratide");
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(home).join(".local/share/narratide");
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
            return PathBuf::from(local).join("Narratide");
        }
    }
    std::env::temp_dir().join("narratide")
}

/// Returns the writable application root directory.
///
/// Uses `current_dir()` during CLI or portable runs, and falls back to the OS user data
/// directory when launched from a macOS `.app` bundle or read-only root (`/`).
pub fn default_app_root_dir() -> PathBuf {
    match std::env::current_dir() {
        Ok(cwd) if !is_unwritable_bundle_cwd(&cwd) => cwd,
        _ => platform_user_data_dir(),
    }
}

/// Resolves a workspace directory path, anchoring relative paths to [`default_app_root_dir`]
/// when running inside an `.app` bundle or read-only working directory.
pub fn resolve_workspace_dir(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    let p = Path::new(if trimmed.is_empty() {
        "./projects"
    } else {
        trimmed
    });
    if p.is_absolute() {
        return p.to_path_buf();
    }
    match std::env::current_dir() {
        Ok(cwd) if !is_unwritable_bundle_cwd(&cwd) => p.to_path_buf(),
        _ => default_app_root_dir().join(p),
    }
}

/// Returns `<default_app_root_dir>/config`.
pub fn default_config_dir() -> PathBuf {
    default_app_root_dir().join("config")
}

impl AppSettings {
    /// Validates setting bounds and repository identifier syntax.
    pub fn validate(&self) -> CoreResult<()> {
        if self.ai_retry_count > MAX_AI_RETRY_COUNT {
            return Err(CoreError::Validation(format!(
                "ai_retry_count ({}) cannot exceed {MAX_AI_RETRY_COUNT}",
                self.ai_retry_count
            )));
        }
        if !(100..=60_000).contains(&self.ai_retry_backoff_ms) {
            return Err(CoreError::Validation(format!(
                "ai_retry_backoff_ms ({}) must be between 100 and 60000",
                self.ai_retry_backoff_ms
            )));
        }
        validate_github_repo(&self.github_repo)?;
        if self.default_workspace_dir.trim().is_empty() {
            return Err(CoreError::Validation(
                "default_workspace_dir cannot be empty".to_string(),
            ));
        }
        Ok(())
    }

    /// Loads `settings.toml` from `config_dir`, returning defaults if not yet created.
    pub fn load_from_dir(config_dir: &Path) -> CoreResult<Self> {
        let path = config_dir.join("settings.toml");
        if !path.is_file() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(&path)?;
        let parsed: Self = toml::from_str(&raw)?;
        parsed.validate()?;
        Ok(parsed)
    }

    /// Validates and atomically writes `settings.toml` inside `config_dir`.
    pub fn save_to_dir(&self, config_dir: &Path) -> CoreResult<PathBuf> {
        self.validate()?;
        let path = config_dir.join("settings.toml");
        let serialized = toml::to_string_pretty(self)?;
        ProjectStorage::atomic_write_text(&path, &serialized)?;
        Ok(path)
    }

    /// Loads settings from `<current_working_dir>/config/settings.toml` (falling back to defaults on read errors).
    pub fn load_default() -> Self {
        Self::load_from_dir(&default_config_dir()).unwrap_or_default()
    }

    /// Saves settings to `<current_working_dir>/config/settings.toml`.
    pub fn save_default(&self) -> CoreResult<PathBuf> {
        self.save_to_dir(&default_config_dir())
    }
}

/// Validates an `owner/repo` GitHub repository slug.
pub fn validate_github_repo(repo: &str) -> CoreResult<()> {
    let trimmed = repo.trim();
    let Some((owner, name)) = trimmed.split_once('/') else {
        return Err(CoreError::Validation(format!(
            "github_repo '{repo}' must follow 'owner/repo' format"
        )));
    };
    let valid_part = |s: &str| {
        !s.is_empty()
            && !s.contains("..")
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    if !valid_part(owner) || !valid_part(name) || name.contains('/') {
        return Err(CoreError::Validation(format!(
            "github_repo '{repo}' contains invalid characters"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn defaults_to_english_and_three_retries() {
        let s = AppSettings::default();
        assert_eq!(s.language, AppLanguage::En);
        assert_eq!(s.ai_retry_count, 3);
        assert_eq!(s.ai_retry_backoff_ms, 1500);
        assert_eq!(s.github_repo, "Othkkartho/NarratideProject");
        assert!(!s.allow_edit_detected_model_info);
        assert!(s.validate().is_ok());
    }

    #[test]
    fn saves_and_loads_roundtrip_in_config_dir() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("config");

        // Missing file loads defaults without error.
        let initial = AppSettings::load_from_dir(&dir).unwrap();
        assert_eq!(initial, AppSettings::default());

        let custom = AppSettings {
            language: AppLanguage::Ko,
            ai_retry_count: 5,
            ai_retry_backoff_ms: 2_000,
            github_repo: "Othkkartho/NarratideProject".to_string(),
            default_workspace_dir: "./my_novels".to_string(),
            auto_check_updates: true,
            allow_edit_detected_model_info: true,
        };
        let saved_path = custom.save_to_dir(&dir).unwrap();
        assert!(saved_path.is_file());

        let loaded = AppSettings::load_from_dir(&dir).unwrap();
        assert_eq!(loaded, custom);

        // Legacy TOML without allow_edit_detected_model_info defaults it to false.
        let legacy_toml = r#"
language = "ko"
ai_retry_count = 3
ai_retry_backoff_ms = 1500
github_repo = "Othkkartho/NarratideProject"
default_workspace_dir = "./projects"
auto_check_updates = false
"#;
        std::fs::write(&saved_path, legacy_toml).unwrap();
        let legacy_loaded = AppSettings::load_from_dir(&dir).unwrap();
        assert!(!legacy_loaded.allow_edit_detected_model_info);
    }

    #[test]
    fn rejects_invalid_retry_or_github_repo() {
        let mut s = AppSettings {
            ai_retry_count: MAX_AI_RETRY_COUNT + 1,
            ..Default::default()
        };
        assert!(s.validate().is_err());

        s.ai_retry_count = 3;
        s.ai_retry_backoff_ms = 50;
        assert!(s.validate().is_err());

        s.ai_retry_backoff_ms = 1000;
        for bad_repo in [
            "invalid",
            "owner/repo/extra",
            "owner/../bad",
            "bad space/repo",
        ] {
            s.github_repo = bad_repo.to_string();
            assert!(s.validate().is_err(), "expected '{bad_repo}' to fail");
        }
    }
}
