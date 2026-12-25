//! Dual-Column FTS5 (`words` + `chars` CJK fallback), Time-Decayed BM25, Zero-Token Rare-Word Precheck,
//! & Surrounding-Rounds Verbatim Conversation Read (`conversation_read(around=3)`).
//!
//! Directly solves the two classic memory-search failure modes documented in MiniMax Bunny:
//! 1. **Self-Match Prevention**: `exclude_msg_ids` + `before_ms` filters ensure the incoming user prompt
//!    NEVER matches itself in history.
//! 2. **Veto / Reversal Recall**: `conversation_read(session_id, msg_id, around=3)` returns the verbatim
//!    message plus up to 3 readable neighboring turns before & after (skipping `tool`/`card` noise), so
//!    finding a proposal ALWAYS retrieves the immediate next-turn rejection/veto!

use crate::bunny::disk::{clamp_chars, estimate_tokens_fast};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

pub const PRECHECK_MAX_TERMS: usize = 12;
pub const PRECHECK_MAX_POINTERS: usize = 3;
pub const PRECHECK_MAX_TOKENS: usize = 400;
pub const PRECHECK_SNIPPET_CHARS: usize = 140;
pub const TIME_DECAY_HALF_LIFE_DAYS: f64 = 30.0;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BunnySearchHit {
    pub msg_id: i64,
    pub session_id: String,
    pub role: String,
    pub content: String,
    pub created_ms: i64,
    pub bm25_score: f64,
    pub decayed_score: f64,
    pub matched_column: String, // "words_and" | "words_or" | "chars_cjk"
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrecheckPointer {
    pub msg_id: i64,
    pub session_id: String,
    pub role: String,
    pub matched_term: String,
    pub doc_freq: usize,
    pub snippet: String,
    pub original_chars: usize,
    pub truncated: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PrecheckResult {
    pub extracted_terms: Vec<String>,
    pub pointers: Vec<PrecheckPointer>,
    pub injected_block: String,
    pub injected_tokens: usize,
    pub elapsed_us: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationTurn {
    pub msg_id: i64,
    pub session_id: String,
    pub role: String,
    pub content: String,
    pub created_ms: i64,
    pub is_target: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ConversationReadResult {
    pub session_id: String,
    pub target_msg_id: i64,
    pub around: usize,
    pub turns: Vec<ConversationTurn>,
    pub elapsed_us: u64,
}

/// Converts text into CJK-friendly space-separated character unigrams + ASCII tokens for `bunny_fts.chars`.
pub fn build_cjk_chars_column(text: &str) -> String {
    if text.is_ascii() {
        return text.to_ascii_lowercase();
    }
    let mut out = String::with_capacity(text.len() + 32);
    let mut in_ascii_word = false;
    for ch in text.chars() {
        if is_cjk(ch) {
            if !out.is_empty() && !out.ends_with(' ') {
                out.push(' ');
            }
            out.push(ch);
            out.push(' ');
            in_ascii_word = false;
        } else if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch.to_ascii_lowercase());
            in_ascii_word = true;
        } else if in_ascii_word {
            out.push(' ');
            in_ascii_word = false;
        }
    }
    out.trim().to_string()
}

#[inline]
pub fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0xF900..=0xFAFF | 0x3040..=0x30FF | 0xAC00..=0xD7AF
    )
}

/// Computes time-decayed BM25 score (`|bm25| * 0.5^(age_days / 30)`). Note SQLite FTS5 `bm25()` is negative
/// (more negative = better match), so we normalize to a positive rank where HIGHER is better!
#[inline]
pub fn time_decayed_bm25(raw_bm25: f64, created_ms: i64, now_ms: i64) -> f64 {
    let mag = raw_bm25.abs().max(0.0001);
    let age_days = ((now_ms.saturating_sub(created_ms)) as f64) / 86_400_000.0;
    let decay = 0.5_f64.powf(age_days.max(0.0) / TIME_DECAY_HALF_LIFE_DAYS);
    mag * decay
}

/// Extracts up to 12 candidate rare terms / entities (English identifiers, numbers/IDs, CJK 2-4 char chunks)
/// without calling any LLM (0 tokens).
pub fn extract_candidate_terms(prompt: &str) -> Vec<String> {
    let mut terms = Vec::with_capacity(PRECHECK_MAX_TERMS);
    let mut seen = HashSet::new();

    const STOP_EN: [&str; 22] = [
        "the", "and", "for", "that", "this", "with", "from", "have", "what", "when", "where",
        "which", "about", "please", "could", "would", "should", "into", "just", "make", "need",
        "check",
    ];

    // 1. ASCII technical identifiers / proper nouns / versions (len >= 3)
    for token in prompt.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')) {
        let t = token.trim_matches(|c: char| c == '.' || c == '-');
        if t.len() < 3 {
            continue;
        }
        let lower = t.to_ascii_lowercase();
        if STOP_EN.contains(&lower.as_str()) {
            continue;
        }
        if seen.insert(lower.clone()) {
            terms.push(lower);
            if terms.len() >= PRECHECK_MAX_TERMS {
                return terms;
            }
        }
    }

    // 2. CJK contiguous entity phrases (2..=4 chars)
    let mut cjk_run = String::new();
    for ch in prompt.chars().chain(std::iter::once(' ')) {
        if is_cjk(ch) {
            cjk_run.push(ch);
        } else if !cjk_run.is_empty() {
            let chars: Vec<char> = cjk_run.chars().collect();
            if chars.len() >= 2 {
                // Take leading 2..4 char chunk and trailing 2..4 char chunk if longer
                let chunk_len = chars.len().min(4);
                let phrase: String = chars[..chunk_len].iter().collect();
                if !is_cjk_stop(&phrase) && seen.insert(phrase.clone()) {
                    terms.push(phrase);
                    if terms.len() >= PRECHECK_MAX_TERMS {
                        return terms;
                    }
                }
                if chars.len() > 4 {
                    let tail: String = chars[chars.len() - 3..].iter().collect();
                    if !is_cjk_stop(&tail) && seen.insert(tail.clone()) {
                        terms.push(tail);
                        if terms.len() >= PRECHECK_MAX_TERMS {
                            return terms;
                        }
                    }
                }
            }
            cjk_run.clear();
        }
    }

    terms
}

fn is_cjk_stop(s: &str) -> bool {
    matches!(
        s,
        "我们" | "你们" | "他们" | "这个" | "那个" | "可以" | "一下" | "帮我" | "怎么" | "什么" | "没有" | "现在"
    )
}

/// Formats up to 3 rare-word pointers within `<= 400` tokens, marking truncated texts with `（原文 N 字）`.
pub fn format_precheck_pointers(pointers: &[PrecheckPointer]) -> (String, usize) {
    if pointers.is_empty() {
        return (String::new(), 0);
    }
    let mut out = String::from("<bunny-precheck-hints>\n");
    let mut tokens = estimate_tokens_fast(&out);
    for p in pointers.iter().take(PRECHECK_MAX_POINTERS) {
        let trunc_note = if p.truncated {
            format!("（原文 {} 字，可用 conversation_read(msg_id={}, around=3) 查看完整上下文）", p.original_chars, p.msg_id)
        } else {
            String::new()
        };
        let line = format!(
            "- [msg#{} | {} | term=`{}` df={}] {}{}\n",
            p.msg_id, p.session_id, p.matched_term, p.doc_freq, p.snippet, trunc_note
        );
        let t = estimate_tokens_fast(&line);
        if tokens + t > PRECHECK_MAX_TOKENS {
            break;
        }
        out.push_str(&line);
        tokens += t;
    }
    out.push_str("</bunny-precheck-hints>");
    tokens = estimate_tokens_fast(&out);
    (out, tokens)
}

/// Helper to build a snippet with truncation warning metadata.
pub fn make_pointer_snippet(content: &str) -> (String, usize, bool) {
    let total_chars = content.chars().count();
    if total_chars <= PRECHECK_SNIPPET_CHARS {
        (content.replace('\n', " "), total_chars, false)
    } else {
        let clamped = clamp_chars(&content.replace('\n', " "), PRECHECK_SNIPPET_CHARS);
        (format!("{clamped}…"), total_chars, true)
    }
}

/// Builds a strict AND FTS5 query targeting the `words` column.
pub fn build_fts_words_and(query: &str) -> String {
    let mut out = String::with_capacity(query.len() + 24);
    for (i, w) in query.split_whitespace().enumerate() {
        let clean = w.trim_matches(|c: char| !c.is_alphanumeric() && !is_cjk(c) && c != '_' && c != '-');
        if clean.is_empty() {
            continue;
        }
        if i > 0 && !out.is_empty() {
            out.push_str(" AND ");
        }
        out.push_str("words:\"");
        for ch in clean.chars() {
            if ch == '"' {
                out.push_str("\"\"");
            } else {
                out.push(ch);
            }
        }
        out.push('"');
    }
    out
}

/// Builds a relaxed OR FTS5 query targeting the `words` column.
pub fn build_fts_words_or(query: &str) -> String {
    let mut out = String::with_capacity(query.len() + 24);
    for w in query.split_whitespace() {
        let clean = w.trim_matches(|c: char| !c.is_alphanumeric() && !is_cjk(c) && c != '_' && c != '-');
        if clean.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push_str(" OR ");
        }
        out.push_str("words:\"");
        for ch in clean.chars() {
            if ch == '"' {
                out.push_str("\"\"");
            } else {
                out.push(ch);
            }
        }
        out.push('"');
    }
    out
}

/// Builds a CJK fallback FTS5 query targeting the `chars` column.
pub fn build_fts_chars_query(query: &str) -> String {
    let mut tokens: Vec<String> = Vec::new();
    let mut seen = HashSet::new();
    for ch in query.chars() {
        if is_cjk(ch) {
            let s = ch.to_string();
            if seen.insert(s.clone()) {
                tokens.push(format!("chars:\"{s}\""));
                if tokens.len() >= 10 {
                    break;
                }
            }
        }
    }
    if tokens.is_empty() {
        return String::new();
    }
    tokens.join(" AND ")
}

/// Selects readable surrounding turns (`user` and `assistant`, skipping noisy `tool` / `card` turns)
/// centered around `target_msg_id` with up to `around` turns before and `around` turns after.
pub fn slice_surrounding_readable_turns(
    all_session_msgs: &[(i64, String, String, i64)], // (id, role, content, created_ms) ordered by id ASC
    session_id: &str,
    target_msg_id: i64,
    around: usize,
) -> Vec<ConversationTurn> {
    let readable: Vec<&(i64, String, String, i64)> = all_session_msgs
        .iter()
        .filter(|(id, role, _, _)| {
            *id == target_msg_id || matches!(role.as_str(), "user" | "assistant" | "system")
        })
        .collect();
    let Some(pos) = readable.iter().position(|(id, _, _, _)| *id == target_msg_id) else {
        return Vec::new();
    };
    let start = pos.saturating_sub(around);
    let end = (pos + around + 1).min(readable.len());
    readable[start..end]
        .iter()
        .map(|(id, role, content, ts)| ConversationTurn {
            msg_id: *id,
            session_id: session_id.to_string(),
            role: role.clone(),
            content: content.clone(),
            created_ms: *ts,
            is_target: *id == target_msg_id,
        })
        .collect()
}

/// Ranks rare-word hits preferring DF 1-2 (very rare) then DF 3-5, deduplicating by `msg_id`.
pub fn select_top_rare_pointers(
    candidates: Vec<(String, usize, i64, String, String, String)>, // (term, df, msg_id, sid, role, content)
) -> Vec<PrecheckPointer> {
    let mut filtered: Vec<_> = candidates
        .into_iter()
        .filter(|(_, df, _, _, _, _)| *df >= 1 && *df <= 5)
        .collect();
    // Prefer very rare terms (df 1-2) first, then lower df, then newer msg_id
    filtered.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| b.2.cmp(&a.2)));

    let mut seen_msgs = HashMap::new();
    let mut out = Vec::with_capacity(PRECHECK_MAX_POINTERS);
    for (term, df, msg_id, sid, role, content) in filtered {
        if seen_msgs.contains_key(&msg_id) {
            continue;
        }
        seen_msgs.insert(msg_id, true);
        let (snippet, original_chars, truncated) = make_pointer_snippet(&content);
        out.push(PrecheckPointer {
            msg_id,
            session_id: sid,
            role,
            matched_term: term,
            doc_freq: df,
            snippet,
            original_chars,
            truncated,
        });
        if out.len() >= PRECHECK_MAX_POINTERS {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn surrounding_rounds_recovers_immediate_veto_and_skips_tool_noise() {
        let msgs = vec![
            (1, "user".into(), "我想给结算费率加上 12% 上浮方案".into(), 100),
            (2, "assistant".into(), "提案 A：将 merchant-alpha 结算费率调整到 12%".into(), 200),
            (3, "tool".into(), "{\"raw_dump\":\"noisy tool json\"}".into(), 250),
            (4, "user".into(), "不行！12% 太高了，立刻否决这个提案，维持 6%！".into(), 300),
            (5, "assistant".into(), "收到，已撤销 12% 提案并锁定 6% 费率。".into(), 400),
        ];
        let window = slice_surrounding_readable_turns(&msgs, "s1", 2, 3);
        assert_eq!(window.len(), 4); // Skipped tool turn #3!
        assert!(window.iter().any(|t| t.msg_id == 4 && t.content.contains("否决")));
        assert!(window.iter().any(|t| t.msg_id == 2 && t.is_target));
    }

    #[test]
    fn time_decay_favors_recent_documents_and_cjk_chars_column_splits() {
        let now = 1_735_000_000_000i64;
        let recent = time_decayed_bm25(-5.0, now - 86_400_000, now);
        let old = time_decayed_bm25(-5.0, now - 60 * 86_400_000, now);
        assert!(recent > old * 3.5);
        assert_eq!(build_cjk_chars_column("费率Audit"), "费 率 audit");
    }
}
