//! Early 60% Soft Compaction + 95% Hard Line + 256 KiB Tool-Result Watermark + 6-Share Rebuild Budget.
//!
//! Directly implements MiniMax Bunny's context hygiene discipline:
//! - `effective_window E = window - min(max_output, window / 4)`
//! - **Soft Line `S = 0.60 * E`**: triggers proactive compaction BEFORE the model enters attention degradation
//! - **Hard Line `H = 0.95 * E`**: triggers emergency zero-LLM truncation strictly `<= S`
//! - **Tool-Result Watermark = 256 KiB**: single oversized tool outputs shrink immediately preserving head + tail
//! - **6-Share Rebuild Budget `B = min(0.20 * S, 25_000)`**:
//!   - Header 58%: `summary 30%`, `ledger 10%` (further split **70% rules / 30% open questions**), `spaces 10%`, `status 8%`
//!   - Retained 42%: `recent_turns 22%`, `user_words 20%`

use crate::bunny::disk::estimate_tokens_fast;
use serde::{Deserialize, Serialize};

pub const TOOL_RESULT_WATERMARK_BYTES: usize = 256 * 1024;
pub const MAX_REBUILD_BUDGET_TOKENS: usize = 25_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionLevel {
    Healthy,
    SoftCompact,
    HardEmergency,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionThresholds {
    pub context_window: usize,
    pub max_output_tokens: usize,
    pub effective_window: usize,
    pub soft_line: usize,
    pub hard_line: usize,
    pub rebuild_budget: usize,
    pub tool_watermark_bytes: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RebuildShares {
    pub total: usize,
    // Header 58%
    pub summary: usize,       // 30%
    pub ledger: usize,        // 10% (70% rules / 30% open_questions)
    pub ledger_rules: usize,  // 7%
    pub ledger_questions: usize, // 3%
    pub spaces: usize,        // 10%
    pub status: usize,        // 8%
    // Retained 42%
    pub recent_turns: usize,  // 22%
    pub user_words: usize,    // 20%
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CompactionStatus {
    pub level: CompactionLevel,
    pub used_tokens: usize,
    pub utilization_pct: f64,
    pub thresholds: CompactionThresholds,
    pub shares: RebuildShares,
    pub oversized_tool_results: usize,
    pub saved_tokens: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CompactionInput {
    pub context_window: usize,
    pub max_output_tokens: usize,
    pub summary: String,
    pub ledger_rules: Vec<String>,
    pub ledger_open_questions: Vec<String>,
    pub active_space_briefs: Vec<String>,
    pub status_line: String,
    pub turns: Vec<(String, String)>, // (role, content)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CompactedContext {
    pub status: CompactionStatus,
    pub header_block: String,
    pub retained_turns: Vec<(String, String)>,
    pub dropped_turns: usize,
    pub original_tokens: usize,
    pub compacted_tokens: usize,
}

#[inline]
pub fn compute_thresholds(context_window: usize, max_output_tokens: usize) -> CompactionThresholds {
    let win = context_window.max(4_096);
    let reserve = max_output_tokens.min(win / 4);
    let effective = win.saturating_sub(reserve);
    let soft_line = effective * 60 / 100;
    let hard_line = effective * 95 / 100;
    let rebuild_budget = (soft_line * 20 / 100).min(MAX_REBUILD_BUDGET_TOKENS);
    CompactionThresholds {
        context_window: win,
        max_output_tokens: max_output_tokens,
        effective_window: effective,
        soft_line,
        hard_line,
        rebuild_budget,
        tool_watermark_bytes: TOOL_RESULT_WATERMARK_BYTES,
    }
}

#[inline]
pub fn compute_shares(rebuild_budget: usize) -> RebuildShares {
    let summary = rebuild_budget * 30 / 100;
    let ledger = rebuild_budget * 10 / 100;
    let ledger_rules = ledger * 70 / 100;
    let ledger_questions = ledger.saturating_sub(ledger_rules);
    let spaces = rebuild_budget * 10 / 100;
    let status = rebuild_budget * 8 / 100;
    let recent_turns = rebuild_budget * 22 / 100;
    let user_words = rebuild_budget.saturating_sub(summary + ledger + spaces + status + recent_turns);
    RebuildShares {
        total: rebuild_budget,
        summary,
        ledger,
        ledger_rules,
        ledger_questions,
        spaces,
        status,
        recent_turns,
        user_words,
    }
}

/// Shrinks any single tool output exceeding 256 KiB, preserving head + tail + truncation marker.
pub fn guard_tool_result(raw: &str) -> (String, bool) {
    if raw.len() <= TOOL_RESULT_WATERMARK_BYTES {
        return (raw.to_string(), false);
    }
    let head_bytes = 8 * 1024;
    let tail_bytes = 4 * 1024;
    let head_end = floor_char_boundary(raw, head_bytes);
    let tail_start = ceil_char_boundary(raw, raw.len().saturating_sub(tail_bytes));
    let shrunk = format!(
        "{}\n\n... [Bunny 256 KiB 工具水位线截断：原始大小 {} 字节，已保留首尾关键输出] ...\n\n{}",
        &raw[..head_end],
        raw.len(),
        &raw[tail_start..]
    );
    (shrunk, true)
}

/// Evaluates utilization and runs deterministic 6-share compaction (or zero-LLM emergency rebuild)
/// whenever `used_tokens >= soft_line`, strictly guaranteeing `compacted_tokens <= soft_line`.
pub fn evaluate_and_compact(input: &CompactionInput) -> CompactedContext {
    let thresholds = compute_thresholds(input.context_window, input.max_output_tokens);
    let shares = compute_shares(thresholds.rebuild_budget);

    let mut oversized = 0usize;
    let mut guarded_turns: Vec<(String, String)> = Vec::with_capacity(input.turns.len());
    let mut original_tokens = estimate_tokens_fast(&input.summary) + estimate_tokens_fast(&input.status_line);
    for r in &input.ledger_rules {
        original_tokens += estimate_tokens_fast(r);
    }
    for q in &input.ledger_open_questions {
        original_tokens += estimate_tokens_fast(q);
    }
    for s in &input.active_space_briefs {
        original_tokens += estimate_tokens_fast(s);
    }
    for (role, content) in &input.turns {
        original_tokens += estimate_tokens_fast(content);
        if role == "tool" && content.len() > TOOL_RESULT_WATERMARK_BYTES {
            let (shrunk, did) = guard_tool_result(content);
            if did {
                oversized += 1;
            }
            guarded_turns.push((role.clone(), shrunk));
        } else {
            guarded_turns.push((role.clone(), content.clone()));
        }
    }

    let level = if original_tokens >= thresholds.hard_line {
        CompactionLevel::HardEmergency
    } else if original_tokens >= thresholds.soft_line {
        CompactionLevel::SoftCompact
    } else {
        CompactionLevel::Healthy
    };

    let utilization_pct = if thresholds.effective_window > 0 {
        (original_tokens as f64 / thresholds.effective_window as f64) * 100.0
    } else {
        0.0
    };

    if level == CompactionLevel::Healthy && oversized == 0 {
        return CompactedContext {
            status: CompactionStatus {
                level,
                used_tokens: original_tokens,
                utilization_pct,
                thresholds,
                shares,
                oversized_tool_results: 0,
                saved_tokens: 0,
            },
            header_block: String::new(),
            retained_turns: guarded_turns,
            dropped_turns: 0,
            original_tokens,
            compacted_tokens: original_tokens,
        };
    }

    // Build 58% Header: summary (30%) + ledger (10% = 70% rules / 30% open questions) + spaces (10%) + status (8%)
    let summary_part = truncate_to_tokens(&input.summary, shares.summary);
    let rules_part = join_within_tokens(&input.ledger_rules, shares.ledger_rules);
    let questions_part = join_within_tokens(&input.ledger_open_questions, shares.ledger_questions);
    let spaces_part = join_within_tokens(&input.active_space_briefs, shares.spaces);
    let status_part = truncate_to_tokens(&input.status_line, shares.status);

    let mut header = String::with_capacity(2048);
    header.push_str("## [Bunny 60% 软压缩工作台摘要]\n");
    if !summary_part.is_empty() {
        header.push_str("### 阶段摘要\n");
        header.push_str(&summary_part);
        header.push('\n');
    }
    if !rules_part.is_empty() || !questions_part.is_empty() {
        header.push_str("### 工作态账本 (70% 约束 / 30% 待定)\n");
        if !rules_part.is_empty() {
            header.push_str("**已确立约束/纠偏**：\n");
            header.push_str(&rules_part);
            header.push('\n');
        }
        if !questions_part.is_empty() {
            header.push_str("**待定问题**：\n");
            header.push_str(&questions_part);
            header.push('\n');
        }
    }
    if !spaces_part.is_empty() {
        header.push_str("### 活跃事项空间\n");
        header.push_str(&spaces_part);
        header.push('\n');
    }
    if !status_part.is_empty() {
        header.push_str("### 运行态势\n");
        header.push_str(&status_part);
        header.push('\n');
    }

    // Build 42% Retained: recent turns (22%) + verbatim user words (20%)
    let mut kept_indices = vec![false; guarded_turns.len()];
    let mut recent_used = 0usize;
    for idx in (0..guarded_turns.len()).rev() {
        let t = estimate_tokens_fast(&guarded_turns[idx].1);
        if recent_used + t <= shares.recent_turns || idx + 1 == guarded_turns.len() {
            kept_indices[idx] = true;
            recent_used += t;
        } else {
            break;
        }
    }
    // Preserve verbatim user instructions from earlier turns within the 20% user_words budget
    let mut user_used = 0usize;
    for idx in (0..guarded_turns.len()).rev() {
        if kept_indices[idx] {
            continue;
        }
        if guarded_turns[idx].0 == "user" {
            let t = estimate_tokens_fast(&guarded_turns[idx].1);
            if user_used + t <= shares.user_words {
                kept_indices[idx] = true;
                user_used += t;
            }
        }
    }

    let mut retained = Vec::new();
    let mut dropped = 0usize;
    for (i, turn) in guarded_turns.into_iter().enumerate() {
        if kept_indices[i] {
            retained.push(turn);
        } else {
            dropped += 1;
        }
    }

    // Zero-LLM Emergency Guarantee: strictly clamp compacted_tokens <= soft_line!
    let mut compacted_tokens = estimate_tokens_fast(&header)
        + retained.iter().map(|(_, c)| estimate_tokens_fast(c)).sum::<usize>();
    while compacted_tokens > thresholds.soft_line && retained.len() > 1 {
        let removed = retained.remove(0);
        dropped += 1;
        compacted_tokens = compacted_tokens.saturating_sub(estimate_tokens_fast(&removed.1));
    }
    if compacted_tokens > thresholds.soft_line {
        let allowed_last = thresholds
            .soft_line
            .saturating_sub(estimate_tokens_fast(&header))
            .max(64);
        if let Some(last) = retained.last_mut() {
            last.1 = truncate_to_tokens(&last.1, allowed_last);
        }
        compacted_tokens = estimate_tokens_fast(&header)
            + retained.iter().map(|(_, c)| estimate_tokens_fast(c)).sum::<usize>();
    }

    let saved_tokens = original_tokens.saturating_sub(compacted_tokens);
    CompactedContext {
        status: CompactionStatus {
            level,
            used_tokens: original_tokens,
            utilization_pct,
            thresholds,
            shares,
            oversized_tool_results: oversized,
            saved_tokens,
        },
        header_block: header,
        retained_turns: retained,
        dropped_turns: dropped,
        original_tokens,
        compacted_tokens,
    }
}

pub fn truncate_to_tokens(text: &str, max_tokens: usize) -> String {
    if max_tokens == 0 || text.is_empty() {
        return String::new();
    }
    if estimate_tokens_fast(text) <= max_tokens {
        return text.to_string();
    }
    let mut out = String::new();
    let mut cjk = 0usize;
    let mut ascii = 0usize;
    for ch in text.chars() {
        if ch.is_ascii() {
            ascii += 1;
        } else {
            cjk += 1;
        }
        let est = ((cjk * 2 + 2) / 3) + ((ascii + 3) / 4);
        if est > max_tokens {
            break;
        }
        out.push(ch);
    }
    out
}

pub fn join_within_tokens(items: &[String], max_tokens: usize) -> String {
    if max_tokens == 0 || items.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0usize;
    for item in items {
        let line = format!("- {}\n", item.trim());
        let t = estimate_tokens_fast(&line);
        if used + t > max_tokens {
            if out.is_empty() {
                out.push_str(&truncate_to_tokens(&line, max_tokens));
            }
            break;
        }
        out.push_str(&line);
        used += t;
    }
    out
}

#[inline]
fn floor_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

#[inline]
fn ceil_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx < s.len() && !s.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn soft_compaction_triggers_at_60pct_and_enforces_70_30_ledger_split() {
        let th = compute_thresholds(100_000, 16_000);
        // reserve = min(16000, 25000) = 16000 -> E = 84000 -> S = 50400 -> H = 79800 -> B = 10080
        assert_eq!(th.effective_window, 84_000);
        assert_eq!(th.soft_line, 50_400);
        assert_eq!(th.hard_line, 79_800);
        assert_eq!(th.rebuild_budget, 10_080);

        let shares = compute_shares(th.rebuild_budget);
        assert_eq!(shares.ledger, 1_008);
        assert_eq!(shares.ledger_rules, 705);
        assert_eq!(shares.ledger_questions, 303);

        // Simulate 65% context load + an oversized 300 KiB tool output
        let big_tool = "X".repeat(300 * 1024);
        let mut turns = vec![("tool".to_string(), big_tool)];
        for i in 0..80 {
            turns.push((
                if i % 2 == 0 { "user" } else { "assistant" }.to_string(),
                format!("Turn {i}: 详细讨论项目架构与性能指标，确保 60% 软压缩能保留关键用户原话。"),
            ));
        }
        let res = evaluate_and_compact(&CompactionInput {
            context_window: 100_000,
            max_output_tokens: 16_000,
            summary: "阶段总结：已完成 Rust Tokio 重构方案定型。".to_string(),
            ledger_rules: vec!["严禁使用 Arc<Mutex<Node>> 链表".to_string()],
            ledger_open_questions: vec!["HTTP/2 与 Keep-Alive 吞吐上限".to_string()],
            active_space_briefs: vec!["Space[rust-refactoring]: 推进 Tokio+Bunny".to_string()],
            status_line: "active_assignments=2/20".to_string(),
            turns,
        });
        assert_ne!(res.status.level, CompactionLevel::Healthy);
        assert_eq!(res.status.oversized_tool_results, 1);
        assert!(res.compacted_tokens <= th.soft_line);
        assert!(res.status.saved_tokens > 50_000);
        assert!(res.header_block.contains("70% 约束 / 30% 待定"));
    }
}
