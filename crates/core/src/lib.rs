//! Narratide core engine library.
//!
//! Provides UI-agnostic data persistence, configuration validation,
//! pipeline event streaming, and workspace file storage for long-form
//! Korean novel generation with local LLMs.

pub mod config;
pub mod db;
pub mod error;
pub mod events;
pub mod explorer;
pub mod export;
pub mod genre;
pub mod llm;
pub mod logging;
pub mod memory;
pub mod pipeline;
pub mod profile_catalog;
pub mod prompt;
pub mod settings;
pub mod storage;
pub mod updater;
