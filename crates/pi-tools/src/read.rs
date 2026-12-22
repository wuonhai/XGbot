//! File reading tool (`read`) with offset/limit pagination, head truncation, and magic-byte image detection.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use base64::Engine;
use pi_agent::{AgentTool, AgentToolResult, AgentToolUpdateCallback};
use pi_ai::{AbortSignal, ImageContent, JsonValue, TextContent, UserContentBlock};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::path_utils::{read_candidates, PathCandidate};
use crate::truncate::{
    format_size, truncate_head, TruncatedBy, TruncationOptions, TruncationResult,
    DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadToolDetails {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncation: Option<TruncationResult>,
}

#[async_trait]
pub trait ReadOperations: Send + Sync {
    async fn access(&self, absolute_path: &Path) -> Result<(), std::io::Error>;
    async fn read_file(&self, absolute_path: &Path) -> Result<Vec<u8>, std::io::Error>;
}

#[derive(Default)]
pub struct ReadToolOptions {
    pub operations: Option<Arc<dyn ReadOperations>>,
}

struct DefaultReadOperations;

#[async_trait]
impl ReadOperations for DefaultReadOperations {
    async fn access(&self, absolute_path: &Path) -> Result<(), std::io::Error> {
        tokio::fs::File::open(absolute_path).await.map(|_| ())
    }

    async fn read_file(&self, absolute_path: &Path) -> Result<Vec<u8>, std::io::Error> {
        tokio::fs::read(absolute_path).await
    }
}

fn check_aborted(signal: &Option<AbortSignal>) -> Result<(), String> {
    if signal.as_ref().is_some_and(AbortSignal::is_aborted) {
        return Err("Operation aborted".to_string());
    }
    Ok(())
}

fn detect_image_mime_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 8 && bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Some("image/png");
    }
    if bytes.len() >= 3 && bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some("image/jpeg");
    }
    if bytes.len() >= 6 && (bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) {
        return Some("image/gif");
    }
    if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    None
}

async fn find_readable_candidate(
    candidates: &[PathCandidate],
    ops: &dyn ReadOperations,
    is_custom: bool,
    signal: &Option<AbortSignal>,
) -> Result<PathCandidate, String> {
    check_aborted(signal)?;
    if candidates.len() == 1 {
        let written = &candidates[0];
        ops.access(&written.absolute_path)
            .await
            .map_err(|e| format!("{e}"))?;
        check_aborted(signal)?;
        return Ok(written.clone());
    }

    let mut first_absence: Option<std::io::Error> = None;
    for candidate in candidates {
        check_aborted(signal)?;
        if !is_custom {
            match tokio::fs::symlink_metadata(&candidate.absolute_path).await {
                Ok(_) => {
                    ops.access(&candidate.absolute_path)
                        .await
                        .map_err(|e| format!("{e}"))?;
                    check_aborted(signal)?;
                    return Ok(candidate.clone());
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    if first_absence.is_none() {
                        first_absence = Some(err);
                    }
                    continue;
                }
                Err(err) => return Err(format!("{err}")),
            }
        } else {
            match ops.access(&candidate.absolute_path).await {
                Ok(()) => {
                    check_aborted(signal)?;
                    return Ok(candidate.clone());
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    if first_absence.is_none() {
                        first_absence = Some(err);
                    }
                    continue;
                }
                Err(err) => return Err(format!("{err}")),
            }
        }
    }

    let written = &candidates[0];
    if let Some(err) = first_absence {
        Err(format!("{err}"))
    } else {
        Err(format!(
            "ENOENT: no such file or directory, open '{}'",
            written.absolute_path.display()
        ))
    }
}

pub struct ReadTool {
    cwd: PathBuf,
    options: ReadToolOptions,
    description: String,
}

impl ReadTool {
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self::with_options(cwd, ReadToolOptions::default())
    }

    pub fn with_options(cwd: impl Into<PathBuf>, options: ReadToolOptions) -> Self {
        let description = format!(
            "Read the contents of a file. Supports text files and images (jpg, png, gif, webp). Images are sent as attachments. For text files, output is truncated to {DEFAULT_MAX_LINES} lines or {}KB (whichever is hit first). Use offset/limit for large files. When you need the full file, continue with offset until complete.",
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
impl AgentTool for ReadTool {
    fn execution_mode(&self) -> Option<pi_agent::ToolExecutionMode> {
        Some(pi_agent::ToolExecutionMode::Parallel)
    }

    fn replay(&self) -> Option<pi_agent::ToolReplayPolicy> {
        Some(pi_agent::ToolReplayPolicy::Safe)
    }

    fn name(&self) -> &str {
        "read"
    }

    fn label(&self) -> &str {
        "read"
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
                    "description": "Path to the file to read (relative or absolute)"
                },
                "offset": {
                    "type": "number",
                    "description": "Line number to start reading from (1-indexed)"
                },
                "limit": {
                    "type": "number",
                    "description": "Maximum number of lines to read"
                }
            },
            "required": ["path"]
        })
    }

    async fn execute(
        &self,
        _tool_call_id: String,
        params: JsonValue,
        signal: Option<AbortSignal>,
        _on_update: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String> {
        check_aborted(&signal)?;

        let path = params
            .get("path")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| "Missing required string parameter `path`".to_string())?;
        let offset = params.get("offset").and_then(JsonValue::as_f64);
        let limit = params.get("limit").and_then(JsonValue::as_f64);

        let default_ops = DefaultReadOperations;
        let ops: &dyn ReadOperations = match &self.options.operations {
            Some(custom) => custom.as_ref(),
            None => &default_ops,
        };

        let candidates = read_candidates(path, &self.cwd);
        let chosen =
            find_readable_candidate(&candidates, ops, self.options.operations.is_some(), &signal)
                .await?;
        check_aborted(&signal)?;

        let bytes = ops
            .read_file(&chosen.absolute_path)
            .await
            .map_err(|e| format!("{e}"))?;
        check_aborted(&signal)?;

        if let Some(mime_type) = detect_image_mime_type(&bytes) {
            let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
            let note = format!("Read image file [{mime_type}]");
            let structured = json!({
                "type": "image",
                "data": encoded,
                "mimeType": mime_type,
                "note": note,
            });
            return Ok(AgentToolResult {
                content: vec![
                    UserContentBlock::Text(TextContent::new(note)),
                    UserContentBlock::Image(ImageContent::new(encoded, mime_type)),
                ],
                details: json!({}),
                structured_content: Some(structured),
                usage: None,
                is_error: None,
                terminate: None,
            });
        }

        let text = String::from_utf8_lossy(&bytes);
        let all_lines: Vec<&str> = text.split('\n').collect();
        let total_file_lines = all_lines.len();

        let start_line: usize = match offset {
            Some(o) if o >= 1.0 => (o.floor() as usize).saturating_sub(1),
            _ => 0,
        };
        let start_line_display = start_line + 1;

        if start_line >= total_file_lines {
            let display_offset = offset.map(|o| o as i64).unwrap_or(start_line_display as i64);
            return Err(format!(
                "Offset {display_offset} is beyond end of file ({total_file_lines} lines total)"
            ));
        }

        let end_line = match limit {
            Some(l) if l >= 0.0 => (start_line + l.floor() as usize).min(total_file_lines),
            Some(_) => start_line,
            None => total_file_lines,
        };

        let selected = all_lines[start_line..end_line].join("\n");
        let truncation = truncate_head(&selected, TruncationOptions::default());
        let first_line_bytes = if truncation.first_line_exceeds_limit {
            all_lines[start_line].len()
        } else {
            0
        };

        let user_limited_lines = limit.map(|_| end_line - start_line);
        let mut details = json!({});

        let output_text = if truncation.first_line_exceeds_limit {
            let first_line_size = format_size(first_line_bytes);
            details = serde_json::to_value(ReadToolDetails {
                truncation: Some(truncation),
            })
            .unwrap_or_else(|_| json!({}));
            format!(
                "[Line {start_line_display} is {first_line_size}, exceeds {} limit. Use bash: sed -n '{start_line_display}p' {} | head -c {DEFAULT_MAX_BYTES}]",
                format_size(DEFAULT_MAX_BYTES),
                chosen.spelling
            )
        } else if truncation.truncated {
            let end_line_display = start_line_display + truncation.output_lines - 1;
            let next_offset = end_line_display + 1;
            let notice = match truncation.truncated_by {
                Some(TruncatedBy::Lines) => format!(
                    "[Showing lines {start_line_display}-{end_line_display} of {total_file_lines}. Use offset={next_offset} to continue.]"
                ),
                _ => format!(
                    "[Showing lines {start_line_display}-{end_line_display} of {total_file_lines} ({} limit). Use offset={next_offset} to continue.]",
                    format_size(DEFAULT_MAX_BYTES)
                ),
            };
            let body = truncation.content.clone();
            details = serde_json::to_value(ReadToolDetails {
                truncation: Some(truncation),
            })
            .unwrap_or_else(|_| json!({}));
            format!("{body}\n\n{notice}")
        } else if let Some(ul) = user_limited_lines {
            if start_line + ul < total_file_lines {
                let remaining = total_file_lines - (start_line + ul);
                let next_offset = start_line + ul + 1;
                format!(
                    "{}\n\n[{remaining} more lines in file. Use offset={next_offset} to continue.]",
                    truncation.content
                )
            } else {
                truncation.content
            }
        } else {
            truncation.content
        };

        Ok(AgentToolResult::text(output_text.clone())
            .with_details(details)
            .with_structured_content(json!(output_text)))
    }
}

pub fn create_read_tool(cwd: impl Into<PathBuf>) -> Arc<dyn AgentTool> {
    Arc::new(ReadTool::new(cwd))
}
