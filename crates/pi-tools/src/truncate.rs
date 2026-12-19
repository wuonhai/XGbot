//! Shared truncation utilities for Pi tool outputs.
//!
//! Truncation enforces two independent limits — whichever is hit first wins:
//! - Line limit (default: 2000 lines)
//! - Byte limit (default: 50KB)
//!
//! All string slicing is UTF-8 char-boundary safe and never panics on multibyte CJK or emoji.

use serde::{Deserialize, Serialize};

pub const DEFAULT_MAX_LINES: usize = 2000;
pub const DEFAULT_MAX_BYTES: usize = 50 * 1024;
pub const GREP_MAX_LINE_LENGTH: usize = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TruncatedBy {
    Lines,
    Bytes,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TruncationResult {
    pub content: String,
    pub truncated: bool,
    pub truncated_by: Option<TruncatedBy>,
    pub total_lines: usize,
    pub total_bytes: usize,
    pub output_lines: usize,
    pub output_bytes: usize,
    pub last_line_partial: bool,
    pub first_line_exceeds_limit: bool,
    pub max_lines: usize,
    pub max_bytes: usize,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TruncationOptions {
    pub max_lines: Option<usize>,
    pub max_bytes: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TruncatedLine {
    pub text: String,
    pub was_truncated: bool,
}

fn split_lines_for_counting(content: &str) -> Vec<&str> {
    if content.is_empty() {
        return Vec::new();
    }
    let mut lines: Vec<&str> = content.split('\n').collect();
    if content.ends_with('\n') {
        lines.pop();
    }
    lines
}

fn is_blank_line(line: &str) -> bool {
    line.trim().is_empty()
}

/// Format bytes as a human-readable size string (`B`, `KB`, `MB`).
pub fn format_size(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes}B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1}KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1}MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

/// Truncate content from the head (keep first N lines/bytes).
/// Never returns partial lines; if the first line alone exceeds `max_bytes`, returns empty
/// content with `first_line_exceeds_limit = true`.
pub fn truncate_head(content: &str, options: TruncationOptions) -> TruncationResult {
    let max_lines = options.max_lines.unwrap_or(DEFAULT_MAX_LINES);
    let max_bytes = options.max_bytes.unwrap_or(DEFAULT_MAX_BYTES);

    let total_bytes = content.len();
    let lines = split_lines_for_counting(content);
    let total_lines = lines.len();

    if total_lines <= max_lines && total_bytes <= max_bytes {
        return TruncationResult {
            content: content.to_string(),
            truncated: false,
            truncated_by: None,
            total_lines,
            total_bytes,
            output_lines: total_lines,
            output_bytes: total_bytes,
            last_line_partial: false,
            first_line_exceeds_limit: false,
            max_lines,
            max_bytes,
        };
    }

    if let Some(first) = lines.first() {
        if first.len() > max_bytes {
            return TruncationResult {
                content: String::new(),
                truncated: true,
                truncated_by: Some(TruncatedBy::Bytes),
                total_lines,
                total_bytes,
                output_lines: 0,
                output_bytes: 0,
                last_line_partial: false,
                first_line_exceeds_limit: true,
                max_lines,
                max_bytes,
            };
        }
    }

    let mut output_lines_arr: Vec<&str> = Vec::new();
    let mut output_bytes_count = 0usize;
    let mut truncated_by = TruncatedBy::Lines;

    for (i, line) in lines.iter().enumerate() {
        if i >= max_lines {
            break;
        }
        let line_bytes = line.len() + usize::from(i > 0);
        if output_bytes_count + line_bytes > max_bytes {
            truncated_by = TruncatedBy::Bytes;
            break;
        }
        output_lines_arr.push(line);
        output_bytes_count += line_bytes;
    }

    if output_lines_arr.len() >= max_lines && output_bytes_count <= max_bytes {
        truncated_by = TruncatedBy::Lines;
    }

    let output_content = output_lines_arr.join("\n");
    let final_output_bytes = output_content.len();

    TruncationResult {
        content: output_content,
        truncated: true,
        truncated_by: Some(truncated_by),
        total_lines,
        total_bytes,
        output_lines: output_lines_arr.len(),
        output_bytes: final_output_bytes,
        last_line_partial: false,
        first_line_exceeds_limit: false,
        max_lines,
        max_bytes,
    }
}

/// Truncate content from the tail (keep last N lines/bytes).
/// May return a partial first output line if the last non-blank line exceeds `max_bytes`.
pub fn truncate_tail(content: &str, options: TruncationOptions) -> TruncationResult {
    let max_lines = options.max_lines.unwrap_or(DEFAULT_MAX_LINES);
    let max_bytes = options.max_bytes.unwrap_or(DEFAULT_MAX_BYTES);

    let total_bytes = content.len();
    let lines = split_lines_for_counting(content);
    let total_lines = lines.len();

    if total_lines <= max_lines && total_bytes <= max_bytes {
        return TruncationResult {
            content: content.to_string(),
            truncated: false,
            truncated_by: None,
            total_lines,
            total_bytes,
            output_lines: total_lines,
            output_bytes: total_bytes,
            last_line_partial: false,
            first_line_exceeds_limit: false,
            max_lines,
            max_bytes,
        };
    }

    let mut output_lines_rev: Vec<String> = Vec::new();
    let mut output_bytes_count = 0usize;
    let mut truncated_by = TruncatedBy::Lines;
    let mut last_line_partial = false;

    for line in lines.iter().rev() {
        if output_lines_rev.len() >= max_lines {
            break;
        }
        let sep_bytes = usize::from(!output_lines_rev.is_empty());
        let line_bytes = line.len() + sep_bytes;

        if output_bytes_count + line_bytes > max_bytes {
            truncated_by = TruncatedBy::Bytes;
            let remaining_bytes = max_bytes.saturating_sub(output_bytes_count + sep_bytes);
            if output_lines_rev.is_empty()
                || (!is_blank_line(line)
                    && output_lines_rev.iter().all(|l| is_blank_line(l))
                    && remaining_bytes > 0)
            {
                let truncated_line = truncate_str_to_bytes_from_end(line, remaining_bytes);
                let added_bytes = truncated_line.len() + sep_bytes;
                output_lines_rev.push(truncated_line.to_string());
                output_bytes_count += added_bytes;
                last_line_partial = true;
            }
            break;
        }

        output_lines_rev.push((*line).to_string());
        output_bytes_count += line_bytes;
    }

    if output_lines_rev.len() >= max_lines && output_bytes_count <= max_bytes {
        truncated_by = TruncatedBy::Lines;
    }

    output_lines_rev.reverse();
    let output_content = output_lines_rev.join("\n");
    let final_output_bytes = output_content.len();

    TruncationResult {
        content: output_content,
        truncated: true,
        truncated_by: Some(truncated_by),
        total_lines,
        total_bytes,
        output_lines: output_lines_rev.len(),
        output_bytes: final_output_bytes,
        last_line_partial,
        first_line_exceeds_limit: false,
        max_lines,
        max_bytes,
    }
}

/// Truncate a UTF-8 string from the end so the returned suffix is at most `max_bytes` bytes
/// and starts on a valid UTF-8 character boundary.
pub(crate) fn truncate_str_to_bytes_from_end(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut start = s.len() - max_bytes;
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    &s[start..]
}

/// Truncate a single line to at most `max_chars` UTF-16 code units without splitting any
/// Unicode scalar value or UTF-16 surrogate pair, appending `... [truncated]` when truncated.
pub fn truncate_line(line: &str, max_chars: usize) -> TruncatedLine {
    let total_units: usize = line.chars().map(char::len_utf16).sum();
    if total_units <= max_chars {
        return TruncatedLine {
            text: line.to_string(),
            was_truncated: false,
        };
    }
    let prefix = slice_head(line, max_chars);
    TruncatedLine {
        text: format!("{prefix}... [truncated]"),
        was_truncated: true,
    }
}

/// Returns at most the first `max_units` UTF-16 code units of `text`, always ending on a valid
/// UTF-8 char boundary and never splitting a surrogate pair.
pub fn slice_head(text: &str, max_units: usize) -> &str {
    if max_units == 0 {
        return "";
    }
    let mut units = 0usize;
    let mut end_byte = 0usize;
    for (idx, ch) in text.char_indices() {
        let ch_units = ch.len_utf16();
        if units + ch_units > max_units {
            return &text[..idx];
        }
        units += ch_units;
        end_byte = idx + ch.len_utf8();
    }
    &text[..end_byte]
}

/// Returns at most the last `max_units` UTF-16 code units of `text`, always starting on a valid
/// UTF-8 char boundary and never splitting a surrogate pair.
pub fn slice_tail(text: &str, max_units: usize) -> &str {
    if max_units == 0 {
        return "";
    }
    let mut units = 0usize;
    let mut start_byte = text.len();
    for (idx, ch) in text.char_indices().rev() {
        let ch_units = ch.len_utf16();
        if units + ch_units > max_units {
            break;
        }
        units += ch_units;
        start_byte = idx;
    }
    &text[start_byte..]
}
