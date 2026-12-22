//! Pure-Rust native glob file-finder tool (`find`) respecting `.gitignore`.
//!
//! Uses `ignore::WalkBuilder` + `globset` directly in-process — zero external `fd` binary required.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use globset::GlobBuilder;
use ignore::WalkBuilder;
use pi_agent::{AgentTool, AgentToolResult, AgentToolUpdateCallback};
use pi_ai::{AbortSignal, JsonValue};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::path_utils::{path_exists, read_candidates, PathCandidate};
use crate::truncate::{
    format_size, truncate_head, TruncationOptions, TruncationResult, DEFAULT_MAX_BYTES,
};

const DEFAULT_LIMIT: usize = 1000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FindToolDetails {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncation: Option<TruncationResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result_limit_reached: Option<usize>,
}

#[async_trait]
pub trait FindOperations: Send + Sync {
    async fn exists(&self, absolute_path: &Path) -> Result<bool, std::io::Error>;
    async fn glob(
        &self,
        pattern: &str,
        search_path: &Path,
        limit: usize,
    ) -> Result<Vec<String>, String>;
}

#[derive(Default)]
pub struct FindToolOptions {
    pub operations: Option<Arc<dyn FindOperations>>,
}

/// Relativize a find result against `search_path` and normalize path separators to `/`,
/// preserving a trailing `/` directory indicator if present.
pub fn relativize_find_result_path(result_path: &str, search_path: &Path) -> String {
    let had_trailing_sep = result_path.ends_with('/') || result_path.ends_with('\\');
    let raw = Path::new(result_path);
    let rel = if raw.is_absolute() {
        raw.strip_prefix(search_path).unwrap_or(raw)
    } else {
        raw
    };
    let mut posix = rel.to_string_lossy().replace('\\', "/");
    if had_trailing_sep && !posix.ends_with('/') {
        posix.push('/');
    }
    posix
}

fn has_git_ancestor(dir: &Path) -> bool {
    let mut cur = dir;
    loop {
        if cur.join(".git").exists() {
            return true;
        }
        match cur.parent() {
            Some(parent) if parent != cur => cur = parent,
            _ => return false,
        }
    }
}

async fn resolve_find_dir(
    candidates: &[PathCandidate],
    custom_ops: Option<&Arc<dyn FindOperations>>,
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
        let exists = match custom_ops {
            Some(ops) => ops
                .exists(&written.absolute_path)
                .await
                .map_err(|e| format!("Could not check {}: {e}", written.absolute_path.display()))?,
            None => path_exists(&written.absolute_path).await,
        };
        check_aborted()?;
        if !exists {
            return Err(format!("Path not found: {}", written.absolute_path.display()));
        }
        return Ok(written.absolute_path.clone());
    }

    for candidate in candidates {
        check_aborted()?;
        match custom_ops {
            Some(ops) => {
                let exists = ops
                    .exists(&candidate.absolute_path)
                    .await
                    .map_err(|e| format!("Could not check {}: {e}", candidate.absolute_path.display()))?;
                if exists {
                    check_aborted()?;
                    return Ok(candidate.absolute_path.clone());
                }
            }
            None => match tokio::fs::symlink_metadata(&candidate.absolute_path).await {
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
            },
        }
    }

    Err(format!(
        "Path not found: {}",
        candidates[0].absolute_path.display()
    ))
}

pub struct FindTool {
    cwd: PathBuf,
    options: FindToolOptions,
    description: String,
}

impl FindTool {
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self::with_options(cwd, FindToolOptions::default())
    }

    pub fn with_options(cwd: impl Into<PathBuf>, options: FindToolOptions) -> Self {
        let description = format!(
            "Search for files by glob pattern. Returns matching file paths relative to the search directory. Respects .gitignore. Output is truncated to {DEFAULT_LIMIT} results or {}KB (whichever is hit first).",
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
impl AgentTool for FindTool {
    fn execution_mode(&self) -> Option<pi_agent::ToolExecutionMode> {
        Some(pi_agent::ToolExecutionMode::Parallel)
    }

    fn replay(&self) -> Option<pi_agent::ToolReplayPolicy> {
        Some(pi_agent::ToolReplayPolicy::Safe)
    }

    fn name(&self) -> &str {
        "find"
    }

    fn label(&self) -> &str {
        "find"
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> JsonValue {
        json!({
            "type": "object",
            "properties": {
                "pattern": {
                    "type": "string",
                    "description": "Glob pattern relative to the search directory, e.g. 'src/**/*.ts'. Without '/', e.g. '*.ts', it matches file names at any depth"
                },
                "path": {
                    "type": "string",
                    "description": "Directory to search in (default: current directory)"
                },
                "limit": {
                    "type": "number",
                    "description": "Maximum number of results (default: 1000)"
                }
            },
            "required": ["pattern"]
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

        let pattern = params
            .get("pattern")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| "Missing required string parameter `pattern`".to_string())?
            .to_string();
        let search_dir = params
            .get("path")
            .and_then(JsonValue::as_str)
            .unwrap_or(".");
        let effective_limit = params
            .get("limit")
            .and_then(JsonValue::as_f64)
            .map(|l| (l.floor() as isize).max(1) as usize)
            .unwrap_or(DEFAULT_LIMIT);

        let candidates = read_candidates(search_dir, &self.cwd);
        let search_path =
            resolve_find_dir(&candidates, self.options.operations.as_ref(), &signal).await?;

        if signal.as_ref().is_some_and(AbortSignal::is_aborted) {
            return Err("Operation aborted".to_string());
        }

        if let Some(ref custom_ops) = self.options.operations {
            let results = custom_ops
                .glob(&pattern, &search_path, effective_limit + 1)
                .await?;
            if signal.as_ref().is_some_and(AbortSignal::is_aborted) {
                return Err("Operation aborted".to_string());
            }
            if results.is_empty() {
                return Ok(AgentToolResult::text("No files found matching pattern"));
            }
            let result_limit_reached = results.len() > effective_limit;
            let relativized: Vec<String> = results
                .into_iter()
                .take(effective_limit)
                .map(|p| relativize_find_result_path(&p, &search_path))
                .collect();
            let raw_output = relativized.join("\n");
            let truncation = truncate_head(
                &raw_output,
                TruncationOptions {
                    max_lines: Some(usize::MAX),
                    max_bytes: Some(DEFAULT_MAX_BYTES),
                },
            );
            return Ok(format_find_result(
                truncation,
                result_limit_reached,
                effective_limit,
                false,
            ));
        }

        // Normalize pattern: Windows `\` -> `/`, strip leading `./`
        let mut effective_pattern = if cfg!(windows) {
            pattern.replace('\\', "/")
        } else {
            pattern.clone()
        };
        while let Some(rest) = effective_pattern.strip_prefix("./") {
            effective_pattern = rest.to_string();
        }
        let is_path_pattern = effective_pattern.contains('/');
        let ignore_case = effective_pattern == effective_pattern.to_lowercase();
        let glob_pattern = if effective_pattern.ends_with("/**") {
            format!("{effective_pattern}/*")
        } else {
            effective_pattern.clone()
        };

        let matcher = GlobBuilder::new(&glob_pattern)
            .case_insensitive(ignore_case)
            .literal_separator(is_path_pattern)
            .build()
            .map_err(|e| format!("Error parsing glob `{pattern}`: {e}"))?
            .compile_matcher();

        let signal_clone = signal.clone();
        let (stored_results, result_count, output_bytes, result_limit_reached) =
            tokio::task::spawn_blocking(
                move || -> Result<(Vec<String>, usize, usize, bool), String> {
                    let inside_git = has_git_ancestor(&search_path);
                    let mut builder = WalkBuilder::new(&search_path);
                    builder
                        .hidden(false)
                        .git_ignore(true)
                        .git_global(true)
                        .git_exclude(true)
                        .require_git(inside_git)
                        .ignore(true)
                        .filter_entry(|entry| {
                            !(entry.file_type().is_some_and(|ft| ft.is_dir())
                                && entry.file_name() == ".git")
                        });

                    let mut stored: Vec<String> = Vec::new();
                    let mut count = 0usize;
                    let mut bytes = 0usize;
                    let mut limit_reached = false;

                    for entry_res in builder.build() {
                        if signal_clone.as_ref().is_some_and(AbortSignal::is_aborted) {
                            return Err("Operation aborted".to_string());
                        }
                        let Ok(entry) = entry_res else {
                            continue;
                        };
                        if entry.depth() == 0 {
                            continue;
                        }
                        let abs = entry.path();
                        let Ok(rel) = abs.strip_prefix(&search_path) else {
                            continue;
                        };
                        let rel_posix = rel.to_string_lossy().replace('\\', "/");
                        if rel_posix.is_empty() {
                            continue;
                        }
                        let is_dir = entry.file_type().is_some_and(|ft| ft.is_dir());

                        let matched = if is_path_pattern {
                            matcher.is_match(&rel_posix)
                        } else {
                            let base = entry.file_name().to_string_lossy();
                            matcher.is_match(base.as_ref())
                        };
                        if !matched {
                            continue;
                        }

                        if count == effective_limit {
                            limit_reached = true;
                            break;
                        }

                        let display = if is_dir {
                            format!("{rel_posix}/")
                        } else {
                            rel_posix
                        };
                        count += 1;
                        if bytes.saturating_sub(1) <= DEFAULT_MAX_BYTES {
                            stored.push(display.clone());
                        }
                        bytes += display.len() + 1;
                    }

                    Ok((stored, count, bytes, limit_reached))
                },
            )
            .await
            .map_err(|e| format!("find worker panicked: {e}"))??;

        if result_count == 0 {
            return Ok(AgentToolResult::text("No files found matching pattern"));
        }

        let mut truncation = truncate_head(
            &stored_results.join("\n"),
            TruncationOptions {
                max_lines: Some(usize::MAX),
                max_bytes: Some(DEFAULT_MAX_BYTES),
            },
        );
        truncation.total_lines = result_count;
        truncation.total_bytes = output_bytes.saturating_sub(1);

        Ok(format_find_result(
            truncation,
            result_limit_reached,
            effective_limit,
            true,
        ))
    }
}

fn format_find_result(
    truncation: TruncationResult,
    result_limit_reached: bool,
    effective_limit: usize,
    include_hint: bool,
) -> AgentToolResult {
    let mut output = truncation.content.clone();
    let mut details = FindToolDetails {
        truncation: None,
        result_limit_reached: None,
    };
    let mut notices: Vec<String> = Vec::new();
    if result_limit_reached {
        if include_hint {
            notices.push(format!(
                "{effective_limit} results limit reached. Use limit={} for more, or refine pattern",
                effective_limit * 2
            ));
        } else {
            notices.push(format!("{effective_limit} results limit reached"));
        }
        details.result_limit_reached = Some(effective_limit);
    }
    if truncation.truncated {
        notices.push(format!("{} limit reached", format_size(DEFAULT_MAX_BYTES)));
        details.truncation = Some(truncation);
    }
    if !notices.is_empty() {
        output.push_str(&format!("\n\n[{}]", notices.join(". ")));
    }
    let details_val = if details.truncation.is_some() || details.result_limit_reached.is_some() {
        serde_json::to_value(details).unwrap_or_else(|_| json!({}))
    } else {
        json!({})
    };
    AgentToolResult::text(output).with_details(details_val)
}

pub fn create_find_tool(cwd: impl Into<PathBuf>) -> Arc<dyn AgentTool> {
    Arc::new(FindTool::new(cwd))
}
