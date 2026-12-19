//! Reasoning replay data of the `openai-completions` API matching
//! `pi-mono/packages/ai/src/api/openai-completions-reasoning.ts`.

use serde_json::{json, Value};

use crate::types::{JsonObject, JsonValue};

/// Assistant message fields that carry plain reasoning text, in stream preference order.
pub const OPENAI_COMPLETIONS_REASONING_FIELDS: [&str; 3] =
    ["reasoning_content", "reasoning", "reasoning_text"];

#[derive(Debug, Clone, PartialEq)]
pub enum CompletionsThinkingSignature {
    Field(String),
    Details(Vec<JsonValue>),
    Opaque {
        field: Option<String>,
        opaque: String,
    },
}

pub fn is_openai_completions_reasoning_field(field: &str) -> bool {
    OPENAI_COMPLETIONS_REASONING_FIELDS.contains(&field)
}

/// Decodes a stored `thinkingSignature`; `None` when empty or not one of the known formats.
pub fn decode_thinking_signature(signature: Option<&str>) -> Option<CompletionsThinkingSignature> {
    let sig = signature?;
    if sig.is_empty() {
        return None;
    }
    if is_openai_completions_reasoning_field(sig) {
        return Some(CompletionsThinkingSignature::Field(sig.to_string()));
    }
    match sig.as_bytes().first() {
        Some(b'[') => decode_details_signature(sig),
        Some(b'{') => decode_opaque_signature(sig),
        _ => None,
    }
}

/// Encodes replay data for `thinkingSignature`, in the format `decode_thinking_signature` reads.
pub fn encode_thinking_signature(signature: &CompletionsThinkingSignature) -> String {
    match signature {
        CompletionsThinkingSignature::Field(field) => field.clone(),
        CompletionsThinkingSignature::Details(details) => {
            serde_json::to_string(details).unwrap_or_else(|_| "[]".to_string())
        }
        CompletionsThinkingSignature::Opaque { field, opaque } => {
            let mut obj = JsonObject::new();
            if let Some(f) = field {
                obj.insert("field".to_string(), json!(f));
            }
            obj.insert("reasoning_opaque".to_string(), json!(opaque));
            Value::Object(obj).to_string()
        }
    }
}

fn decode_details_signature(signature: &str) -> Option<CompletionsThinkingSignature> {
    let parsed: JsonValue = serde_json::from_str(signature).ok()?;
    let arr = parsed.as_array()?;
    if arr.is_empty() || !arr.iter().all(is_openai_reasoning_detail) {
        return None;
    }
    Some(CompletionsThinkingSignature::Details(arr.clone()))
}

fn decode_opaque_signature(signature: &str) -> Option<CompletionsThinkingSignature> {
    let parsed: JsonValue = serde_json::from_str(signature).ok()?;
    let obj = parsed.as_object()?;
    let opaque = obj.get("reasoning_opaque")?.as_str()?;
    if opaque.is_empty() {
        return None;
    }
    match obj.get("field") {
        None => Some(CompletionsThinkingSignature::Opaque {
            field: None,
            opaque: opaque.to_string(),
        }),
        Some(field_val) => {
            let field = field_val.as_str()?;
            if is_openai_completions_reasoning_field(field) {
                Some(CompletionsThinkingSignature::Opaque {
                    field: Some(field.to_string()),
                    opaque: opaque.to_string(),
                })
            } else {
                None
            }
        }
    }
}

fn has_valid_common_reasoning_detail_fields(obj: &JsonObject) -> bool {
    let id_ok = matches!(obj.get("id"), None | Some(Value::Null) | Some(Value::String(_)));
    let format_ok = matches!(obj.get("format"), None | Some(Value::String(_)));
    let index_ok = matches!(obj.get("index"), None | Some(Value::Number(_)));
    id_ok && format_ok && index_ok
}

pub fn is_openai_reasoning_detail(detail: &JsonValue) -> bool {
    let Some(obj) = detail.as_object() else {
        return false;
    };
    if !has_valid_common_reasoning_detail_fields(obj) {
        return false;
    }
    match obj.get("type").and_then(Value::as_str) {
        Some("reasoning.summary") => obj.get("summary").is_some_and(Value::is_string),
        Some("reasoning.encrypted") => obj.get("data").is_some_and(Value::is_string),
        Some("reasoning.text") => {
            let text_ok = obj.get("text").is_some_and(Value::is_string);
            let sig_ok = matches!(
                obj.get("signature"),
                None | Some(Value::Null) | Some(Value::String(_))
            );
            text_ok && sig_ok
        }
        _ => false,
    }
}

/// Validates a streamed `reasoning_details` delta, normalizing signature-only `reasoning.text` deltas to `text: ""`.
pub fn parse_openai_reasoning_detail(detail: &JsonValue) -> Option<JsonValue> {
    if is_openai_reasoning_detail(detail) {
        return Some(detail.clone());
    }
    let obj = detail.as_object()?;
    if !has_valid_common_reasoning_detail_fields(obj) {
        return None;
    }
    if obj.get("type").and_then(Value::as_str) == Some("reasoning.text")
        && matches!(obj.get("text"), None | Some(Value::Null))
        && obj
            .get("signature")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
    {
        let mut normalized = obj.clone();
        normalized.insert("text".to_string(), Value::String(String::new()));
        return Some(Value::Object(normalized));
    }
    None
}

fn fill_missing_common_fields(target: &mut JsonObject, source: &JsonObject) {
    if matches!(target.get("id"), None | Some(Value::Null)) {
        if let Some(id) = source.get("id") {
            if !id.is_null() {
                target.insert("id".to_string(), id.clone());
            }
        }
    }
    let target_format_empty = target
        .get("format")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty);
    if target_format_empty {
        if let Some(fmt) = source.get("format").and_then(Value::as_str) {
            if !fmt.is_empty() {
                target.insert("format".to_string(), Value::String(fmt.to_string()));
            }
        }
    }
    if matches!(target.get("index"), None | Some(Value::Null)) {
        if let Some(idx) = source.get("index") {
            if !idx.is_null() {
                target.insert("index".to_string(), idx.clone());
            }
        }
    }
}

/// Appends a streamed `reasoning_details` delta, merging consecutive same-index text/summary entries.
pub fn append_openai_reasoning_detail(details: &mut Vec<JsonValue>, detail: JsonValue) {
    let Some(src_obj) = detail.as_object() else {
        return;
    };
    let src_type = src_obj.get("type").and_then(Value::as_str);
    let src_index = src_obj.get("index").and_then(Value::as_i64);

    if let Some(last_obj) = details.last_mut().and_then(Value::as_object_mut) {
        let last_type = last_obj.get("type").and_then(Value::as_str);
        let last_index = last_obj.get("index").and_then(Value::as_i64);
        let same_index = src_index.is_none() || last_index.is_none() || src_index == last_index;

        if same_index && src_type == Some("reasoning.text") && last_type == Some("reasoning.text") {
            let add_text = src_obj.get("text").and_then(Value::as_str).unwrap_or("");
            let cur_text = last_obj.get("text").and_then(Value::as_str).unwrap_or("");
            last_obj.insert("text".to_string(), Value::String(format!("{cur_text}{add_text}")));
            if let Some(sig) = src_obj.get("signature").and_then(Value::as_str) {
                if !sig.is_empty()
                    && last_obj
                        .get("signature")
                        .and_then(Value::as_str)
                        .is_none_or(str::is_empty)
                {
                    last_obj.insert("signature".to_string(), Value::String(sig.to_string()));
                }
            }
            fill_missing_common_fields(last_obj, src_obj);
            return;
        }

        if same_index
            && src_type == Some("reasoning.summary")
            && last_type == Some("reasoning.summary")
        {
            let add_summary = src_obj.get("summary").and_then(Value::as_str).unwrap_or("");
            let cur_summary = last_obj.get("summary").and_then(Value::as_str).unwrap_or("");
            last_obj.insert(
                "summary".to_string(),
                Value::String(format!("{cur_summary}{add_summary}")),
            );
            fill_missing_common_fields(last_obj, src_obj);
            return;
        }
    }

    details.push(detail);
}

/// Reads the encrypted `reasoning_details` entry stored in a legacy tool call's `thoughtSignature`.
pub fn decode_legacy_tool_call_reasoning_detail(thought_signature: Option<&str>) -> Option<JsonValue> {
    let sig = thought_signature?;
    if !sig.starts_with('{') {
        return None;
    }
    let parsed: JsonValue = serde_json::from_str(sig).ok()?;
    if !is_openai_reasoning_detail(&parsed) {
        return None;
    }
    let obj = parsed.as_object()?;
    if obj.get("type").and_then(Value::as_str) != Some("reasoning.encrypted") {
        return None;
    }
    let id = obj.get("id").and_then(Value::as_str)?;
    let data = obj.get("data").and_then(Value::as_str)?;
    if id.is_empty() || data.is_empty() {
        return None;
    }
    Some(parsed)
}
