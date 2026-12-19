//! Context overflow detection and context token estimation matching
//! `pi-mono/packages/ai/src/utils/overflow.ts` and `utils/estimate.ts`.

use std::sync::LazyLock;

use regex::Regex;

use crate::transcript::get_system_message_text;
use crate::types::{
    AssistantMessage, ContentBlock, Message, StopReason, TranscriptContext, Usage, UserContent,
    UserContentBlock,
};

const CHARS_PER_TOKEN: f64 = 3.5;
const ESTIMATED_IMAGE_CHARS: usize = 4800;

static OVERFLOW_PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    let raw = [
        r"(?i)prompt (?:is )?too long",
        r"(?i)prompt exceeds max length",
        r"(?i)(?:^|[^a-z0-9_])request_too_large(?:$|[^a-z0-9_])",
        r"(?i)decoded body exceeds \d+ bytes",
        r"(?i)input is too long for requested model",
        r"(?i)exceeds the context window",
        r"(?i)exceeds (?:the )?(?:model'?s )?maximum context length(?: of [\d,]+ tokens?|\s*\([\d,]+\))",
        r"(?i)context window exceeded",
        r"(?i)input token count.*exceeds the maximum",
        r"(?i)maximum prompt length is \d+",
        r"(?i)reduce the length of the messages",
        r"(?i)maximum context length is \d+ tokens",
        r"(?i)exceeds (?:the )?maximum allowed input length of [\d,]+ tokens?",
        r"(?i)input \(\d+ tokens\) is longer than the model'?s context length \(\d+ tokens\)",
        r"(?i)exceeds the limit of \d+",
        r"(?i)exceeds the available context size",
        r"(?i)greater than the context length",
        r"(?i)context window exceeds limit",
        r"(?i)exceeded model token limit",
        r"(?i)too large for model with \d+ maximum context length",
        r"(?i)prompt has [\d,]+ tokens?, but the configured context size is [\d,]+ tokens?",
        r"(?i)model_context_window_exceeded",
        r"(?i)prompt too long; exceeded (?:max )?context length",
        r"(?i)range of input length should be",
        r"(?i)context[_ ]length[_ ]exceeded",
        r"(?i)too many tokens",
        r"(?i)token limit exceeded",
        r"(?i)^(?:[\w -]+ API error \(413\):|413(?:\s|:|$))",
    ];
    raw.iter()
        .map(|p| Regex::new(p).expect("valid overflow regex"))
        .collect()
});

static CEREBRAS_BODYLESS_OVERFLOW_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^4(?:00|13)\s*(?:status code)?\s*\(no body\)").expect("cerebras regex")
});

static NON_OVERFLOW_PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r"(?i)^(Throttling error|Service unavailable):",
        r"(?i)rate limit",
        r"(?i)too many requests",
    ]
    .iter()
    .map(|p| Regex::new(p).expect("valid non-overflow regex"))
    .collect()
});

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextUsageEstimate {
    pub tokens: u64,
    pub usage_tokens: u64,
    pub trailing_tokens: u64,
    pub last_usage_index: Option<usize>,
}

/// Checks if an assistant message represents a context overflow error.
pub fn is_context_overflow(message: &AssistantMessage, context_window: Option<u64>) -> bool {
    // Case 1: Error-based overflow
    if message.stop_reason == StopReason::Error {
        if let Some(error_message) = message.error_message.as_deref() {
            if !error_message.is_empty() {
                let is_non_overflow = NON_OVERFLOW_PATTERNS
                    .iter()
                    .any(|p| p.is_match(error_message));
                if !is_non_overflow {
                    if OVERFLOW_PATTERNS.iter().any(|p| p.is_match(error_message)) {
                        return true;
                    }
                    if message.provider == "cerebras"
                        && CEREBRAS_BODYLESS_OVERFLOW_PATTERN.is_match(error_message)
                    {
                        return true;
                    }
                }
            }
        }
    }

    // Case 2: Silent overflow (z.ai style)
    if let Some(window) = context_window {
        if window > 0 && message.stop_reason == StopReason::Stop {
            let input_tokens = message.usage.input.saturating_add(message.usage.cache_read);
            if input_tokens > window {
                return true;
            }
        }
    }

    // Case 3: Length-stop overflow (Xiaomi MiMo style)
    if let Some(window) = context_window {
        if window > 0
            && message.stop_reason == StopReason::Length
            && message.usage.output == 0
        {
            let input_tokens = message.usage.input.saturating_add(message.usage.cache_read);
            if (input_tokens as f64) >= (window as f64) * 0.99 {
                return true;
            }
        }
    }

    false
}

/// Checks whether a length stop ended below the intended output limit.
pub fn is_recoverable_length(message: &AssistantMessage, desired_max_output: u64) -> bool {
    message.stop_reason == StopReason::Length
        && desired_max_output > 0
        && message.usage.output < desired_max_output
}

/// Returns the compiled regex patterns used to detect context overflow errors.
pub fn get_overflow_patterns() -> &'static [Regex] {
    OVERFLOW_PATTERNS.as_slice()
}

pub fn calculate_context_tokens(usage: &Usage) -> u64 {
    if usage.total_tokens > 0 {
        usage.total_tokens
    } else {
        usage
            .input
            .saturating_add(usage.output)
            .saturating_add(usage.cache_read)
            .saturating_add(usage.cache_write)
    }
}

pub fn estimate_text_tokens(text: &str) -> u64 {
    ((text.encode_utf16().count() as f64) / CHARS_PER_TOKEN).ceil() as u64
}

fn estimate_user_blocks_chars(blocks: &[UserContentBlock]) -> usize {
    let mut chars = 0usize;
    for block in blocks {
        match block {
            UserContentBlock::Text(t) => chars += t.text.encode_utf16().count(),
            UserContentBlock::Image(_) => chars += ESTIMATED_IMAGE_CHARS,
        }
    }
    chars
}

pub fn estimate_text_and_image_content_tokens(content: &UserContent) -> u64 {
    let chars = match content {
        UserContent::Text(t) => t.encode_utf16().count(),
        UserContent::Blocks(blocks) => estimate_user_blocks_chars(blocks),
    };
    ((chars as f64) / CHARS_PER_TOKEN).ceil() as u64
}

fn estimate_json_list_tokens<T: serde::Serialize>(items: Option<&[T]>) -> u64 {
    let Some(list) = items else {
        return 0;
    };
    if list.is_empty() {
        return 0;
    }
    let serialized = serde_json::to_string(list).unwrap_or_else(|_| "[unserializable]".to_string());
    estimate_text_tokens(&serialized)
}

pub fn estimate_message_tokens(message: &Message) -> u64 {
    match message {
        Message::System(sys) => {
            estimate_text_tokens(&get_system_message_text(sys))
                + estimate_json_list_tokens(sys.tools_added.as_deref())
                + estimate_json_list_tokens(sys.tools_removed.as_deref())
        }
        Message::User(u) => estimate_text_and_image_content_tokens(&u.content),
        Message::ToolResult(tr) => {
            let chars = estimate_user_blocks_chars(&tr.content);
            ((chars as f64) / CHARS_PER_TOKEN).ceil() as u64
        }
        Message::Assistant(asst) => {
            let mut chars = 0usize;
            for block in &asst.content {
                match block {
                    ContentBlock::Text(t) => chars += t.text.encode_utf16().count(),
                    ContentBlock::Thinking(th) => chars += th.thinking.encode_utf16().count(),
                    ContentBlock::ToolCall(tc) => {
                        let args_str = serde_json::to_string(&tc.arguments)
                            .unwrap_or_else(|_| "{}".to_string());
                        chars += tc.name.encode_utf16().count() + args_str.encode_utf16().count();
                    }
                    ContentBlock::Image(_) => chars += ESTIMATED_IMAGE_CHARS,
                }
            }
            ((chars as f64) / CHARS_PER_TOKEN).ceil() as u64
        }
    }
}

pub fn estimate_context_tokens(context: &TranscriptContext) -> ContextUsageEstimate {
    estimate_messages_tokens(&context.messages)
}

pub fn estimate_messages_tokens(messages: &[Message]) -> ContextUsageEstimate {
    let mut latest_prefix_ts: Option<u64> = None;
    let mut usage_info: Option<(&Usage, usize)> = None;

    for (i, message) in messages.iter().enumerate() {
        if let Message::Assistant(assistant) = message {
            let usage_applies = latest_prefix_ts.is_none_or(|ts| assistant.timestamp >= ts);
            if usage_applies
                && assistant.stop_reason != StopReason::Aborted
                && assistant.stop_reason != StopReason::Error
                && calculate_context_tokens(&assistant.usage) > 0
            {
                usage_info = Some((&assistant.usage, i));
            }
        }
        latest_prefix_ts = Some(match latest_prefix_ts {
            Some(prev) => prev.max(message.timestamp()),
            None => message.timestamp(),
        });
    }

    if let Some((usage, last_idx)) = usage_info {
        let usage_tokens = calculate_context_tokens(usage);
        let mut trailing_tokens = 0u64;
        for msg in &messages[last_idx + 1..] {
            trailing_tokens += estimate_message_tokens(msg);
        }
        return ContextUsageEstimate {
            tokens: usage_tokens + trailing_tokens,
            usage_tokens,
            trailing_tokens,
            last_usage_index: Some(last_idx),
        };
    }

    let mut tokens = 0u64;
    for msg in messages {
        tokens += estimate_message_tokens(msg);
    }
    ContextUsageEstimate {
        tokens,
        usage_tokens: 0,
        trailing_tokens: tokens,
        last_usage_index: None,
    }
}
