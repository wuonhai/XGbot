//! Precision file editing tool (`edit`) with exact + fuzzy matching, CRLF/BOM preservation,
//! multi-edit support, legacy `oldText`/`newText` compatibility, and `similar`-powered diffs.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use pi_agent::{AgentTool, AgentToolResult, AgentToolUpdateCallback};
use pi_ai::{AbortSignal, JsonValue};
use serde::{Deserialize, Serialize};
use serde_json::json;
use similar::{ChangeTag, TextDiff};
use unicode_normalization::UnicodeNormalization;

use crate::file_mutation_queue::with_file_mutation_queues;
use crate::path_utils::{read_candidates, PathCandidate};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Edit {
    pub old_text: String,
    pub new_text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextReplacement {
    pub match_index: usize,
    pub match_length: usize,
    pub new_text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FuzzyMatchResult {
    pub found: bool,
    pub index: usize,
    pub match_length: usize,
    pub used_fuzzy_match: bool,
    pub content_for_replacement: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedEditsResult {
    pub base_content: String,
    pub new_content: String,
    pub replacements: Vec<TextReplacement>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EditDiff {
    pub diff: String,
    pub patch: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_changed_line: Option<usize>,
}

pub type EditToolDetails = EditDiff;

#[async_trait]
pub trait EditOperations: Send + Sync {
    async fn access(&self, absolute_path: &Path) -> Result<(), std::io::Error>;
    async fn read_file(&self, absolute_path: &Path) -> Result<Vec<u8>, std::io::Error>;
    async fn write_file(&self, absolute_path: &Path, content: &str) -> Result<(), std::io::Error>;
}

struct DefaultEditOperations;

#[async_trait]
impl EditOperations for DefaultEditOperations {
    async fn access(&self, absolute_path: &Path) -> Result<(), std::io::Error> {
        tokio::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(absolute_path)
            .await
            .map(|_| ())
    }

    async fn read_file(&self, absolute_path: &Path) -> Result<Vec<u8>, std::io::Error> {
        tokio::fs::read(absolute_path).await
    }

    async fn write_file(&self, absolute_path: &Path, content: &str) -> Result<(), std::io::Error> {
        tokio::fs::write(absolute_path, content).await
    }
}

#[derive(Default)]
pub struct EditToolOptions {
    pub operations: Option<Arc<dyn EditOperations>>,
}

/// Split a leading UTF-8 BOM (`\u{FEFF}`) if present.
fn split_bom(text: &str) -> (&str, &str) {
    if let Some(rest) = text.strip_prefix('\u{FEFF}') {
        ("\u{FEFF}", rest)
    } else {
        ("", text)
    }
}

/// Normalize CRLF and lone CR line endings to LF.
pub fn normalize_to_lf(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// Normalize text for fuzzy matching:
/// - NFKC compatibility normalization
/// - Strip trailing whitespace per line
/// - Normalize smart single/double quotes to ASCII quotes
/// - Normalize Unicode dashes/hyphens to `-`
/// - Normalize special Unicode spaces to plain ASCII space
pub fn normalize_for_fuzzy_match(text: &str) -> String {
    let nfkc: String = text.nfkc().collect();
    let trimmed_lines: Vec<&str> = nfkc.split('\n').map(str::trim_end).collect();
    let joined = trimmed_lines.join("\n");

    let mut out = String::with_capacity(joined.len());
    for ch in joined.chars() {
        let mapped = match ch {
            '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => '\'',
            '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' => '"',
            '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2015}'
            | '\u{2212}' => '-',
            '\u{00A0}' | '\u{2002}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => ' ',
            other => other,
        };
        out.push(mapped);
    }
    out
}

/// Find `old_text` in `content`, preferring exact match and falling back to fuzzy match.
pub fn fuzzy_find_text(content: &str, old_text: &str) -> FuzzyMatchResult {
    if let Some(exact_index) = content.find(old_text) {
        return FuzzyMatchResult {
            found: true,
            index: exact_index,
            match_length: old_text.len(),
            used_fuzzy_match: false,
            content_for_replacement: content.to_string(),
        };
    }

    let fuzzy_content = normalize_for_fuzzy_match(content);
    let fuzzy_old_text = normalize_for_fuzzy_match(old_text);
    if let Some(fuzzy_index) = fuzzy_content.find(&fuzzy_old_text) {
        return FuzzyMatchResult {
            found: true,
            index: fuzzy_index,
            match_length: fuzzy_old_text.len(),
            used_fuzzy_match: true,
            content_for_replacement: fuzzy_content,
        };
    }

    FuzzyMatchResult {
        found: false,
        index: 0,
        match_length: 0,
        used_fuzzy_match: false,
        content_for_replacement: content.to_string(),
    }
}

fn count_occurrences(content: &str, old_text: &str) -> usize {
    let fuzzy_content = normalize_for_fuzzy_match(content);
    let fuzzy_old = normalize_for_fuzzy_match(old_text);
    if fuzzy_old.is_empty() {
        return 0;
    }
    fuzzy_content.matches(&fuzzy_old).count()
}

#[derive(Clone, Copy)]
struct LineSpan {
    start: usize,
    end: usize,
}

fn get_line_spans(content: &str) -> Vec<LineSpan> {
    let mut spans = Vec::new();
    let mut start = 0usize;
    for (idx, ch) in content.char_indices() {
        if ch == '\n' {
            let end = idx + 1;
            spans.push(LineSpan { start, end });
            start = end;
        }
    }
    if start < content.len() {
        spans.push(LineSpan {
            start,
            end: content.len(),
        });
    }
    spans
}

fn get_replacement_line_range(
    lines: &[LineSpan],
    replacement: &TextReplacement,
) -> Result<(usize, usize), String> {
    let rep_start = replacement.match_index;
    let rep_end = replacement.match_index + replacement.match_length;

    let start_line = lines
        .iter()
        .position(|line| rep_start >= line.start && rep_start < line.end)
        .ok_or_else(|| "Replacement range is outside the base content.".to_string())?;

    let mut end_line = start_line;
    while end_line < lines.len() && lines[end_line].end < rep_end {
        end_line += 1;
    }
    if end_line >= lines.len() {
        return Err("Replacement range is outside the base content.".to_string());
    }
    Ok((start_line, end_line + 1))
}

fn apply_replacements(content: &str, replacements: &[TextReplacement], offset: usize) -> String {
    let mut result = content.to_string();
    for rep in replacements.iter().rev() {
        let start = rep.match_index - offset;
        let end = start + rep.match_length;
        result.replace_range(start..end, &rep.new_text);
    }
    result
}

fn widen_replacements_to_lines(
    original_content: &str,
    base_content: &str,
    replacements: &[TextReplacement],
) -> Result<Vec<TextReplacement>, String> {
    let original_lines = get_line_spans(original_content);
    let base_lines = get_line_spans(base_content);
    if original_lines.len() != base_lines.len() {
        return Err(
            "Cannot preserve unchanged lines because the base content has a different line count."
                .to_string(),
        );
    }

    struct Group {
        start_line: usize,
        end_line: usize,
        replacements: Vec<TextReplacement>,
    }

    let mut sorted = replacements.to_vec();
    sorted.sort_by_key(|r| r.match_index);

    let mut groups: Vec<Group> = Vec::new();
    for rep in sorted {
        let (start_line, end_line) = get_replacement_line_range(&base_lines, &rep)?;
        if let Some(current) = groups.last_mut() {
            if start_line < current.end_line {
                current.end_line = current.end_line.max(end_line);
                current.replacements.push(rep);
                continue;
            }
        }
        groups.push(Group {
            start_line,
            end_line,
            replacements: vec![rep],
        });
    }

    Ok(groups
        .into_iter()
        .map(|group| {
            let group_start_offset = base_lines[group.start_line].start;
            let group_end_offset = base_lines[group.end_line - 1].end;
            let original_start = original_lines[group.start_line].start;
            let original_end = original_lines[group.end_line - 1].end;
            TextReplacement {
                match_index: original_start,
                match_length: original_end - original_start,
                new_text: apply_replacements(
                    &base_content[group_start_offset..group_end_offset],
                    &group.replacements,
                    group_start_offset,
                ),
            }
        })
        .collect())
}

/// Apply one or more edits to LF-normalized content.
pub fn apply_edits_to_normalized_content(
    normalized_content: &str,
    edits: &[Edit],
    path: &str,
) -> Result<AppliedEditsResult, String> {
    let normalized_edits: Vec<Edit> = edits
        .iter()
        .map(|e| Edit {
            old_text: normalize_to_lf(&e.old_text),
            new_text: normalize_to_lf(&e.new_text),
        })
        .collect();

    let total_edits = normalized_edits.len();
    for (i, edit) in normalized_edits.iter().enumerate() {
        if edit.old_text.is_empty() {
            return Err(if total_edits == 1 {
                format!("oldText must not be empty in {path}.")
            } else {
                format!("edits[{i}].oldText must not be empty in {path}.")
            });
        }
    }

    let used_fuzzy_match = normalized_edits
        .iter()
        .any(|e| fuzzy_find_text(normalized_content, &e.old_text).used_fuzzy_match);

    let replacement_base = if used_fuzzy_match {
        normalize_for_fuzzy_match(normalized_content)
    } else {
        normalized_content.to_string()
    };

    struct MatchedEdit {
        edit_index: usize,
        replacement: TextReplacement,
    }

    let mut matched: Vec<MatchedEdit> = Vec::with_capacity(total_edits);
    for (i, edit) in normalized_edits.iter().enumerate() {
        let match_res = fuzzy_find_text(&replacement_base, &edit.old_text);
        if !match_res.found {
            return Err(if total_edits == 1 {
                format!(
                    "Could not find the exact text in {path}. The old text must match exactly including all whitespace and newlines."
                )
            } else {
                format!(
                    "Could not find edits[{i}] in {path}. The oldText must match exactly including all whitespace and newlines."
                )
            });
        }

        let occurrences = count_occurrences(&replacement_base, &edit.old_text);
        if occurrences > 1 {
            return Err(if total_edits == 1 {
                format!(
                    "Found {occurrences} occurrences of the text in {path}. The text must be unique. Please provide more context to make it unique."
                )
            } else {
                format!(
                    "Found {occurrences} occurrences of edits[{i}] in {path}. Each oldText must be unique. Please provide more context to make it unique."
                )
            });
        }

        matched.push(MatchedEdit {
            edit_index: i,
            replacement: TextReplacement {
                match_index: match_res.index,
                match_length: match_res.match_length,
                new_text: edit.new_text.clone(),
            },
        });
    }

    matched.sort_by_key(|m| m.replacement.match_index);
    for pair in matched.windows(2) {
        let prev = &pair[0];
        let curr = &pair[1];
        if prev.replacement.match_index + prev.replacement.match_length
            > curr.replacement.match_index
        {
            return Err(format!(
                "edits[{}] and edits[{}] overlap in {path}. Merge them into one edit or target disjoint regions.",
                prev.edit_index, curr.edit_index
            ));
        }
    }

    let raw_replacements: Vec<TextReplacement> =
        matched.into_iter().map(|m| m.replacement).collect();
    let replacements = if used_fuzzy_match {
        widen_replacements_to_lines(normalized_content, &replacement_base, &raw_replacements)?
    } else {
        raw_replacements
    };

    let new_content = apply_replacements(normalized_content, &replacements, 0);
    if new_content == normalized_content {
        return Err(if total_edits == 1 {
            format!(
                "No changes made to {path}. The replacement produced identical content. This might indicate an issue with special characters or the text not existing as expected."
            )
        } else {
            format!("No changes made to {path}. The replacements produced identical content.")
        });
    }

    Ok(AppliedEditsResult {
        base_content: normalized_content.to_string(),
        new_content,
        replacements,
    })
}

fn get_line_ending_at(content: &str, offset: usize) -> &'static str {
    let bytes = content.as_bytes();
    let clamped = offset.min(bytes.len());
    let lf = content[clamped..]
        .find('\n')
        .map(|rel| clamped + rel)
        .or_else(|| content[..clamped].rfind('\n'));
    match lf {
        None => {
            if content.contains('\r') {
                "\r"
            } else {
                "\n"
            }
        }
        Some(pos) => {
            if pos > 0 && bytes[pos - 1] == b'\r' {
                "\r\n"
            } else {
                "\n"
            }
        }
    }
}

/// Apply replacements matched in `normalize_to_lf(original_content)` back onto `original_content`,
/// preserving original CRLF / LF / lone CR line endings on untouched lines and adopting the replaced
/// line's ending for inserted newlines.
pub fn apply_replacements_to_original(
    original_content: &str,
    replacements: &[TextReplacement],
) -> String {
    let mut crlf_before = 0usize;
    let mut next_crlf = original_content.find("\r\n");

    let mut to_original = |offset: usize| -> usize {
        while let Some(pos) = next_crlf {
            if pos - crlf_before < offset {
                crlf_before += 1;
                next_crlf = original_content[pos + 2..].find("\r\n").map(|r| pos + 2 + r);
            } else {
                break;
            }
        }
        offset + crlf_before
    };

    let mut result = String::with_capacity(original_content.len());
    let mut ends_with_cr = false;
    let mut push = |part: &str| {
        if part.is_empty() {
            return;
        }
        if ends_with_cr && part.starts_with('\n') {
            result.push('\n');
        }
        result.push_str(part);
        ends_with_cr = part.ends_with('\r');
    };

    let mut position = 0usize;
    for rep in replacements {
        let start = to_original(rep.match_index);
        push(&original_content[position..start]);
        let ending = get_line_ending_at(original_content, start);
        if ending == "\n" {
            push(&rep.new_text);
        } else {
            let adapted = rep.new_text.replace('\n', ending);
            push(&adapted);
        }
        position = to_original(rep.match_index + rep.match_length);
    }
    push(&original_content[position..]);
    result
}

/// Generate a standard unified patch using `similar::TextDiff`.
pub fn generate_unified_patch(
    path: &str,
    old_content: &str,
    new_content: &str,
    context_lines: usize,
) -> String {
    let diff = TextDiff::from_lines(old_content, new_content);
    diff.unified_diff()
        .context_radius(context_lines)
        .header(path, path)
        .to_string()
}

fn count_lines(text: &str) -> usize {
    text.bytes().filter(|&b| b == b'\n').count() + 1
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PartKind {
    Equal,
    Delete,
    Insert,
}

struct DiffPart {
    kind: PartKind,
    lines: Vec<String>,
}

/// Generate a Pi display-oriented diff string with padded line numbers and context elision (`...`),
/// returning `(diff, first_changed_line)`.
pub fn generate_diff_string(
    old_content: &str,
    new_content: &str,
    context_lines: usize,
) -> (String, Option<usize>) {
    let line_num_width = count_lines(old_content)
        .max(count_lines(new_content))
        .to_string()
        .len();

    let text_diff = TextDiff::from_lines(old_content, new_content);
    let mut parts: Vec<DiffPart> = Vec::new();
    for change in text_diff.iter_all_changes() {
        let kind = match change.tag() {
            ChangeTag::Equal => PartKind::Equal,
            ChangeTag::Delete => PartKind::Delete,
            ChangeTag::Insert => PartKind::Insert,
        };
        let line = change.value().trim_end_matches('\n').to_string();
        if let Some(last) = parts.last_mut() {
            if last.kind == kind {
                last.lines.push(line);
                continue;
            }
        }
        parts.push(DiffPart {
            kind,
            lines: vec![line],
        });
    }

    let mut output: Vec<String> = Vec::new();
    let mut old_line_num = 1usize;
    let mut new_line_num = 1usize;
    let mut last_was_change = false;
    let mut first_changed_line: Option<usize> = None;

    for (i, part) in parts.iter().enumerate() {
        match part.kind {
            PartKind::Insert | PartKind::Delete => {
                if first_changed_line.is_none() {
                    first_changed_line = Some(new_line_num);
                }
                for line in &part.lines {
                    if part.kind == PartKind::Insert {
                        output.push(format!("+{new_line_num:>line_num_width$} {line}"));
                        new_line_num += 1;
                    } else {
                        output.push(format!("-{old_line_num:>line_num_width$} {line}"));
                        old_line_num += 1;
                    }
                }
                last_was_change = true;
            }
            PartKind::Equal => {
                let next_is_change = parts
                    .get(i + 1)
                    .is_some_and(|p| p.kind != PartKind::Equal);
                let raw = &part.lines;
                if last_was_change && next_is_change {
                    if raw.len() <= context_lines * 2 {
                        for line in raw {
                            output.push(format!(" {old_line_num:>line_num_width$} {line}"));
                            old_line_num += 1;
                            new_line_num += 1;
                        }
                    } else {
                        let leading = &raw[..context_lines];
                        let trailing = &raw[raw.len() - context_lines..];
                        let skipped = raw.len() - leading.len() - trailing.len();
                        for line in leading {
                            output.push(format!(" {old_line_num:>line_num_width$} {line}"));
                            old_line_num += 1;
                            new_line_num += 1;
                        }
                        output.push(format!(" {:>line_num_width$} ...", ""));
                        old_line_num += skipped;
                        new_line_num += skipped;
                        for line in trailing {
                            output.push(format!(" {old_line_num:>line_num_width$} {line}"));
                            old_line_num += 1;
                            new_line_num += 1;
                        }
                    }
                } else if last_was_change {
                    let shown = raw.len().min(context_lines);
                    let skipped = raw.len() - shown;
                    for line in &raw[..shown] {
                        output.push(format!(" {old_line_num:>line_num_width$} {line}"));
                        old_line_num += 1;
                        new_line_num += 1;
                    }
                    if skipped > 0 {
                        output.push(format!(" {:>line_num_width$} ...", ""));
                        old_line_num += skipped;
                        new_line_num += skipped;
                    }
                } else if next_is_change {
                    let skipped = raw.len().saturating_sub(context_lines);
                    if skipped > 0 {
                        output.push(format!(" {:>line_num_width$} ...", ""));
                        old_line_num += skipped;
                        new_line_num += skipped;
                    }
                    for line in &raw[skipped..] {
                        output.push(format!(" {old_line_num:>line_num_width$} {line}"));
                        old_line_num += 1;
                        new_line_num += 1;
                    }
                } else {
                    old_line_num += raw.len();
                    new_line_num += raw.len();
                }
                last_was_change = false;
            }
        }
    }

    (output.join("\n"), first_changed_line)
}

/// Generate both display diff and standard unified patch for an edit.
pub fn generate_edit_diff(
    path: &str,
    base_content: &str,
    new_content: &str,
    _replacements: &[TextReplacement],
    context_lines: usize,
) -> EditDiff {
    let (diff, first_changed_line) = generate_diff_string(base_content, new_content, context_lines);
    let patch = generate_unified_patch(path, base_content, new_content, context_lines);
    EditDiff {
        diff,
        patch,
        first_changed_line,
    }
}

fn is_single_edit_obj(val: &JsonValue) -> bool {
    val.as_object().is_some_and(|obj| {
        obj.get("oldText").is_some_and(JsonValue::is_string)
            && obj.get("newText").is_some_and(JsonValue::is_string)
    })
}

/// Compatibility shim matching Pi's `prepareEditArguments`:
/// - Parses stringified JSON `edits` (array or single edit object)
/// - Wraps single edit object `edits` in an array
/// - Folds legacy top-level `oldText`/`newText` into `edits`
fn normalize_edit_arguments(args: JsonValue) -> JsonValue {
    let Some(mut obj) = args.as_object().cloned() else {
        return args;
    };

    if let Some(edits_val) = obj.get("edits").cloned() {
        if let Some(s) = edits_val.as_str() {
            if let Ok(parsed) = serde_json::from_str::<JsonValue>(s) {
                if parsed.is_array() {
                    obj.insert("edits".to_string(), parsed);
                } else if is_single_edit_obj(&parsed) {
                    obj.insert("edits".to_string(), JsonValue::Array(vec![parsed]));
                }
            }
        } else if is_single_edit_obj(&edits_val) {
            obj.insert("edits".to_string(), JsonValue::Array(vec![edits_val]));
        }
    }

    let has_legacy = obj.get("oldText").is_some_and(JsonValue::is_string)
        && obj.get("newText").is_some_and(JsonValue::is_string);
    if has_legacy {
        let old_text = obj.remove("oldText").unwrap();
        let new_text = obj.remove("newText").unwrap();
        let mut edits = obj
            .get("edits")
            .and_then(JsonValue::as_array)
            .cloned()
            .unwrap_or_default();
        edits.push(json!({ "oldText": old_text, "newText": new_text }));
        obj.insert("edits".to_string(), JsonValue::Array(edits));
    }

    JsonValue::Object(obj)
}

fn access_error_text(err: &std::io::Error) -> String {
    match err.kind() {
        std::io::ErrorKind::NotFound => "Error code: ENOENT".to_string(),
        std::io::ErrorKind::PermissionDenied => "Error code: EACCES".to_string(),
        _ => err.to_string(),
    }
}

async fn find_editable_candidate(
    candidates: &[PathCandidate],
    ops: &dyn EditOperations,
    is_custom: bool,
    signal: &Option<AbortSignal>,
) -> Result<PathCandidate, String> {
    let check_aborted = || -> Result<(), String> {
        if signal.as_ref().is_some_and(AbortSignal::is_aborted) {
            return Err("Operation aborted".to_string());
        }
        Ok(())
    };
    check_aborted()?;

    if candidates.len() == 1 {
        let written = &candidates[0];
        ops.access(&written.absolute_path).await.map_err(|e| {
            format!(
                "Could not edit file: {}. {}.",
                written.spelling,
                access_error_text(&e)
            )
        })?;
        check_aborted()?;
        return Ok(written.clone());
    }

    let mut first_absence: Option<std::io::Error> = None;
    for candidate in candidates {
        check_aborted()?;
        if !is_custom {
            match tokio::fs::symlink_metadata(&candidate.absolute_path).await {
                Ok(_) => {
                    ops.access(&candidate.absolute_path).await.map_err(|e| {
                        format!(
                            "Could not edit file: {}. {}.",
                            candidate.spelling,
                            access_error_text(&e)
                        )
                    })?;
                    check_aborted()?;
                    return Ok(candidate.clone());
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    if first_absence.is_none() {
                        first_absence = Some(err);
                    }
                    continue;
                }
                Err(err) => {
                    return Err(format!(
                        "Could not edit file: {}. {}.",
                        candidate.spelling,
                        access_error_text(&err)
                    ));
                }
            }
        } else {
            match ops.access(&candidate.absolute_path).await {
                Ok(()) => {
                    check_aborted()?;
                    return Ok(candidate.clone());
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    if first_absence.is_none() {
                        first_absence = Some(err);
                    }
                    continue;
                }
                Err(err) => {
                    return Err(format!(
                        "Could not edit file: {}. {}.",
                        candidate.spelling,
                        access_error_text(&err)
                    ));
                }
            }
        }
    }

    let written = &candidates[0];
    let reason = first_absence
        .as_ref()
        .map(access_error_text)
        .unwrap_or_else(|| "Error code: ENOENT".to_string());
    Err(format!("Could not edit file: {}. {reason}.", written.spelling))
}

pub struct EditTool {
    cwd: PathBuf,
    options: EditToolOptions,
}

impl EditTool {
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self::with_options(cwd, EditToolOptions::default())
    }

    pub fn with_options(cwd: impl Into<PathBuf>, options: EditToolOptions) -> Self {
        Self {
            cwd: cwd.into(),
            options,
        }
    }
}

#[async_trait]
impl AgentTool for EditTool {
    fn name(&self) -> &str {
        "edit"
    }

    fn label(&self) -> &str {
        "edit"
    }

    fn description(&self) -> &str {
        "Edit a single file using exact text replacement. Every edits[].oldText must match a unique, non-overlapping region of the original file. If two changes affect the same block or nearby lines, merge them into one edit instead of emitting overlapping edits. Do not include large unchanged regions just to connect distant changes."
    }

    fn parameters(&self) -> JsonValue {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Path to the file to edit (relative or absolute)"
                },
                "edits": {
                    "type": "array",
                    "description": "One or more targeted replacements. Each edit is matched against the original file, not incrementally. Do not include overlapping or nested edits.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "oldText": {
                                "type": "string",
                                "description": "Exact text for one targeted replacement. It must be unique in the original file."
                            },
                            "newText": {
                                "type": "string",
                                "description": "Replacement text for this targeted edit."
                            }
                        },
                        "required": ["oldText", "newText"]
                    }
                }
            },
            "required": ["path", "edits"]
        })
    }

    fn prepare_arguments(&self, args: JsonValue) -> Result<JsonValue, String> {
        Ok(normalize_edit_arguments(args))
    }

    fn is_pre_effect_error(&self, err: &str) -> bool {
        err.starts_with("Missing required string parameter ")
            || err.starts_with("Edit tool input is invalid.")
            || err.starts_with("Could not edit file:")
            || err.starts_with("Failed to read file ")
            || (err.starts_with("File ") && err.contains(" is not valid UTF-8:"))
            || err.starts_with("oldText must not be empty in ")
            || (err.starts_with("edits[") && err.contains("].oldText must not be empty in "))
            || err.starts_with("Could not find the exact text in ")
            || err.starts_with("Could not find edits[")
            || (err.starts_with("Found ") && err.contains(" occurrences of "))
            || (err.starts_with("edits[") && err.contains(" overlap in "))
            || err == "Replacement range is outside the base content."
            || err == "Cannot preserve unchanged lines because the base content has a different line count."
            || err.starts_with("No changes made to ")
    }

    async fn execute(
        &self,
        _tool_call_id: String,
        params: JsonValue,
        signal: Option<AbortSignal>,
        _on_update: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String> {
        // Also normalize if caller bypassed `prepare_arguments()`
        let normalized_params = normalize_edit_arguments(params);

        let path = normalized_params
            .get("path")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| "Missing required string parameter `path`".to_string())?
            .to_string();

        let edits_val = normalized_params
            .get("edits")
            .ok_or_else(|| {
                "Edit tool input is invalid. edits must contain at least one replacement."
                    .to_string()
            })?;
        let edits: Vec<Edit> = serde_json::from_value(edits_val.clone()).map_err(|e| {
            format!("Edit tool input is invalid. Failed to parse edits: {e}")
        })?;
        if edits.is_empty() {
            return Err(
                "Edit tool input is invalid. edits must contain at least one replacement."
                    .to_string(),
            );
        }

        let candidates = read_candidates(&path, &self.cwd);
        let queue_paths: Vec<PathBuf> = candidates.iter().map(|c| c.absolute_path.clone()).collect();

        let default_ops = DefaultEditOperations;
        let ops: &dyn EditOperations = match &self.options.operations {
            Some(custom) => custom.as_ref(),
            None => &default_ops,
        };
        let is_custom = self.options.operations.is_some();

        with_file_mutation_queues(&queue_paths, || async move {
            let check_aborted = || -> Result<(), String> {
                if signal.as_ref().is_some_and(AbortSignal::is_aborted) {
                    return Err("Operation aborted".to_string());
                }
                Ok(())
            };

            check_aborted()?;
            let chosen = find_editable_candidate(&candidates, ops, is_custom, &signal).await?;
            check_aborted()?;

            let bytes = ops
                .read_file(&chosen.absolute_path)
                .await
                .map_err(|e| format!("Failed to read file {}: {e}", chosen.spelling))?;
            check_aborted()?;

            let raw_content = String::from_utf8(bytes).map_err(|e| {
                format!(
                    "File {} is not valid UTF-8: {e}",
                    chosen.spelling
                )
            })?;

            let (bom, content) = split_bom(&raw_content);
            let normalized_content = normalize_to_lf(content);
            let applied =
                apply_edits_to_normalized_content(&normalized_content, &edits, &chosen.spelling)?;

            // Compute diff before writing so a diff failure never mutates disk
            let edit_diff = generate_edit_diff(
                &chosen.spelling,
                &applied.base_content,
                &applied.new_content,
                &applied.replacements,
                4,
            );
            check_aborted()?;

            let final_body = if content == normalized_content {
                applied.new_content
            } else {
                apply_replacements_to_original(content, &applied.replacements)
            };
            let final_content = format!("{bom}{final_body}");

            ops.write_file(&chosen.absolute_path, &final_content)
                .await
                .map_err(|e| format!("Failed to write file {}: {e}", chosen.spelling))?;
            check_aborted()?;

            let details = serde_json::to_value(&edit_diff).unwrap_or_else(|_| json!({}));
            Ok(AgentToolResult::text(format!(
                "Successfully replaced {} block(s) in {}.",
                edits.len(),
                chosen.spelling
            ))
            .with_details(details))
        })
        .await
    }
}

pub fn create_edit_tool(cwd: impl Into<PathBuf>) -> Arc<dyn AgentTool> {
    Arc::new(EditTool::new(cwd))
}
