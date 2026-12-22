//! Pi + DeepSeek Harness context compaction:
//! - Tool-pairing-balanced cut-point detection (works inside single-prompt 100+ turn tool loops)
//! - Capacity-scaled compaction budgets (`threshold_ratio`, `retain_ratio`, `headroom_tokens`)
//! - L2 pressure-gated batch tool-result pruner (UTF-8 safe, cache-preserving)
//! - L3 prefix-cache-reusing LLM summarization (`compact_with_warm_prefix`) + shrink gate

use std::collections::{BTreeSet, HashSet};

use pi_agent::AgentMessage;
use pi_ai::{
    calculate_context_tokens, complete_simple, get_system_message_text, now_millis,
    CacheRetention, ContentBlock, Context, Message, Model, SimpleStreamOptions, StopReason,
    TextContent, Tool, Usage, UserContent, UserContentBlock, UserMessage,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::session_manager::{
    build_context_entries, build_session_context, entry_to_context_messages,
    session_convert_to_llm, SessionEntry, COMPACTION_SUMMARY_PREFIX, COMPACTION_SUMMARY_SUFFIX,
};
use crate::SessionError;

pub const DEFAULT_RESERVE_TOKENS: usize = 16_384;
pub const DEFAULT_KEEP_RECENT_TOKENS: usize = 20_000;
pub const DEFAULT_THRESHOLD_RATIO: f64 = 0.80;
pub const DEFAULT_RETAIN_RATIO: f64 = 0.16;
pub const DEFAULT_HEADROOM_TOKENS: usize = 65_536;
pub const DEFAULT_PRUNE_THRESHOLD_CHARS: usize = 8_192;
pub const DEFAULT_PRUNE_HEAD_CHARS: usize = 4_096;
pub const DEFAULT_PRUNE_TAIL_CHARS: usize = 1_024;
pub const TOOL_RESULT_MAX_CHARS: usize = 2_000;
pub const TOOL_RESULT_PRUNE_MARKER: &str = "\n\n[... tool result middle pruned ...]\n\n";
const ESTIMATED_IMAGE_CHARS: usize = 4_800;
const MESSAGE_FRAMING_OVERHEAD_TOKENS: usize = 4;

pub const SUMMARIZATION_SYSTEM_PROMPT: &str = "You are a context summarization assistant. Your task is to read a conversation between a user and an AI assistant, then produce a structured summary following the exact format specified.\n\nDo NOT continue the conversation. Do NOT respond to any questions in the conversation. ONLY output the structured summary.";

pub const WARM_PREFIX_COMPACTION_INSTRUCTION: &str = "You are performing a CONTEXT CHECKPOINT COMPACTION. Create a handoff summary for another LLM that will resume the task.\n\nInclude:\n- Current progress and key decisions made\n- Important context, constraints, or user preferences\n- What remains to be done (clear next steps)\n- Any critical data, examples, or references needed to continue\n\nBe concise, structured, and focused on helping the next LLM seamlessly continue the work.\n\n- Output only the checkpoint text: do not call any tool.\n- If the conversation contains an earlier <summary> or <compacted-summary> block, preserve facts that are still true and merge newer information into this summary instead of copying it forward.";

const SUMMARIZATION_PROMPT: &str = r#"The messages above are a conversation to summarize. Create a structured context checkpoint summary that another LLM will use to continue the work.

Use this EXACT format:

## Goal
[What is the user trying to accomplish? Can be multiple items if the session covers different tasks.]

## Constraints & Preferences
- [Any constraints, preferences, or requirements mentioned by user]
- [Or "(none)" if none were mentioned]

## Progress
### Done
- [x] [Completed tasks/changes]

### In Progress
- [ ] [Current work]

### Blocked
- [Issues preventing progress, if any]

## Key Decisions
- **[Decision]**: [Brief rationale]

## Next Steps
1. [Ordered list of what should happen next]

## Critical Context
- [Any data, examples, or references needed to continue]
- [Or "(none)" if not applicable]

Keep each section concise. Preserve exact file paths, function names, and error messages."#;

const UPDATE_SUMMARIZATION_PROMPT: &str = r#"The messages above are NEW conversation messages to incorporate into the existing summary provided in <previous-summary> tags.

Update the existing structured summary with new information. RULES:
- PRESERVE all existing information from the previous summary
- ADD new progress, decisions, and context from the new messages
- UPDATE the Progress section: move items from "In Progress" to "Done" when completed
- UPDATE "Next Steps" based on what was accomplished
- PRESERVE exact file paths, function names, and error messages
- If something is no longer relevant, you may remove it

Use the EXACT format with ## Goal, ## Constraints & Preferences, ## Progress (### Done, ### In Progress, ### Blocked), ## Key Decisions, ## Next Steps, ## Critical Context."#;

fn default_threshold_ratio() -> f64 {
    DEFAULT_THRESHOLD_RATIO
}

fn default_retain_ratio() -> f64 {
    DEFAULT_RETAIN_RATIO
}

fn default_headroom_tokens() -> usize {
    DEFAULT_HEADROOM_TOKENS
}

/// Compaction thresholds and switches matching Pi + DeepSeek Harness defaults.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionSettings {
    pub enabled: bool,
    pub reserve_tokens: usize,
    pub keep_recent_tokens: usize,
    #[serde(default = "default_threshold_ratio")]
    pub threshold_ratio: f64,
    #[serde(default = "default_retain_ratio")]
    pub retain_ratio: f64,
    #[serde(default = "default_headroom_tokens")]
    pub headroom_tokens: usize,
}

impl Default for CompactionSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            reserve_tokens: DEFAULT_RESERVE_TOKENS,
            keep_recent_tokens: DEFAULT_KEEP_RECENT_TOKENS,
            threshold_ratio: DEFAULT_THRESHOLD_RATIO,
            retain_ratio: DEFAULT_RETAIN_RATIO,
            headroom_tokens: DEFAULT_HEADROOM_TOKENS,
        }
    }
}

/// Capacity-scaled compaction budget computed by [`CompactionSettings::effective_budget`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionBudget {
    pub threshold_tokens: usize,
    pub retain_tokens: usize,
    pub headroom_tokens: usize,
}

impl CompactionSettings {
    /// Compute capacity-scaled threshold and retain budgets for a given model window and max output cap.
    ///
    /// Uses DeepSeek Harness's formula `threshold = floor(min(W * threshold_ratio, W - O - B))`
    /// and `retain = floor((W - O) * retain_ratio)` when `W > O + B`, falling back cleanly to
    /// `W - reserve_tokens` and `keep_recent_tokens` for small test context windows.
    pub fn effective_budget(
        &self,
        context_window: usize,
        max_output_tokens: usize,
    ) -> CompactionBudget {
        let ratio = self.threshold_ratio.clamp(0.0, 1.0);
        let retain_ratio = self.retain_ratio.clamp(0.0, 1.0);

        if context_window > max_output_tokens.saturating_add(self.headroom_tokens) {
            let ratio_cap = ((context_window as f64) * ratio).floor().max(0.0) as usize;
            let pressure_budget = context_window - max_output_tokens - self.headroom_tokens;
            let threshold_tokens = ratio_cap.min(pressure_budget);
            let message_budget = context_window - max_output_tokens;
            let retain_tokens =
                ((message_budget as f64) * retain_ratio).floor().max(0.0) as usize;
            CompactionBudget {
                threshold_tokens,
                retain_tokens,
                headroom_tokens: self.headroom_tokens,
            }
        } else {
            // Small-window safe fallback (e.g. 500–64K test windows where W <= O + headroom)
            let threshold_tokens = if self.reserve_tokens > 0 {
                context_window.saturating_sub(self.reserve_tokens)
            } else {
                ((context_window as f64) * ratio).floor().max(0.0) as usize
            };
            let retain_tokens = if self.keep_recent_tokens < context_window {
                self.keep_recent_tokens
            } else {
                let message_budget = context_window.saturating_sub(max_output_tokens);
                ((message_budget as f64) * retain_ratio).floor().max(0.0) as usize
            };
            CompactionBudget {
                threshold_tokens,
                retain_tokens,
                headroom_tokens: self.headroom_tokens.min(context_window),
            }
        }
    }
}

/// Statistics returned by [`prune_oversized_tool_results`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PruneStats {
    pub pruned_count: usize,
    pub chars_before: usize,
    pub chars_after: usize,
    pub tokens_saved_estimate: usize,
}

/// Output of [`prune_oversized_tool_results`].
#[derive(Debug, Clone, PartialEq)]
pub struct PruneToolResultsOutput {
    pub messages: Vec<AgentMessage>,
    pub stats: PruneStats,
}

/// Warm-prefix context passed to [`compact_with_warm_prefix`] to maximize KV cache reuse.
#[derive(Debug, Clone, Default)]
pub struct WarmPrefixContext {
    pub system_prompt: Option<String>,
    pub tools: Vec<Tool>,
    pub session_id: Option<String>,
}

/// Result of [`find_cut_point`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CutPointResult {
    pub first_kept_entry_index: usize,
    pub turn_start_index: Option<usize>,
    pub is_split_turn: bool,
}

/// Pre-computed compaction input passed to [`compact`] or [`compact_with_warm_prefix`].
#[derive(Debug, Clone, PartialEq)]
pub struct CompactionPreparation {
    pub first_kept_entry_id: String,
    pub messages_to_summarize: Vec<AgentMessage>,
    pub tokens_before: usize,
    pub previous_summary: Option<String>,
    pub read_files: Vec<String>,
    pub modified_files: Vec<String>,
    pub settings: CompactionSettings,
}

/// Output produced by [`compact`] / [`compact_with_warm_prefix`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionResult {
    pub summary: String,
    pub first_kept_entry_id: String,
    pub tokens_before: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
}

/// Returns `true` when `settings.enabled` is true and `context_tokens > context_window - reserve_tokens`.
pub fn should_compact(
    context_tokens: usize,
    context_window: usize,
    settings: &CompactionSettings,
) -> bool {
    if !settings.enabled {
        return false;
    }
    context_tokens > context_window.saturating_sub(settings.reserve_tokens)
}

/// Returns `true` when `context_tokens` reaches the model's capacity-scaled threshold budget.
pub fn should_compact_for_budget(
    context_tokens: usize,
    context_window: usize,
    max_output_tokens: usize,
    settings: &CompactionSettings,
) -> bool {
    if !settings.enabled || context_window == 0 {
        return false;
    }
    let budget = settings.effective_budget(context_window, max_output_tokens);
    if context_window > max_output_tokens.saturating_add(settings.headroom_tokens) {
        context_tokens >= budget.threshold_tokens
    } else {
        context_tokens > budget.threshold_tokens
    }
}

fn estimate_user_blocks_chars(blocks: &[UserContentBlock]) -> usize {
    blocks
        .iter()
        .map(|b| match b {
            UserContentBlock::Text(t) => t.text.chars().count(),
            UserContentBlock::Image(_) => ESTIMATED_IMAGE_CHARS,
        })
        .sum()
}

/// Estimate token count for a single [`AgentMessage`] using Pi's chars/4 heuristic.
pub fn estimate_agent_message_tokens(msg: &AgentMessage) -> usize {
    let chars: usize = match msg {
        AgentMessage::Llm(Message::System(sys)) => {
            let mut c = get_system_message_text(sys).chars().count();
            if let Some(tools) = &sys.tools_added {
                c += serde_json::to_string(tools).map(|s| s.len()).unwrap_or(0);
            }
            c
        }
        AgentMessage::Llm(Message::User(u)) => match &u.content {
            UserContent::Text(s) => s.chars().count(),
            UserContent::Blocks(blocks) => estimate_user_blocks_chars(blocks),
        },
        AgentMessage::Llm(Message::Assistant(a)) => a
            .content
            .iter()
            .map(|b| match b {
                ContentBlock::Text(t) => t.text.chars().count(),
                ContentBlock::Thinking(th) => th.thinking.chars().count(),
                ContentBlock::ToolCall(tc) => {
                    tc.name.chars().count()
                        + serde_json::to_string(&tc.arguments)
                            .map(|s| s.len())
                            .unwrap_or(2)
                }
                ContentBlock::Image(_) => ESTIMATED_IMAGE_CHARS,
            })
            .sum(),
        AgentMessage::Llm(Message::ToolResult(tr)) => estimate_user_blocks_chars(&tr.content),
        AgentMessage::Custom(v) => {
            let role = v.get("role").and_then(Value::as_str).unwrap_or("");
            match role {
                "compactionSummary" => {
                    return estimate_framed_compaction_tokens(
                        v.get("summary").and_then(Value::as_str).unwrap_or(""),
                    );
                }
                "branchSummary" => v
                    .get("summary")
                    .and_then(Value::as_str)
                    .map(|s| s.chars().count())
                    .unwrap_or(0),
                "bashExecution" => {
                    if v.get("excludeFromContext")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                    {
                        0
                    } else {
                        let cmd = v.get("command").and_then(Value::as_str).unwrap_or("");
                        let out = v.get("output").and_then(Value::as_str).unwrap_or("");
                        cmd.chars().count() + out.chars().count()
                    }
                }
                _ => {
                    if let Some(s) = v.get("content").and_then(Value::as_str) {
                        s.chars().count()
                    } else {
                        v.to_string().chars().count()
                    }
                }
            }
        }
    };
    chars.div_ceil(4)
}

/// Estimate total context tokens for a slice of [`AgentMessage`]s, anchoring on the last valid assistant usage.
pub fn estimate_session_context_tokens(messages: &[AgentMessage]) -> usize {
    let mut last_usage: Option<(usize, usize)> = None;
    // A retained assistant's usage can still describe the much larger, pre-summary
    // transcript. Only subsequent requests can establish a fresh usage baseline.
    let mut compacted_at = None;
    for (idx, msg) in messages.iter().enumerate() {
        if msg.role() == "compactionSummary" {
            last_usage = None;
            compacted_at = Some(msg.timestamp());
        }
        if let AgentMessage::Llm(Message::Assistant(a)) = msg {
            if compacted_at.is_some_and(|at| a.timestamp <= at) {
                continue;
            }
            if a.stop_reason != StopReason::Aborted && a.stop_reason != StopReason::Error {
                let total = calculate_context_tokens(&a.usage) as usize;
                if total > 0 {
                    last_usage = Some((idx, total));
                }
            }
        }
    }

    match last_usage {
        Some((idx, usage_tokens)) => {
            let trailing: usize = messages[idx + 1..]
                .iter()
                .map(estimate_agent_message_tokens)
                .sum();
            usage_tokens.saturating_add(trailing)
        }
        None => messages.iter().map(estimate_agent_message_tokens).sum(),
    }
}

/// Estimate framed token count of a compaction checkpoint message for shrink-gate verification.
pub fn estimate_framed_compaction_tokens(summary: &str) -> usize {
    let framed_chars = COMPACTION_SUMMARY_PREFIX.chars().count()
        + summary.chars().count()
        + COMPACTION_SUMMARY_SUFFIX.chars().count();
    framed_chars.div_ceil(4) + MESSAGE_FRAMING_OVERHEAD_TOKENS
}

fn estimate_shadowed_tokens(messages: &[AgentMessage]) -> usize {
    messages
        .iter()
        .map(|m| estimate_agent_message_tokens(m) + MESSAGE_FRAMING_OVERHEAD_TOKENS)
        .sum()
}

fn compute_balanced_before_table(entries: &[SessionEntry]) -> Vec<bool> {
    let mut balanced = Vec::with_capacity(entries.len() + 1);
    let mut in_progress_ids: HashSet<String> = HashSet::new();
    let mut anonymous_in_progress: usize = 0;

    for entry in entries {
        balanced.push(in_progress_ids.is_empty() && anonymous_in_progress == 0);
        match entry {
            SessionEntry::Message {
                message: AgentMessage::Llm(Message::Assistant(a)),
                ..
            } => {
                for block in &a.content {
                    if let ContentBlock::ToolCall(tc) = block {
                        if tc.id.is_empty() {
                            anonymous_in_progress += 1;
                        } else {
                            in_progress_ids.insert(tc.id.clone());
                        }
                    }
                }
            }
            SessionEntry::Message {
                message: AgentMessage::Llm(Message::ToolResult(tr)),
                ..
            } => {
                if !tr.tool_call_id.is_empty() && in_progress_ids.remove(&tr.tool_call_id) {
                    // matched by exact tool_call_id
                } else if anonymous_in_progress > 0 {
                    anonymous_in_progress -= 1;
                } else if !in_progress_ids.is_empty() {
                    // Defensive fallback if IDs differed slightly
                    if let Some(first) = in_progress_ids.iter().next().cloned() {
                        in_progress_ids.remove(&first);
                    }
                }
            }
            SessionEntry::Message {
                message: AgentMessage::Llm(Message::User(_)),
                ..
            }
            | SessionEntry::BranchSummary { .. }
            | SessionEntry::Compaction { .. } => {
                // Fresh user turn / summary resets any abandoned/aborted tool-call tracking
                in_progress_ids.clear();
                anonymous_in_progress = 0;
            }
            _ => {}
        }
    }
    balanced.push(in_progress_ids.is_empty() && anonymous_in_progress == 0);
    balanced
}

/// Returns `true` iff tool call / tool result pairing is balanced immediately before `entries[idx]`.
pub fn tool_pairing_balanced_before(entries: &[SessionEntry], idx: usize) -> bool {
    let table = compute_balanced_before_table(entries);
    table[idx.min(entries.len())]
}

fn is_turn_start_entry(entry: &SessionEntry) -> bool {
    match entry {
        SessionEntry::Message { message, .. } => match message {
            AgentMessage::Llm(Message::User(_)) => true,
            AgentMessage::Custom(v) => {
                matches!(
                    v.get("role").and_then(Value::as_str),
                    Some("custom" | "branchSummary" | "compactionSummary" | "bashExecution")
                )
            }
            _ => false,
        },
        SessionEntry::BranchSummary { summary, .. } => !summary.is_empty(),
        _ => false,
    }
}

fn is_context_cut_candidate(entry: &SessionEntry) -> bool {
    match entry {
        SessionEntry::Compaction { .. } => false,
        SessionEntry::Message { message, .. } => match message {
            AgentMessage::Llm(Message::ToolResult(_)) | AgentMessage::Llm(Message::System(_)) => {
                false
            }
            AgentMessage::Llm(Message::User(_)) | AgentMessage::Llm(Message::Assistant(_)) => true,
            AgentMessage::Custom(_) => !entry_to_context_messages(entry).is_empty(),
        },
        SessionEntry::BranchSummary { summary, .. } => !summary.is_empty(),
        _ => false,
    }
}

/// Walk backwards from `end_idx` accumulating tokens until `keep_recent_tokens`,
/// stopping at ANY tool-pairing-balanced boundary (`in_progress_tool_calls == 0`),
/// never splitting an `Assistant(ToolCall)` from its matching `ToolResult` messages.
pub fn find_cut_point(
    entries: &[SessionEntry],
    start_idx: usize,
    end_idx: usize,
    keep_recent_tokens: usize,
) -> CutPointResult {
    let end = end_idx.min(entries.len());
    let start = start_idx.min(end);

    let balanced_before = compute_balanced_before_table(entries);
    let mut cut_points = Vec::new();
    for (i, entry) in entries.iter().enumerate().take(end).skip(start) {
        if balanced_before[i] && is_context_cut_candidate(entry) {
            cut_points.push(i);
        }
    }

    if cut_points.is_empty() {
        return CutPointResult {
            first_kept_entry_index: start,
            turn_start_index: None,
            is_split_turn: false,
        };
    }

    let mut cut_index = if keep_recent_tokens == 0 {
        // Keep only the final balanced entry/turn (maximal compaction)
        *cut_points.last().expect("non-empty cut points")
    } else {
        let mut accumulated = 0usize;
        let mut selected = cut_points[0];
        for i in (start..end).rev() {
            let entry_tokens: usize = entry_to_context_messages(&entries[i])
                .iter()
                .map(estimate_agent_message_tokens)
                .sum();
            if entry_tokens == 0 {
                continue;
            }
            accumulated = accumulated.saturating_add(entry_tokens);
            if accumulated >= keep_recent_tokens {
                // Walk backward to the nearest tool-pairing-balanced cut point <= i
                // so an oversized ToolResult is always kept together with its Assistant(ToolCall).
                selected = cut_points
                    .iter()
                    .copied()
                    .rev()
                    .find(|&candidate| candidate <= i)
                    .unwrap_or(cut_points[0]);
                break;
            }
        }
        selected
    };

    // Include immediately preceding non-context metadata entries (model/thinking/label/session_info)
    while cut_index > start {
        let prev = &entries[cut_index - 1];
        if matches!(prev, SessionEntry::Compaction { .. })
            || !entry_to_context_messages(prev).is_empty()
        {
            break;
        }
        cut_index -= 1;
    }

    let starts_turn = is_turn_start_entry(&entries[cut_index]);
    let turn_start_index = if starts_turn {
        None
    } else {
        (start..cut_index)
            .rev()
            .find(|&i| is_turn_start_entry(&entries[i]))
    };

    CutPointResult {
        first_kept_entry_index: cut_index,
        turn_start_index,
        is_split_turn: !starts_turn && turn_start_index.is_some(),
    }
}

/// Pressure-gated batch pruner that middle-trims oversized `ToolResult` text blocks (UTF-8 char-safe).
///
/// Never alters `User`, `Assistant`, `System`, or `Custom` messages, nor `ToolResult` messages
/// whose combined text character length is `<= threshold_chars`.
pub fn prune_oversized_tool_results(
    messages: &[AgentMessage],
    threshold_chars: usize,
    head_chars: usize,
    tail_chars: usize,
) -> PruneToolResultsOutput {
    let mut out = Vec::with_capacity(messages.len());
    let mut stats = PruneStats::default();

    for msg in messages {
        if let AgentMessage::Llm(Message::ToolResult(tr)) = msg {
            let mut joined = String::new();
            let mut preserved_images = Vec::new();
            for block in &tr.content {
                match block {
                    UserContentBlock::Text(t) => joined.push_str(&t.text),
                    UserContentBlock::Image(img) => {
                        preserved_images.push(UserContentBlock::Image(img.clone()));
                    }
                }
            }

            let total_chars = joined.chars().count();
            if total_chars > threshold_chars {
                let head: String = joined.chars().take(head_chars).collect();
                let skip_for_tail = total_chars.saturating_sub(tail_chars);
                let tail: String = joined.chars().skip(skip_for_tail).collect();
                let pruned_text = format!("{head}{TOOL_RESULT_PRUNE_MARKER}{tail}");
                let pruned_chars = pruned_text.chars().count();

                if pruned_chars < total_chars {
                    let mut new_tr = tr.clone();
                    let mut new_content =
                        vec![UserContentBlock::Text(TextContent::new(pruned_text))];
                    new_content.extend(preserved_images);
                    new_tr.content = new_content;

                    stats.pruned_count += 1;
                    stats.chars_before += total_chars;
                    stats.chars_after += pruned_chars;
                    stats.tokens_saved_estimate +=
                        total_chars.div_ceil(4).saturating_sub(pruned_chars.div_ceil(4));

                    out.push(AgentMessage::Llm(Message::ToolResult(new_tr)));
                    continue;
                }
            }
        }
        out.push(msg.clone());
    }

    PruneToolResultsOutput {
        messages: out,
        stats,
    }
}

fn truncate_for_summary(text: &str, max_chars: usize) -> String {
    let total_chars = text.chars().count();
    if total_chars <= max_chars {
        return text.to_string();
    }
    let head: String = text.chars().take(max_chars).collect();
    let truncated = total_chars - max_chars;
    format!("{head}\n\n[... {truncated} more characters truncated]")
}

fn user_blocks_text(blocks: &[UserContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(|b| match b {
            UserContentBlock::Text(t) => Some(t.text.as_str()),
            UserContentBlock::Image(_) => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

/// Serialize conversation messages into structured `[User]`, `[Assistant]`, `[Assistant thinking]`,
/// `[Assistant tool calls]`, and `[Tool result]` blocks (truncating tool results past 2000 chars).
pub fn serialize_conversation(messages: &[AgentMessage]) -> String {
    let llm_messages = session_convert_to_llm(messages);
    let mut parts = Vec::new();

    for msg in &llm_messages {
        match msg {
            Message::User(u) => {
                let text = match &u.content {
                    UserContent::Text(s) => s.clone(),
                    UserContent::Blocks(blocks) => user_blocks_text(blocks),
                };
                if !text.is_empty() {
                    parts.push(format!("[User]: {text}"));
                }
            }
            Message::Assistant(a) => {
                let mut thinking_parts = Vec::new();
                let mut text_parts = Vec::new();
                let mut tool_calls = Vec::new();

                for block in &a.content {
                    match block {
                        ContentBlock::Thinking(th) if !th.thinking.is_empty() => {
                            thinking_parts.push(th.thinking.as_str());
                        }
                        ContentBlock::Text(t) if !t.text.is_empty() => {
                            text_parts.push(t.text.as_str());
                        }
                        ContentBlock::ToolCall(tc) => {
                            let args_str = tc
                                .arguments
                                .iter()
                                .map(|(k, v)| {
                                    let val = serde_json::to_string(v).unwrap_or_default();
                                    format!("{k}={val}")
                                })
                                .collect::<Vec<_>>()
                                .join(", ");
                            tool_calls.push(format!("{}({args_str})", tc.name));
                        }
                        _ => {}
                    }
                }

                if !thinking_parts.is_empty() {
                    parts.push(format!(
                        "[Assistant thinking]: {}",
                        thinking_parts.join("\n")
                    ));
                }
                if !text_parts.is_empty() {
                    parts.push(format!("[Assistant]: {}", text_parts.join("\n")));
                }
                if !tool_calls.is_empty() {
                    parts.push(format!("[Assistant tool calls]: {}", tool_calls.join("; ")));
                }
            }
            Message::ToolResult(tr) => {
                let text = user_blocks_text(&tr.content);
                if !text.is_empty() {
                    let truncated = truncate_for_summary(&text, TOOL_RESULT_MAX_CHARS);
                    parts.push(format!("[Tool result]: {truncated}"));
                }
            }
            Message::System(_) => {}
        }
    }

    parts.join("\n\n")
}

fn extract_file_ops(
    messages: &[AgentMessage],
    prev_details: Option<&Value>,
) -> (Vec<String>, Vec<String>) {
    let mut read_set: BTreeSet<String> = BTreeSet::new();
    let mut modified_set: BTreeSet<String> = BTreeSet::new();

    if let Some(details) = prev_details {
        if let Some(arr) = details.get("readFiles").and_then(Value::as_array) {
            for v in arr {
                if let Some(p) = v.as_str() {
                    read_set.insert(p.to_string());
                }
            }
        }
        if let Some(arr) = details.get("modifiedFiles").and_then(Value::as_array) {
            for v in arr {
                if let Some(p) = v.as_str() {
                    modified_set.insert(p.to_string());
                }
            }
        }
    }

    for msg in messages {
        if let AgentMessage::Llm(Message::Assistant(a)) = msg {
            for block in &a.content {
                if let ContentBlock::ToolCall(tc) = block {
                    if let Some(path) = tc.arguments.get("path").and_then(Value::as_str) {
                        match tc.name.as_str() {
                            "read" => {
                                read_set.insert(path.to_string());
                            }
                            "write" | "edit" => {
                                modified_set.insert(path.to_string());
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    }

    let read_files: Vec<String> = read_set
        .into_iter()
        .filter(|p| !modified_set.contains(p))
        .collect();
    let modified_files: Vec<String> = modified_set.into_iter().collect();
    (read_files, modified_files)
}

fn format_file_operations(read_files: &[String], modified_files: &[String]) -> String {
    let mut sections = Vec::new();
    if !read_files.is_empty() {
        sections.push(format!("<read-files>\n{}\n</read-files>", read_files.join("\n")));
    }
    if !modified_files.is_empty() {
        sections.push(format!(
            "<modified-files>\n{}\n</modified-files>",
            modified_files.join("\n")
        ));
    }
    if sections.is_empty() {
        String::new()
    } else {
        format!("\n\n{}", sections.join("\n\n"))
    }
}

/// Extract messages to summarize, cut boundary, prior summary, and file ops from a branch path.
pub fn prepare_compaction(
    path_entries: &[SessionEntry],
    settings: &CompactionSettings,
) -> Option<CompactionPreparation> {
    prepare_compaction_with_keep_recent(path_entries, settings, settings.keep_recent_tokens)
}

/// Prepare compaction using an explicit `keep_recent_tokens` override (e.g. `0` for overflow recovery
/// or `budget.retain_tokens` for capacity-scaled compaction).
pub fn prepare_compaction_with_keep_recent(
    path_entries: &[SessionEntry],
    settings: &CompactionSettings,
    keep_recent_tokens: usize,
) -> Option<CompactionPreparation> {
    if path_entries.is_empty() {
        return None;
    }
    if matches!(path_entries.last(), Some(SessionEntry::Compaction { .. })) {
        return None;
    }

    let leaf_id = path_entries.last().map(SessionEntry::id);
    let active_entries = build_context_entries(path_entries, leaf_id);
    if active_entries.is_empty() {
        return None;
    }

    let (previous_summary, prev_details, boundary_start) = match active_entries.first() {
        Some(SessionEntry::Compaction {
            summary, details, ..
        }) => (Some(summary.clone()), details.as_ref(), 1usize),
        _ => (None, None, 0usize),
    };

    let ctx = build_session_context(path_entries, leaf_id);
    let tokens_before = estimate_session_context_tokens(&ctx.messages);

    let cut = find_cut_point(
        &active_entries,
        boundary_start,
        active_entries.len(),
        keep_recent_tokens,
    );

    let first_kept_entry = active_entries.get(cut.first_kept_entry_index)?;
    let first_kept_entry_id = first_kept_entry.id().to_string();

    let mut messages_to_summarize = Vec::new();
    for entry in &active_entries[boundary_start..cut.first_kept_entry_index] {
        if matches!(entry, SessionEntry::Compaction { .. }) {
            continue;
        }
        for msg in entry_to_context_messages(entry) {
            if msg.role() != "system" {
                messages_to_summarize.push(msg);
            }
        }
    }

    if messages_to_summarize.is_empty() {
        return None;
    }

    let (read_files, modified_files) = extract_file_ops(&messages_to_summarize, prev_details);

    Some(CompactionPreparation {
        first_kept_entry_id,
        messages_to_summarize,
        tokens_before,
        previous_summary,
        read_files,
        modified_files,
        settings: *settings,
    })
}

fn validate_and_finalize_summary(
    response: pi_ai::AssistantMessage,
    preparation: &CompactionPreparation,
    enforce_shrink_gate: bool,
) -> Result<CompactionResult, SessionError> {
    match response.stop_reason {
        StopReason::Error => {
            return Err(SessionError::Compaction(format!(
                "Summarization failed: {}",
                response
                    .error_message
                    .unwrap_or_else(|| "Unknown error".to_string())
            )));
        }
        StopReason::Length => {
            return Err(SessionError::Compaction(
                "Summarization failed: generation hit the token cap and the summary is incomplete"
                    .to_string(),
            ));
        }
        StopReason::Aborted => {
            return Err(SessionError::Compaction(
                "Summarization aborted".to_string(),
            ));
        }
        _ => {}
    }

    if response
        .content
        .iter()
        .any(|b| matches!(b, ContentBlock::ToolCall(_)))
    {
        return Err(SessionError::Compaction(
            "Summarization attempted to call a tool".to_string(),
        ));
    }

    let mut summary = response
        .content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("");

    if summary.trim().is_empty() {
        return Err(SessionError::Compaction(
            "Summarization produced empty summary".to_string(),
        ));
    }

    summary.push_str(&format_file_operations(
        &preparation.read_files,
        &preparation.modified_files,
    ));

    if enforce_shrink_gate {
        let shadowed_tokens = estimate_shadowed_tokens(&preparation.messages_to_summarize);
        let framed_tokens = estimate_framed_compaction_tokens(&summary);
        if framed_tokens >= shadowed_tokens {
            return Err(SessionError::Compaction(format!(
                "Compaction summary did not shrink context ({framed_tokens} >= {shadowed_tokens} tokens)"
            )));
        }
    }

    let details = json!({
        "readFiles": preparation.read_files,
        "modifiedFiles": preparation.modified_files,
    });

    Ok(CompactionResult {
        summary,
        first_kept_entry_id: preparation.first_kept_entry_id.clone(),
        tokens_before: preparation.tokens_before,
        details: Some(details),
        usage: Some(response.usage),
    })
}

/// Run LLM summarization via [`pi_ai::complete_simple`] using flattened `<conversation>` text.
pub async fn compact(
    preparation: &CompactionPreparation,
    model: &Model,
    options: Option<&SimpleStreamOptions>,
    custom_instructions: Option<&str>,
) -> Result<CompactionResult, SessionError> {
    let conversation_text = serialize_conversation(&preparation.messages_to_summarize);

    let mut instructions = if preparation.previous_summary.is_some() {
        UPDATE_SUMMARIZATION_PROMPT.to_string()
    } else {
        SUMMARIZATION_PROMPT.to_string()
    };
    if let Some(extra) = custom_instructions {
        if !extra.trim().is_empty() {
            instructions.push_str("\n\nAdditional focus: ");
            instructions.push_str(extra.trim());
        }
    }

    let mut prompt = format!("<conversation>\n{conversation_text}\n</conversation>\n\n");
    if let Some(prev) = &preparation.previous_summary {
        prompt.push_str(&format!("<previous-summary>\n{prev}\n</previous-summary>\n\n"));
    }
    prompt.push_str(&instructions);

    let context = Context {
        system_prompt: Some(SUMMARIZATION_SYSTEM_PROMPT.to_string()),
        messages: vec![Message::User(UserMessage {
            content: UserContent::Blocks(vec![UserContentBlock::Text(TextContent::new(prompt))]),
            timestamp: now_millis(),
        })],
        tools: None,
    };

    let mut req_opts = options.cloned().unwrap_or_default();
    if req_opts.base.cache_retention.is_none() {
        req_opts.base.cache_retention = Some(CacheRetention::None);
    }

    let response = complete_simple(model, &context, Some(&req_opts)).await?;
    validate_and_finalize_summary(response, preparation, true)
}

/// Run warm-prefix-reusing LLM compaction with lexicographically sorted tools, `CacheRetention::Short`,
/// preserved `session_id`, and a strict shrink gate (`framed_tokens < shadowed_tokens`).
pub async fn compact_with_warm_prefix(
    preparation: &CompactionPreparation,
    warm_prefix: &WarmPrefixContext,
    model: &Model,
    options: Option<&SimpleStreamOptions>,
    custom_instructions: Option<&str>,
) -> Result<CompactionResult, SessionError> {
    let mut sorted_tools = warm_prefix.tools.clone();
    sorted_tools.sort_by(|a, b| a.name.cmp(&b.name));

    let mut messages = session_convert_to_llm(&preparation.messages_to_summarize);

    // If there was a previous summary that wasn't already inside `messages_to_summarize`,
    // prepend it as a framed compaction summary so iterative compaction preserves earlier facts.
    if let Some(prev) = &preparation.previous_summary {
        let already_present = messages.iter().any(|m| match m {
            Message::User(u) => match &u.content {
                UserContent::Text(s) => s.contains(prev),
                UserContent::Blocks(b) => b.iter().any(|blk| match blk {
                    UserContentBlock::Text(t) => t.text.contains(prev),
                    _ => false,
                }),
            },
            _ => false,
        });
        if !already_present {
            messages.insert(
                0,
                Message::User(UserMessage {
                    content: UserContent::Blocks(vec![UserContentBlock::Text(TextContent::new(
                        format!("{COMPACTION_SUMMARY_PREFIX}{prev}{COMPACTION_SUMMARY_SUFFIX}"),
                    ))]),
                    timestamp: now_millis(),
                }),
            );
        }
    }

    let mut instruction = WARM_PREFIX_COMPACTION_INSTRUCTION.to_string();
    if let Some(extra) = custom_instructions {
        if !extra.trim().is_empty() {
            instruction.push_str("\n\nAdditional focus: ");
            instruction.push_str(extra.trim());
        }
    }

    messages.push(Message::User(UserMessage {
        content: UserContent::Blocks(vec![UserContentBlock::Text(TextContent::new(instruction))]),
        timestamp: now_millis(),
    }));

    let context = Context {
        system_prompt: warm_prefix.system_prompt.clone(),
        messages,
        tools: if sorted_tools.is_empty() {
            None
        } else {
            Some(sorted_tools)
        },
    };

    let mut req_opts = options.cloned().unwrap_or_default();
    req_opts.base.cache_retention = Some(CacheRetention::Short);
    if let Some(sid) = &warm_prefix.session_id {
        req_opts.base.session_id = Some(sid.clone());
    }
    if req_opts.base.max_tokens.is_none() && preparation.settings.headroom_tokens > 0 {
        let cap = if model.max_tokens > 0 {
            (model.max_tokens as usize).min(preparation.settings.headroom_tokens)
        } else {
            preparation.settings.headroom_tokens
        };
        if cap > 0 {
            req_opts.base.max_tokens = Some(cap as u64);
        }
    }

    let response = complete_simple(model, &context, Some(&req_opts)).await?;
    validate_and_finalize_summary(response, preparation, true)
}
