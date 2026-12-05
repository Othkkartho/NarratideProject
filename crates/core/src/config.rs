//! Project configuration, scale limits, sampling presets, and model profiles.

use serde::{Deserialize, Serialize};

use crate::error::{CoreError, CoreResult};

/// Maximum number of chapters allowed in a single project.
pub const MAX_CHAPTERS: u32 = 100;

/// Recommended chapter count for long-form novels.
pub const RECOMMENDED_CHAPTERS: u32 = 50;

/// Minimum allowed target character count per chapter.
pub const MIN_CHAPTER_CHARS: u32 = 500;

/// Default minimum target character count per chapter (Korean characters).
pub const DEFAULT_CHAPTER_MIN_CHARS: u32 = 2_500;

/// Default maximum target character count per chapter (Korean characters).
pub const DEFAULT_CHAPTER_MAX_CHARS: u32 = 5_500;

/// Hard upper bound for user-specified chapter length.
pub const MAX_CHAPTER_CHARS: u32 = 10_000;

/// Minimum supported effective context window in tokens.
pub const MIN_CONTEXT_LIMIT: u32 = 2_048;

/// Conservative default Korean token-to-character ratio prior to calibration.
pub const DEFAULT_KO_TOKENS_PER_CHAR: f64 = 1.35;

/// Model parameter/context scale tier for adaptive chunking.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelTier {
    /// Small models (7B~14B, 8K~16K context).
    Small,
    /// Medium models (24B~35B, 16K~32K context, e.g., Gemma 4 31B).
    Medium,
    /// Large models (70B+, 32K~128K+ context).
    Large,
    /// User-defined custom profile.
    Custom,
}

/// Supported external LLM HTTP API protocols.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, sqlx::Type)]
#[serde(rename_all = "snake_case")]
#[sqlx(type_name = "TEXT", rename_all = "snake_case")]
pub enum LlmProviderKind {
    /// OpenAI-compatible HTTP API (LM Studio, vLLM, llama-server).
    OpenAiCompat,
    /// Ollama native `/api/chat` HTTP API.
    Ollama,
}

fn default_true() -> bool {
    true
}

/// Task-specific LLM sampling hyperparameters.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SamplingPreset {
    pub temperature: f32,
    pub top_p: f32,
    pub min_p: f32,
    pub frequency_penalty: f32,
    pub presence_penalty: f32,
    pub repeat_penalty: f32,
    pub max_tokens: u32,
    #[serde(default)]
    pub enable_thinking: bool,
    #[serde(default = "default_true")]
    pub strict_json_schema: bool,
}

impl SamplingPreset {
    /// Preset for synopsis and arc-based treatment planning.
    pub fn outline(max_tokens: u32) -> Self {
        Self {
            temperature: 0.55,
            top_p: 0.90,
            min_p: 0.05,
            frequency_penalty: 0.10,
            presence_penalty: 0.05,
            repeat_penalty: 1.05,
            max_tokens,
            enable_thinking: false,
            strict_json_schema: true,
        }
    }

    /// Preset for creative prose drafting (gentle repeat penalty tuned for Gemma 4 31B).
    pub fn prose(max_tokens: u32) -> Self {
        Self {
            temperature: 0.78,
            top_p: 0.92,
            min_p: 0.05,
            frequency_penalty: 0.15,
            presence_penalty: 0.10,
            repeat_penalty: 1.06,
            max_tokens,
            enable_thinking: false,
            strict_json_schema: true,
        }
    }

    /// Low-temperature preset for structured JSON extraction and overlap auditing.
    pub fn extraction(max_tokens: u32) -> Self {
        Self {
            temperature: 0.20,
            top_p: 0.85,
            min_p: 0.02,
            frequency_penalty: 0.10,
            presence_penalty: 0.05,
            repeat_penalty: 1.06,
            max_tokens,
            enable_thinking: false,
            strict_json_schema: true,
        }
    }

    /// Ultra-conservative preset for surgical paragraph patch proofreading.
    pub fn proofread(max_tokens: u32) -> Self {
        Self {
            temperature: 0.10,
            top_p: 0.80,
            min_p: 0.02,
            frequency_penalty: 0.00,
            presence_penalty: 0.00,
            repeat_penalty: 1.02,
            max_tokens,
            enable_thinking: false,
            strict_json_schema: true,
        }
    }

    /// Retry preset used after the streaming repetition watchdog aborts a loop.
    pub fn backoff(max_tokens: u32) -> Self {
        Self {
            temperature: 0.68,
            top_p: 0.88,
            min_p: 0.06,
            frequency_penalty: 0.35,
            presence_penalty: 0.25,
            repeat_penalty: 1.12,
            max_tokens,
            enable_thinking: false,
            strict_json_schema: true,
        }
    }
}

/// Elastic chunking and budget profile matched to the local model's capacity.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelProfile {
    pub tier: ModelTier,
    pub safe_output_tokens: u32,
    pub target_chars_per_beat: u32,
    pub treatment_batch_size: u32,
    pub proofread_chunk_chars: u32,
    pub rolling_tail_chars: u32,
    pub summary_tier2_window: u32,
}

impl ModelProfile {
    /// Profile for small 7B~14B models running with 8K~16K context.
    pub fn small() -> Self {
        Self {
            tier: ModelTier::Small,
            safe_output_tokens: 1_200,
            target_chars_per_beat: 750,
            treatment_batch_size: 3,
            proofread_chunk_chars: 800,
            rolling_tail_chars: 450,
            summary_tier2_window: 3,
        }
    }

    /// Default profile tuned for LM Studio + Gemma 4 31B (24K~32K context).
    pub fn medium_gemma4_31b() -> Self {
        Self {
            tier: ModelTier::Medium,
            safe_output_tokens: 2_200,
            target_chars_per_beat: 1_150,
            treatment_batch_size: 5,
            proofread_chunk_chars: 1_300,
            rolling_tail_chars: 650,
            summary_tier2_window: 4,
        }
    }

    /// Profile for large 70B+ models with 32K~128K context.
    pub fn large() -> Self {
        Self {
            tier: ModelTier::Large,
            safe_output_tokens: 3_500,
            target_chars_per_beat: 1_750,
            treatment_batch_size: 8,
            proofread_chunk_chars: 2_200,
            rolling_tail_chars: 900,
            summary_tier2_window: 6,
        }
    }

    /// Computes how many beats a chapter with `target_chars` should be split into.
    pub fn recommended_beat_count(&self, target_chars: u32) -> u32 {
        let per_beat = self.target_chars_per_beat.max(1);
        target_chars.div_ceil(per_beat).max(3)
    }

    /// Validates profile bounds against the configured effective context limit.
    pub fn validate(&self, context_limit: u32) -> CoreResult<()> {
        if self.safe_output_tokens < 256 {
            return Err(CoreError::Validation(
                "safe_output_tokens must be at least 256".to_string(),
            ));
        }
        if self.safe_output_tokens >= context_limit {
            return Err(CoreError::Validation(format!(
                "safe_output_tokens ({}) must be smaller than context_limit ({})",
                self.safe_output_tokens, context_limit
            )));
        }
        if self.target_chars_per_beat < 200 {
            return Err(CoreError::Validation(
                "target_chars_per_beat must be at least 200".to_string(),
            ));
        }
        if self.treatment_batch_size == 0 || self.treatment_batch_size > 15 {
            return Err(CoreError::Validation(
                "treatment_batch_size must be between 1 and 15".to_string(),
            ));
        }
        if self.proofread_chunk_chars < 300 {
            return Err(CoreError::Validation(
                "proofread_chunk_chars must be at least 300".to_string(),
            ));
        }
        if self.rolling_tail_chars < 200 {
            return Err(CoreError::Validation(
                "rolling_tail_chars must be at least 200".to_string(),
            ));
        }
        Ok(())
    }
}

/// Top-level validated configuration persisted in `project.toml` and SQLite.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProjectConfig {
    pub slug: String,
    pub title: String,
    #[serde(default)]
    pub genre_id: String,
    #[serde(default)]
    pub genre: String,
    pub target_chapters: u32,
    pub chapter_min_chars: u32,
    pub chapter_max_chars: u32,
    pub llm_provider: LlmProviderKind,
    pub llm_base_url: String,
    pub llm_model: String,
    pub context_limit: u32,
    pub model_profile: ModelProfile,
}

impl ProjectConfig {
    /// Creates a default configuration targeting LM Studio + Gemma 4 31B.
    pub fn default_gemma4_31b(slug: impl Into<String>, title: impl Into<String>) -> Self {
        Self {
            slug: slug.into(),
            title: title.into(),
            genre_id: String::new(),
            genre: String::new(),
            target_chapters: RECOMMENDED_CHAPTERS,
            chapter_min_chars: DEFAULT_CHAPTER_MIN_CHARS,
            chapter_max_chars: DEFAULT_CHAPTER_MAX_CHARS,
            llm_provider: LlmProviderKind::OpenAiCompat,
            llm_base_url: "http://127.0.0.1:1234/v1".to_string(),
            llm_model: "gemma-4-31b".to_string(),
            context_limit: 24_576,
            model_profile: ModelProfile::medium_gemma4_31b(),
        }
    }

    /// Validates all project constraints including slug syntax, length caps, and model profile.
    pub fn validate(&self) -> CoreResult<()> {
        validate_slug(&self.slug)?;

        if self.title.trim().is_empty() {
            return Err(CoreError::Validation("title cannot be empty".to_string()));
        }
        if self.target_chapters == 0 || self.target_chapters > MAX_CHAPTERS {
            return Err(CoreError::Validation(format!(
                "target_chapters ({}) must be between 1 and {MAX_CHAPTERS}",
                self.target_chapters
            )));
        }
        if self.chapter_min_chars < MIN_CHAPTER_CHARS {
            return Err(CoreError::Validation(format!(
                "chapter_min_chars ({}) must be at least {MIN_CHAPTER_CHARS}",
                self.chapter_min_chars
            )));
        }
        if self.chapter_max_chars > MAX_CHAPTER_CHARS {
            return Err(CoreError::Validation(format!(
                "chapter_max_chars ({}) cannot exceed {MAX_CHAPTER_CHARS}",
                self.chapter_max_chars
            )));
        }
        if self.chapter_min_chars > self.chapter_max_chars {
            return Err(CoreError::Validation(format!(
                "chapter_min_chars ({}) cannot exceed chapter_max_chars ({})",
                self.chapter_min_chars, self.chapter_max_chars
            )));
        }
        if self.context_limit < MIN_CONTEXT_LIMIT {
            return Err(CoreError::Validation(format!(
                "context_limit ({}) must be at least {MIN_CONTEXT_LIMIT}",
                self.context_limit
            )));
        }
        if self.llm_base_url.trim().is_empty() {
            return Err(CoreError::Validation(
                "llm_base_url cannot be empty".to_string(),
            ));
        }
        if self.llm_model.trim().is_empty() {
            return Err(CoreError::Validation(
                "llm_model cannot be empty".to_string(),
            ));
        }

        self.model_profile.validate(self.context_limit)
    }
}

/// Validates that a project slug contains only safe lowercase ASCII characters.
pub fn validate_slug(slug: &str) -> CoreResult<()> {
    if slug.is_empty() || slug.len() > 64 {
        return Err(CoreError::Validation(
            "slug must be between 1 and 64 characters".to_string(),
        ));
    }
    let valid = slug
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
    if !valid {
        return Err(CoreError::Validation(
            "slug may only contain lowercase ASCII letters, digits, '-' and '_'".to_string(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_is_valid() {
        let cfg = ProjectConfig::default_gemma4_31b("my-novel-01", "테스트 장편 소설");
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn rejects_chapter_max_chars_over_10000() {
        let mut cfg = ProjectConfig::default_gemma4_31b("novel-1", "제목");
        cfg.chapter_max_chars = 10_001;
        let err = cfg.validate().unwrap_err();
        assert!(matches!(err, CoreError::Validation(_)));
    }

    #[test]
    fn rejects_invalid_target_chapter_counts() {
        let mut cfg = ProjectConfig::default_gemma4_31b("novel-1", "제목");
        cfg.target_chapters = 0;
        assert!(cfg.validate().is_err());

        cfg.target_chapters = 101;
        assert!(cfg.validate().is_err());

        cfg.target_chapters = 100;
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn rejects_min_greater_than_max_chars() {
        let mut cfg = ProjectConfig::default_gemma4_31b("novel-1", "제목");
        cfg.chapter_min_chars = 6_000;
        cfg.chapter_max_chars = 5_000;
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn rejects_unsafe_slugs() {
        for bad in ["", "../escape", "Upper", "with space", "한글"] {
            let cfg = ProjectConfig::default_gemma4_31b(bad, "제목");
            assert!(cfg.validate().is_err(), "expected slug '{bad}' to fail");
        }
    }

    #[test]
    fn calculates_beat_counts_across_profiles() {
        let small = ModelProfile::small();
        let medium = ModelProfile::medium_gemma4_31b();
        let large = ModelProfile::large();

        assert_eq!(small.recommended_beat_count(3_000), 4);
        assert_eq!(small.recommended_beat_count(10_000), 14);

        assert_eq!(medium.recommended_beat_count(3_000), 3);
        assert_eq!(medium.recommended_beat_count(5_500), 5);
        assert_eq!(medium.recommended_beat_count(10_000), 9);

        assert_eq!(large.recommended_beat_count(3_000), 3);
        assert_eq!(large.recommended_beat_count(5_500), 4);
        assert_eq!(large.recommended_beat_count(10_000), 6);
    }
}
