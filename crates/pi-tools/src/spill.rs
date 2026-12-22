//! Unified L1 post-tool disk spill policy (inspired by DeepSeek Harness `@deepseek-ai/dsh-spill-policy`).
//!
//! When a tool result exceeds `max_inline_tokens`, the full raw output is persisted to disk under
//! `spill_dir` and replaced inline with a UTF-8-safe 50/50 head + tail preview plus a deterministic
//! file pointer telling the model how to inspect the spilled file with `read` or `grep`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use pi_agent::{AfterToolCallContext, AfterToolCallHook, AfterToolCallResult};
use pi_ai::{TextContent, UserContentBlock};
use sha2::{Digest, Sha256};

/// Default inline token budget before spilling full output to disk (~50KB at 4 bytes/token).
pub const DEFAULT_MAX_INLINE_TOKENS: usize = 12_500;

/// Gap marker placed between the retained head and tail preview slices.
pub const SPILL_GAP: &str = "\n\n[...]\n\n";

/// Estimate token count for plain text using DeepSeek Harness's conservative `ceil(bytes / 4)` rule.
pub fn estimate_text_tokens(text: &str) -> usize {
    text.len().div_ceil(4)
}

#[derive(Debug, Clone)]
pub struct SpillPolicy {
    pub max_inline_tokens: usize,
    pub spill_dir: PathBuf,
    pub skip_tools: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpillOutcome {
    pub text: String,
    pub spilled: bool,
    pub spill_path: Option<PathBuf>,
    pub original_bytes: usize,
    pub omitted_bytes: usize,
}

impl Default for SpillPolicy {
    fn default() -> Self {
        Self {
            max_inline_tokens: DEFAULT_MAX_INLINE_TOKENS,
            spill_dir: std::env::temp_dir().join("xgbot-spill"),
            skip_tools: vec!["read".to_string()],
        }
    }
}

fn sanitize_tool_segment(tool_name: &str) -> String {
    let cleaned: String = tool_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "tool".to_string()
    } else {
        cleaned
    }
}

fn slice_head_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn slice_tail_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut start = s.len() - max_bytes;
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    &s[start..]
}

fn format_spill_footer(omitted_bytes: usize, path: &Path) -> String {
    format!(
        "\n\n(Omitted {omitted_bytes} bytes. Full formatted result stored at: {}. Use read with offset/limit or grep to inspect.)",
        path.display()
    )
}

impl SpillPolicy {
    pub fn new(spill_dir: impl Into<PathBuf>) -> Self {
        Self {
            spill_dir: spill_dir.into(),
            ..Self::default()
        }
    }

    pub fn with_max_inline_tokens(mut self, max_inline_tokens: usize) -> Self {
        self.max_inline_tokens = max_inline_tokens;
        self
    }

    pub fn with_skip_tools(mut self, skip_tools: Vec<String>) -> Self {
        self.skip_tools = skip_tools;
        self
    }

    /// Evaluate spill policy for `tool_name` and `text`.
    ///
    /// Returns the text inline untouched when `tool_name` is in `skip_tools` or when
    /// `estimate_text_tokens(text) <= max_inline_tokens`. Otherwise persists full `text` under
    /// `spill_dir` and returns a UTF-8-safe 50/50 head + tail preview with a clear pointer notice.
    pub fn apply_spill(&self, tool_name: &str, text: &str) -> SpillOutcome {
        let original_bytes = text.len();
        if self.skip_tools.iter().any(|skip| skip == tool_name)
            || estimate_text_tokens(text) <= self.max_inline_tokens
        {
            return SpillOutcome {
                text: text.to_string(),
                spilled: false,
                spill_path: None,
                original_bytes,
                omitted_bytes: 0,
            };
        }

        let unique = &uuid::Uuid::new_v4().simple().to_string()[..12];
        let filename = format!("{unique}-{}.txt", sanitize_tool_segment(tool_name));
        let spill_path = self.spill_dir.join(filename);

        if fs::create_dir_all(&self.spill_dir).is_err() || fs::write(&spill_path, text).is_err() {
            // Fail open: if disk spill cannot be written, preserve inline text rather than losing data.
            return SpillOutcome {
                text: text.to_string(),
                spilled: false,
                spill_path: None,
                original_bytes,
                omitted_bytes: 0,
            };
        }

        let max_total_bytes = self.max_inline_tokens.saturating_mul(4);
        let worst_footer = format_spill_footer(original_bytes, &spill_path);
        let overhead = SPILL_GAP.len() + worst_footer.len();
        let content_budget = max_total_bytes.saturating_sub(overhead);

        let (preview, omitted_bytes) = if content_budget == 0 {
            let omitted = original_bytes;
            let footer = format_spill_footer(omitted, &spill_path);
            (footer.trim_start().to_string(), omitted)
        } else {
            let head_budget = content_budget.div_ceil(2);
            let tail_budget = content_budget / 2;

            let head = slice_head_bytes(text, head_budget);
            let remaining_after_head = &text[head.len()..];
            let tail = slice_tail_bytes(remaining_after_head, tail_budget);

            let retained = head.len() + tail.len();
            let omitted = original_bytes.saturating_sub(retained);
            let footer = format_spill_footer(omitted, &spill_path);
            (format!("{head}{SPILL_GAP}{tail}{footer}"), omitted)
        };

        SpillOutcome {
            text: preview,
            spilled: true,
            spill_path: Some(spill_path),
            original_bytes,
            omitted_bytes,
        }
    }

    /// Convert this `SpillPolicy` into a `pi_agent::AfterToolCallHook` that automatically spills
    /// oversized tool outputs globally for every non-skipped tool.
    pub fn into_after_tool_call_hook(self) -> AfterToolCallHook {
        let policy = Arc::new(self);
        Arc::new(move |ctx: AfterToolCallContext, _signal| {
            let policy = Arc::clone(&policy);
            Box::pin(async move {
                let tool_name = &ctx.tool_call.name;
                if policy.skip_tools.iter().any(|skip| skip == tool_name) {
                    return Ok(None);
                }

                let mut text_parts: Vec<&str> = Vec::new();
                let mut non_text_blocks: Vec<UserContentBlock> = Vec::new();
                for block in &ctx.result.content {
                    match block {
                        UserContentBlock::Text(t) => text_parts.push(t.text.as_str()),
                        other => non_text_blocks.push(other.clone()),
                    }
                }
                if text_parts.is_empty() {
                    return Ok(None);
                }

                let combined = if text_parts.len() == 1 {
                    text_parts[0].to_string()
                } else {
                    text_parts.join("\n")
                };

                if estimate_text_tokens(&combined) <= policy.max_inline_tokens {
                    return Ok(None);
                }

                let outcome = policy.apply_spill(tool_name, &combined);
                if !outcome.spilled {
                    return Ok(None);
                }

                // Fingerprint the filtered full result before replacing its middle
                // with a random file reference. Include images and block boundaries.
                let mut hash = Sha256::new();
                serde_json::to_writer(&mut hash, &ctx.result.content).map_err(|e| e.to_string())?;
                let mut details = match ctx.result.details {
                    serde_json::Value::Object(map) => map,
                    serde_json::Value::Null => Default::default(),
                    other => serde_json::Map::from_iter([("originalDetails".into(), other)]),
                };
                details.insert(
                    "spillSha256".into(),
                    format!("{:x}", hash.finalize()).into(),
                );
                let mut new_content = Vec::with_capacity(1 + non_text_blocks.len());
                new_content.push(UserContentBlock::Text(TextContent::new(outcome.text)));
                new_content.extend(non_text_blocks);

                Ok(Some(AfterToolCallResult {
                    content: Some(new_content),
                    details: Some(details.into()),
                    ..Default::default()
                }))
            })
        })
    }
}
