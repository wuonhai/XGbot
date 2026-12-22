//! Directory listing tool (`ls`) with case-insensitive sorting, dotfiles, and `/` directory suffix.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use pi_agent::{AgentTool, AgentToolResult, AgentToolUpdateCallback};
use pi_ai::{AbortSignal, JsonValue};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::path_utils::{path_exists, read_candidates, PathCandidate};
use crate::truncate::{
    format_size, truncate_head, TruncationOptions, TruncationResult, DEFAULT_MAX_BYTES,
};

const DEFAULT_LIMIT: usize = 500;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LsToolDetails {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncation: Option<TruncationResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entry_limit_reached: Option<usize>,
}

#[async_trait]
pub trait LsOperations: Send + Sync {
    async fn exists(&self, absolute_path: &Path) -> Result<bool, std::io::Error>;
    async fn is_directory(&self, absolute_path: &Path) -> Result<bool, std::io::Error>;
    async fn readdir(&self, absolute_path: &Path) -> Result<Vec<String>, std::io::Error>;
}

struct DefaultLsOperations;

#[async_trait]
impl LsOperations for DefaultLsOperations {
    async fn exists(&self, absolute_path: &Path) -> Result<bool, std::io::Error> {
        Ok(path_exists(absolute_path).await)
    }

    async fn is_directory(&self, absolute_path: &Path) -> Result<bool, std::io::Error> {
        let meta = tokio::fs::metadata(absolute_path).await?;
        Ok(meta.is_dir())
    }

    async fn readdir(&self, absolute_path: &Path) -> Result<Vec<String>, std::io::Error> {
        let mut rd = tokio::fs::read_dir(absolute_path).await?;
        let mut names = Vec::new();
        while let Some(entry) = rd.next_entry().await? {
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
        Ok(names)
    }
}

#[derive(Default)]
pub struct LsToolOptions {
    pub operations: Option<Arc<dyn LsOperations>>,
}

async fn resolve_ls_dir(
    candidates: &[PathCandidate],
    ops: &dyn LsOperations,
    is_custom: bool,
    signal: &Option<AbortSignal>,
) -> Result<PathBuf, String> {
    let check_aborted = || -> Result<(), String> {
        if signal.as_ref().is_some_and(AbortSignal::is_aborted) {
            return Err("Operation aborted".to_string());
        }
        Ok(())
    };
    check_aborted()?;

    if candidates.len() == 1 {
        let written = &candidates[0];
        let exists = ops
            .exists(&written.absolute_path)
            .await
            .map_err(|e| format!("Could not check {}: {e}", written.absolute_path.display()))?;
        check_aborted()?;
        if !exists {
            return Err(format!("Path not found: {}", written.absolute_path.display()));
        }
        return Ok(written.absolute_path.clone());
    }

    for candidate in candidates {
        check_aborted()?;
        if !is_custom {
            match tokio::fs::symlink_metadata(&candidate.absolute_path).await {
                Ok(_) => {
                    check_aborted()?;
                    return Ok(candidate.absolute_path.clone());
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => {
                    return Err(format!(
                        "Could not check {}: {err}",
                        candidate.absolute_path.display()
                    ));
                }
            }
        } else {
            let exists = ops
                .exists(&candidate.absolute_path)
                .await
                .map_err(|e| format!("Could not check {}: {e}", candidate.absolute_path.display()))?;
            if exists {
                check_aborted()?;
                return Ok(candidate.absolute_path.clone());
            }
        }
    }

    Err(format!(
        "Path not found: {}",
        candidates[0].absolute_path.display()
    ))
}

pub struct LsTool {
    cwd: PathBuf,
    options: LsToolOptions,
    description: String,
}

impl LsTool {
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self::with_options(cwd, LsToolOptions::default())
    }

    pub fn with_options(cwd: impl Into<PathBuf>, options: LsToolOptions) -> Self {
        let description = format!(
            "List directory contents. Returns entries sorted alphabetically, with '/' suffix for directories. Includes dotfiles. Output is truncated to {DEFAULT_LIMIT} entries or {}KB (whichever is hit first).",
            DEFAULT_MAX_BYTES / 1024
        );
        Self {
            cwd: cwd.into(),
            options,
            description,
        }
    }
}

#[async_trait]
impl AgentTool for LsTool {
    fn execution_mode(&self) -> Option<pi_agent::ToolExecutionMode> {
        Some(pi_agent::ToolExecutionMode::Parallel)
    }

    fn replay(&self) -> Option<pi_agent::ToolReplayPolicy> {
        Some(pi_agent::ToolReplayPolicy::Safe)
    }

    fn name(&self) -> &str {
        "ls"
    }

    fn label(&self) -> &str {
        "ls"
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> JsonValue {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Directory to list (default: current directory)"
                },
                "limit": {
                    "type": "number",
                    "description": "Maximum number of entries to return (default: 500)"
                }
            }
        })
    }

    async fn execute(
        &self,
        _tool_call_id: String,
        params: JsonValue,
        signal: Option<AbortSignal>,
        _on_update: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String> {
        if signal.as_ref().is_some_and(AbortSignal::is_aborted) {
            return Err("Operation aborted".to_string());
        }

        let dir_arg = params
            .get("path")
            .and_then(JsonValue::as_str)
            .unwrap_or(".");
        let effective_limit = params
            .get("limit")
            .and_then(JsonValue::as_f64)
            .map(|l| (l.floor() as isize).max(1) as usize)
            .unwrap_or(DEFAULT_LIMIT);

        let default_ops = DefaultLsOperations;
        let ops: &dyn LsOperations = match &self.options.operations {
            Some(custom) => custom.as_ref(),
            None => &default_ops,
        };

        let candidates = read_candidates(dir_arg, &self.cwd);
        let dir_path = resolve_ls_dir(
            &candidates,
            ops,
            self.options.operations.is_some(),
            &signal,
        )
        .await?;

        if signal.as_ref().is_some_and(AbortSignal::is_aborted) {
            return Err("Operation aborted".to_string());
        }

        let is_dir = ops
            .is_directory(&dir_path)
            .await
            .map_err(|e| format!("Could not stat {}: {e}", dir_path.display()))?;
        if !is_dir {
            return Err(format!("Not a directory: {}", dir_path.display()));
        }

        let mut entries = ops
            .readdir(&dir_path)
            .await
            .map_err(|e| format!("Cannot read directory: {e}"))?;

        entries.sort_by(|a, b| {
            a.to_lowercase()
                .cmp(&b.to_lowercase())
                .then_with(|| a.cmp(b))
        });

        let mut results: Vec<String> = Vec::new();
        let mut entry_limit_reached = false;
        for entry in entries {
            if signal.as_ref().is_some_and(AbortSignal::is_aborted) {
                return Err("Operation aborted".to_string());
            }
            if results.len() >= effective_limit {
                entry_limit_reached = true;
                break;
            }
            let full = dir_path.join(&entry);
            match ops.is_directory(&full).await {
                Ok(true) => results.push(format!("{entry}/")),
                Ok(false) => results.push(entry),
                Err(_) => continue,
            }
        }

        if results.is_empty() {
            return Ok(AgentToolResult::text("(empty directory)"));
        }

        let raw_output = results.join("\n");
        let truncation = truncate_head(
            &raw_output,
            TruncationOptions {
                max_lines: Some(usize::MAX),
                max_bytes: Some(DEFAULT_MAX_BYTES),
            },
        );
        let mut output = truncation.content.clone();
        let mut details = LsToolDetails {
            truncation: None,
            entry_limit_reached: None,
        };
        let mut notices: Vec<String> = Vec::new();
        if entry_limit_reached {
            notices.push(format!(
                "{effective_limit} entries limit reached. Use limit={} for more",
                effective_limit * 2
            ));
            details.entry_limit_reached = Some(effective_limit);
        }
        if truncation.truncated {
            notices.push(format!("{} limit reached", format_size(DEFAULT_MAX_BYTES)));
            details.truncation = Some(truncation);
        }
        if !notices.is_empty() {
            output.push_str(&format!("\n\n[{}]", notices.join(". ")));
        }

        let details_val = if details.truncation.is_some() || details.entry_limit_reached.is_some() {
            serde_json::to_value(details).unwrap_or_else(|_| json!({}))
        } else {
            json!({})
        };

        Ok(AgentToolResult::text(output).with_details(details_val))
    }
}

pub fn create_ls_tool(cwd: impl Into<PathBuf>) -> Arc<dyn AgentTool> {
    Arc::new(LsTool::new(cwd))
}
