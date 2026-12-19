//! OpenAI Chat Completions (including DeepSeek & OpenAI-compatible endpoints) provider
//! matching `pi-mono/packages/ai/src/api/openai-completions.ts`.

#[path = "openai/constrained_sampling.rs"]
pub mod constrained_sampling;
#[path = "openai/reasoning.rs"]
pub mod reasoning;

use std::collections::HashMap;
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
use crate::providers::ApiProvider;
use crate::retry::{
    build_provider_http_client, compute_transport_retry_delay_ms, is_empty_stop_response,
    is_retryable_mid_stream_error, resolve_sse_idle_timeout_ms, retry_provider_request,
    sleep_abortable, OnErrorResponseFn, ProviderRetryError, ProviderRetryOptions,
    DEFAULT_EMPTY_RESPONSE_MAX_RETRIES,
};
use crate::sanitize::sanitize_surrogates;
use crate::simple_options::{
    build_base_options, clamp_thinking_budget_to_answer_room, resolve_sampling_params,
    thinking_budget_for_level,
};
use crate::sse::SseDecoder;
use crate::streaming_json::ToolCallArgumentsStream;
use crate::transcript::{
    get_declared_tools, get_system_message_text, render_system_message_update, resolve_transcript,
    resolve_transcript_tools, TranscriptToolSupport,
};
use crate::transform_messages::{normalize_openai_tool_call_id, transform_messages};
use crate::types::{
    known_api, now_millis, AssistantMessage, AssistantMessageEvent, CacheRetention, ContentBlock,
    JsonObject, JsonValue, Message, Model, ModelInputModality, ModelThinkingLevel, ProviderEnv,
    ProviderHeaders, ProviderResponse, SimpleStreamOptions, StopReason, StreamOptions, TextContent,
    ThinkingBudgets, ThinkingContent, ThinkingLevel, Tool, ToolCall, ToolChoice, TranscriptContext,
    Usage, UserContent, UserContentBlock,
};

use constrained_sampling::{
    append_grammar_tool_input_json_delta, close_grammar_tool_input_json,
    create_grammar_tool_input_properties, get_grammar_tool_input, get_json_schema_tool_parameters,
    resolve_grammar_constrained_sampling, resolve_json_schema_strict_sampling,
    GrammarToolInputJsonBuffer,
};
use reasoning::{
    append_openai_reasoning_detail, decode_legacy_tool_call_reasoning_detail,
    decode_thinking_signature, encode_thinking_signature, parse_openai_reasoning_detail,
    CompletionsThinkingSignature, OPENAI_COMPLETIONS_REASONING_FIELDS,
};

pub const OPENAI_PROMPT_CACHE_KEY_MAX_LENGTH: usize = 64;

#[derive(Debug, Clone, Default)]
pub struct OpenAICompletionsOptions {
    pub base: StreamOptions,
    pub tool_choice: Option<JsonValue>,
    pub reasoning_effort: Option<ThinkingLevel>,
    pub thinking_budgets: Option<ThinkingBudgets>,
    pub sse_idle_timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedOpenAICompletionsCompat {
    pub supports_store: bool,
    pub supports_developer_role: bool,
    pub supports_reasoning_effort: bool,
    pub supports_usage_in_streaming: bool,
    pub supports_finish_reason: bool,
    pub max_tokens_field: String,
    pub requires_tool_result_name: bool,
    pub requires_assistant_after_tool_result: bool,
    pub requires_non_null_assistant_content: bool,
    pub requires_tools_with_tool_history: bool,
    pub requires_thinking_as_text: bool,
    pub requires_reasoning_content_on_assistant_messages: bool,
    pub thinking_format: String,
    pub open_router_routing: JsonObject,
    pub vercel_gateway_routing: JsonObject,
    pub chat_template_kwargs: JsonObject,
    pub chat_template_args: JsonObject,
    pub zai_tool_stream: bool,
    pub supports_thinking_token_budget: bool,
    pub thinking_token_budget_field: Option<String>,
    pub supports_strict_mode: bool,
    pub supports_open_ai_grammar_tools: bool,
    pub supports_mid_convo_system_messages: bool,
    pub supports_mid_convo_tool_additions: bool,
    pub cache_control_format: Option<String>,
    pub send_session_affinity_headers: bool,
    pub session_affinity_format: String,
    pub supports_long_cache_retention: bool,
    pub prompt_cache_key_mode: Option<String>,
    pub vllm_priority: Option<f64>,
}

pub struct OpenAICompletionsProvider;

impl ApiProvider for OpenAICompletionsProvider {
    fn api(&self) -> &str {
        known_api::OPENAI_COMPLETIONS
    }

    fn stream(
        &self,
        model: &Model,
        context: &TranscriptContext,
        options: Option<&StreamOptions>,
    ) -> AssistantMessageEventStream {
        let opts = options.map(|base| OpenAICompletionsOptions {
            base: base.clone(),
            ..Default::default()
        });
        stream_openai_completions(model, context, opts.as_ref())
    }

    fn stream_simple(
        &self,
        model: &Model,
        context: &TranscriptContext,
        options: Option<&SimpleStreamOptions>,
    ) -> AssistantMessageEventStream {
        stream_openai_completions_simple(model, context, options)
    }
}

pub fn clamp_openai_prompt_cache_key(key: Option<&str>) -> Option<String> {
    let k = key?;
    let mut chars = k.chars();
    let clamped: String = chars.by_ref().take(OPENAI_PROMPT_CACHE_KEY_MAX_LENGTH).collect();
    Some(clamped)
}

pub fn is_openrouter_model(model: &Model) -> bool {
    model.provider == "openrouter" || model.base_url.contains("openrouter.ai")
}

fn is_valid_cost(v: Option<f64>) -> Option<f64> {
    v.filter(|x| x.is_finite() && *x >= 0.0)
}

pub fn apply_openrouter_reported_cost(usage: &mut Usage, raw_usage: &JsonValue) {
    let Some(obj) = raw_usage.as_object() else {
        return;
    };
    let Some(cost) = is_valid_cost(obj.get("cost").and_then(Value::as_f64)) else {
        return;
    };
    match obj.get("is_byok").and_then(Value::as_bool) {
        Some(false) => {
            usage.cost.total = cost;
            usage.cost.total_from_provider = Some(true);
        }
        Some(true) => {
            let Some(details) = obj.get("cost_details").and_then(Value::as_object) else {
                return;
            };
            let upstream = match details.get("upstream_inference_cost") {
                Some(Value::Null) => {
                    let Some(prompt_c) = is_valid_cost(
                        details
                            .get("upstream_inference_prompt_cost")
                            .and_then(Value::as_f64),
                    ) else {
                        return;
                    };
                    let Some(comp_c) = is_valid_cost(
                        details
                            .get("upstream_inference_completions_cost")
                            .and_then(Value::as_f64),
                    ) else {
                        return;
                    };
                    prompt_c + comp_c
                }
                Some(v) => {
                    let Some(u) = is_valid_cost(v.as_f64()) else {
                        return;
                    };
                    u
                }
                None => return,
            };
            usage.cost.total = cost + upstream;
            usage.cost.total_from_provider = Some(true);
        }
        None => {}
    }
}

pub fn detect_compat(model: &Model) -> ResolvedOpenAICompletionsCompat {
    let provider = model.provider.as_str();
    let base_url = model.base_url.as_str();
    let base_lower = base_url.to_lowercase();

    let is_zai = provider == "zai"
        || provider == "zai-coding-cn"
        || base_url.contains("api.z.ai")
        || base_url.contains("open.bigmodel.cn");
    let is_together = provider == "together"
        || base_url.contains("api.together.ai")
        || base_url.contains("api.together.xyz");
    let is_moonshot = provider == "moonshotai"
        || provider == "moonshotai-cn"
        || base_url.contains("api.moonshot.");
    let is_openrouter = provider == "openrouter" || base_url.contains("openrouter.ai");
    let is_cf_workers =
        provider == "cloudflare-workers-ai" || base_url.contains("api.cloudflare.com");
    let is_cf_aig =
        provider == "cloudflare-ai-gateway" || base_url.contains("gateway.ai.cloudflare.com");
    let is_nvidia = provider == "nvidia" || base_url.contains("integrate.api.nvidia.com");
    let is_ant_ling = provider == "ant-ling" || base_url.contains("api.ant-ling.com");
    let is_cerebras = provider == "cerebras" || base_url.contains("cerebras.ai");
    let is_deepseek = provider == "deepseek" || base_lower.contains("deepseek.com");
    let is_grok = provider == "xai" || base_url.contains("api.x.ai");
    let is_openai = provider == "openai" || base_url.contains("api.openai.com");

    let is_non_standard = is_nvidia
        || is_cerebras
        || is_grok
        || is_together
        || base_url.contains("chutes.ai")
        || is_deepseek
        || is_zai
        || is_moonshot
        || provider == "opencode"
        || base_url.contains("opencode.ai")
        || is_cf_workers
        || is_cf_aig
        || is_ant_ling;

    let use_max_tokens = base_url.contains("chutes.ai")
        || is_deepseek
        || is_moonshot
        || is_cf_aig
        || is_together
        || is_nvidia
        || is_ant_ling
        || is_zai;

    let cache_control_format = if provider == "openrouter" && model.id.starts_with("anthropic/") {
        Some("anthropic".to_string())
    } else {
        None
    };

    let thinking_format = if is_deepseek || is_ant_ling {
        "deepseek"
    } else if is_zai {
        "zai"
    } else if is_together {
        "together"
    } else if is_openrouter {
        "openrouter"
    } else {
        "openai"
    };

    ResolvedOpenAICompletionsCompat {
        supports_store: !is_non_standard,
        supports_developer_role: is_openai,
        supports_reasoning_effort: !is_grok
            && !is_zai
            && !is_moonshot
            && !is_together
            && !is_cf_aig
            && !is_nvidia
            && !is_ant_ling,
        supports_usage_in_streaming: true,
        supports_finish_reason: true,
        max_tokens_field: if use_max_tokens {
            "max_tokens".to_string()
        } else {
            "max_completion_tokens".to_string()
        },
        requires_tool_result_name: false,
        requires_assistant_after_tool_result: false,
        requires_non_null_assistant_content: false,
        requires_tools_with_tool_history: false,
        requires_thinking_as_text: false,
        requires_reasoning_content_on_assistant_messages: is_deepseek,
        thinking_format: thinking_format.to_string(),
        open_router_routing: JsonObject::new(),
        vercel_gateway_routing: JsonObject::new(),
        chat_template_kwargs: JsonObject::new(),
        chat_template_args: JsonObject::new(),
        zai_tool_stream: false,
        supports_thinking_token_budget: false,
        thinking_token_budget_field: None,
        supports_strict_mode: false,
        supports_open_ai_grammar_tools: false,
        supports_mid_convo_system_messages: false,
        supports_mid_convo_tool_additions: false,
        cache_control_format,
        send_session_affinity_headers: is_openrouter,
        session_affinity_format: if is_openrouter {
            "openrouter".to_string()
        } else {
            "openai".to_string()
        },
        supports_long_cache_retention: !(is_together
            || is_cf_workers
            || is_cf_aig
            || is_nvidia
            || is_ant_ling),
        prompt_cache_key_mode: None,
        vllm_priority: None,
    }
}

pub fn get_compat(model: &Model) -> ResolvedOpenAICompletionsCompat {
    let detected = detect_compat(model);
    let Some(c) = &model.compat else {
        return detected;
    };

    let thinking_format = match c.thinking_format.as_deref() {
        Some("ant-ling") => "deepseek".to_string(),
        Some(other) => other.to_string(),
        None => detected.thinking_format,
    };

    ResolvedOpenAICompletionsCompat {
        supports_store: c.supports_store.unwrap_or(detected.supports_store),
        supports_developer_role: c
            .supports_developer_role
            .unwrap_or(detected.supports_developer_role),
        supports_reasoning_effort: c
            .supports_reasoning_effort
            .unwrap_or(detected.supports_reasoning_effort),
        supports_usage_in_streaming: c
            .supports_usage_in_streaming
            .unwrap_or(detected.supports_usage_in_streaming),
        supports_finish_reason: c
            .supports_finish_reason
            .unwrap_or(detected.supports_finish_reason),
        max_tokens_field: c
            .max_tokens_field
            .clone()
            .unwrap_or(detected.max_tokens_field),
        requires_tool_result_name: c
            .requires_tool_result_name
            .unwrap_or(detected.requires_tool_result_name),
        requires_assistant_after_tool_result: c
            .requires_assistant_after_tool_result
            .unwrap_or(detected.requires_assistant_after_tool_result),
        requires_non_null_assistant_content: c
            .requires_non_null_assistant_content
            .unwrap_or(detected.requires_non_null_assistant_content),
        requires_tools_with_tool_history: c
            .requires_tools_with_tool_history
            .unwrap_or(detected.requires_tools_with_tool_history),
        requires_thinking_as_text: c
            .requires_thinking_as_text
            .unwrap_or(detected.requires_thinking_as_text),
        requires_reasoning_content_on_assistant_messages: c
            .requires_reasoning_content_on_assistant_messages
            .unwrap_or(detected.requires_reasoning_content_on_assistant_messages),
        thinking_format,
        open_router_routing: c.open_router_routing.clone().unwrap_or_default(),
        vercel_gateway_routing: c
            .vercel_gateway_routing
            .clone()
            .unwrap_or(detected.vercel_gateway_routing),
        chat_template_kwargs: c
            .chat_template_kwargs
            .clone()
            .unwrap_or(detected.chat_template_kwargs),
        chat_template_args: c
            .chat_template_args
            .clone()
            .unwrap_or(detected.chat_template_args),
        zai_tool_stream: c.zai_tool_stream.unwrap_or(detected.zai_tool_stream),
        supports_thinking_token_budget: c
            .supports_thinking_token_budget
            .unwrap_or(detected.supports_thinking_token_budget),
        thinking_token_budget_field: c
            .thinking_token_budget_field
            .clone()
            .or(detected.thinking_token_budget_field),
        supports_strict_mode: c
            .supports_strict_mode
            .unwrap_or(detected.supports_strict_mode),
        supports_open_ai_grammar_tools: c
            .supports_open_ai_grammar_tools
            .unwrap_or(detected.supports_open_ai_grammar_tools),
        supports_mid_convo_system_messages: c
            .supports_mid_convo_system_messages
            .unwrap_or(detected.supports_mid_convo_system_messages),
        supports_mid_convo_tool_additions: c
            .supports_mid_convo_tool_additions
            .unwrap_or(detected.supports_mid_convo_tool_additions),
        cache_control_format: c
            .cache_control_format
            .clone()
            .or(detected.cache_control_format),
        send_session_affinity_headers: c
            .send_session_affinity_headers
            .unwrap_or(detected.send_session_affinity_headers),
        session_affinity_format: c
            .session_affinity_format
            .clone()
            .unwrap_or(detected.session_affinity_format),
        supports_long_cache_retention: c
            .supports_long_cache_retention
            .unwrap_or(detected.supports_long_cache_retention),
        prompt_cache_key_mode: c.prompt_cache_key_mode.clone(),
        vllm_priority: c.vllm_priority,
    }
}

pub fn map_stop_reason(reason: Option<&str>) -> (StopReason, Option<String>) {
    match reason {
        None | Some("stop") | Some("end") => (StopReason::Stop, None),
        Some("length") => (StopReason::Length, None),
        Some("function_call") | Some("tool_calls") => (StopReason::ToolUse, None),
        Some("content_filter") => (
            StopReason::Error,
            Some("Provider finish_reason: content_filter".to_string()),
        ),
        Some("network_error") => (
            StopReason::Error,
            Some("Provider finish_reason: network_error".to_string()),
        ),
        Some(other) => (
            StopReason::Error,
            Some(format!("Provider finish_reason: {other}")),
        ),
    }
}

pub fn parse_chunk_usage(raw_usage: &JsonValue, model: &Model) -> Usage {
    let prompt_tokens = raw_usage
        .get("prompt_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_read = raw_usage
        .get("prompt_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .and_then(Value::as_u64)
        .or_else(|| raw_usage.get("prompt_cache_hit_tokens").and_then(Value::as_u64))
        .or_else(|| raw_usage.get("cached_tokens").and_then(Value::as_u64))
        .unwrap_or(0);
    let cache_write = raw_usage
        .get("prompt_tokens_details")
        .and_then(|d| d.get("cache_write_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);

    let input = prompt_tokens
        .saturating_sub(cache_read)
        .saturating_sub(cache_write);
    let output = raw_usage
        .get("completion_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let reasoning = raw_usage
        .get("completion_tokens_details")
        .and_then(|d| d.get("reasoning_tokens"))
        .and_then(Value::as_u64)
        .or_else(|| raw_usage.get("reasoning_tokens").and_then(Value::as_u64))
        .unwrap_or(0);

    let mut usage = Usage {
        input,
        output,
        cache_read,
        cache_write,
        cache_write_1h: None,
        reasoning: Some(reasoning),
        image_output: None,
        total_tokens: input
            .saturating_add(output)
            .saturating_add(cache_read)
            .saturating_add(cache_write),
        cost: Default::default(),
    };
    calculate_cost(model, &mut usage);
    if is_openrouter_model(model) {
        apply_openrouter_reported_cost(&mut usage, raw_usage);
    }
    usage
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
    let Some(map) = headers else {
        return false;
    };
    map.iter().any(|(k, v)| {
        k.eq_ignore_ascii_case(name) && v.as_deref().is_some_and(|s| !s.trim().is_empty())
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

fn has_tool_history(messages: &[Message]) -> bool {
    for msg in messages {
        match msg {
            Message::ToolResult(_) => return true,
            Message::Assistant(a)
                if a.content
                    .iter()
                    .any(|b| matches!(b, ContentBlock::ToolCall(_))) =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}

fn insert_header_ci(map: &mut IndexMap<String, Option<String>>, key: String, value: Option<String>) {
    if let Some(existing_key) = map
        .keys()
        .find(|k| k.eq_ignore_ascii_case(&key))
        .cloned()
    {
        map.shift_remove(&existing_key);
    }
    map.insert(key, value);
}

pub fn build_headers(
    model: &Model,
    _context: &TranscriptContext,
    api_key: &str,
    options: Option<&OpenAICompletionsOptions>,
    compat: &ResolvedOpenAICompletionsCompat,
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
        if compat.send_session_affinity_headers {
            if compat.session_affinity_format == "openrouter" {
                insert_header_ci(&mut headers, "x-session-id".to_string(), Some(sid.to_string()));
            } else {
                if compat.session_affinity_format == "openai" {
                    insert_header_ci(&mut headers, "session_id".to_string(), Some(sid.to_string()));
                }
                insert_header_ci(
                    &mut headers,
                    "x-client-request-id".to_string(),
                    Some(sid.to_string()),
                );
                insert_header_ci(
                    &mut headers,
                    "x-session-affinity".to_string(),
                    Some(sid.to_string()),
                );
            }
        }
    }

    if let Some(opt_headers) = options.and_then(|o| o.base.headers.as_ref()) {
        for (k, v) in opt_headers {
            insert_header_ci(&mut headers, k.clone(), v.clone());
        }
    }

    headers
}

fn resolve_reasoning_replay(
    thinking_blocks: &[&ThinkingContent],
    tool_calls: &[&ToolCall],
) -> Option<CompletionsThinkingSignature> {
    let signatures: Vec<Option<CompletionsThinkingSignature>> = thinking_blocks
        .iter()
        .map(|b| decode_thinking_signature(b.thinking_signature.as_deref()))
        .collect();

    if let Some(details) = signatures
        .iter()
        .flatten()
        .find(|s| matches!(s, CompletionsThinkingSignature::Details(_)))
    {
        return Some(details.clone());
    }

    let legacy_details: Vec<JsonValue> = tool_calls
        .iter()
        .filter_map(|tc| decode_legacy_tool_call_reasoning_detail(tc.thought_signature.as_deref()))
        .collect();
    if !legacy_details.is_empty() {
        return Some(CompletionsThinkingSignature::Details(legacy_details));
    }

    if let Some(opaque) = signatures
        .iter()
        .rev()
        .flatten()
        .find(|s| matches!(s, CompletionsThinkingSignature::Opaque { .. }))
    {
        return Some(opaque.clone());
    }

    let first_with_text_idx = thinking_blocks
        .iter()
        .position(|b| !b.thinking.trim().is_empty())?;
    match signatures.get(first_with_text_idx).and_then(|s| s.as_ref()) {
        Some(f @ CompletionsThinkingSignature::Field(_)) => Some(f.clone()),
        _ => None,
    }
}

pub fn convert_tools(
    tools: &[Tool],
    compat: &ResolvedOpenAICompletionsCompat,
) -> Result<Vec<JsonValue>, String> {
    let mut out = Vec::with_capacity(tools.len());
    for tool in tools {
        if let Some(grammar) =
            resolve_grammar_constrained_sampling(tool, compat.supports_open_ai_grammar_tools)?
        {
            out.push(json!({
                "type": "custom",
                "custom": {
                    "name": tool.name,
                    "description": tool.description,
                    "format": {
                        "type": "grammar",
                        "grammar": {
                            "syntax": grammar.format,
                            "definition": grammar.definition
                        }
                    }
                }
            }));
            continue;
        }

        let strict = resolve_json_schema_strict_sampling(tool, compat.supports_strict_mode, None)?;
        let parameters = get_json_schema_tool_parameters(tool, strict)?;
        let mut func = JsonObject::new();
        func.insert("name".to_string(), json!(tool.name));
        func.insert("description".to_string(), json!(tool.description));
        func.insert("parameters".to_string(), parameters);
        if compat.supports_strict_mode {
            func.insert("strict".to_string(), json!(strict.unwrap_or(false)));
        }
        out.push(json!({
            "type": "function",
            "function": Value::Object(func)
        }));
    }
    Ok(out)
}

pub fn convert_messages(
    model: &Model,
    context: &TranscriptContext,
    compat: &ResolvedOpenAICompletionsCompat,
) -> Result<Vec<JsonValue>, String> {
    let normalized_context = resolve_transcript(context, compat.supports_mid_convo_system_messages);
    let grammar_props = create_grammar_tool_input_properties(
        &get_declared_tools(&normalized_context.messages),
        compat.supports_open_ai_grammar_tools,
    )?;
    convert_messages_with_grammar(model, &normalized_context, compat, &grammar_props)
}

fn convert_messages_with_grammar(
    model: &Model,
    normalized_context: &TranscriptContext,
    compat: &ResolvedOpenAICompletionsCompat,
    grammar_props: &HashMap<String, String>,
) -> Result<Vec<JsonValue>, String> {
    let transformed = transform_messages(
        &normalized_context.messages,
        model,
        Some(&normalize_openai_tool_call_id),
    );
    let tool_support =
        if compat.supports_mid_convo_system_messages && compat.supports_mid_convo_tool_additions {
            TranscriptToolSupport::Additions
        } else {
            TranscriptToolSupport::None
        };
    let transcript_tools = resolve_transcript_tools(&normalized_context.messages, tool_support);
    let instruction_role = if model.reasoning && compat.supports_developer_role {
        "developer"
    } else {
        "system"
    };

    let mut params: Vec<JsonValue> = Vec::new();
    let mut last_role: Option<&str> = None;
    let mut system_index = 0usize;
    let mut i = 0usize;

    while i < transformed.len() {
        let msg = &transformed[i];

        if compat.requires_assistant_after_tool_result
            && last_role == Some("toolResult")
            && matches!(msg, Message::User(_))
        {
            params.push(json!({
                "role": "assistant",
                "content": "I have processed the tool results."
            }));
        }

        match msg {
            Message::System(sys) => {
                let added_tools = if system_index >= transcript_tools.folded_system_messages {
                    sys.tools_added.as_deref().unwrap_or(&[])
                } else {
                    &[]
                };
                system_index += 1;
                if !added_tools.is_empty() {
                    params.push(json!({
                        "role": "system",
                        "tools": convert_tools(added_tools, compat)?
                    }));
                }
                let text = if i == 0 {
                    get_system_message_text(sys)
                } else {
                    render_system_message_update(sys)
                };
                if !text.is_empty() {
                    params.push(json!({
                        "role": instruction_role,
                        "content": sanitize_surrogates(&text)
                    }));
                }
                last_role = Some("system");
            }
            Message::User(u) => {
                match &u.content {
                    UserContent::Text(s) => {
                        params.push(json!({
                            "role": "user",
                            "content": sanitize_surrogates(s)
                        }));
                    }
                    UserContent::Blocks(blocks) => {
                        let mut parts: Vec<JsonValue> = Vec::new();
                        for item in blocks {
                            match item {
                                UserContentBlock::Text(t) => {
                                    if !t.text.is_empty() {
                                        parts.push(json!({
                                            "type": "text",
                                            "text": sanitize_surrogates(&t.text)
                                        }));
                                    }
                                }
                                UserContentBlock::Image(img) => {
                                    parts.push(json!({
                                        "type": "image_url",
                                        "image_url": {
                                            "url": format!("data:{};base64,{}", img.mime_type, img.data)
                                        }
                                    }));
                                }
                            }
                        }
                        if parts.is_empty() {
                            i += 1;
                            continue;
                        }
                        params.push(json!({
                            "role": "user",
                            "content": parts
                        }));
                    }
                }
                last_role = Some("user");
            }
            Message::Assistant(asst) => {
                let mut assistant_obj = JsonObject::new();
                assistant_obj.insert("role".to_string(), json!("assistant"));
                assistant_obj.insert(
                    "content".to_string(),
                    if compat.requires_assistant_after_tool_result
                        || compat.requires_non_null_assistant_content
                    {
                        json!("")
                    } else {
                        Value::Null
                    },
                );

                let assistant_text_parts: Vec<JsonValue> = asst
                    .content
                    .iter()
                    .filter_map(|b| match b {
                        ContentBlock::Text(t) if !t.text.trim().is_empty() => Some(json!({
                            "type": "text",
                            "text": sanitize_surrogates(&t.text)
                        })),
                        _ => None,
                    })
                    .collect();
                let assistant_text: String = assistant_text_parts
                    .iter()
                    .filter_map(|p| p.get("text").and_then(Value::as_str))
                    .collect();

                let thinking_blocks: Vec<&ThinkingContent> = asst
                    .content
                    .iter()
                    .filter_map(|b| match b {
                        ContentBlock::Thinking(t) => Some(t),
                        _ => None,
                    })
                    .collect();
                let tool_calls: Vec<&ToolCall> = asst
                    .content
                    .iter()
                    .filter_map(|b| match b {
                        ContentBlock::ToolCall(tc) => Some(tc),
                        _ => None,
                    })
                    .collect();

                let reasoning_replay = resolve_reasoning_replay(&thinking_blocks, &tool_calls);
                let non_empty_thinking: Vec<&ThinkingContent> = thinking_blocks
                    .iter()
                    .copied()
                    .filter(|b| !b.thinking.trim().is_empty())
                    .collect();

                if !non_empty_thinking.is_empty() {
                    if compat.requires_thinking_as_text {
                        let thinking_text = non_empty_thinking
                            .iter()
                            .map(|b| sanitize_surrogates(&b.thinking))
                            .collect::<Vec<_>>()
                            .join("\n\n");
                        let mut parts = vec![json!({ "type": "text", "text": thinking_text })];
                        parts.extend(assistant_text_parts);
                        assistant_obj.insert("content".to_string(), Value::Array(parts));
                    } else {
                        if !assistant_text.is_empty() {
                            assistant_obj.insert("content".to_string(), json!(assistant_text));
                        }
                        if !matches!(
                            reasoning_replay,
                            Some(CompletionsThinkingSignature::Details(_))
                        ) {
                            let mut field = match &reasoning_replay {
                                Some(CompletionsThinkingSignature::Field(f)) => Some(f.as_str()),
                                Some(CompletionsThinkingSignature::Opaque { field, .. }) => {
                                    field.as_deref()
                                }
                                _ => None,
                            };
                            if model.provider == "opencode-go" && field == Some("reasoning") {
                                field = Some("reasoning_content");
                            }
                            if let Some(f) = field {
                                let joined = non_empty_thinking
                                    .iter()
                                    .map(|b| b.thinking.as_str())
                                    .collect::<Vec<_>>()
                                    .join("\n");
                                assistant_obj.insert(f.to_string(), json!(joined));
                            }
                        }
                    }
                } else if !assistant_text.is_empty() {
                    assistant_obj.insert("content".to_string(), json!(assistant_text));
                }

                if !tool_calls.is_empty() {
                    let mut serialized_tcs = Vec::with_capacity(tool_calls.len());
                    for tc in &tool_calls {
                        if let Some(prop) = grammar_props.get(&tc.name) {
                            let input_str = get_grammar_tool_input(&tc.name, &tc.arguments, prop)?;
                            serialized_tcs.push(json!({
                                "id": tc.id,
                                "type": "custom",
                                "custom": {
                                    "name": tc.name,
                                    "input": sanitize_surrogates(&input_str)
                                }
                            }));
                        } else {
                            let args_str = serde_json::to_string(&tc.arguments)
                                .unwrap_or_else(|_| "{}".to_string());
                            serialized_tcs.push(json!({
                                "id": tc.id,
                                "type": "function",
                                "function": {
                                    "name": tc.name,
                                    "arguments": args_str
                                }
                            }));
                        }
                    }
                    assistant_obj.insert("tool_calls".to_string(), Value::Array(serialized_tcs));
                }

                match reasoning_replay {
                    Some(CompletionsThinkingSignature::Details(details)) => {
                        assistant_obj
                            .insert("reasoning_details".to_string(), Value::Array(details));
                    }
                    Some(CompletionsThinkingSignature::Opaque { opaque, .. }) => {
                        assistant_obj.insert("reasoning_opaque".to_string(), json!(opaque));
                    }
                    _ => {}
                }

                if compat.requires_reasoning_content_on_assistant_messages
                    && model.reasoning
                    && !assistant_obj.contains_key("reasoning_content")
                {
                    assistant_obj.insert("reasoning_content".to_string(), json!(""));
                }

                let has_content = match assistant_obj.get("content") {
                    Some(Value::String(s)) => !s.is_empty(),
                    Some(Value::Array(arr)) => !arr.is_empty(),
                    _ => false,
                };
                if !has_content && !assistant_obj.contains_key("tool_calls") {
                    i += 1;
                    continue;
                }
                params.push(Value::Object(assistant_obj));
                last_role = Some("assistant");
            }
            Message::ToolResult(_) => {
                let mut image_blocks: Vec<JsonValue> = Vec::new();
                let mut j = i;
                while j < transformed.len() {
                    let Message::ToolResult(tr) = &transformed[j] else {
                        break;
                    };
                    let text_result = tr
                        .content
                        .iter()
                        .filter_map(|b| match b {
                            UserContentBlock::Text(t) => Some(t.text.as_str()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    let has_images = tr
                        .content
                        .iter()
                        .any(|b| matches!(b, UserContentBlock::Image(_)));
                    let tool_text = if !text_result.trim().is_empty() {
                        text_result
                    } else if has_images {
                        "(see attached image)".to_string()
                    } else {
                        "(no tool output)".to_string()
                    };

                    let mut tool_obj = JsonObject::new();
                    tool_obj.insert("role".to_string(), json!("tool"));
                    tool_obj.insert("content".to_string(), json!(sanitize_surrogates(&tool_text)));
                    tool_obj.insert("tool_call_id".to_string(), json!(tr.tool_call_id));
                    if compat.requires_tool_result_name && !tr.tool_name.is_empty() {
                        tool_obj.insert("name".to_string(), json!(tr.tool_name));
                    }
                    params.push(Value::Object(tool_obj));

                    if has_images && model.input.contains(&ModelInputModality::Image) {
                        for b in &tr.content {
                            if let UserContentBlock::Image(img) = b {
                                image_blocks.push(json!({
                                    "type": "image_url",
                                    "image_url": {
                                        "url": format!("data:{};base64,{}", img.mime_type, img.data)
                                    }
                                }));
                            }
                        }
                    }
                    j += 1;
                }
                i = j - 1;

                if !image_blocks.is_empty() {
                    if compat.requires_assistant_after_tool_result {
                        params.push(json!({
                            "role": "assistant",
                            "content": "I have processed the tool results."
                        }));
                    }
                    let mut content = vec![json!({
                        "type": "text",
                        "text": "Attached image(s) from tool result:"
                    })];
                    content.extend(image_blocks);
                    params.push(json!({
                        "role": "user",
                        "content": content
                    }));
                    last_role = Some("user");
                } else {
                    last_role = Some("toolResult");
                }
            }
        }
        i += 1;
    }

    Ok(params)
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

fn map_thinking_level_entry(
    model: &Model,
    level: ModelThinkingLevel,
) -> Option<Option<&str>> {
    model
        .thinking_level_map
        .as_ref()
        .and_then(|m| m.get(&level))
        .map(|opt| opt.as_deref())
}

fn resolve_effort_string(model: &Model, effort: ThinkingLevel) -> Option<String> {
    let model_level = ModelThinkingLevel::from(effort);
    match map_thinking_level_entry(model, model_level) {
        Some(Some(s)) => Some(s.to_string()),
        Some(None) => None,
        None => Some(thinking_level_str(effort).to_string()),
    }
}

fn resolve_thinking_token_budget_field(compat: &ResolvedOpenAICompletionsCompat) -> Option<&str> {
    if let Some(f) = compat.thinking_token_budget_field.as_deref() {
        return Some(f);
    }
    if compat.supports_thinking_token_budget {
        return Some("thinking_token_budget");
    }
    None
}

fn resolve_clamped_thinking_budget(
    model: &Model,
    options: Option<&OpenAICompletionsOptions>,
    params: &JsonObject,
) -> Option<u64> {
    let effort = options?.reasoning_effort?;
    if !model.reasoning {
        return None;
    }
    let ceiling = params
        .get("max_tokens")
        .or_else(|| params.get("max_completion_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(model.max_tokens);
    let budget = clamp_thinking_budget_to_answer_room(
        thinking_budget_for_level(effort, options.and_then(|o| o.thinking_budgets.as_ref())),
        ceiling,
    );
    (budget > 0).then_some(budget)
}

fn resolve_chat_template_kwarg_value(
    model: &Model,
    options: Option<&OpenAICompletionsOptions>,
    value: &JsonValue,
    thinking_budget: Option<u64>,
) -> Option<JsonValue> {
    let Some(obj) = value.as_object() else {
        return Some(value.clone());
    };
    let effort = options.and_then(|o| o.reasoning_effort);
    if effort.is_none() && obj.get("omitWhenOff").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    match obj.get("$var").and_then(Value::as_str) {
        Some("thinking.enabled") => Some(Value::Bool(effort.is_some())),
        Some("thinking.budget") => thinking_budget.map(|b| json!(b)),
        _ => {
            let mapped = match effort {
                Some(e) => resolve_effort_string(model, e),
                None => map_thinking_level_entry(model, ModelThinkingLevel::Off)
                    .flatten()
                    .map(ToString::to_string),
            };
            mapped.map(Value::String)
        }
    }
}

fn build_chat_template_values(
    model: &Model,
    options: Option<&OpenAICompletionsOptions>,
    values: &JsonObject,
    thinking_budget: Option<u64>,
) -> Option<JsonObject> {
    let mut out = JsonObject::new();
    for (k, v) in values {
        if let Some(resolved) = resolve_chat_template_kwarg_value(model, options, v, thinking_budget)
        {
            out.insert(k.clone(), resolved);
        }
    }
    (!out.is_empty()).then_some(out)
}

fn get_compat_cache_control(
    compat: &ResolvedOpenAICompletionsCompat,
    retention: CacheRetention,
) -> Option<JsonValue> {
    if compat.cache_control_format.as_deref() != Some("anthropic")
        || retention == CacheRetention::None
    {
        return None;
    }
    if retention == CacheRetention::Long && compat.supports_long_cache_retention {
        Some(json!({ "type": "ephemeral", "ttl": "1h" }))
    } else {
        Some(json!({ "type": "ephemeral" }))
    }
}

fn add_cache_control_to_message(msg: &mut JsonValue, cache_control: &JsonValue) -> bool {
    let Some(obj) = msg.as_object_mut() else {
        return false;
    };
    match obj.get_mut("content") {
        Some(Value::String(s)) => {
            if s.is_empty() {
                return false;
            }
            let text = s.clone();
            obj.insert(
                "content".to_string(),
                json!([{ "type": "text", "text": text, "cache_control": cache_control }]),
            );
            true
        }
        Some(Value::Array(arr)) => {
            for part in arr.iter_mut().rev() {
                if part.get("type").and_then(Value::as_str) == Some("text") {
                    if let Some(part_obj) = part.as_object_mut() {
                        part_obj.insert("cache_control".to_string(), cache_control.clone());
                        return true;
                    }
                }
            }
            false
        }
        _ => false,
    }
}

fn apply_anthropic_cache_control(
    messages: &mut [JsonValue],
    tools: Option<&mut Vec<JsonValue>>,
    cache_control: &JsonValue,
) {
    // 1. First system/developer message
    for msg in messages.iter_mut() {
        let role = msg.get("role").and_then(Value::as_str);
        if matches!(role, Some("system") | Some("developer")) {
            add_cache_control_to_message(msg, cache_control);
            break;
        }
    }
    // 2. Last tool
    if let Some(tool_list) = tools {
        if let Some(last_tool) = tool_list.last_mut().and_then(Value::as_object_mut) {
            last_tool.insert("cache_control".to_string(), cache_control.clone());
        }
    }
    // 3. Last conversation message (user/assistant/tool)
    for msg in messages.iter_mut().rev() {
        let role = msg.get("role").and_then(Value::as_str);
        if matches!(role, Some("user") | Some("assistant") | Some("tool"))
            && add_cache_control_to_message(msg, cache_control)
        {
            break;
        }
    }
}

pub fn build_params(
    model: &Model,
    context: &TranscriptContext,
    options: Option<&OpenAICompletionsOptions>,
    compat: &ResolvedOpenAICompletionsCompat,
) -> Result<JsonValue, String> {
    let normalized_context = resolve_transcript(context, compat.supports_mid_convo_system_messages);
    let cache_retention = resolve_cache_retention(
        options.and_then(|o| o.base.cache_retention),
        options.and_then(|o| o.base.env.as_ref()),
    );
    let grammar_props = create_grammar_tool_input_properties(
        &get_declared_tools(&normalized_context.messages),
        compat.supports_open_ai_grammar_tools,
    )?;
    let tool_support =
        if compat.supports_mid_convo_system_messages && compat.supports_mid_convo_tool_additions {
            TranscriptToolSupport::Additions
        } else {
            TranscriptToolSupport::None
        };
    let transcript_tools = resolve_transcript_tools(&normalized_context.messages, tool_support);
    let mut messages =
        convert_messages_with_grammar(model, &normalized_context, compat, &grammar_props)?;

    let cache_control = get_compat_cache_control(compat, cache_retention);
    let prompt_cache_key_mode = compat.prompt_cache_key_mode.as_deref().unwrap_or("auto");
    let supports_prompt_cache_key = prompt_cache_key_mode == "enabled"
        || (prompt_cache_key_mode == "auto"
            && (model.base_url.contains("api.openai.com")
                || (cache_retention == CacheRetention::Long
                    && compat.supports_long_cache_retention)));

    let mut params = JsonObject::new();
    params.insert("model".to_string(), json!(model.id));
    params.insert("stream".to_string(), json!(true));

    if cache_retention != CacheRetention::None && supports_prompt_cache_key {
        if let Some(key) =
            clamp_openai_prompt_cache_key(options.and_then(|o| o.base.session_id.as_deref()))
        {
            params.insert("prompt_cache_key".to_string(), json!(key));
        }
    }
    if cache_retention == CacheRetention::Long && compat.supports_long_cache_retention {
        params.insert("prompt_cache_retention".to_string(), json!("24h"));
    }
    if compat.supports_usage_in_streaming {
        params.insert("stream_options".to_string(), json!({ "include_usage": true }));
    }
    if compat.supports_store {
        params.insert("store".to_string(), json!(false));
    }

    if let Some(max_tokens) = options.and_then(|o| o.base.max_tokens) {
        if compat.max_tokens_field == "max_tokens" {
            params.insert("max_tokens".to_string(), json!(max_tokens));
        } else {
            params.insert("max_completion_tokens".to_string(), json!(max_tokens));
        }
    }

    if let Some(temp) = options.and_then(|o| o.base.temperature) {
        params.insert("temperature".to_string(), json!(temp));
    }

    let mut tools_vec: Option<Vec<JsonValue>> = None;
    if !transcript_tools.request_tools.is_empty() {
        tools_vec = Some(convert_tools(&transcript_tools.request_tools, compat)?);
        if compat.zai_tool_stream {
            params.insert("tool_stream".to_string(), json!(true));
        }
    } else if compat.requires_tools_with_tool_history
        && has_tool_history(&normalized_context.messages)
    {
        tools_vec = Some(Vec::new());
    }

    if let Some(cc) = &cache_control {
        apply_anthropic_cache_control(&mut messages, tools_vec.as_mut(), cc);
    }

    params.insert("messages".to_string(), Value::Array(messages));
    if let Some(tools) = tools_vec {
        params.insert("tools".to_string(), Value::Array(tools));
    }

    if let Some(tc) = options.and_then(|o| o.tool_choice.as_ref()) {
        params.insert("tool_choice".to_string(), tc.clone());
    }
    if let Some(priority) = compat.vllm_priority {
        params.insert("priority".to_string(), json!(priority));
    }

    let thinking_budget_field = resolve_thinking_token_budget_field(compat);
    let thinking_budget = resolve_clamped_thinking_budget(model, options, &params);
    let effort = options.and_then(|o| o.reasoning_effort);
    let off_disabled = map_thinking_level_entry(model, ModelThinkingLevel::Off) == Some(None);

    if model.reasoning {
        match compat.thinking_format.as_str() {
            "zai" => {
                if let Some(e) = effort {
                    params.insert(
                        "thinking".to_string(),
                        json!({ "type": "enabled", "clear_thinking": false }),
                    );
                    if compat.supports_reasoning_effort {
                        if let Some(s) = resolve_effort_string(model, e) {
                            params.insert("reasoning_effort".to_string(), json!(s));
                        }
                    }
                } else {
                    params.insert("thinking".to_string(), json!({ "type": "disabled" }));
                }
            }
            "qwen" => {
                params.insert("enable_thinking".to_string(), json!(effort.is_some()));
                if let Some(e) = effort {
                    if compat.supports_reasoning_effort {
                        if let Some(s) = resolve_effort_string(model, e) {
                            params.insert("reasoning_effort".to_string(), json!(s));
                        }
                    }
                }
            }
            "qwen-chat-template" => {
                params.insert(
                    "chat_template_kwargs".to_string(),
                    json!({
                        "enable_thinking": effort.is_some(),
                        "preserve_thinking": true
                    }),
                );
            }
            "chat-template" => {
                if let Some(kwargs) = build_chat_template_values(
                    model,
                    options,
                    &compat.chat_template_kwargs,
                    thinking_budget,
                ) {
                    params.insert("chat_template_kwargs".to_string(), Value::Object(kwargs));
                }
            }
            "baseten" => {
                if let Some(args) = build_chat_template_values(
                    model,
                    options,
                    &compat.chat_template_args,
                    thinking_budget,
                ) {
                    params.insert("chat_template_args".to_string(), Value::Object(args));
                }
                if compat.supports_reasoning_effort {
                    let mapped = match effort {
                        Some(e) => resolve_effort_string(model, e),
                        None => map_thinking_level_entry(model, ModelThinkingLevel::Off)
                            .flatten()
                            .map(ToString::to_string),
                    };
                    if let Some(s) = mapped {
                        params.insert("reasoning_effort".to_string(), json!(s));
                    }
                }
            }
            "deepseek" => {
                if let Some(e) = effort {
                    params.insert("thinking".to_string(), json!({ "type": "enabled" }));
                    if compat.supports_reasoning_effort {
                        if let Some(s) = resolve_effort_string(model, e) {
                            params.insert("reasoning_effort".to_string(), json!(s));
                        }
                    }
                } else if !off_disabled {
                    params.insert("thinking".to_string(), json!({ "type": "disabled" }));
                }
            }
            "openrouter" => {
                if let Some(e) = effort {
                    if let Some(s) = resolve_effort_string(model, e) {
                        params.insert("reasoning".to_string(), json!({ "effort": s }));
                    }
                } else if !off_disabled {
                    let off_str = map_thinking_level_entry(model, ModelThinkingLevel::Off)
                        .flatten()
                        .unwrap_or("none");
                    params.insert("reasoning".to_string(), json!({ "effort": off_str }));
                }
            }
            "together" => {
                params.insert(
                    "reasoning".to_string(),
                    json!({ "enabled": effort.is_some() }),
                );
                if let Some(e) = effort {
                    if compat.supports_reasoning_effort {
                        if let Some(s) = resolve_effort_string(model, e) {
                            params.insert("reasoning_effort".to_string(), json!(s));
                        }
                    }
                }
            }
            "string-thinking" => {
                if let Some(e) = effort {
                    if let Some(s) = resolve_effort_string(model, e) {
                        params.insert("thinking".to_string(), json!(s));
                    }
                } else if !off_disabled {
                    let off_str = map_thinking_level_entry(model, ModelThinkingLevel::Off)
                        .flatten()
                        .unwrap_or("none");
                    params.insert("thinking".to_string(), json!(off_str));
                }
            }
            _ => {
                if compat.supports_reasoning_effort {
                    if let Some(e) = effort {
                        if let Some(s) = resolve_effort_string(model, e) {
                            params.insert("reasoning_effort".to_string(), json!(s));
                        }
                    } else if let Some(Some(off_str)) =
                        map_thinking_level_entry(model, ModelThinkingLevel::Off)
                    {
                        params.insert("reasoning_effort".to_string(), json!(off_str));
                    }
                }
            }
        }
    }

    if let (Some(field), Some(budget)) = (thinking_budget_field, thinking_budget) {
        params.insert(field.to_string(), json!(budget));
    }

    if !compat.open_router_routing.is_empty() {
        params.insert(
            "provider".to_string(),
            Value::Object(compat.open_router_routing.clone()),
        );
    }

    if !compat.vercel_gateway_routing.is_empty() {
        let mut gw = JsonObject::new();
        if let Some(only) = compat.vercel_gateway_routing.get("only") {
            gw.insert("only".to_string(), only.clone());
        }
        if let Some(order) = compat.vercel_gateway_routing.get("order") {
            gw.insert("order".to_string(), order.clone());
        }
        if !gw.is_empty() {
            params.insert(
                "providerOptions".to_string(),
                json!({ "gateway": Value::Object(gw) }),
            );
        }
    }

    // Sampling params merged LAST so model/request sampling overrides named fields
    let thinking_level = effort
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

enum ToolCallInputState {
    Json(Box<ToolCallArgumentsStream>),
    Custom {
        property: String,
        buffer: GrammarToolInputJsonBuffer,
    },
}

struct ActiveToolCall {
    content_index: usize,
    stream_index: Option<i64>,
    input: ToolCallInputState,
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

fn apply_openrouter_native_finish_reason(
    output: &mut AssistantMessage,
    finish_reason: &str,
    native_reason: &str,
) {
    if native_reason == finish_reason {
        return;
    }
    output.raw_stop_reason = Some(format!("{finish_reason}.{native_reason}"));
    if output.stop_reason == StopReason::Error {
        if let Some(msg) = &mut output.error_message {
            msg.push_str(&format!(" (native_finish_reason: {native_reason})"));
        }
    }
}

fn flag_openrouter_empty_stop(output: &mut AssistantMessage, native_reason: &str) {
    if output.stop_reason != StopReason::Stop
        || !native_reason.eq_ignore_ascii_case("malformed_response")
    {
        return;
    }
    let has_visible = output.content.iter().any(|b| match b {
        ContentBlock::ToolCall(_) => true,
        ContentBlock::Text(t) => !t.text.trim().is_empty(),
        _ => false,
    });
    if has_visible {
        return;
    }
    output.stop_reason = StopReason::Error;
    output.error_message = Some(format!(
        "OpenRouter returned an empty response (native_finish_reason: {native_reason})"
    ));
}

fn reset_completions_output(
    output: &mut AssistantMessage,
    streamed_reasoning_details: &mut Option<Vec<JsonValue>>,
    streamed_reasoning_field: &mut Option<String>,
    streamed_reasoning_opaque: &mut Option<String>,
) {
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
    *streamed_reasoning_details = None;
    *streamed_reasoning_field = None;
    *streamed_reasoning_opaque = None;
}

pub fn stream_openai_completions(
    model: &Model,
    context: &TranscriptContext,
    options: Option<&OpenAICompletionsOptions>,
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

        let mut streamed_reasoning_details: Option<Vec<JsonValue>> = None;
        let mut streamed_reasoning_field: Option<String> = None;
        let mut streamed_reasoning_opaque: Option<String> = None;

        let apply_replay_data = |block: &mut ThinkingContent,
                                 details: &Option<Vec<JsonValue>>,
                                 field: &Option<String>,
                                 opaque: &Option<String>| {
            if let Some(d) = details {
                block.thinking_signature = Some(encode_thinking_signature(
                    &CompletionsThinkingSignature::Details(d.clone()),
                ));
            } else if let Some(op) = opaque {
                block.thinking_signature = Some(encode_thinking_signature(
                    &CompletionsThinkingSignature::Opaque {
                        field: field.clone(),
                        opaque: op.clone(),
                    },
                ));
            }
        };

        let run_res: Result<(), String> = async {
            let api_key = get_client_api_key(
                &model.provider,
                options.base.api_key.as_deref(),
                options.base.headers.as_ref(),
            )?;

            let grammar_props = create_grammar_tool_input_properties(
                &get_declared_tools(&normalized_context.messages),
                compat.supports_open_ai_grammar_tools,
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

            let req_headers = build_headers(
                &model,
                &normalized_context,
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

            let url = format!("{}/chat/completions", model.base_url.trim_end_matches('/'));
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

                let mut text_block_idx: Option<usize> = None;
                let mut thinking_block_idx: Option<usize> = None;
                let mut has_finish_reason = false;
                let is_openrouter = is_openrouter_model(&model);
                let mut native_finish_reason: Option<String> = None;
                let mut tc_by_stream_idx: HashMap<i64, usize> = HashMap::new();
                let mut tc_by_id: HashMap<String, usize> = HashMap::new();
                let mut active_tool_calls: Vec<ActiveToolCall> = Vec::new();

                let mut sse = SseDecoder::new();
                let mut byte_stream = response.bytes_stream();

                let stream_res: Result<(), String> = async {
                    let mut process_chunk = |chunk: JsonValue| {
                if let Some(cb) = &options.base.on_provider_stream_event {
                    cb(chunk.clone(), &model);
                }
                let Some(chunk_obj) = chunk.as_object() else {
                    return;
                };

                if output.response_id.is_none() {
                    if let Some(id) = chunk_obj.get("id").and_then(Value::as_str) {
                        if !id.is_empty() {
                            output.response_id = Some(id.to_string());
                        }
                    }
                }
                if output.response_model.is_none() {
                    if let Some(rm) = chunk_obj.get("model").and_then(Value::as_str) {
                        if !rm.is_empty() && rm != model.id {
                            output.response_model = Some(rm.to_string());
                        }
                    }
                }
                if let Some(usage_val) = chunk_obj.get("usage").filter(|v| v.is_object()) {
                    output.usage = parse_chunk_usage(usage_val, &model);
                }

                let Some(choice) = chunk_obj
                    .get("choices")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.first())
                    .and_then(Value::as_object)
                else {
                    return;
                };

                if chunk_obj.get("usage").is_none_or(Value::is_null) {
                    if let Some(choice_usage) = choice.get("usage").filter(|v| v.is_object()) {
                        output.usage = parse_chunk_usage(choice_usage, &model);
                    }
                }

                if is_openrouter {
                    if let Some(native) = choice
                        .get("native_finish_reason")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        native_finish_reason = Some(native.to_string());
                    }
                }

                if let Some(finish_reason) = choice
                    .get("finish_reason")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    output.raw_stop_reason = Some(finish_reason.to_string());
                    let (stop, err_msg) = map_stop_reason(Some(finish_reason));
                    output.stop_reason = stop;
                    if err_msg.is_some() {
                        output.error_message = err_msg;
                    }
                    if let Some(native) = native_finish_reason.as_deref() {
                        apply_openrouter_native_finish_reason(&mut output, finish_reason, native);
                    }
                    has_finish_reason = true;
                }

                let Some(delta) = choice.get("delta").and_then(Value::as_object) else {
                    return;
                };

                // 1. Reasoning BEFORE content (first non-empty reasoning field only)
                let mut found_reasoning: Option<(&str, &str)> = None;
                for field in OPENAI_COMPLETIONS_REASONING_FIELDS {
                    if let Some(val) = delta.get(field).and_then(Value::as_str) {
                        if !val.is_empty() {
                            found_reasoning = Some((field, val));
                            break;
                        }
                    }
                }
                if let Some((field, delta_str)) = found_reasoning {
                    let sig = if model.provider == "opencode-go" && field == "reasoning" {
                        "reasoning_content"
                    } else {
                        field
                    };
                    streamed_reasoning_field = Some(sig.to_string());
                    let idx = match thinking_block_idx {
                        Some(i) => i,
                        None => {
                            let i = output.content.len();
                            output.content.push(ContentBlock::Thinking(ThinkingContent {
                                thinking: String::new(),
                                thinking_signature: Some(sig.to_string()),
                                redacted: None,
                            }));
                            thinking_block_idx = Some(i);
                            stream_out.push(AssistantMessageEvent::ThinkingStart {
                                content_index: i,
                                partial: output.clone(),
                            });
                            i
                        }
                    };
                    if let Some(ContentBlock::Thinking(t)) = output.content.get_mut(idx) {
                        t.thinking.push_str(delta_str);
                    }
                    stream_out.push(AssistantMessageEvent::ThinkingDelta {
                        content_index: idx,
                        delta: delta_str.to_string(),
                        partial: output.clone(),
                    });
                }

                if let Some(opaque) = delta
                    .get("reasoning_opaque")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    if thinking_block_idx.is_none() {
                        let i = output.content.len();
                        output.content.push(ContentBlock::Thinking(ThinkingContent {
                            thinking: String::new(),
                            thinking_signature: Some(String::new()),
                            redacted: None,
                        }));
                        thinking_block_idx = Some(i);
                        stream_out.push(AssistantMessageEvent::ThinkingStart {
                            content_index: i,
                            partial: output.clone(),
                        });
                    }
                    streamed_reasoning_opaque = Some(opaque.to_string());
                }

                if let Some(details_arr) = delta.get("reasoning_details").and_then(Value::as_array)
                {
                    for raw_detail in details_arr {
                        if let Some(detail) = parse_openai_reasoning_detail(raw_detail) {
                            if thinking_block_idx.is_none() {
                                let i = output.content.len();
                                output.content.push(ContentBlock::Thinking(ThinkingContent {
                                    thinking: String::new(),
                                    thinking_signature: Some(String::new()),
                                    redacted: None,
                                }));
                                thinking_block_idx = Some(i);
                                stream_out.push(AssistantMessageEvent::ThinkingStart {
                                    content_index: i,
                                    partial: output.clone(),
                                });
                            }
                            let list = streamed_reasoning_details.get_or_insert_with(Vec::new);
                            append_openai_reasoning_detail(list, detail);
                        }
                    }
                }

                // 2. Text content
                if let Some(content_str) = delta
                    .get("content")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    let idx = match text_block_idx {
                        Some(i) => i,
                        None => {
                            let i = output.content.len();
                            output.content.push(ContentBlock::Text(TextContent::new("")));
                            text_block_idx = Some(i);
                            stream_out.push(AssistantMessageEvent::TextStart {
                                content_index: i,
                                partial: output.clone(),
                            });
                            i
                        }
                    };
                    if let Some(ContentBlock::Text(t)) = output.content.get_mut(idx) {
                        t.text.push_str(content_str);
                    }
                    stream_out.push(AssistantMessageEvent::TextDelta {
                        content_index: idx,
                        delta: content_str.to_string(),
                        partial: output.clone(),
                    });
                }

                // 3. Tool calls
                if let Some(tool_calls) = delta.get("tool_calls").and_then(Value::as_array) {
                    for tc_val in tool_calls {
                        let Some(tc_obj) = tc_val.as_object() else {
                            continue;
                        };
                        let stream_index = tc_obj.get("index").and_then(Value::as_i64);
                        let tc_id = tc_obj
                            .get("id")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty());
                        let func_obj = tc_obj.get("function").and_then(Value::as_object);
                        let custom_obj = tc_obj.get("custom").and_then(Value::as_object);
                        let name = func_obj
                            .and_then(|f| f.get("name"))
                            .and_then(Value::as_str)
                            .or_else(|| {
                                custom_obj
                                    .and_then(|c| c.get("name"))
                                    .and_then(Value::as_str)
                            })
                            .unwrap_or("");

                        let mut existing_state_pos = stream_index
                            .and_then(|si| tc_by_stream_idx.get(&si).copied());
                        if existing_state_pos.is_none() {
                            if let Some(id) = tc_id {
                                existing_state_pos = tc_by_id.get(id).copied();
                            }
                        }

                        let state_pos = match existing_state_pos {
                            Some(pos) => pos,
                            None => {
                                let is_custom_only = custom_obj.is_some() && func_obj.is_none();
                                let custom_prop = if is_custom_only {
                                    Some(
                                        grammar_props
                                            .get(name)
                                            .cloned()
                                            .unwrap_or_else(|| "input".to_string()),
                                    )
                                } else {
                                    None
                                };
                                let mut initial_args = JsonObject::new();
                                if let Some(prop) = &custom_prop {
                                    initial_args.insert(prop.clone(), json!(""));
                                }
                                let content_idx = output.content.len();
                                output.content.push(ContentBlock::ToolCall(ToolCall::new(
                                    tc_id.unwrap_or(""),
                                    name,
                                    initial_args,
                                )));
                                let input_state = match custom_prop {
                                    Some(prop) => ToolCallInputState::Custom {
                                        property: prop,
                                        buffer: GrammarToolInputJsonBuffer::default(),
                                    },
                                    None => ToolCallInputState::Json(Box::new(ToolCallArgumentsStream::new())),
                                };
                                let pos = active_tool_calls.len();
                                active_tool_calls.push(ActiveToolCall {
                                    content_index: content_idx,
                                    stream_index,
                                    input: input_state,
                                });
                                if let Some(si) = stream_index {
                                    tc_by_stream_idx.insert(si, pos);
                                }
                                if let Some(id) = tc_id {
                                    tc_by_id.insert(id.to_string(), pos);
                                }
                                stream_out.push(AssistantMessageEvent::ToolcallStart {
                                    content_index: content_idx,
                                    partial: output.clone(),
                                });
                                pos
                            }
                        };

                        let active = &mut active_tool_calls[state_pos];
                        if let Some(si) = stream_index {
                            if active.stream_index.is_none() {
                                active.stream_index = Some(si);
                                tc_by_stream_idx.insert(si, state_pos);
                            }
                        }
                        if let Some(id) = tc_id {
                            tc_by_id.insert(id.to_string(), state_pos);
                        }

                        let content_idx = active.content_index;
                        if let Some(ContentBlock::ToolCall(tc_block)) =
                            output.content.get_mut(content_idx)
                        {
                            if tc_block.id.is_empty() {
                                if let Some(id) = tc_id {
                                    tc_block.id = id.to_string();
                                }
                            }
                            if tc_block.name.is_empty() && !name.is_empty() {
                                tc_block.name = name.to_string();
                            }
                            if custom_obj.is_some()
                                && func_obj.is_none()
                                && !matches!(active.input, ToolCallInputState::Custom { .. })
                            {
                                let prop = grammar_props
                                    .get(&tc_block.name)
                                    .cloned()
                                    .unwrap_or_else(|| "input".to_string());
                                let mut m = JsonObject::new();
                                m.insert(prop.clone(), json!(""));
                                tc_block.arguments = m;
                                active.input = ToolCallInputState::Custom {
                                    property: prop,
                                    buffer: GrammarToolInputJsonBuffer::default(),
                                };
                            }

                            let mut emitted_delta = String::new();
                            match &mut active.input {
                                ToolCallInputState::Json(args_stream) => {
                                    if let Some(arg_chunk) = func_obj
                                        .and_then(|f| f.get("arguments"))
                                        .and_then(Value::as_str)
                                        .filter(|s| !s.is_empty())
                                    {
                                        emitted_delta = arg_chunk.to_string();
                                        tc_block.arguments = args_stream.append(arg_chunk).clone();
                                    }
                                }
                                ToolCallInputState::Custom { property, buffer } => {
                                    if let Some(in_chunk) = custom_obj
                                        .and_then(|c| c.get("input"))
                                        .and_then(Value::as_str)
                                        .filter(|s| !s.is_empty())
                                    {
                                        if let Ok(Some(d)) = append_grammar_tool_input_json_delta(
                                            buffer, property, in_chunk,
                                        ) {
                                            emitted_delta = d;
                                        }
                                        let mut m = JsonObject::new();
                                        m.insert(property.clone(), json!(buffer.input));
                                        tc_block.arguments = m;
                                    }
                                }
                            }
                            stream_out.push(AssistantMessageEvent::ToolcallDelta {
                                content_index: content_idx,
                                delta: emitted_delta,
                                partial: output.clone(),
                            });
                        }
                    }
                }
            };

            let idle_timeout_ms = resolve_sse_idle_timeout_ms(
                options.sse_idle_timeout_ms,
                options.base.env.as_ref(),
            );
            let idle_timeout = Duration::from_millis(idle_timeout_ms);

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
                                process_chunk(parsed);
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
                    process_chunk(parsed);
                }
            }

            // Finalize all blocks in content order
            let mut active_by_content: HashMap<usize, ActiveToolCall> = active_tool_calls
                .into_iter()
                .map(|a| (a.content_index, a))
                .collect();

            for content_idx in 0..output.content.len() {
                match &mut output.content[content_idx] {
                    ContentBlock::Text(t) => {
                        let text = t.text.clone();
                        stream_out.push(AssistantMessageEvent::TextEnd {
                            content_index: content_idx,
                            content: text,
                            partial: output.clone(),
                        });
                    }
                    ContentBlock::Thinking(t) => {
                        apply_replay_data(
                            t,
                            &streamed_reasoning_details,
                            &streamed_reasoning_field,
                            &streamed_reasoning_opaque,
                        );
                        let thinking = t.thinking.clone();
                        stream_out.push(AssistantMessageEvent::ThinkingEnd {
                            content_index: content_idx,
                            content: thinking,
                            partial: output.clone(),
                        });
                    }
                    ContentBlock::ToolCall(tc) => {
                        if let Some(mut active) = active_by_content.remove(&content_idx) {
                            match &mut active.input {
                                ToolCallInputState::Json(args_stream) => {
                                    let finished = args_stream.finish();
                                    tc.arguments = finished.arguments;
                                    tc.arguments_error = finished.arguments_error;
                                }
                                ToolCallInputState::Custom { property, buffer } => {
                                    if let Ok(Some(delta)) =
                                        close_grammar_tool_input_json(buffer, property, None)
                                    {
                                        stream_out.push(AssistantMessageEvent::ToolcallDelta {
                                            content_index: content_idx,
                                            delta,
                                            partial: output.clone(),
                                        });
                                    }
                                }
                            }
                        }
                        let tc_clone = match &output.content[content_idx] {
                            ContentBlock::ToolCall(tc) => tc.clone(),
                            _ => unreachable!(),
                        };
                        stream_out.push(AssistantMessageEvent::ToolcallEnd {
                            content_index: content_idx,
                            tool_call: tc_clone,
                            partial: output.clone(),
                        });
                    }
                    ContentBlock::Image(_) => {}
                }
            }

            if options.base.signal.as_ref().is_some_and(|s| s.is_aborted()) {
                return Err("Request was aborted".to_string());
            }
            if output.stop_reason == StopReason::Aborted {
                return Err("Request was aborted".to_string());
            }
            if !has_finish_reason && !compat.supports_finish_reason {
                output.stop_reason = if output
                    .content
                    .iter()
                    .any(|b| matches!(b, ContentBlock::ToolCall(_)))
                {
                    StopReason::ToolUse
                } else {
                    StopReason::Stop
                };
            }
            if let Some(native) = native_finish_reason.as_deref() {
                flag_openrouter_empty_stop(&mut output, native);
            }
            if output.stop_reason == StopReason::Error {
                return Err(output
                    .error_message
                    .clone()
                    .unwrap_or_else(|| "Provider returned an error stop reason".to_string()));
            }
                    if (compat.supports_finish_reason && !has_finish_reason)
                        || output.stop_reason == StopReason::Pending
                    {
                        return Err("Stream ended without finish_reason".to_string());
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
                            reset_completions_output(
                                &mut output,
                                &mut streamed_reasoning_details,
                                &mut streamed_reasoning_field,
                                &mut streamed_reasoning_opaque,
                            );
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
                            reset_completions_output(
                                &mut output,
                                &mut streamed_reasoning_details,
                                &mut streamed_reasoning_field,
                                &mut streamed_reasoning_opaque,
                            );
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
            for block in &mut output.content {
                if let ContentBlock::Thinking(t) = block {
                    apply_replay_data(
                        t,
                        &streamed_reasoning_details,
                        &streamed_reasoning_field,
                        &streamed_reasoning_opaque,
                    );
                }
            }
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

pub fn stream_openai_completions_simple(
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

    let opts = OpenAICompletionsOptions {
        base,
        tool_choice,
        reasoning_effort,
        thinking_budgets: options.and_then(|o| o.thinking_budgets.clone()),
        sse_idle_timeout_ms: None,
    };
    stream_openai_completions(model, context, Some(&opts))
}
