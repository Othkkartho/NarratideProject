//! Structured error types for the Narratide core engine.

use thiserror::Error;

/// Unified result alias used across `narratide-core`.
pub type CoreResult<T> = Result<T, CoreError>;

/// Domain and infrastructure errors returned by `narratide-core`.
#[derive(Debug, Error)]
pub enum CoreError {
    /// SQLx database query or connection error.
    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),

    /// SQLite schema migration error.
    #[error("migration error: {0}")]
    Migration(#[from] sqlx::migrate::MigrateError),

    /// Filesystem I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// JSON serialization or deserialization error.
    #[error("JSON serialization error: {0}")]
    Serialization(#[from] serde_json::Error),

    /// TOML serialization error.
    #[error("TOML serialization error: {0}")]
    TomlSerialize(#[from] toml::ser::Error),

    /// TOML deserialization error.
    #[error("TOML deserialization error: {0}")]
    TomlDeserialize(#[from] toml::de::Error),

    /// Input or configuration constraint violation.
    #[error("validation error: {0}")]
    Validation(String),

    /// Requested entity or file was not found.
    #[error("not found: {0}")]
    NotFound(String),

    /// Operation is invalid in the current pipeline or entity state.
    #[error("invalid state: {0}")]
    InvalidState(String),

    /// HTTP client or transport error while calling an external LLM server.
    #[error("HTTP request error: {0}")]
    Http(#[from] reqwest::Error),

    /// Non-success HTTP response returned by an external LLM API.
    #[error("LLM API error (HTTP {status}): {body}")]
    LlmApi { status: u16, body: String },

    /// Malformed or unexpected SSE/NDJSON stream payload from an LLM server.
    #[error("LLM stream error: {0}")]
    LlmStream(String),

    /// Structured JSON output failed schema/deserialization validation after retries.
    #[error("structured JSON parse failed after {attempts} attempts: {last_error}")]
    StructuredParseFailed {
        attempts: u32,
        last_error: String,
        raw_output: String,
    },

    /// Operation was cancelled before completion.
    #[error("operation cancelled: {0}")]
    Cancelled(String),

    /// Prompt template rendering error.
    #[error("prompt template error: {0}")]
    Template(#[from] minijinja::Error),

    /// YAML serialization or deserialization error.
    #[error("YAML error: {0}")]
    Yaml(#[from] serde_yaml::Error),
}
