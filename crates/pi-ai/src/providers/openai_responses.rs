//! OpenAI Responses API provider (including DeepSeek `/responses` & OpenAI-compatible Responses
//! endpoints) matching `pi-mono/packages/ai/src/api/openai-responses.ts` and
//! `openai-responses-shared.ts`.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use indexmap::IndexMap;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::{json, Value};

use crate::event_stream::{create_assistant_message_event_stream, AssistantMessageEventStream};
use crate::identity::get_identity_headers;
use crate::json_parse::parse_json_with_repair;
use crate::models::{calculate_cost, clamp_thinking_level};
use crate::providers::openai_completions::clamp_openai_prompt_cache_key;
use crate::providers::openai_completions::constrained_sampling::{
    append_grammar_tool_input_json_delta, close_grammar_tool_input_json,
    create_grammar_tool_input_properties, get_grammar_tool_input, get_json_schema_tool_parameters,
    resolve_grammar_constrained_sampling, resolve_json_schema_strict_sampling,
    GrammarToolInputJsonBuffer,
};
use crate::providers::ApiProvider;
use crate::retry::{
    build_provider_http_client, compute_transport_retry_delay_ms, is_empty_stop_response,
    is_retryable_mid_stream_error, resolve_sse_idle_timeout_ms, retry_provider_request,
    sleep_abortable, OnErrorResponseFn, ProviderRetryError, ProviderRetryOptions,
    DEFAULT_EMPTY_RESPONSE_MAX_RETRIES,
};
use crate::sanitize::sanitize_surrogates;
use crate::simple_options::{build_base_options, resolve_sampling_params};
use crate::sse::SseDecoder;
use crate::streaming_json::ToolCallArgumentsStream;
use crate::transcript::{
    get_declared_tools, get_system_message_text, render_system_message_update, resolve_transcript,
    resolve_transcript_tools, TranscriptToolSupport,
};
use crate::transform_messages::{short_hash, transform_messages};
use crate::types::{
    known_api, now_millis, AssistantMessage, AssistantMessageDiagnostic, AssistantMessageEvent,
    CacheRetention, ContentBlock, JsonObject, JsonValue, Message, Model, ModelInputModality,
    ModelThinkingLevel, ProviderEnv, ProviderHeaders, ProviderResponse, SimpleStreamOptions,
    StopReason, StreamOptions, TextContent, ThinkingContent, ThinkingLevel, Tool, ToolCall,
    ToolChoice, TranscriptContext, Usage, UserContent, UserContentBlock,
};

pub const OPENAI_RESPONSES_MIN_OUTPUT_TOKENS: u64 = 16;

#[derive(Debug, Clone, Default)]
pub struct OpenAIResponsesOptions {
    pub base: StreamOptions,
    pub instructions: Option<String>,
    pub reasoning_effort: Option<ThinkingLevel>,
    pub reasoning_summary: Option<String>,
    pub service_tier: Option<String>,
    pub tool_choice: Option<JsonValue>,
    pub sse_idle_timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedOpenAIResponsesCompat {
    pub supports_developer_role: bool,
    pub supports_mid_convo_system_messages: bool,
    pub session_affinity_format: String,
    pub prompt_cache_key_mode: String,
    pub supports_long_cache_retention: bool,
    pub supports_strict_mode: bool,
    pub supports_open_ai_grammar_tools: bool,
    pub supports_store: bool,
    pub supports_max_output_tokens: bool,
}

#[derive(Debug, Clone, Default)]
pub struct ConvertResponsesToolsOptions {
    pub strict: Option<bool>,
    pub supports_strict_mode: bool,
    pub supports_open_ai_grammar_tools: bool,
}

#[derive(Debug, Clone, Default)]
pub struct ConvertResponsesMessagesOptions {
    pub grammar_tool_input_properties: HashMap<String, String>,
    pub supports_mid_convo_system_messages: bool,
}

pub struct OpenAIResponsesProvider;

impl ApiProvider for OpenAIResponsesProvider {
    fn api(&self) -> &str {
        known_api::OPENAI_RESPONSES
    }

    fn stream(
        &self,
        model: &Model,
        context: &TranscriptContext,
        options: Option<&StreamOptions>,
    ) -> AssistantMessageEventStream {
        let opts = options.map(|base| OpenAIResponsesOptions {
            base: base.clone(),
            ..Default::default()
        });
        stream_openai_responses(model, context, opts.as_ref())
    }

    fn stream_simple(
        &self,
        model: &Model,
        context: &TranscriptContext,
        options: Option<&SimpleStreamOptions>,
    ) -> AssistantMessageEventStream {
        stream_openai_responses_simple(model, context, options)
    }
}

fn is_deepseek_model(model: &Model) -> bool {
    model.provider == "deepseek" || model.base_url.to_lowercase().contains("deepseek.com")
}

fn is_openrouter_endpoint(model: &Model) -> bool {
    model.provider == "openrouter" || model.base_url.contains("openrouter.ai")
}

pub fn get_compat(model: &Model) -> ResolvedOpenAIResponsesCompat {
    let is_deepseek = is_deepseek_model(model);
    let is_openrouter = is_openrouter_endpoint(model);
    let c = model.compat.as_ref();

    ResolvedOpenAIResponsesCompat {
        supports_developer_role: c
            .and_then(|x| x.supports_developer_role)
            .unwrap_or(!is_deepseek),
        supports_mid_convo_system_messages: c
            .and_then(|x| x.supports_mid_convo_system_messages)
            .unwrap_or(false),
        session_affinity_format: c
            .and_then(|x| x.session_affinity_format.clone())
            .unwrap_or_else(|| {
                if is_openrouter {
                    "openrouter".to_string()
                } else {
                    "openai".to_string()
                }
            }),
        prompt_cache_key_mode: c
            .and_then(|x| x.prompt_cache_key_mode.clone())
            .unwrap_or_else(|| {
                if is_deepseek {
                    "disabled".to_string()
                } else {
                    "auto".to_string()
                }
            }),
        supports_long_cache_retention: c
            .and_then(|x| x.supports_long_cache_retention)
            .unwrap_or(!is_deepseek),
        supports_strict_mode: c.and_then(|x| x.supports_strict_mode).unwrap_or(false),
        supports_open_ai_grammar_tools: c
            .and_then(|x| x.supports_open_ai_grammar_tools)
            .unwrap_or(false),
        supports_store: c.and_then(|x| x.supports_store).unwrap_or(!is_deepseek),
        supports_max_output_tokens: true,
    }
}

pub fn responses_endpoint_url(base_url: &str) -> String {
    format!("{}/responses", base_url.trim_end_matches('/'))
}

fn default_allowed_tool_call_providers() -> HashSet<String> {
    ["openai", "openai-codex", "opencode"]
        .into_iter()
        .map(ToString::to_string)
        .collect()
}

fn get_env_value(key: &str, env: Option<&ProviderEnv>) -> Option<String> {
    if let Some(map) = env {
        if let Some(v) = map.get(key) {
            if !v.is_empty() {
                return Some(v.clone());
            }
        }
    }
    std::env::var(key).ok().filter(|v| !v.is_empty())
}

fn resolve_cache_retention(
    cache_retention: Option<CacheRetention>,
    env: Option<&ProviderEnv>,
) -> CacheRetention {
    if let Some(r) = cache_retention {
        return r;
    }
    if get_env_value("PI_CACHE_RETENTION", env).as_deref() == Some("long") {
        return CacheRetention::Long;
    }
    CacheRetention::Short
}

fn has_header(headers: Option<&ProviderHeaders>, name: &str) -> bool {
    headers.is_some_and(|m| {
        m.iter().any(|(k, v)| {
            k.eq_ignore_ascii_case(name) && v.as_deref().is_some_and(|s| !s.trim().is_empty())
        })
    })
}

fn get_client_api_key(
    provider: &str,
    api_key: Option<&str>,
    headers: Option<&ProviderHeaders>,
) -> Result<String, String> {
    if let Some(key) = api_key.filter(|k| !k.is_empty()) {
        return Ok(key.to_string());
    }
    if has_header(headers, "authorization") || has_header(headers, "cf-aig-authorization") {
        return Ok("unused".to_string());
    }
    Err(format!("No API key for provider: {provider}"))
}

fn insert_header_ci(map: &mut IndexMap<String, Option<String>>, key: String, value: Option<String>) {
    if let Some(existing) = map
        .keys()
        .find(|k| k.eq_ignore_ascii_case(&key))
        .cloned()
    {
        map.shift_remove(&existing);
    }
    map.insert(key, value);
}

pub fn build_headers(
    model: &Model,
    api_key: &str,
    options: Option<&OpenAIResponsesOptions>,
    compat: &ResolvedOpenAIResponsesCompat,
    cache_session_id: Option<&str>,
) -> IndexMap<String, Option<String>> {
    let mut headers: IndexMap<String, Option<String>> = IndexMap::new();
    let identity = options.and_then(|o| o.base.identity.as_ref());

    for (k, v) in get_identity_headers(&model.provider, &model.base_url, identity) {
        insert_header_ci(&mut headers, k, Some(v));
    }

    if !api_key.is_empty() && api_key != "unused" {
        insert_header_ci(
            &mut headers,
            "Authorization".to_string(),
            Some(format!("Bearer {api_key}")),
        );
    }

    if let Some(model_headers) = &model.headers {
        for (k, v) in model_headers {
            insert_header_ci(&mut headers, k.clone(), Some(v.clone()));
        }
    }

    if let Some(sid) = cache_session_id {
        if compat.session_affinity_format == "openrouter" {
            insert_header_ci(&mut headers, "x-session-id".to_string(), Some(sid.to_string()));
        } else {
            if compat.session_affinity_format == "openai" {
                insert_header_ci(&mut headers, "session-id".to_string(), Some(sid.to_string()));
            }
            insert_header_ci(
                &mut headers,
                "x-client-request-id".to_string(),
                Some(sid.to_string()),
            );
        }
    }

    if let Some(opt_headers) = options.and_then(|o| o.base.headers.as_ref()) {
        for (k, v) in opt_headers {
            insert_header_ci(&mut headers, k.clone(), v.clone());
        }
    }

    headers
}

// ---------------------------------------------------------------------------
// Text Signature & Tool Result Output Helpers
// ---------------------------------------------------------------------------

fn encode_text_signature_v1(id: &str, phase: Option<&str>) -> String {
    let mut obj = JsonObject::new();
    obj.insert("v".to_string(), json!(1));
    obj.insert("id".to_string(), json!(id));
    if let Some(p) = phase {
        obj.insert("phase".to_string(), json!(p));
    }
    Value::Object(obj).to_string()
}

fn parse_text_signature(signature: Option<&str>) -> Option<(String, Option<String>)> {
    let sig = signature?;
    if sig.is_empty() {
        return None;
    }
    if sig.starts_with('{') {
        if let Ok(parsed) = serde_json::from_str::<JsonValue>(sig) {
            if parsed.get("v").and_then(Value::as_u64) == Some(1) {
                if let Some(id) = parsed.get("id").and_then(Value::as_str) {
                    let phase = parsed
                        .get("phase")
                        .and_then(Value::as_str)
                        .filter(|p| *p == "commentary" || *p == "final_answer")
                        .map(ToString::to_string);
                    return Some((id.to_string(), phase));
                }
            }
        }
    }
    Some((sig.to_string(), None))
}

fn convert_tool_result_output(model: &Model, content: &[UserContentBlock]) -> JsonValue {
    let text_result = content
        .iter()
        .filter_map(|b| match b {
            UserContentBlock::Text(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    let images: Vec<_> = content
        .iter()
        .filter_map(|b| match b {
            UserContentBlock::Image(img) => Some(img),
            _ => None,
        })
        .collect();
    let has_text = !text_result.trim().is_empty();

    if images.is_empty() || !model.input.contains(&ModelInputModality::Image) {
        let placeholder = if has_text {
            text_result
        } else if !images.is_empty() {
            "(see attached image)".to_string()
        } else {
            "(no tool output)".to_string()
        };
        return json!(sanitize_surrogates(&placeholder));
    }

    let mut out = Vec::new();
    if has_text {
        out.push(json!({
            "type": "input_text",
            "text": sanitize_surrogates(&text_result)
        }));
    }
    for img in images {
        out.push(json!({
            "type": "input_image",
            "detail": "auto",
            "image_url": format!("data:{};base64,{}", img.mime_type, img.data)
        }));
    }
    Value::Array(out)
}

fn normalize_id_part(part: &str) -> String {
    let sanitized: String = part
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    sanitized.trim_end_matches('_').to_string()
}

fn build_foreign_responses_item_id(item_id: &str) -> String {
    let normalized = format!("fc_{}", short_hash(item_id));
    normalized.chars().take(64).collect()
}

// ---------------------------------------------------------------------------
// Tool & Message Conversion
// ---------------------------------------------------------------------------

pub fn convert_responses_tools(
    tools: &[Tool],
    options: Option<&ConvertResponsesToolsOptions>,
) -> Result<Vec<JsonValue>, String> {
    let default_strict = options.and_then(|o| o.strict).unwrap_or(false);
    let supports_strict_mode = options.is_none_or(|o| o.supports_strict_mode);
    let supports_grammar = options.is_some_and(|o| o.supports_open_ai_grammar_tools);

    let mut out = Vec::with_capacity(tools.len());
    for tool in tools {
        if let Some(grammar) = resolve_grammar_constrained_sampling(tool, supports_grammar)? {
            out.push(json!({
                "type": "custom",
                "name": tool.name,
                "description": tool.description,
                "format": {
                    "type": "grammar",
                    "syntax": grammar.format,
                    "definition": grammar.definition
                }
            }));
            continue;
        }

        let constrained_strict =
            resolve_json_schema_strict_sampling(tool, supports_strict_mode, None)?;
        let strict = constrained_strict.unwrap_or(default_strict);
        let parameters = get_json_schema_tool_parameters(tool, Some(strict))?;

        let mut func = JsonObject::new();
        func.insert("type".to_string(), json!("function"));
        func.insert("name".to_string(), json!(tool.name));
        func.insert("description".to_string(), json!(tool.description));
        func.insert("parameters".to_string(), parameters);
        if supports_strict_mode {
            func.insert("strict".to_string(), json!(strict));
        }
        out.push(Value::Object(func));
    }
    Ok(out)
}

pub fn convert_responses_messages(
    model: &Model,
    context: &TranscriptContext,
    allowed_tool_call_providers: &HashSet<String>,
    options: Option<&ConvertResponsesMessagesOptions>,
) -> Result<Vec<JsonValue>, String> {
    let supports_mid_convo = options.is_some_and(|o| o.supports_mid_convo_system_messages);
    let normalized_context = resolve_transcript(context, supports_mid_convo);

    let normalize_tc_id = |id: &str, target: &Model, source: &AssistantMessage| -> String {
        if !allowed_tool_call_providers.contains(&target.provider) {
            return normalize_id_part(id);
        }
        let Some((call_part, item_part)) = id.split_once('|') else {
            return normalize_id_part(id);
        };
        let norm_call = normalize_id_part(call_part);
        let is_foreign = source.provider != target.provider || source.api != target.api;
        let mut norm_item = if is_foreign {
            build_foreign_responses_item_id(item_part)
        } else {
            normalize_id_part(item_part)
        };
        if !norm_item.starts_with("fc_") {
            norm_item = normalize_id_part(&format!("fc_{norm_item}"));
        }
        format!("{norm_call}|{norm_item}")
    };

    let transformed = transform_messages(
        &normalized_context.messages,
        model,
        Some(&normalize_tc_id),
    );

    let compat = get_compat(model);
    let instruction_role = if model.reasoning && compat.supports_developer_role {
        "developer"
    } else {
        "system"
    };

    let mut messages: Vec<JsonValue> = Vec::new();
    let mut msg_index = 0usize;

    for (source_index, msg) in transformed.iter().enumerate() {
        let is_leading_sys = source_index == 0 && matches!(msg, Message::System(_));
        match msg {
            Message::System(sys) => {
                let text = if is_leading_sys {
                    get_system_message_text(sys)
                } else {
                    render_system_message_update(sys)
                };
                if !text.is_empty() {
                    messages.push(json!({
                        "role": instruction_role,
                        "content": sanitize_surrogates(&text)
                    }));
                }
            }
            Message::User(u) => match &u.content {
                UserContent::Text(s) => {
                    messages.push(json!({
                        "role": "user",
                        "content": [{ "type": "input_text", "text": sanitize_surrogates(s) }]
                    }));
                }
                UserContent::Blocks(blocks) => {
                    let parts: Vec<JsonValue> = blocks
                        .iter()
                        .map(|item| match item {
                            UserContentBlock::Text(t) => json!({
                                "type": "input_text",
                                "text": sanitize_surrogates(&t.text)
                            }),
                            UserContentBlock::Image(img) => json!({
                                "type": "input_image",
                                "detail": "auto",
                                "image_url": format!("data:{};base64,{}", img.mime_type, img.data)
                            }),
                        })
                        .collect();
                    if !parts.is_empty() {
                        messages.push(json!({
                            "role": "user",
                            "content": parts
                        }));
                    }
                }
            },
            Message::Assistant(asst) => {
                let mut output_items: Vec<JsonValue> = Vec::new();
                let is_same_provider_and_api =
                    asst.provider == model.provider && asst.api == model.api;
                let is_same_model = is_same_provider_and_api && asst.model == model.id;
                let is_different_model = is_same_provider_and_api && asst.model != model.id;
                let mut text_block_index = 0usize;

                for block in &asst.content {
                    match block {
                        ContentBlock::Thinking(th) => {
                            if let Some(sig) = th.thinking_signature.as_deref() {
                                if let Ok(reasoning_item) = serde_json::from_str::<JsonValue>(sig) {
                                    output_items.push(reasoning_item);
                                }
                            }
                        }
                        ContentBlock::Text(t) => {
                            let parsed_sig = parse_text_signature(t.text_signature.as_deref());
                            let fallback_id = if text_block_index == 0 {
                                format!("msg_pi_{msg_index}")
                            } else {
                                format!("msg_pi_{msg_index}_{text_block_index}")
                            };
                            text_block_index += 1;

                            let mut msg_id = parsed_sig
                                .as_ref()
                                .map(|(id, _)| id.clone())
                                .unwrap_or(fallback_id);
                            if msg_id.len() > 64 {
                                msg_id = format!("msg_{}", short_hash(&msg_id));
                            }
                            let mut item_obj = JsonObject::new();
                            item_obj.insert("type".to_string(), json!("message"));
                            item_obj.insert("role".to_string(), json!("assistant"));
                            item_obj.insert(
                                "content".to_string(),
                                json!([{
                                    "type": "output_text",
                                    "text": sanitize_surrogates(&t.text),
                                    "annotations": []
                                }]),
                            );
                            item_obj.insert("status".to_string(), json!("completed"));
                            item_obj.insert("id".to_string(), json!(msg_id));
                            if let Some((_, Some(phase))) = parsed_sig {
                                item_obj.insert("phase".to_string(), json!(phase));
                            }
                            output_items.push(Value::Object(item_obj));
                        }
                        ContentBlock::ToolCall(tc) => {
                            let (call_id, item_id_raw) = match tc.id.split_once('|') {
                                Some((c, i)) => (c, Some(i)),
                                None => (tc.id.as_str(), None),
                            };
                            let custom_prop = options
                                .and_then(|o| o.grammar_tool_input_properties.get(&tc.name));
                            let expected_prefix = if custom_prop.is_some() { "ctc_" } else { "fc_" };
                            let item_id = item_id_raw
                                .filter(|id| !is_different_model && id.starts_with(expected_prefix));

                            let mut call_obj = JsonObject::new();
                            if let Some(id) = item_id {
                                call_obj.insert("id".to_string(), json!(id));
                            }
                            call_obj.insert("call_id".to_string(), json!(call_id));
                            call_obj.insert("name".to_string(), json!(tc.name));
                            call_obj.insert("status".to_string(), json!("completed"));
                            if is_same_model {
                                if let Some(ns) = &tc.namespace {
                                    call_obj.insert("namespace".to_string(), json!(ns));
                                }
                            }
                            if let Some(prop) = custom_prop {
                                let input_str =
                                    get_grammar_tool_input(&tc.name, &tc.arguments, prop)?;
                                call_obj.insert("type".to_string(), json!("custom_tool_call"));
                                call_obj.insert(
                                    "input".to_string(),
                                    json!(sanitize_surrogates(&input_str)),
                                );
                            } else {
                                let args_str = serde_json::to_string(&tc.arguments)
                                    .unwrap_or_else(|_| "{}".to_string());
                                call_obj.insert("type".to_string(), json!("function_call"));
                                call_obj.insert("arguments".to_string(), json!(args_str));
                            }
                            output_items.push(Value::Object(call_obj));
                        }
                        ContentBlock::Image(_) => {}
                    }
                }
                if !output_items.is_empty() {
                    messages.extend(output_items);
                }
            }
            Message::ToolResult(tr) => {
                let call_id = tr.tool_call_id.split('|').next().unwrap_or(&tr.tool_call_id);
                let output = convert_tool_result_output(model, &tr.content);
                let is_custom = options
                    .is_some_and(|o| o.grammar_tool_input_properties.contains_key(&tr.tool_name));
                messages.push(json!({
                    "type": if is_custom { "custom_tool_call_output" } else { "function_call_output" },
                    "call_id": call_id,
                    "output": output
                }));
            }
        }
        if !is_leading_sys {
            msg_index += 1;
        }
    }

    Ok(messages)
}

fn thinking_level_str(level: ThinkingLevel) -> &'static str {
    match level {
        ThinkingLevel::Minimal => "minimal",
        ThinkingLevel::Low => "low",
        ThinkingLevel::Medium => "medium",
        ThinkingLevel::High => "high",
        ThinkingLevel::Xhigh => "xhigh",
        ThinkingLevel::Max => "max",
    }
}

pub fn build_params(
    model: &Model,
    context: &TranscriptContext,
    options: Option<&OpenAIResponsesOptions>,
    compat: &ResolvedOpenAIResponsesCompat,
) -> Result<JsonValue, String> {
    let normalized_context = resolve_transcript(context, compat.supports_mid_convo_system_messages);
    let grammar_props = create_grammar_tool_input_properties(
        &get_declared_tools(&normalized_context.messages),
        compat.supports_open_ai_grammar_tools,
    )?;

    let allowed = default_allowed_tool_call_providers();
    let input = convert_responses_messages(
        model,
        &normalized_context,
        &allowed,
        Some(&ConvertResponsesMessagesOptions {
            grammar_tool_input_properties: grammar_props,
            supports_mid_convo_system_messages: compat.supports_mid_convo_system_messages,
        }),
    )?;

    let transcript_tools =
        resolve_transcript_tools(&normalized_context.messages, TranscriptToolSupport::None);
    let request_tools = convert_responses_tools(
        &transcript_tools.request_tools,
        Some(&ConvertResponsesToolsOptions {
            strict: None,
            supports_strict_mode: compat.supports_strict_mode,
            supports_open_ai_grammar_tools: compat.supports_open_ai_grammar_tools,
        }),
    )?;

    let cache_retention = resolve_cache_retention(
        options.and_then(|o| o.base.cache_retention),
        options.and_then(|o| o.base.env.as_ref()),
    );
    let send_prompt_cache_key =
        cache_retention != CacheRetention::None && compat.prompt_cache_key_mode != "disabled";

    let mut params = JsonObject::new();
    params.insert("model".to_string(), json!(model.id));
    params.insert("input".to_string(), Value::Array(input));
    params.insert("stream".to_string(), json!(true));

    if compat.supports_store {
        params.insert("store".to_string(), json!(false));
    }

    if let Some(instr) = options.and_then(|o| o.instructions.as_deref()) {
        if !instr.is_empty() {
            params.insert("instructions".to_string(), json!(sanitize_surrogates(instr)));
        }
    }

    if send_prompt_cache_key {
        if let Some(key) =
            clamp_openai_prompt_cache_key(options.and_then(|o| o.base.session_id.as_deref()))
        {
            params.insert("prompt_cache_key".to_string(), json!(key));
        }
    }
    if cache_retention == CacheRetention::Long && compat.supports_long_cache_retention {
        params.insert("prompt_cache_retention".to_string(), json!("24h"));
    }

    if let Some(max_tokens) = options.and_then(|o| o.base.max_tokens) {
        if compat.supports_max_output_tokens {
            params.insert(
                "max_output_tokens".to_string(),
                json!(max_tokens.max(OPENAI_RESPONSES_MIN_OUTPUT_TOKENS)),
            );
        }
    }

    if let Some(temp) = options.and_then(|o| o.base.temperature) {
        params.insert("temperature".to_string(), json!(temp));
    }

    if let Some(tier) = options.and_then(|o| o.service_tier.as_deref()) {
        params.insert("service_tier".to_string(), json!(tier));
    }

    if !request_tools.is_empty() {
        params.insert("tools".to_string(), Value::Array(request_tools));
    }

    if let Some(tc) = options.and_then(|o| o.tool_choice.as_ref()) {
        params.insert("tool_choice".to_string(), tc.clone());
    }

    let eff = options.and_then(|o| o.reasoning_effort).or_else(|| {
        options
            .and_then(|o| o.reasoning_summary.as_deref())
            .map(|_| ThinkingLevel::Medium)
    });
    if model.reasoning {
        if let Some(e) = eff {
            let model_level = ModelThinkingLevel::from(e);
            let mapped_str = model
                .thinking_level_map
                .as_ref()
                .and_then(|m| m.get(&model_level))
                .and_then(|opt| opt.as_deref())
                .unwrap_or_else(|| thinking_level_str(e));
            let summary = options
                .and_then(|o| o.reasoning_summary.as_deref())
                .unwrap_or("auto");
            params.insert(
                "reasoning".to_string(),
                json!({ "effort": mapped_str, "summary": summary }),
            );
            params.insert("include".to_string(), json!(["reasoning.encrypted_content"]));
        } else if model.provider != "github-copilot" {
            let off_entry = model
                .thinking_level_map
                .as_ref()
                .and_then(|m| m.get(&ModelThinkingLevel::Off));
            if !matches!(off_entry, Some(None)) {
                let off_str = off_entry.and_then(|o| o.as_deref()).unwrap_or("none");
                params.insert("reasoning".to_string(), json!({ "effort": off_str }));
            }
        }
        if model.provider == "xai" {
            params.insert("include".to_string(), json!(["reasoning.encrypted_content"]));
        }
    }

    // Merge sampling params LAST
    let thinking_level = eff
        .map(ModelThinkingLevel::from)
        .unwrap_or(ModelThinkingLevel::Off);
    if let Some(sampling) = resolve_sampling_params(
        model,
        thinking_level,
        options.and_then(|o| o.base.sampling_params.as_ref()),
    ) {
        for (k, v) in sampling {
            params.insert(k, v);
        }
    }

    Ok(Value::Object(params))
}

// ---------------------------------------------------------------------------
// Stream Event State Machine
// ---------------------------------------------------------------------------

pub fn map_stop_reason(
    status: Option<&str>,
    incomplete_reason: Option<&str>,
) -> Result<(StopReason, Option<String>), String> {
    match status {
        None | Some("completed") | Some("in_progress") | Some("queued") => {
            Ok((StopReason::Stop, None))
        }
        Some("incomplete") => {
            if incomplete_reason == Some("max_output_tokens") {
                Ok((StopReason::Length, None))
            } else {
                let msg = match incomplete_reason {
                    Some(r) => format!("Response incomplete: {r}"),
                    None => "Response incomplete without a provider reason".to_string(),
                };
                Ok((StopReason::Error, Some(msg)))
            }
        }
        Some("failed") | Some("cancelled") => Ok((StopReason::Error, None)),
        Some(other) => Err(format!("Unhandled stop reason: {other}")),
    }
}

fn service_tier_multiplier(model: &Model, tier: Option<&str>) -> f64 {
    match tier {
        Some("flex") => 0.5,
        Some("priority") | Some("fast") => {
            if model.id == "gpt-5.5" {
                2.5
            } else {
                2.0
            }
        }
        _ => 1.0,
    }
}

fn apply_service_tier_pricing(usage: &mut Usage, tier: Option<&str>, model: &Model) {
    let mult = service_tier_multiplier(model, tier);
    if (mult - 1.0).abs() < f64::EPSILON {
        return;
    }
    usage.cost.input *= mult;
    usage.cost.output *= mult;
    usage.cost.cache_read *= mult;
    usage.cost.cache_write *= mult;
    usage.cost.total =
        usage.cost.input + usage.cost.output + usage.cost.cache_read + usage.cost.cache_write;
}

enum SlotInput {
    Json(Box<ToolCallArgumentsStream>),
    Custom {
        property: String,
        buffer: GrammarToolInputJsonBuffer,
        unsent: String,
    },
}

enum OutputSlot {
    Thinking {
        content_index: usize,
    },
    Text {
        content_index: usize,
    },
    ToolCall {
        content_index: usize,
        input: SlotInput,
    },
}

struct ResponsesStreamState {
    saw_terminal_response_event: bool,
    output_slots: HashMap<i64, OutputSlot>,
    unfinished_tool_calls: Vec<usize>,
    reasoning_blocks_by_id: HashMap<String, usize>,
    next_missing_index: i64,
}

impl ResponsesStreamState {
    fn new() -> Self {
        Self {
            saw_terminal_response_event: false,
            output_slots: HashMap::new(),
            unfinished_tool_calls: Vec::new(),
            reasoning_blocks_by_id: HashMap::new(),
            next_missing_index: -1,
        }
    }

    fn slot_key(&mut self, event: &JsonValue, create_if_missing: bool) -> i64 {
        if let Some(idx) = event.get("output_index").and_then(Value::as_i64) {
            idx
        } else if create_if_missing {
            let k = self.next_missing_index;
            self.next_missing_index -= 1;
            k
        } else {
            i64::MIN
        }
    }

    fn create_slot(
        &mut self,
        output_index: i64,
        item: &JsonValue,
        output: &mut AssistantMessage,
        stream: &AssistantMessageEventStream,
        grammar_props: &HashMap<String, String>,
    ) {
        let Some(item_obj) = item.as_object() else {
            return;
        };
        match item_obj.get("type").and_then(Value::as_str).unwrap_or("") {
            "reasoning" => {
                let idx = output.content.len();
                output
                    .content
                    .push(ContentBlock::Thinking(ThinkingContent::new("")));
                self.output_slots
                    .insert(output_index, OutputSlot::Thinking { content_index: idx });
                stream.push(AssistantMessageEvent::ThinkingStart {
                    content_index: idx,
                    partial: output.clone(),
                });
            }
            "message" => {
                if item_obj.get("phase").and_then(Value::as_str) == Some("final_answer") {
                    output.stop_reason = StopReason::Stop;
                }
                let idx = output.content.len();
                output.content.push(ContentBlock::Text(TextContent::new("")));
                self.output_slots
                    .insert(output_index, OutputSlot::Text { content_index: idx });
                stream.push(AssistantMessageEvent::TextStart {
                    content_index: idx,
                    partial: output.clone(),
                });
            }
            "function_call" => {
                let call_id = item_obj
                    .get("call_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let item_id = item_obj
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty());
                let combined_id = match item_id {
                    Some(iid) => format!("{call_id}|{iid}"),
                    None => call_id.to_string(),
                };
                let name = item_obj.get("name").and_then(Value::as_str).unwrap_or("");
                let mut args_stream = ToolCallArgumentsStream::new();
                let initial_args = item_obj
                    .get("arguments")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(|a| args_stream.append(a).clone())
                    .unwrap_or_default();
                let mut tc = ToolCall::new(combined_id, name, initial_args);
                if let Some(ns) = item_obj.get("namespace").and_then(Value::as_str) {
                    tc.namespace = Some(ns.to_string());
                }
                let idx = output.content.len();
                output.content.push(ContentBlock::ToolCall(tc));
                self.unfinished_tool_calls.push(idx);
                self.output_slots.insert(
                    output_index,
                    OutputSlot::ToolCall {
                        content_index: idx,
                        input: SlotInput::Json(Box::new(args_stream)),
                    },
                );
                stream.push(AssistantMessageEvent::ToolcallStart {
                    content_index: idx,
                    partial: output.clone(),
                });
            }
            "custom_tool_call" => {
                let call_id = item_obj
                    .get("call_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let item_id = item_obj
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty());
                let combined_id = match item_id {
                    Some(iid) => format!("{call_id}|{iid}"),
                    None => call_id.to_string(),
                };
                let name = item_obj.get("name").and_then(Value::as_str).unwrap_or("");
                let prop = grammar_props
                    .get(name)
                    .cloned()
                    .unwrap_or_else(|| "input".to_string());
                let initial_input = item_obj.get("input").and_then(Value::as_str).unwrap_or("");
                let mut buf = GrammarToolInputJsonBuffer::default();
                let unsent = append_grammar_tool_input_json_delta(&mut buf, &prop, initial_input)
                    .ok()
                    .flatten()
                    .unwrap_or_default();
                let mut initial_args = JsonObject::new();
                initial_args.insert(prop.clone(), json!(initial_input));
                let mut tc = ToolCall::new(combined_id, name, initial_args);
                if let Some(ns) = item_obj.get("namespace").and_then(Value::as_str) {
                    tc.namespace = Some(ns.to_string());
                }
                let idx = output.content.len();
                output.content.push(ContentBlock::ToolCall(tc));
                self.unfinished_tool_calls.push(idx);
                self.output_slots.insert(
                    output_index,
                    OutputSlot::ToolCall {
                        content_index: idx,
                        input: SlotInput::Custom {
                            property: prop,
                            buffer: buf,
                            unsent,
                        },
                    },
                );
                stream.push(AssistantMessageEvent::ToolcallStart {
                    content_index: idx,
                    partial: output.clone(),
                });
            }
            _ => {}
        }
    }

    fn handle_event(
        &mut self,
        event: &JsonValue,
        output: &mut AssistantMessage,
        stream: &AssistantMessageEventStream,
        model: &Model,
        grammar_props: &HashMap<String, String>,
        service_tier: Option<&str>,
    ) -> Result<(), String> {
        let ev_type = event.get("type").and_then(Value::as_str).unwrap_or("");
        match ev_type {
            "response.created" => {
                if let Some(id) = event
                    .get("response")
                    .and_then(|r| r.get("id"))
                    .and_then(Value::as_str)
                {
                    output.response_id = Some(id.to_string());
                }
            }
            "response.output_item.added" => {
                let key = self.slot_key(event, true);
                if let Some(item) = event.get("item") {
                    self.create_slot(key, item, output, stream, grammar_props);
                }
            }
            "response.content_part.added" => {
                let key = self.slot_key(event, false);
                if let Some(OutputSlot::Text { content_index }) = self.output_slots.get(&key) {
                    let idx = *content_index;
                    if let Some(initial) = event
                        .get("part")
                        .and_then(|p| p.get("text"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        if let Some(ContentBlock::Text(t)) = output.content.get_mut(idx) {
                            t.text.push_str(initial);
                        }
                        stream.push(AssistantMessageEvent::TextDelta {
                            content_index: idx,
                            delta: initial.to_string(),
                            partial: output.clone(),
                        });
                    }
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                let key = self.slot_key(event, false);
                if let Some(OutputSlot::Thinking { content_index }) = self.output_slots.get(&key) {
                    let idx = *content_index;
                    if let Some(delta) = event.get("delta").and_then(Value::as_str) {
                        if let Some(ContentBlock::Thinking(th)) = output.content.get_mut(idx) {
                            th.thinking.push_str(delta);
                        }
                        stream.push(AssistantMessageEvent::ThinkingDelta {
                            content_index: idx,
                            delta: delta.to_string(),
                            partial: output.clone(),
                        });
                    }
                }
            }
            "response.reasoning_summary_part.done" => {
                let key = self.slot_key(event, false);
                if let Some(OutputSlot::Thinking { content_index }) = self.output_slots.get(&key) {
                    let idx = *content_index;
                    if let Some(ContentBlock::Thinking(th)) = output.content.get_mut(idx) {
                        th.thinking.push_str("\n\n");
                    }
                    stream.push(AssistantMessageEvent::ThinkingDelta {
                        content_index: idx,
                        delta: "\n\n".to_string(),
                        partial: output.clone(),
                    });
                }
            }
            "response.output_text.delta" | "response.refusal.delta" => {
                let key = self.slot_key(event, false);
                if let Some(OutputSlot::Text { content_index }) = self.output_slots.get(&key) {
                    let idx = *content_index;
                    if let Some(delta) = event.get("delta").and_then(Value::as_str) {
                        if let Some(ContentBlock::Text(t)) = output.content.get_mut(idx) {
                            t.text.push_str(delta);
                        }
                        stream.push(AssistantMessageEvent::TextDelta {
                            content_index: idx,
                            delta: delta.to_string(),
                            partial: output.clone(),
                        });
                    }
                }
            }
            "response.function_call_arguments.delta" => {
                let key = self.slot_key(event, false);
                if let Some(OutputSlot::ToolCall {
                    content_index,
                    input: SlotInput::Json(args_stream),
                }) = self.output_slots.get_mut(&key)
                {
                    let idx = *content_index;
                    if let Some(delta) = event.get("delta").and_then(Value::as_str) {
                        if let Some(ContentBlock::ToolCall(tc)) = output.content.get_mut(idx) {
                            tc.arguments = args_stream.append(delta).clone();
                        }
                        stream.push(AssistantMessageEvent::ToolcallDelta {
                            content_index: idx,
                            delta: delta.to_string(),
                            partial: output.clone(),
                        });
                    }
                }
            }
            "response.function_call_arguments.done" => {
                let key = self.slot_key(event, false);
                if let Some(OutputSlot::ToolCall {
                    content_index,
                    input: SlotInput::Json(args_stream),
                }) = self.output_slots.get_mut(&key)
                {
                    let idx = *content_index;
                    if let Some(args_str) = event.get("arguments").and_then(Value::as_str) {
                        let replaced = args_stream.replace(args_str);
                        if let Some(ContentBlock::ToolCall(tc)) = output.content.get_mut(idx) {
                            tc.arguments = replaced.arguments;
                        }
                        if let Some(delta) = replaced.delta {
                            stream.push(AssistantMessageEvent::ToolcallDelta {
                                content_index: idx,
                                delta,
                                partial: output.clone(),
                            });
                        }
                    }
                }
            }
            "response.custom_tool_call_input.delta" => {
                let key = self.slot_key(event, false);
                if let Some(OutputSlot::ToolCall {
                    content_index,
                    input:
                        SlotInput::Custom {
                            property,
                            buffer,
                            unsent,
                        },
                }) = self.output_slots.get_mut(&key)
                {
                    let idx = *content_index;
                    if let Some(delta) = event.get("delta").and_then(Value::as_str) {
                        let json_delta =
                            append_grammar_tool_input_json_delta(buffer, property, delta)
                                .ok()
                                .flatten();
                        if let Some(ContentBlock::ToolCall(tc)) = output.content.get_mut(idx) {
                            let mut m = JsonObject::new();
                            m.insert(property.clone(), json!(buffer.input));
                            tc.arguments = m;
                        }
                        let emitted = if !unsent.is_empty() {
                            let mut s = std::mem::take(unsent);
                            if let Some(jd) = json_delta {
                                s.push_str(&jd);
                            }
                            Some(s)
                        } else {
                            json_delta
                        };
                        if let Some(d) = emitted {
                            stream.push(AssistantMessageEvent::ToolcallDelta {
                                content_index: idx,
                                delta: d,
                                partial: output.clone(),
                            });
                        }
                    }
                }
            }
            "response.custom_tool_call_input.done" => {
                let key = self.slot_key(event, false);
                if let Some(OutputSlot::ToolCall {
                    content_index,
                    input:
                        SlotInput::Custom {
                            property,
                            buffer,
                            unsent,
                        },
                }) = self.output_slots.get_mut(&key)
                {
                    let idx = *content_index;
                    let final_in = event.get("input").and_then(Value::as_str);
                    let json_delta =
                        close_grammar_tool_input_json(buffer, property, final_in)
                            .ok()
                            .flatten();
                    if let Some(ContentBlock::ToolCall(tc)) = output.content.get_mut(idx) {
                        let mut m = JsonObject::new();
                        m.insert(property.clone(), json!(buffer.input));
                        tc.arguments = m;
                    }
                    let emitted = if !unsent.is_empty() {
                        let mut s = std::mem::take(unsent);
                        if let Some(jd) = json_delta {
                            s.push_str(&jd);
                        }
                        Some(s)
                    } else {
                        json_delta
                    };
                    if let Some(d) = emitted {
                        stream.push(AssistantMessageEvent::ToolcallDelta {
                            content_index: idx,
                            delta: d,
                            partial: output.clone(),
                        });
                    }
                }
            }
            "response.output_item.done" => {
                let Some(item) = event.get("item") else {
                    return Ok(());
                };
                if item.get("type").and_then(Value::as_str) == Some("message")
                    && item.get("phase").and_then(Value::as_str) == Some("final_answer")
                {
                    output.stop_reason = StopReason::Stop;
                }
                let key = self.slot_key(event, false);
                if !self.output_slots.contains_key(&key) && key != i64::MIN {
                    self.create_slot(key, item, output, stream, grammar_props);
                }
                let Some(slot) = self.output_slots.remove(&key) else {
                    return Ok(());
                };
                let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
                match (item_type, slot) {
                    ("reasoning", OutputSlot::Thinking { content_index }) => {
                        let summary_text = item
                            .get("summary")
                            .and_then(Value::as_array)
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|s| s.get("text").and_then(Value::as_str))
                                    .collect::<Vec<_>>()
                                    .join("\n\n")
                            })
                            .unwrap_or_default();
                        let content_text = item
                            .get("content")
                            .and_then(Value::as_array)
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|c| c.get("text").and_then(Value::as_str))
                                    .collect::<Vec<_>>()
                                    .join("\n\n")
                            })
                            .unwrap_or_default();
                        let mut final_thinking = String::new();
                        if let Some(ContentBlock::Thinking(th)) =
                            output.content.get_mut(content_index)
                        {
                            if !summary_text.is_empty() {
                                th.thinking = summary_text;
                            } else if !content_text.is_empty() {
                                th.thinking = content_text;
                            }
                            th.thinking_signature = Some(item.to_string());
                            final_thinking = th.thinking.clone();
                        }
                        if let Some(id) = item.get("id").and_then(Value::as_str) {
                            self.reasoning_blocks_by_id
                                .insert(id.to_string(), content_index);
                        }
                        stream.push(AssistantMessageEvent::ThinkingEnd {
                            content_index,
                            content: final_thinking,
                            partial: output.clone(),
                        });
                    }
                    ("message", OutputSlot::Text { content_index }) => {
                        let full_text = item
                            .get("content")
                            .and_then(Value::as_array)
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|c| {
                                        if c.get("type").and_then(Value::as_str)
                                            == Some("output_text")
                                        {
                                            c.get("text").and_then(Value::as_str)
                                        } else {
                                            c.get("refusal").and_then(Value::as_str)
                                        }
                                    })
                                    .collect::<Vec<_>>()
                                    .join("")
                            })
                            .unwrap_or_default();
                        let id = item.get("id").and_then(Value::as_str).unwrap_or("");
                        let phase = item.get("phase").and_then(Value::as_str);
                        if let Some(ContentBlock::Text(t)) = output.content.get_mut(content_index) {
                            t.text = full_text.clone();
                            t.text_signature = Some(encode_text_signature_v1(id, phase));
                        }
                        stream.push(AssistantMessageEvent::TextEnd {
                            content_index,
                            content: full_text,
                            partial: output.clone(),
                        });
                    }
                    (
                        "function_call",
                        OutputSlot::ToolCall {
                            content_index,
                            input: SlotInput::Json(mut args_stream),
                        },
                    ) => {
                        if let Some(args_str) = item
                            .get("arguments")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            args_stream.replace(args_str);
                        }
                        let finished = args_stream.finish();
                        let tc_clone = if let Some(ContentBlock::ToolCall(tc)) =
                            output.content.get_mut(content_index)
                        {
                            tc.arguments = finished.arguments;
                            tc.arguments_error = finished.arguments_error;
                            if let Some(ns) = item.get("namespace").and_then(Value::as_str) {
                                tc.namespace = Some(ns.to_string());
                            }
                            Some(tc.clone())
                        } else {
                            None
                        };
                        self.unfinished_tool_calls.retain(|&i| i != content_index);
                        if let Some(tc) = tc_clone {
                            stream.push(AssistantMessageEvent::ToolcallEnd {
                                content_index,
                                tool_call: tc,
                                partial: output.clone(),
                            });
                        }
                    }
                    (
                        "custom_tool_call",
                        OutputSlot::ToolCall {
                            content_index,
                            input:
                                SlotInput::Custom {
                                    property,
                                    mut buffer,
                                    mut unsent,
                                },
                        },
                    ) => {
                        let final_in = item.get("input").and_then(Value::as_str);
                        let json_delta =
                            close_grammar_tool_input_json(&mut buffer, &property, final_in)
                                .ok()
                                .flatten();
                        let emitted = if !unsent.is_empty() {
                            let mut s = std::mem::take(&mut unsent);
                            if let Some(jd) = json_delta {
                                s.push_str(&jd);
                            }
                            Some(s)
                        } else {
                            json_delta
                        };
                        if let Some(ContentBlock::ToolCall(tc)) =
                            output.content.get_mut(content_index)
                        {
                            let mut m = JsonObject::new();
                            m.insert(property.clone(), json!(buffer.input));
                            tc.arguments = m;
                            if let Some(ns) = item.get("namespace").and_then(Value::as_str) {
                                tc.namespace = Some(ns.to_string());
                            }
                        }
                        if let Some(d) = emitted {
                            stream.push(AssistantMessageEvent::ToolcallDelta {
                                content_index,
                                delta: d,
                                partial: output.clone(),
                            });
                        }
                        self.unfinished_tool_calls.retain(|&i| i != content_index);
                        if let Some(ContentBlock::ToolCall(tc)) = output.content.get(content_index)
                        {
                            stream.push(AssistantMessageEvent::ToolcallEnd {
                                content_index,
                                tool_call: tc.clone(),
                                partial: output.clone(),
                            });
                        }
                    }
                    _ => {}
                }
            }
            "response.completed" | "response.incomplete" => {
                self.saw_terminal_response_event = true;
                if let Some(resp) = event.get("response") {
                    // Backfill reasoning encrypted_content from response.output if missing
                    if let Some(out_arr) = resp.get("output").and_then(Value::as_array) {
                        for item in out_arr {
                            if item.get("type").and_then(Value::as_str) != Some("reasoning") {
                                continue;
                            }
                            let Some(enc) = item
                                .get("encrypted_content")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                            else {
                                continue;
                            };
                            let Some(id) = item.get("id").and_then(Value::as_str) else {
                                continue;
                            };
                            if let Some(&idx) = self.reasoning_blocks_by_id.get(id) {
                                if let Some(ContentBlock::Thinking(th)) =
                                    output.content.get_mut(idx)
                                {
                                    if let Some(sig) = th.thinking_signature.as_deref() {
                                        if let Ok(mut parsed) =
                                            serde_json::from_str::<JsonValue>(sig)
                                        {
                                            if parsed
                                                .get("encrypted_content")
                                                .and_then(Value::as_str)
                                                .is_none_or(str::is_empty)
                                            {
                                                if let Some(obj) = parsed.as_object_mut() {
                                                    obj.insert(
                                                        "encrypted_content".to_string(),
                                                        json!(enc),
                                                    );
                                                    th.thinking_signature =
                                                        Some(Value::Object(obj.clone()).to_string());
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }

                    // Input transformations diagnostic (excluding turn_boundary)
                    if let Some(transforms) =
                        resp.get("input_transformations").and_then(Value::as_array)
                    {
                        let removals: Vec<JsonValue> = transforms
                            .iter()
                            .filter(|t| {
                                t.get("type").and_then(Value::as_str) == Some("reasoning")
                                    && t.get("action").and_then(Value::as_str) == Some("removed")
                                    && t.get("reason").and_then(Value::as_str)
                                        != Some("turn_boundary")
                            })
                            .cloned()
                            .collect();
                        if !removals.is_empty() {
                            let mut details = JsonObject::new();
                            details.insert("transformations".to_string(), Value::Array(removals));
                            output.diagnostics.get_or_insert_with(Vec::new).push(
                                AssistantMessageDiagnostic {
                                    diagnostic_type: "openai_input_transformations".to_string(),
                                    timestamp: now_millis(),
                                    error: None,
                                    details: Some(details),
                                },
                            );
                        }
                    }

                    if let Some(id) = resp.get("id").and_then(Value::as_str) {
                        output.response_id = Some(id.to_string());
                    }

                    if let Some(u) = resp.get("usage").and_then(Value::as_object) {
                        let input_details = u.get("input_tokens_details").and_then(Value::as_object);
                        let cached = input_details
                            .and_then(|d| d.get("cached_tokens"))
                            .and_then(Value::as_u64)
                            .unwrap_or(0);
                        let cache_write = input_details
                            .and_then(|d| d.get("cache_write_tokens"))
                            .and_then(Value::as_u64)
                            .unwrap_or(0);
                        let raw_in = u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
                        let out_toks = u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
                        let reasoning_toks = u
                            .get("output_tokens_details")
                            .and_then(|d| d.get("reasoning_tokens"))
                            .and_then(Value::as_u64)
                            .unwrap_or(0);
                        let total = u
                            .get("total_tokens")
                            .and_then(Value::as_u64)
                            .unwrap_or_else(|| raw_in.saturating_add(out_toks));
                        output.usage = Usage {
                            input: raw_in.saturating_sub(cached).saturating_sub(cache_write),
                            output: out_toks,
                            cache_read: cached,
                            cache_write,
                            cache_write_1h: None,
                            reasoning: Some(reasoning_toks),
                            image_output: None,
                            total_tokens: total,
                            cost: Default::default(),
                        };
                    }
                    calculate_cost(model, &mut output.usage);
                    let resolved_tier = resp
                        .get("service_tier")
                        .and_then(Value::as_str)
                        .or(service_tier);
                    apply_service_tier_pricing(&mut output.usage, resolved_tier, model);

                    let status = resp.get("status").and_then(Value::as_str);
                    let incomplete_reason = resp
                        .get("incomplete_details")
                        .and_then(|d| d.get("reason"))
                        .and_then(Value::as_str);
                    output.raw_stop_reason = match (status, incomplete_reason) {
                        (Some(s), Some(r)) => Some(format!("{s}.{r}")),
                        (Some(s), None) => Some(s.to_string()),
                        _ => None,
                    };
                    let (stop, err_msg) = map_stop_reason(status, incomplete_reason)?;
                    output.stop_reason = stop;
                    output.error_message = err_msg;
                    if output.stop_reason == StopReason::Stop
                        && output
                            .content
                            .iter()
                            .any(|b| matches!(b, ContentBlock::ToolCall(_)))
                    {
                        output.stop_reason = StopReason::ToolUse;
                    }
                }
            }
            "error" => {
                let code = event.get("code").and_then(Value::as_str).unwrap_or("unknown");
                let msg = event
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("Unknown error");
                return Err(format!("Error Code {code}: {msg}"));
            }
            "response.failed" => {
                self.saw_terminal_response_event = true;
                if let Some(resp) = event.get("response") {
                    output.raw_stop_reason = resp
                        .get("status")
                        .and_then(Value::as_str)
                        .map(ToString::to_string);
                    if let Some(err) = resp.get("error").and_then(Value::as_object) {
                        let code = err.get("code").and_then(Value::as_str).unwrap_or("unknown");
                        let msg = err
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("no message");
                        return Err(format!("{code}: {msg}"));
                    }
                    if let Some(reason) = resp
                        .get("incomplete_details")
                        .and_then(|d| d.get("reason"))
                        .and_then(Value::as_str)
                    {
                        return Err(format!("incomplete: {reason}"));
                    }
                }
                return Err("Unknown error (no error details in response)".to_string());
            }
            _ => {}
        }
        Ok(())
    }

    fn finish(&self, output: &AssistantMessage) -> Result<(), String> {
        if !self.saw_terminal_response_event {
            return Err("OpenAI Responses stream ended before a terminal response event".to_string());
        }
        if output.stop_reason == StopReason::ToolUse {
            if let Some(&idx) = self.unfinished_tool_calls.first() {
                if let Some(ContentBlock::ToolCall(tc)) = output.content.get(idx) {
                    return Err(format!(
                        "OpenAI Responses stream completed with an unfinished tool call: {} ({})",
                        tc.name, tc.id
                    ));
                }
            }
        }
        Ok(())
    }
}

pub fn process_responses_events(
    events: &[JsonValue],
    output: &mut AssistantMessage,
    stream: &AssistantMessageEventStream,
    model: &Model,
    grammar_props: &HashMap<String, String>,
    service_tier: Option<&str>,
) -> Result<(), String> {
    let mut state = ResponsesStreamState::new();
    for ev in events {
        state.handle_event(ev, output, stream, model, grammar_props, service_tier)?;
    }
    state.finish(output)
}

fn headers_to_map(headers: &HeaderMap) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for (k, v) in headers {
        if let Ok(s) = v.to_str() {
            map.insert(k.as_str().to_lowercase(), s.to_string());
        }
    }
    map
}

fn reset_responses_output(output: &mut AssistantMessage) {
    output.content.clear();
    output.response_model = None;
    output.response_id = None;
    output.provider_thinking_level = None;
    output.diagnostics = None;
    output.usage = Usage::default();
    output.stop_reason = StopReason::Pending;
    output.error_message = None;
    output.raw_stop_reason = None;
    output.end_turn = None;
    output.timestamp = now_millis();
}

pub fn stream_openai_responses(
    model: &Model,
    context: &TranscriptContext,
    options: Option<&OpenAIResponsesOptions>,
) -> AssistantMessageEventStream {
    let stream = create_assistant_message_event_stream();
    let model = model.clone();
    let compat = get_compat(&model);
    let normalized_context = resolve_transcript(context, compat.supports_mid_convo_system_messages);
    let options = options.cloned().unwrap_or_default();
    let stream_out = stream.clone();

    tokio::spawn(async move {
        let mut output = AssistantMessage {
            content: Vec::new(),
            api: model.api.clone(),
            provider: model.provider.clone(),
            model: model.id.clone(),
            response_model: None,
            response_id: None,
            provider_thinking_level: None,
            thinking_level: None,
            diagnostics: None,
            usage: Usage::default(),
            stop_reason: StopReason::Pending,
            deferred: None,
            error_message: None,
            raw_stop_reason: None,
            end_turn: None,
            timestamp: now_millis(),
            duration_ms: None,
        };

        let run_res: Result<(), String> = async {
            let api_key = get_client_api_key(
                &model.provider,
                options.base.api_key.as_deref(),
                options.base.headers.as_ref(),
            )?;

            let cache_retention = resolve_cache_retention(
                options.base.cache_retention,
                options.base.env.as_ref(),
            );
            let cache_session_id = if cache_retention == CacheRetention::None {
                None
            } else {
                options.base.session_id.as_deref()
            };

            let grammar_props = create_grammar_tool_input_properties(
                &get_declared_tools(&normalized_context.messages),
                compat.supports_open_ai_grammar_tools,
            )?;

            let req_headers = build_headers(
                &model,
                &api_key,
                Some(&options),
                &compat,
                cache_session_id,
            );

            let mut params = build_params(&model, &normalized_context, Some(&options), &compat)?;
            if let Some(on_payload) = &options.base.on_payload {
                if let Some(next_params) = on_payload(params.clone(), &model) {
                    params = next_params;
                }
            }

            if options.base.signal.as_ref().is_some_and(|s| s.is_aborted()) {
                return Err("Request was aborted".to_string());
            }

            let initial_client = build_provider_http_client(options.base.timeout_ms)?;
            let max_transport_retries = options
                .base
                .max_retries
                .unwrap_or(DEFAULT_EMPTY_RESPONSE_MAX_RETRIES);
            let mut transport_attempt = 0u32;
            let mut emitted_start = false;

            let url = responses_endpoint_url(&model.base_url);
            let mut http_headers = HeaderMap::new();
            for (k, v_opt) in &req_headers {
                if let Some(v) = v_opt {
                    if let (Ok(name), Ok(val)) = (
                        HeaderName::from_bytes(k.as_bytes()),
                        HeaderValue::from_str(v),
                    ) {
                        http_headers.insert(name, val);
                    }
                }
            }
            http_headers.insert(
                reqwest::header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );

            loop {
                if options.base.signal.as_ref().is_some_and(|s| s.is_aborted()) {
                    return Err("Request was aborted".to_string());
                }

                let on_error_response: Option<OnErrorResponseFn> =
                    options.base.on_response.clone().map(|cb| {
                        let model_cb = model.clone();
                        Arc::new(move |resp: ProviderResponse| {
                            let cb = Arc::clone(&cb);
                            let m = model_cb.clone();
                            Box::pin(async move {
                                cb(resp, &m);
                                Ok(())
                            })
                                as std::pin::Pin<
                                    Box<dyn std::future::Future<Output = Result<(), String>> + Send>,
                                >
                        }) as OnErrorResponseFn
                    });

                let remaining = max_transport_retries.saturating_sub(transport_attempt);
                let retry_opts = ProviderRetryOptions {
                    max_retries: Some(remaining),
                    max_retry_delay_ms: options.base.max_retry_delay_ms,
                    signal: options.base.signal.clone(),
                    no_retry_statuses: None,
                    on_error_response,
                };

                let signal_for_req = options.base.signal.clone();
                let timeout_ms = options.base.timeout_ms;
                let force_fresh = transport_attempt > 0;
                let local_attempt = Arc::new(AtomicU32::new(0));
                let http_retries_used = Arc::new(AtomicU32::new(0));
                let http_retries_used_c = Arc::clone(&http_retries_used);
                let response = retry_provider_request(
                    || {
                        let attempt_idx = local_attempt.fetch_add(1, Ordering::SeqCst);
                        if attempt_idx > 0 {
                            http_retries_used_c.fetch_add(1, Ordering::SeqCst);
                        }
                        let use_fresh = force_fresh || attempt_idx > 0;
                        let initial_client = initial_client.clone();
                        let url = url.clone();
                        let headers = http_headers.clone();
                        let body = params.clone();
                        let sig = signal_for_req.clone();
                        async move {
                            if sig.as_ref().is_some_and(|s| s.is_aborted()) {
                                return Err(ProviderRetryError::Aborted);
                            }
                            let client = if use_fresh {
                                build_provider_http_client(timeout_ms)
                                    .map_err(ProviderRetryError::Other)?
                            } else {
                                initial_client
                            };
                            let send_fut = client.post(&url).headers(headers).json(&body).send();
                            let resp = match &sig {
                                Some(s) => tokio::select! {
                                    _ = s.cancelled() => return Err(ProviderRetryError::Aborted),
                                    res = send_fut => res,
                                },
                                None => send_fut.await,
                            }
                            .map_err(|e| {
                                ProviderRetryError::http(None, HashMap::new(), e.to_string())
                            })?;

                            let status = resp.status();
                            let resp_headers = headers_to_map(resp.headers());
                            if !status.is_success() {
                                let body_text = resp.text().await.unwrap_or_default();
                                let msg = if body_text.trim().is_empty() {
                                    format!("HTTP {}", status.as_u16())
                                } else {
                                    format!("{}: {}", status.as_u16(), body_text.trim())
                                };
                                return Err(ProviderRetryError::http(
                                    Some(status.as_u16()),
                                    resp_headers,
                                    msg,
                                ));
                            }
                            Ok(resp)
                        }
                    },
                    retry_opts,
                )
                .await
                .map_err(|e| e.to_string())?;
                transport_attempt =
                    transport_attempt.saturating_add(http_retries_used.load(Ordering::SeqCst));

                if let Some(on_resp) = &options.base.on_response {
                    on_resp(
                        ProviderResponse {
                            status: response.status().as_u16(),
                            headers: headers_to_map(response.headers()),
                        },
                        &model,
                    );
                }

                if !emitted_start {
                    emitted_start = true;
                    stream_out.push(AssistantMessageEvent::Start {
                        partial: output.clone(),
                    });
                }

                let mut state = ResponsesStreamState::new();
                let mut sse = SseDecoder::new();
                let mut byte_stream = response.bytes_stream();

                let idle_timeout_ms = resolve_sse_idle_timeout_ms(
                    options.sse_idle_timeout_ms,
                    options.base.env.as_ref(),
                );
                let idle_timeout = Duration::from_millis(idle_timeout_ms);

                let stream_res: Result<(), String> = async {
                    loop {
                        let next_chunk = match &options.base.signal {
                            Some(sig) => {
                                if sig.is_aborted() {
                                    return Err("Request was aborted".to_string());
                                }
                                tokio::select! {
                                    _ = sig.cancelled() => return Err("Request was aborted".to_string()),
                                    timed = tokio::time::timeout(idle_timeout, byte_stream.next()) => {
                                        match timed {
                                            Ok(item) => item,
                                            Err(_) => return Err(format!(
                                                "SSE stream idle timeout after {idle_timeout_ms}ms"
                                            )),
                                        }
                                    }
                                }
                            }
                            None => match tokio::time::timeout(idle_timeout, byte_stream.next()).await {
                                Ok(item) => item,
                                Err(_) => {
                                    return Err(format!(
                                        "SSE stream idle timeout after {idle_timeout_ms}ms"
                                    ))
                                }
                            },
                        };
                        match next_chunk {
                            Some(Ok(bytes)) => {
                                for ev in sse.push(&bytes) {
                                    let data = ev.data.trim();
                                    if data.is_empty() || data == "[DONE]" {
                                        continue;
                                    }
                                    if let Ok(parsed) = parse_json_with_repair(data) {
                                        if let Some(cb) = &options.base.on_provider_stream_event {
                                            cb(parsed.clone(), &model);
                                        }
                                        state.handle_event(
                                            &parsed,
                                            &mut output,
                                            &stream_out,
                                            &model,
                                            &grammar_props,
                                            options.service_tier.as_deref(),
                                        )?;
                                    }
                                }
                            }
                            Some(Err(e)) => return Err(format!("Stream read error: {e}")),
                            None => break,
                        }
                    }

                    for ev in sse.end() {
                        let data = ev.data.trim();
                        if data.is_empty() || data == "[DONE]" {
                            continue;
                        }
                        if let Ok(parsed) = parse_json_with_repair(data) {
                            if let Some(cb) = &options.base.on_provider_stream_event {
                                cb(parsed.clone(), &model);
                            }
                            state.handle_event(
                                &parsed,
                                &mut output,
                                &stream_out,
                                &model,
                                &grammar_props,
                                options.service_tier.as_deref(),
                            )?;
                        }
                    }

                    state.finish(&output)?;

                    if options.base.signal.as_ref().is_some_and(|s| s.is_aborted()) {
                        return Err("Request was aborted".to_string());
                    }
                    if output.stop_reason == StopReason::Pending {
                        return Err("OpenAI Responses stream ended without a stop reason".to_string());
                    }
                    if matches!(output.stop_reason, StopReason::Aborted | StopReason::Error) {
                        return Err(output
                            .error_message
                            .clone()
                            .unwrap_or_else(|| "An unknown error occurred".to_string()));
                    }
                    Ok(())
                }
                .await;

                match stream_res {
                    Ok(()) => {
                        let aborted = options.base.signal.as_ref().is_some_and(|s| s.is_aborted());
                        if !aborted
                            && is_empty_stop_response(&output)
                            && transport_attempt < max_transport_retries
                        {
                            transport_attempt += 1;
                            let delay_ms = compute_transport_retry_delay_ms(
                                transport_attempt,
                                options.base.max_retry_delay_ms,
                            );
                            if sleep_abortable(delay_ms, options.base.signal.as_ref())
                                .await
                                .is_err()
                            {
                                return Err("Request was aborted".to_string());
                            }
                            reset_responses_output(&mut output);
                            continue;
                        }
                    }
                    Err(err_msg) => {
                        let aborted = options.base.signal.as_ref().is_some_and(|s| s.is_aborted());
                        if !aborted
                            && transport_attempt < max_transport_retries
                            && is_retryable_mid_stream_error(&err_msg)
                        {
                            transport_attempt += 1;
                            let delay_ms = compute_transport_retry_delay_ms(
                                transport_attempt,
                                options.base.max_retry_delay_ms,
                            );
                            if sleep_abortable(delay_ms, options.base.signal.as_ref())
                                .await
                                .is_err()
                            {
                                return Err("Request was aborted".to_string());
                            }
                            reset_responses_output(&mut output);
                            continue;
                        }
                        return Err(err_msg);
                    }
                }

                stream_out.push(AssistantMessageEvent::Done {
                    reason: output.stop_reason,
                    message: output.clone(),
                });
                stream_out.end(None);
                return Ok(());
            }
        }
        .await;

        if let Err(err_msg) = run_res {
            output.stop_reason = if options.base.signal.as_ref().is_some_and(|s| s.is_aborted()) {
                StopReason::Aborted
            } else {
                StopReason::Error
            };
            output.error_message = Some(err_msg);
            stream_out.push(AssistantMessageEvent::Error {
                reason: output.stop_reason,
                error: output.clone(),
            });
            stream_out.end(None);
        }
    });

    stream
}

pub fn stream_openai_responses_simple(
    model: &Model,
    context: &TranscriptContext,
    options: Option<&SimpleStreamOptions>,
) -> AssistantMessageEventStream {
    let base = build_base_options(
        model,
        context,
        options,
        options.and_then(|o| o.base.api_key.as_deref()),
    );
    let clamped_reasoning = options
        .and_then(|o| o.reasoning)
        .map(|lvl| clamp_thinking_level(model, ModelThinkingLevel::from(lvl)));
    let reasoning_effort = clamped_reasoning.and_then(|lvl| ThinkingLevel::try_from(lvl).ok());

    let tool_choice = options.and_then(|o| o.tool_choice).map(|tc| match tc {
        ToolChoice::Auto => json!("auto"),
        ToolChoice::None => json!("none"),
    });

    let opts = OpenAIResponsesOptions {
        base,
        tool_choice,
        reasoning_effort,
        ..Default::default()
    };
    stream_openai_responses(model, context, Some(&opts))
}
