//! Pure-Rust native ripgrep-powered content search tool (`grep`).
//!
//! Uses ripgrep's official Rust crates (`ignore`, `grep-regex`, `grep-searcher`, `grep-matcher`,
//! `globset`) directly in-process — zero external `rg` binary required.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use globset::{GlobBuilder, GlobMatcher};
use grep_matcher::Matcher;
use grep_regex::RegexMatcherBuilder;
use grep_searcher::{BinaryDetection, Searcher, SearcherBuilder, Sink, SinkContext, SinkMatch};
use ignore::WalkBuilder;
use pi_agent::{AgentTool, AgentToolResult, AgentToolUpdateCallback};
use pi_ai::{AbortSignal, JsonValue};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::path_utils::{read_candidates, PathCandidate};
use crate::truncate::{
    format_size, truncate_head, truncate_line, TruncationOptions, TruncationResult,
    DEFAULT_MAX_BYTES, GREP_MAX_LINE_LENGTH,
};

const DEFAULT_LIMIT: usize = 100;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GrepToolDetails {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncation: Option<TruncationResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub match_limit_reached: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lines_truncated: Option<bool>,
}

#[async_trait]
pub trait GrepOperations: Send + Sync {
    async fn is_directory(&self, absolute_path: &Path) -> Result<bool, std::io::Error>;
}

struct DefaultGrepOperations;

#[async_trait]
impl GrepOperations for DefaultGrepOperations {
    async fn is_directory(&self, absolute_path: &Path) -> Result<bool, std::io::Error> {
        let meta = tokio::fs::metadata(absolute_path).await?;
        Ok(meta.is_dir())
    }
}

#[derive(Default)]
pub struct GrepToolOptions {
    pub operations: Option<Arc<dyn GrepOperations>>,
}

struct GlobFilter {
    negated: bool,
    match_basename_only: bool,
    matcher: GlobMatcher,
}

impl GlobFilter {
    fn compile(raw: &str) -> Result<Self, String> {
        let mut s = raw.replace('\\', "/");
        let negated = if let Some(rest) = s.strip_prefix('!') {
            s = rest.to_string();
            true
        } else {
            false
        };
        while let Some(rest) = s.strip_prefix("./") {
            s = rest.to_string();
        }
        let match_basename_only = !s.contains('/');
        let glob = GlobBuilder::new(&s)
            .literal_separator(true)
            .build()
            .map_err(|e| format!("Invalid glob pattern `{raw}`: {e}"))?;
        Ok(Self {
            negated,
            match_basename_only,
            matcher: glob.compile_matcher(),
        })
    }

    fn matches(&self, rel_posix: &str) -> bool {
        let matched = if self.match_basename_only {
            let base = rel_posix.rsplit('/').next().unwrap_or(rel_posix);
            self.matcher.is_match(base)
        } else {
            self.matcher.is_match(rel_posix)
        };
        if self.negated {
            !matched
        } else {
            matched
        }
    }
}

struct GrepCollector {
    effective_limit: usize,
    context: usize,
    match_count: usize,
    match_limit_reached: bool,
    lines_truncated: bool,
    output_lines: Vec<String>,
    output_bytes: usize,
    output_line_count: usize,
    limit_hit: bool,
    trailing_context_end: u64,
    last_file: Option<String>,
    done: bool,
}

impl GrepCollector {
    fn new(effective_limit: usize, context: usize) -> Self {
        Self {
            effective_limit,
            context,
            match_count: 0,
            match_limit_reached: false,
            lines_truncated: false,
            output_lines: Vec::new(),
            output_bytes: 0,
            output_line_count: 0,
            limit_hit: false,
            trailing_context_end: 0,
            last_file: None,
            done: false,
        }
    }

    fn push_line(&mut self, rel_path: &str, line_number: u64, raw_line: &str, is_match: bool) {
        self.last_file = Some(rel_path.to_string());
        let sanitized = raw_line
            .strip_suffix('\n')
            .unwrap_or(raw_line)
            .strip_suffix('\r')
            .unwrap_or_else(|| raw_line.strip_suffix('\n').unwrap_or(raw_line));
        let truncated = truncate_line(sanitized, GREP_MAX_LINE_LENGTH);
        if truncated.was_truncated {
            self.lines_truncated = true;
        }
        let line = if is_match {
            format!("{rel_path}:{line_number}: {}", truncated.text)
        } else {
            format!("{rel_path}-{line_number}- {}", truncated.text)
        };
        if self.output_bytes.saturating_sub(1) <= DEFAULT_MAX_BYTES {
            self.output_lines.push(line.clone());
        }
        self.output_bytes += line.len() + 1;
        self.output_line_count += 1;
    }

    fn on_line(&mut self, rel_path: &str, line_number: u64, text: &str, is_match: bool) -> bool {
        if self.done {
            return false;
        }
        if !self.limit_hit {
            self.push_line(rel_path, line_number, text, is_match);
            if !is_match {
                return true;
            }
            self.match_count += 1;
            if self.match_count >= self.effective_limit {
                self.limit_hit = true;
                self.trailing_context_end = line_number.saturating_add(self.context as u64);
            }
            return true;
        }

        let in_window = self.last_file.as_deref() == Some(rel_path)
            && line_number <= self.trailing_context_end;
        if in_window {
            // A match inside the last allowed match's trailing context is shown as context.
            self.push_line(rel_path, line_number, text, false);
        }
        if is_match {
            self.match_limit_reached = true;
        }
        if self.match_limit_reached && !(in_window && line_number < self.trailing_context_end) {
            self.done = true;
            return false;
        }
        true
    }
}

struct FileSink<'a> {
    rel_path: &'a str,
    collector: &'a mut GrepCollector,
    signal: &'a Option<AbortSignal>,
    aborted: &'a mut bool,
}

impl Sink for FileSink<'_> {
    type Error = io::Error;

    fn matched(&mut self, _searcher: &Searcher, mat: &SinkMatch<'_>) -> Result<bool, io::Error> {
        if self.signal.as_ref().is_some_and(AbortSignal::is_aborted) {
            *self.aborted = true;
            return Ok(false);
        }
        let line_number = mat.line_number().unwrap_or(1);
        let text = String::from_utf8_lossy(mat.bytes());
        Ok(self.collector.on_line(self.rel_path, line_number, &text, true))
    }

    fn context(
        &mut self,
        _searcher: &Searcher,
        ctx: &SinkContext<'_>,
    ) -> Result<bool, io::Error> {
        if self.signal.as_ref().is_some_and(AbortSignal::is_aborted) {
            *self.aborted = true;
            return Ok(false);
        }
        let line_number = ctx.line_number().unwrap_or(1);
        let text = String::from_utf8_lossy(ctx.bytes());
        Ok(self.collector.on_line(self.rel_path, line_number, &text, false))
    }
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

fn search_one_file<M: Matcher>(
    searcher: &mut Searcher,
    matcher: &M,
    abs_path: &Path,
    rel_path: &str,
    collector: &mut GrepCollector,
    signal: &Option<AbortSignal>,
    aborted: &mut bool,
) {
    let mut sink = FileSink {
        rel_path,
        collector,
        signal,
        aborted,
    };
    let _ = searcher.search_path(matcher, abs_path, &mut sink);
}

fn format_relative_posix(file_path: &Path, search_root: &Path, is_dir: bool) -> String {
    if is_dir {
        if let Ok(rel) = file_path.strip_prefix(search_root) {
            let s = rel.to_string_lossy().replace('\\', "/");
            if !s.is_empty() {
                return s;
            }
        }
    }
    file_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| file_path.to_string_lossy().replace('\\', "/"))
}

async fn resolve_search_target(
    candidates: &[PathCandidate],
    ops: &dyn GrepOperations,
    is_custom: bool,
    signal: &Option<AbortSignal>,
) -> Result<(PathBuf, bool), String> {
    let check_aborted = || -> Result<(), String> {
        if signal.as_ref().is_some_and(AbortSignal::is_aborted) {
            return Err("Operation aborted".to_string());
        }
        Ok(())
    };
    check_aborted()?;

    if candidates.len() == 1 {
        let written = &candidates[0];
        let is_dir = ops
            .is_directory(&written.absolute_path)
            .await
            .map_err(|e| {
                if e.kind() == io::ErrorKind::NotFound {
                    format!("Path not found: {}", written.absolute_path.display())
                } else {
                    format!("Could not check {}: {e}", written.absolute_path.display())
                }
            })?;
        check_aborted()?;
        return Ok((written.absolute_path.clone(), is_dir));
    }

    for candidate in candidates {
        check_aborted()?;
        if !is_custom {
            match tokio::fs::symlink_metadata(&candidate.absolute_path).await {
                Ok(_) => {
                    let is_dir = ops
                        .is_directory(&candidate.absolute_path)
                        .await
                        .map_err(|e| {
                            if e.kind() == io::ErrorKind::NotFound {
                                format!("Path not found: {}", candidate.absolute_path.display())
                            } else {
                                format!(
                                    "Could not check {}: {e}",
                                    candidate.absolute_path.display()
                                )
                            }
                        })?;
                    check_aborted()?;
                    return Ok((candidate.absolute_path.clone(), is_dir));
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
            match ops.is_directory(&candidate.absolute_path).await {
                Ok(is_dir) => {
                    check_aborted()?;
                    return Ok((candidate.absolute_path.clone(), is_dir));
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => {
                    return Err(format!(
                        "Could not check {}: {err}",
                        candidate.absolute_path.display()
                    ));
                }
            }
        }
    }

    Err(format!(
        "Path not found: {}",
        candidates[0].absolute_path.display()
    ))
}

pub struct GrepTool {
    cwd: PathBuf,
    options: GrepToolOptions,
    description: String,
}

impl GrepTool {
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self::with_options(cwd, GrepToolOptions::default())
    }

    pub fn with_options(cwd: impl Into<PathBuf>, options: GrepToolOptions) -> Self {
        let description = format!(
            "Search file contents for a pattern. Returns matching lines with file paths and line numbers. Respects .gitignore. Output is truncated to {DEFAULT_LIMIT} matches or {}KB (whichever is hit first). Long lines are truncated to {GREP_MAX_LINE_LENGTH} chars.",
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
impl AgentTool for GrepTool {
    fn execution_mode(&self) -> Option<pi_agent::ToolExecutionMode> {
        Some(pi_agent::ToolExecutionMode::Parallel)
    }

    fn replay(&self) -> Option<pi_agent::ToolReplayPolicy> {
        Some(pi_agent::ToolReplayPolicy::Safe)
    }

    fn name(&self) -> &str {
        "grep"
    }

    fn label(&self) -> &str {
        "grep"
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
                    "description": "Search pattern (regex or literal string)"
                },
                "path": {
                    "type": "string",
                    "description": "Directory or file to search (default: current directory)"
                },
                "glob": {
                    "type": "string",
                    "description": "Filter files by glob pattern relative to path, e.g. 'src/**/*.ts'. Without '/', e.g. '*.ts', it matches file names at any depth"
                },
                "ignoreCase": {
                    "type": "boolean",
                    "description": "Case-insensitive search (default: false)"
                },
                "literal": {
                    "type": "boolean",
                    "description": "Treat pattern as literal string instead of regex (default: false)"
                },
                "context": {
                    "type": "number",
                    "description": "Number of lines to show before and after each match (default: 0)"
                },
                "limit": {
                    "type": "number",
                    "description": "Maximum number of matches to return (default: 100)"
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
        let glob_pattern = params
            .get("glob")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let ignore_case = params
            .get("ignoreCase")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        let literal = params
            .get("literal")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        let context = params
            .get("context")
            .and_then(JsonValue::as_f64)
            .map(|c| {
                if c > 0.0 && c.is_finite() {
                    (c.floor() as u64).min(1_000_000) as usize
                } else {
                    0
                }
            })
            .unwrap_or(0);
        let effective_limit = params
            .get("limit")
            .and_then(JsonValue::as_f64)
            .map(|l| (l.floor() as isize).max(1) as usize)
            .unwrap_or(DEFAULT_LIMIT);

        let default_ops = DefaultGrepOperations;
        let ops: &dyn GrepOperations = match &self.options.operations {
            Some(custom) => custom.as_ref(),
            None => &default_ops,
        };

        let candidates = read_candidates(search_dir, &self.cwd);
        let (search_path, is_dir) = resolve_search_target(
            &candidates,
            ops,
            self.options.operations.is_some(),
            &signal,
        )
        .await?;

        if signal.as_ref().is_some_and(AbortSignal::is_aborted) {
            return Err("Operation aborted".to_string());
        }

        let glob_filter = match glob_pattern {
            Some(ref g) => Some(GlobFilter::compile(g)?),
            None => None,
        };

        let matcher = RegexMatcherBuilder::new()
            .case_insensitive(ignore_case)
            .fixed_strings(literal)
            .build(&pattern)
            .map_err(|e| format!("Invalid search pattern: {e}"))?;

        let signal_clone = signal.clone();
        let collector_result = tokio::task::spawn_blocking(move || -> Result<GrepCollector, String> {
            let mut collector = GrepCollector::new(effective_limit, context);
            let mut aborted = false;

            let mut searcher = SearcherBuilder::new()
                .binary_detection(BinaryDetection::quit(b'\x00'))
                .bom_sniffing(true)
                .line_number(true)
                .before_context(context)
                .after_context(context)
                .build();

            if !is_dir {
                let rel = format_relative_posix(&search_path, &search_path, false);
                search_one_file(
                    &mut searcher,
                    &matcher,
                    &search_path,
                    &rel,
                    &mut collector,
                    &signal_clone,
                    &mut aborted,
                );
            } else {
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
                        // Never descend into `.git` directory
                        !(entry.file_type().is_some_and(|ft| ft.is_dir())
                            && entry.file_name() == ".git")
                    });

                for entry_res in builder.build() {
                    if signal_clone.as_ref().is_some_and(AbortSignal::is_aborted) {
                        aborted = true;
                        break;
                    }
                    if collector.done {
                        break;
                    }
                    let Ok(entry) = entry_res else {
                        continue;
                    };
                    if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                        continue;
                    }
                    let abs = entry.path();
                    let rel = format_relative_posix(abs, &search_path, true);
                    if let Some(ref filter) = glob_filter {
                        if !filter.matches(&rel) {
                            continue;
                        }
                    }
                    search_one_file(
                        &mut searcher,
                        &matcher,
                        abs,
                        &rel,
                        &mut collector,
                        &signal_clone,
                        &mut aborted,
                    );
                    if aborted || collector.done {
                        break;
                    }
                }
            }

            if aborted || signal_clone.as_ref().is_some_and(AbortSignal::is_aborted) {
                return Err("Operation aborted".to_string());
            }
            Ok(collector)
        })
        .await
        .map_err(|e| format!("grep worker panicked: {e}"))??;

        if collector_result.match_count == 0 {
            return Ok(AgentToolResult::text("No matches found"));
        }

        let raw_output = collector_result.output_lines.join("\n");
        let mut truncation = truncate_head(
            &raw_output,
            TruncationOptions {
                max_lines: Some(usize::MAX),
                max_bytes: Some(DEFAULT_MAX_BYTES),
            },
        );
        truncation.total_lines = collector_result.output_line_count;
        truncation.total_bytes = collector_result.output_bytes.saturating_sub(1);

        let mut output = truncation.content.clone();
        let mut details = GrepToolDetails {
            truncation: None,
            match_limit_reached: None,
            lines_truncated: None,
        };
        let mut notices: Vec<String> = Vec::new();

        if collector_result.match_limit_reached {
            notices.push(format!(
                "{effective_limit} matches limit reached. Use limit={} for more, or refine pattern",
                effective_limit * 2
            ));
            details.match_limit_reached = Some(effective_limit);
        }
        if truncation.truncated {
            notices.push(format!("{} limit reached", format_size(DEFAULT_MAX_BYTES)));
            details.truncation = Some(truncation);
        }
        if collector_result.lines_truncated {
            notices.push(format!(
                "Some lines truncated to {GREP_MAX_LINE_LENGTH} chars. Use read tool to see full lines"
            ));
            details.lines_truncated = Some(true);
        }
        if !notices.is_empty() {
            output.push_str(&format!("\n\n[{}]", notices.join(". ")));
        }

        let details_val = if details.truncation.is_some()
            || details.match_limit_reached.is_some()
            || details.lines_truncated.is_some()
        {
            serde_json::to_value(details).unwrap_or_else(|_| json!({}))
        } else {
            json!({})
        };

        Ok(AgentToolResult::text(output).with_details(details_val))
    }
}

pub fn create_grep_tool(cwd: impl Into<PathBuf>) -> Arc<dyn AgentTool> {
    Arc::new(GrepTool::new(cwd))
}
