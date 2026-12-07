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

fn default_think_budget_ratio() -> f32 {
    0.30
}

fn default_top_p() -> f32 {
    0.90
}

fn default_profile_id() -> String {
    "medium".to_string()
}

fn default_profile_name() -> String {
    "Medium (20B~40B)".to_string()
}

fn default_min_param_b() -> f64 {
    20.0
}

fn default_max_param_b() -> f64 {
    40.0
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
    #[serde(default = "default_think_budget_ratio")]
    pub think_budget_ratio: f32,
    #[serde(default = "default_true")]
    pub strict_json_schema: bool,
}

impl SamplingPreset {
    /// Clamps a thinking-token budget ratio into the supported `0.0..=0.90` range.
    pub fn clamp_think_ratio(ratio: f32) -> f32 {
        if ratio.is_finite() {
            ratio.clamp(0.0, 0.90)
        } else {
            0.30
        }
    }

    /// Computes the maximum reasoning character ceiling derived from `max_tokens` and
    /// `think_budget_ratio` when thinking is enabled, or returns the default `6,000` char safety cap.
    pub fn max_reasoning_chars_ceiling(&self) -> usize {
        if !self.enable_thinking {
            return 6_000;
        }
        let ratio = f64::from(Self::clamp_think_ratio(self.think_budget_ratio)).max(0.30);
        let est = (f64::from(self.max_tokens) * (1.0 + ratio * 3.0) * 3.0).ceil() as usize;
        est.clamp(12_000, 36_000)
    }

    /// Computes completion token limit passed to the server (`max_tokens` / `num_predict`),
    /// adding thinking headroom when `enable_thinking` is enabled so `<think>` tokens do not
    /// starve the actual prose or JSON output.
    pub fn effective_completion_max_tokens(&self, num_ctx: Option<u32>) -> u32 {
        if !self.enable_thinking {
            return self.max_tokens;
        }
        let ratio = f64::from(Self::clamp_think_ratio(self.think_budget_ratio)).clamp(0.25, 0.80);
        let extra = ((f64::from(self.max_tokens) * ratio / (1.0 - ratio)).ceil() as u32).max(1_536);
        let desired = self.max_tokens.saturating_add(extra);
        if let Some(ctx) = num_ctx {
            let cap = (ctx.saturating_mul(3) / 4).max(self.max_tokens);
            desired.min(cap)
        } else {
            desired.min(16_384.max(self.max_tokens))
        }
    }

    /// Returns the OpenAI-compatible `reasoning_effort` hint matching `enable_thinking` and `think_budget_ratio`.
    pub fn reasoning_effort_hint(&self) -> Option<&'static str> {
        if !self.enable_thinking {
            return Some("none");
        }
        let ratio = Self::clamp_think_ratio(self.think_budget_ratio);
        if ratio <= 0.30 {
            Some("low")
        } else if ratio <= 0.65 {
            Some("medium")
        } else {
            Some("high")
        }
    }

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
            think_budget_ratio: default_think_budget_ratio(),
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
            think_budget_ratio: default_think_budget_ratio(),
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
            think_budget_ratio: default_think_budget_ratio(),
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
            think_budget_ratio: default_think_budget_ratio(),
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
            think_budget_ratio: default_think_budget_ratio(),
            strict_json_schema: true,
        }
    }
}

/// Independent generation parameters applied to a specific pipeline stage (1..=6).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StageGenerationConfig {
    #[serde(default)]
    pub enable_thinking: bool,
    #[serde(default = "default_think_budget_ratio")]
    pub think_budget_ratio: f32,
    pub max_tokens: u32,
    pub temperature: f32,
    #[serde(default = "default_top_p")]
    pub top_p: f32,
}

impl StageGenerationConfig {
    /// Validates stage parameter bounds.
    pub fn validate(&self, stage_label: &str) -> CoreResult<()> {
        if self.max_tokens < 128 {
            return Err(CoreError::Validation(format!(
                "{stage_label}.max_tokens ({}) must be at least 128",
                self.max_tokens
            )));
        }
        if !self.think_budget_ratio.is_finite()
            || self.think_budget_ratio < 0.0
            || self.think_budget_ratio > 0.90
        {
            return Err(CoreError::Validation(format!(
                "{stage_label}.think_budget_ratio ({}) must be between 0.0 and 0.90",
                self.think_budget_ratio
            )));
        }
        if !self.temperature.is_finite() || self.temperature < 0.0 || self.temperature > 2.0 {
            return Err(CoreError::Validation(format!(
                "{stage_label}.temperature ({}) must be between 0.0 and 2.0",
                self.temperature
            )));
        }
        if !self.top_p.is_finite() || self.top_p < 0.05 || self.top_p > 1.0 {
            return Err(CoreError::Validation(format!(
                "{stage_label}.top_p ({}) must be between 0.05 and 1.0",
                self.top_p
            )));
        }
        Ok(())
    }
}

/// Per-stage generation hyperparameters across all 6 pipeline stages.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PipelineStageConfigs {
    pub stage_1_setup: StageGenerationConfig,
    pub stage_2_synopsis: StageGenerationConfig,
    pub stage_3_treatment: StageGenerationConfig,
    pub stage_4_drafting: StageGenerationConfig,
    pub stage_5_review: StageGenerationConfig,
    pub stage_6_export: StageGenerationConfig,
}

impl PipelineStageConfigs {
    /// Builds default per-stage settings derived from a profile's `safe_output_tokens`.
    pub fn defaults_for_safe_tokens(safe_output_tokens: u32) -> Self {
        let base = safe_output_tokens.max(256);
        Self {
            stage_1_setup: StageGenerationConfig {
                enable_thinking: false,
                think_budget_ratio: default_think_budget_ratio(),
                max_tokens: 512,
                temperature: 0.20,
                top_p: 0.85,
            },
            stage_2_synopsis: StageGenerationConfig {
                enable_thinking: false,
                think_budget_ratio: default_think_budget_ratio(),
                max_tokens: base.max(1_800),
                temperature: 0.55,
                top_p: 0.90,
            },
            stage_3_treatment: StageGenerationConfig {
                enable_thinking: false,
                think_budget_ratio: default_think_budget_ratio(),
                max_tokens: base.max(2_048),
                temperature: 0.55,
                top_p: 0.90,
            },
            stage_4_drafting: StageGenerationConfig {
                enable_thinking: false,
                think_budget_ratio: default_think_budget_ratio(),
                max_tokens: base,
                temperature: 0.78,
                top_p: 0.92,
            },
            stage_5_review: StageGenerationConfig {
                enable_thinking: false,
                think_budget_ratio: default_think_budget_ratio(),
                max_tokens: base.min(2_048),
                temperature: 0.15,
                top_p: 0.82,
            },
            stage_6_export: StageGenerationConfig {
                enable_thinking: false,
                think_budget_ratio: default_think_budget_ratio(),
                max_tokens: 1_024,
                temperature: 0.20,
                top_p: 0.85,
            },
        }
    }

    /// Validates all 6 stage configurations.
    pub fn validate(&self) -> CoreResult<()> {
        self.stage_1_setup.validate("stage_1_setup")?;
        self.stage_2_synopsis.validate("stage_2_synopsis")?;
        self.stage_3_treatment.validate("stage_3_treatment")?;
        self.stage_4_drafting.validate("stage_4_drafting")?;
        self.stage_5_review.validate("stage_5_review")?;
        self.stage_6_export.validate("stage_6_export")?;
        Ok(())
    }
}

/// Elastic chunking, parameter range, and per-stage budget profile matched to a local model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelProfile {
    #[serde(default = "default_profile_id")]
    pub id: String,
    #[serde(default = "default_profile_name")]
    pub name: String,
    #[serde(default)]
    pub builtin: bool,
    #[serde(default = "default_min_param_b")]
    pub min_param_b: f64,
    #[serde(default = "default_max_param_b")]
    pub max_param_b: f64,
    pub tier: ModelTier,
    pub safe_output_tokens: u32,
    pub target_chars_per_beat: u32,
    pub treatment_batch_size: u32,
    pub proofread_chunk_chars: u32,
    pub rolling_tail_chars: u32,
    pub summary_tier2_window: u32,
    #[serde(default)]
    pub stage_configs: Option<PipelineStageConfigs>,
}

impl ModelProfile {
    /// Profile for small 1B~19.9B models running with 8K~16K context.
    pub fn small() -> Self {
        let safe_output_tokens = 1_200;
        Self {
            id: "small".to_string(),
            name: "Small (1B~19.9B)".to_string(),
            builtin: true,
            min_param_b: 1.0,
            max_param_b: 19.9,
            tier: ModelTier::Small,
            safe_output_tokens,
            target_chars_per_beat: 750,
            treatment_batch_size: 3,
            proofread_chunk_chars: 800,
            rolling_tail_chars: 450,
            summary_tier2_window: 3,
            stage_configs: Some(PipelineStageConfigs::defaults_for_safe_tokens(
                safe_output_tokens,
            )),
        }
    }

    /// Default profile tuned for LM Studio + Gemma 4 31B (20B~40B, 24K~32K context).
    pub fn medium_gemma4_31b() -> Self {
        let safe_output_tokens = 2_200;
        Self {
            id: "medium".to_string(),
            name: "Medium (20B~40B)".to_string(),
            builtin: true,
            min_param_b: 20.0,
            max_param_b: 40.0,
            tier: ModelTier::Medium,
            safe_output_tokens,
            target_chars_per_beat: 1_150,
            treatment_batch_size: 5,
            proofread_chunk_chars: 1_300,
            rolling_tail_chars: 650,
            summary_tier2_window: 4,
            stage_configs: Some(PipelineStageConfigs::defaults_for_safe_tokens(
                safe_output_tokens,
            )),
        }
    }

    /// Profile for large 40.1B+ models with 32K~128K context.
    pub fn large() -> Self {
        let safe_output_tokens = 3_500;
        Self {
            id: "large".to_string(),
            name: "Large (40.1B~500B)".to_string(),
            builtin: true,
            min_param_b: 40.1,
            max_param_b: 500.0,
            tier: ModelTier::Large,
            safe_output_tokens,
            target_chars_per_beat: 1_750,
            treatment_batch_size: 8,
            proofread_chunk_chars: 2_200,
            rolling_tail_chars: 900,
            summary_tier2_window: 6,
            stage_configs: Some(PipelineStageConfigs::defaults_for_safe_tokens(
                safe_output_tokens,
            )),
        }
    }

    /// Returns explicit stage configurations or derives defaults from `safe_output_tokens`.
    pub fn resolved_stage_configs(&self) -> PipelineStageConfigs {
        self.stage_configs.clone().unwrap_or_else(|| {
            PipelineStageConfigs::defaults_for_safe_tokens(self.safe_output_tokens)
        })
    }

    /// Ensures `stage_configs` is populated (e.g. after loading legacy TOML/JSON).
    pub fn with_populated_stage_configs(mut self) -> Self {
        if self.stage_configs.is_none() {
            self.stage_configs = Some(PipelineStageConfigs::defaults_for_safe_tokens(
                self.safe_output_tokens,
            ));
        }
        self
    }

    /// Clamps a requested stage `max_tokens` so it fits comfortably within `context_limit`.
    pub fn clamp_stage_max_tokens(raw_max: u32, context_limit: u32) -> u32 {
        let cap = context_limit.saturating_sub(512).max(256);
        raw_max.max(128).min(cap)
    }

    /// Returns the Stage 1 sampling preset (auto title/slug).
    pub fn sampling_for_stage1(&self, context_limit: u32) -> SamplingPreset {
        let cfg = self.resolved_stage_configs().stage_1_setup;
        let mut p =
            SamplingPreset::extraction(Self::clamp_stage_max_tokens(cfg.max_tokens, context_limit));
        p.temperature = cfg.temperature;
        p.top_p = cfg.top_p;
        p.enable_thinking = cfg.enable_thinking;
        p.think_budget_ratio = SamplingPreset::clamp_think_ratio(cfg.think_budget_ratio);
        p
    }

    /// Returns the Stage 2 sampling preset (synopsis generation).
    pub fn sampling_for_stage2(&self, context_limit: u32) -> SamplingPreset {
        let cfg = self.resolved_stage_configs().stage_2_synopsis;
        let max_tok = Self::clamp_stage_max_tokens(
            cfg.max_tokens,
            (context_limit.saturating_mul(3) / 4).max(1_024),
        );
        let mut p = SamplingPreset::outline(max_tok);
        p.temperature = cfg.temperature;
        p.top_p = cfg.top_p;
        p.enable_thinking = cfg.enable_thinking;
        p.think_budget_ratio = SamplingPreset::clamp_think_ratio(cfg.think_budget_ratio);
        p
    }

    /// Returns the Stage 3 sampling preset (arc-chunked treatments).
    pub fn sampling_for_stage3(&self, context_limit: u32) -> SamplingPreset {
        let cfg = self.resolved_stage_configs().stage_3_treatment;
        let max_tok = Self::clamp_stage_max_tokens(
            cfg.max_tokens,
            (context_limit.saturating_mul(3) / 4).max(1_024),
        );
        let mut p = SamplingPreset::outline(max_tok);
        p.temperature = cfg.temperature;
        p.top_p = cfg.top_p;
        p.enable_thinking = cfg.enable_thinking;
        p.think_budget_ratio = SamplingPreset::clamp_think_ratio(cfg.think_budget_ratio);
        p
    }

    /// Returns the Stage 4 prose drafting sampling preset (with optional repetition backoff).
    pub fn sampling_for_stage4_prose(&self, context_limit: u32, backoff: bool) -> SamplingPreset {
        let cfg = self.resolved_stage_configs().stage_4_drafting;
        let max_tok = Self::clamp_stage_max_tokens(cfg.max_tokens, context_limit);
        let mut p = if backoff {
            SamplingPreset::backoff(max_tok)
        } else {
            let mut base = SamplingPreset::prose(max_tok);
            base.temperature = cfg.temperature;
            base.top_p = cfg.top_p;
            base
        };
        p.enable_thinking = cfg.enable_thinking;
        p.think_budget_ratio = SamplingPreset::clamp_think_ratio(cfg.think_budget_ratio);
        p
    }

    /// Returns the Stage 4 structured post-chapter extraction / arc-summary sampling preset.
    pub fn sampling_for_stage4_extract(&self, context_limit: u32) -> SamplingPreset {
        let cfg = self.resolved_stage_configs().stage_4_drafting;
        let max_tok = Self::clamp_stage_max_tokens(cfg.max_tokens.min(2_048), context_limit);
        let mut p = SamplingPreset::extraction(max_tok);
        p.enable_thinking = cfg.enable_thinking;
        p.think_budget_ratio = SamplingPreset::clamp_think_ratio(cfg.think_budget_ratio);
        p
    }

    /// Returns the Stage 5 semantic overlap & repetition audit sampling preset.
    pub fn sampling_for_stage5_audit(&self, context_limit: u32) -> SamplingPreset {
        let cfg = self.resolved_stage_configs().stage_5_review;
        let max_tok = Self::clamp_stage_max_tokens(cfg.max_tokens.min(1_536), context_limit);
        let mut p = SamplingPreset::extraction(max_tok);
        p.temperature = cfg.temperature;
        p.top_p = cfg.top_p;
        p.enable_thinking = cfg.enable_thinking;
        p.think_budget_ratio = SamplingPreset::clamp_think_ratio(cfg.think_budget_ratio);
        p
    }

    /// Returns the Stage 5 minimal-invasive proofreading sampling preset.
    pub fn sampling_for_stage5_proofread(&self, context_limit: u32) -> SamplingPreset {
        let cfg = self.resolved_stage_configs().stage_5_review;
        let max_tok = Self::clamp_stage_max_tokens(cfg.max_tokens, context_limit);
        let mut p = SamplingPreset::proofread(max_tok);
        p.temperature = cfg.temperature;
        p.top_p = cfg.top_p;
        p.enable_thinking = cfg.enable_thinking;
        p.think_budget_ratio = SamplingPreset::clamp_think_ratio(cfg.think_budget_ratio);
        p
    }

    /// Computes how many beats a chapter with `target_chars` should be split into.
    pub fn recommended_beat_count(&self, target_chars: u32) -> u32 {
        let per_beat = self.target_chars_per_beat.max(1);
        target_chars.div_ceil(per_beat).max(3)
    }

    /// Validates profile internal bounds and parameter range independent of `context_limit`.
    pub fn validate_definition(&self) -> CoreResult<()> {
        if self.name.trim().is_empty() {
            return Err(CoreError::Validation(
                "model profile name cannot be empty".to_string(),
            ));
        }
        if !self.min_param_b.is_finite()
            || !self.max_param_b.is_finite()
            || self.min_param_b < 0.1
            || self.max_param_b < self.min_param_b
            || self.max_param_b > 2_000.0
        {
            return Err(CoreError::Validation(format!(
                "parameter size range ({}B ~ {}B) must satisfy 0.1 <= min <= max <= 2000",
                self.min_param_b, self.max_param_b
            )));
        }
        if self.safe_output_tokens < 256 {
            return Err(CoreError::Validation(
                "safe_output_tokens must be at least 256".to_string(),
            ));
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
        if self.summary_tier2_window == 0 || self.summary_tier2_window > 20 {
            return Err(CoreError::Validation(
                "summary_tier2_window must be between 1 and 20".to_string(),
            ));
        }
        self.resolved_stage_configs().validate()?;
        Ok(())
    }

    /// Validates profile bounds against the configured effective context limit.
    pub fn validate(&self, context_limit: u32) -> CoreResult<()> {
        self.validate_definition()?;
        if self.safe_output_tokens >= context_limit {
            return Err(CoreError::Validation(format!(
                "safe_output_tokens ({}) must be smaller than context_limit ({})",
                self.safe_output_tokens, context_limit
            )));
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

    #[test]
    fn deserializes_legacy_model_profile_without_stage_configs() {
        let legacy_json = r#"{
            "tier": "small",
            "safe_output_tokens": 1200,
            "target_chars_per_beat": 750,
            "treatment_batch_size": 3,
            "proofread_chunk_chars": 800,
            "rolling_tail_chars": 450,
            "summary_tier2_window": 3
        }"#;
        let parsed: ModelProfile = serde_json::from_str(legacy_json).unwrap();
        assert!(parsed.validate(8_192).is_ok());
        let stages = parsed.resolved_stage_configs();
        assert_eq!(stages.stage_4_drafting.max_tokens, 1_200);
        assert!(!stages.stage_4_drafting.enable_thinking);
    }

    #[test]
    fn stage_configs_control_per_stage_thinking_ratio_and_max_tokens() {
        let mut profile = ModelProfile::medium_gemma4_31b();
        let mut stages = profile.resolved_stage_configs();
        stages.stage_2_synopsis.enable_thinking = true;
        stages.stage_2_synopsis.think_budget_ratio = 0.70;
        stages.stage_2_synopsis.max_tokens = 3_000;
        stages.stage_4_drafting.enable_thinking = false;
        stages.stage_4_drafting.max_tokens = 1_900;
        profile.stage_configs = Some(stages);

        let s2 = profile.sampling_for_stage2(24_576);
        assert!(s2.enable_thinking);
        assert!((s2.think_budget_ratio - 0.70).abs() < 1e-6);
        assert_eq!(s2.max_tokens, 3_000);
        assert_eq!(s2.reasoning_effort_hint(), Some("high"));
        assert!(s2.max_reasoning_chars_ceiling() > 4_000);

        let s4 = profile.sampling_for_stage4_prose(24_576, false);
        assert!(!s4.enable_thinking);
        assert_eq!(s4.max_tokens, 1_900);
        assert_eq!(s4.reasoning_effort_hint(), Some("none"));
        assert_eq!(s4.max_reasoning_chars_ceiling(), 6_000);
    }
}
