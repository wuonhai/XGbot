//! Cross-provider message transformation and tool-call ID normalization
//! matching `pi-mono/packages/ai/src/api/transform-messages.ts` and `utils/hash.ts`.

use std::collections::{HashMap, HashSet};

use crate::types::{
    now_millis, AssistantMessage, ContentBlock, ImageContent, Message, Model, ModelInputModality,
    StopReason, TextContent, ToolCall, ToolResultMessage, UserContent, UserContentBlock,
};

const NON_VISION_USER_IMAGE_PLACEHOLDER: &str = "(image omitted: model does not support images)";
const NON_VISION_TOOL_IMAGE_PLACEHOLDER: &str =
    "(tool image omitted: model does not support images)";
const ERROR_TOOL_IMAGE_PLACEHOLDER: &str = "(image attached after the tool results)";

/// An error tool result split into text-only content plus caption and extracted images.
#[derive(Debug, Clone, PartialEq)]
pub struct SplitErrorToolResult {
    pub content: Vec<TextContent>,
    pub caption: String,
    pub images: Vec<ImageContent>,
}

fn to_base36(mut n: u32) -> String {
    if n == 0 {
        return "0".to_string();
    }
    const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut out = Vec::new();
    while n > 0 {
        out.push(DIGITS[(n % 36) as usize] as char);
        n /= 36;
    }
    out.into_iter().rev().collect()
}

/// Fast deterministic hash matching `pi-mono/packages/ai/src/utils/hash.ts`.
pub fn short_hash(s: &str) -> String {
    let mut h1: u32 = 0xdead_beef;
    let mut h2: u32 = 0x41c6_ce57;
    for unit in s.encode_utf16() {
        let ch = unit as u32;
        h1 = (h1 ^ ch).wrapping_mul(2_654_435_761);
        h2 = (h2 ^ ch).wrapping_mul(1_597_334_677);
    }
    h1 = (h1 ^ (h1 >> 16))
        .wrapping_mul(2_246_822_507)
        ^ (h2 ^ (h2 >> 13)).wrapping_mul(3_266_489_909);
    h2 = (h2 ^ (h2 >> 16))
        .wrapping_mul(2_246_822_507)
        ^ (h1 ^ (h1 >> 13)).wrapping_mul(3_266_489_909);
    format!("{}{}", to_base36(h2), to_base36(h1))
}

fn sanitize_id_chars(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Normalizes tool call IDs for OpenAI Completions (`<= 40` chars, `[a-zA-Z0-9_-]`, pipe splitting + hash).
pub fn normalize_openai_tool_call_id(id: &str, model: &Model, _source: &AssistantMessage) -> String {
    if let Some((call_part, item_part)) = id.split_once('|') {
        let call_id = sanitize_id_chars(call_part);
        let item_id = sanitize_id_chars(item_part);
        let combined = format!("{call_id}_{item_id}");
        if combined.len() <= 40 {
            return combined;
        }
        let hash = short_hash(id);
        let hash_suffix: String = hash.chars().take(8).collect();
        let max_prefix = 40usize.saturating_sub(hash_suffix.len() + 1);
        let prefix: String = combined.chars().take(max_prefix).collect();
        return format!("{prefix}_{hash_suffix}");
    }

    let sanitized = sanitize_id_chars(id);
    if model.provider == "openai" && sanitized.len() > 40 {
        return sanitized.chars().take(40).collect();
    }
    sanitized
}

/// Normalizes tool call IDs for Anthropic (`<= 64` chars, `[a-zA-Z0-9_-]`).
pub fn normalize_anthropic_tool_call_id(
    id: &str,
    _model: &Model,
    _source: &AssistantMessage,
) -> String {
    sanitize_id_chars(id).chars().take(64).collect()
}

fn replace_images_with_placeholder(
    content: &[UserContentBlock],
    placeholder: &str,
) -> Vec<TextContent> {
    let mut result = Vec::new();
    let mut prev_was_placeholder = false;

    for block in content {
        match block {
            UserContentBlock::Image(_) => {
                if !prev_was_placeholder {
                    result.push(TextContent::new(placeholder));
                }
                prev_was_placeholder = true;
            }
            UserContentBlock::Text(t) => {
                prev_was_placeholder = t.text == placeholder;
                result.push(t.clone());
            }
        }
    }

    result
}

/// Splits images out of error tool results for APIs that reject images inside error `tool_result` blocks.
pub fn split_error_tool_result_images(msg: &ToolResultMessage) -> Option<SplitErrorToolResult> {
    if !msg.is_error {
        return None;
    }
    let images: Vec<ImageContent> = msg
        .content
        .iter()
        .filter_map(|b| match b {
            UserContentBlock::Image(img) => Some(img.clone()),
            _ => None,
        })
        .collect();
    if images.is_empty() {
        return None;
    }
    Some(SplitErrorToolResult {
        content: replace_images_with_placeholder(&msg.content, ERROR_TOOL_IMAGE_PLACEHOLDER),
        caption: format!(
            "Images from the error result of tool call {} ({}):",
            msg.tool_call_id, msg.tool_name
        ),
        images,
    })
}

fn downgrade_unsupported_images(messages: &[Message], model: &Model) -> Vec<Message> {
    if model.input.contains(&ModelInputModality::Image) {
        return messages.to_vec();
    }

    messages
        .iter()
        .map(|msg| match msg {
            Message::User(u) => match &u.content {
                UserContent::Blocks(blocks) => {
                    let downgraded =
                        replace_images_with_placeholder(blocks, NON_VISION_USER_IMAGE_PLACEHOLDER)
                            .into_iter()
                            .map(UserContentBlock::Text)
                            .collect();
                    let mut cloned = u.clone();
                    cloned.content = UserContent::Blocks(downgraded);
                    Message::User(cloned)
                }
                UserContent::Text(_) => msg.clone(),
            },
            Message::ToolResult(tr) => {
                let downgraded =
                    replace_images_with_placeholder(&tr.content, NON_VISION_TOOL_IMAGE_PLACEHOLDER)
                        .into_iter()
                        .map(UserContentBlock::Text)
                        .collect();
                let mut cloned = tr.clone();
                cloned.content = downgraded;
                Message::ToolResult(cloned)
            }
            _ => msg.clone(),
        })
        .collect()
}

pub type ToolCallIdNormalizer<'a> = &'a dyn Fn(&str, &Model, &AssistantMessage) -> String;

/// Transforms transcript messages for the target `model`.
pub fn transform_messages(
    messages: &[Message],
    model: &Model,
    normalize_tool_call_id: Option<ToolCallIdNormalizer<'_>>,
) -> Vec<Message> {
    let mut tool_call_id_map: HashMap<String, String> = HashMap::new();
    let image_aware = downgrade_unsupported_images(messages, model);

    // First pass: thinking blocks, signatures, tool call ID normalization
    let transformed: Vec<Message> = image_aware
        .into_iter()
        .map(|msg| match msg {
            Message::System(_) | Message::User(_) => msg,
            Message::ToolResult(mut tr) => {
                if let Some(normalized_id) = tool_call_id_map.get(&tr.tool_call_id) {
                    if normalized_id != &tr.tool_call_id {
                        tr.tool_call_id = normalized_id.clone();
                    }
                }
                Message::ToolResult(tr)
            }
            Message::Assistant(asst) => {
                let is_same_model = asst.provider == model.provider
                    && asst.api == model.api
                    && asst.model == model.id;

                let mut transformed_content = Vec::with_capacity(asst.content.len());
                for block in &asst.content {
                    match block {
                        ContentBlock::Thinking(th) => {
                            if !is_same_model {
                                continue;
                            }
                            if th.redacted == Some(true)
                                || th.thinking_signature.as_deref().is_some_and(|s| !s.is_empty())
                                || !th.thinking.trim().is_empty()
                            {
                                transformed_content.push(ContentBlock::Thinking(th.clone()));
                            }
                        }
                        ContentBlock::Text(t) => {
                            if is_same_model {
                                transformed_content.push(ContentBlock::Text(t.clone()));
                            } else {
                                transformed_content.push(ContentBlock::Text(TextContent::new(
                                    t.text.clone(),
                                )));
                            }
                        }
                        ContentBlock::ToolCall(tc) => {
                            let mut normalized_tc = tc.clone();
                            if !is_same_model {
                                normalized_tc.thought_signature = None;
                                if let Some(normalizer) = normalize_tool_call_id {
                                    let normalized_id = normalizer(&tc.id, model, &asst);
                                    if normalized_id != tc.id {
                                        tool_call_id_map.insert(tc.id.clone(), normalized_id.clone());
                                        normalized_tc.id = normalized_id;
                                    }
                                }
                            }
                            transformed_content.push(ContentBlock::ToolCall(normalized_tc));
                        }
                        ContentBlock::Image(img) => {
                            transformed_content.push(ContentBlock::Image(img.clone()));
                        }
                    }
                }

                let mut updated = asst;
                updated.content = transformed_content;
                Message::Assistant(updated)
            }
        })
        .collect();

    // Second pass: drop error/aborted assistants, synthesize orphaned tool results, hold intervening system messages
    let mut result: Vec<Message> = Vec::with_capacity(transformed.len());
    let mut pending_tool_calls: Vec<ToolCall> = Vec::new();
    let mut existing_tool_result_ids: HashSet<String> = HashSet::new();
    let mut held_system_messages: Vec<Message> = Vec::new();

    let close_pending =
        |pending: &mut Vec<ToolCall>,
         existing: &mut HashSet<String>,
         held: &mut Vec<Message>,
         out: &mut Vec<Message>| {
            if !pending.is_empty() {
                for tc in pending.drain(..) {
                    if !existing.contains(&tc.id) {
                        out.push(Message::ToolResult(ToolResultMessage {
                            tool_call_id: tc.id,
                            tool_name: tc.name,
                            content: vec![UserContentBlock::text("No result provided")],
                            details: None,
                            usage: None,
                            is_error: true,
                            timestamp: now_millis(),
                            duration_ms: None,
                        }));
                    }
                }
                existing.clear();
            }
            out.append(held);
        };

    for msg in transformed {
        match msg {
            Message::Assistant(asst) => {
                close_pending(
                    &mut pending_tool_calls,
                    &mut existing_tool_result_ids,
                    &mut held_system_messages,
                    &mut result,
                );
                if matches!(asst.stop_reason, StopReason::Error | StopReason::Aborted) {
                    continue;
                }
                let tcs: Vec<ToolCall> = asst
                    .content
                    .iter()
                    .filter_map(|b| match b {
                        ContentBlock::ToolCall(tc) => Some(tc.clone()),
                        _ => None,
                    })
                    .collect();
                if !tcs.is_empty() {
                    pending_tool_calls = tcs;
                    existing_tool_result_ids.clear();
                }
                result.push(Message::Assistant(asst));
            }
            Message::ToolResult(tr) => {
                existing_tool_result_ids.insert(tr.tool_call_id.clone());
                result.push(Message::ToolResult(tr));
            }
            Message::System(sys) => {
                if !pending_tool_calls.is_empty() {
                    held_system_messages.push(Message::System(sys));
                } else {
                    result.push(Message::System(sys));
                }
            }
            Message::User(u) => {
                close_pending(
                    &mut pending_tool_calls,
                    &mut existing_tool_result_ids,
                    &mut held_system_messages,
                    &mut result,
                );
                result.push(Message::User(u));
            }
        }
    }

    close_pending(
        &mut pending_tool_calls,
        &mut existing_tool_result_ids,
        &mut held_system_messages,
        &mut result,
    );

    result
}
