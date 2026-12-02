//! Narratide core engine library.
//!
//! Provides UI-agnostic data persistence, configuration validation,
//! pipeline event streaming, and workspace file storage for long-form
//! Korean novel generation with local LLMs.

pub mod config;
pub mod db;
pub mod error;
pub mod events;
pub mod export;
pub mod llm;
pub mod memory;
pub mod pipeline;
pub mod prompt;
pub mod storage;
