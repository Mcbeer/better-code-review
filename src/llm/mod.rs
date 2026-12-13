//! Pass 3: opt-in LLM behavioral summary of the report.
//!
//! Off unless a provider is configured. The prompt is built only from the
//! Pass 1 + Pass 2 report and, with a repository, unchanged checkout code
//! around hunks; the answer is strict JSON that is validated and
//! grounded in the report's file paths.

pub mod config;
mod context;
mod http;
pub mod prompt;
pub mod providers;
pub mod summary;

use std::fmt;
use std::path::Path;

use crate::score::Report;
use config::LlmConfig;
use providers::{HttpProvider, LlmProvider};
pub use summary::{LlmChange, LlmSummary};

/// An LLM failure. Messages never hold credentials.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LlmError {
    message: String,
}

impl LlmError {
    fn config(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    fn http(message: impl Into<String>) -> Self {
        Self::config(message)
    }

    fn response(message: impl Into<String>) -> Self {
        Self::config(message)
    }
}

impl fmt::Display for LlmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for LlmError {}

/// Summarize the report with the configured provider over HTTP. With
/// `repo`, the prompt also holds unchanged code around hunks.
pub fn summarize(
    report: &Report,
    config: &LlmConfig,
    repo: Option<&Path>,
) -> Result<LlmSummary, LlmError> {
    summarize_with(&HttpProvider::new(config), report, config, repo)
}

/// Summarize the report with any provider.
pub fn summarize_with(
    provider: &dyn LlmProvider,
    report: &Report,
    config: &LlmConfig,
    repo: Option<&Path>,
) -> Result<LlmSummary, LlmError> {
    let user = prompt::user_prompt(report, repo);
    let text = provider.complete(prompt::SYSTEM_PROMPT, &user)?;
    let files: Vec<summary::KnownFile<'_>> = report
        .files
        .iter()
        .map(|f| summary::KnownFile {
            path: f.path.as_str(),
            ranges: f.hunks.iter().map(|h| h.new_range()).collect(),
        })
        .collect();
    let answer = summary::parse_answer(&text, &files)?;
    Ok(LlmSummary {
        provider: config.provider.as_str().to_string(),
        model: config.model.clone(),
        overview: answer.overview,
        changes: answer.changes,
        review_focus: answer.review_focus,
    })
}

#[cfg(test)]
mod tests;
