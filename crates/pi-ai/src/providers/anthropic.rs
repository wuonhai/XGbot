//! Anthropic Messages API provider matching `pi-mono/packages/ai/src/api/anthropic-messages.ts`.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use indexmap::{IndexMap, IndexSet};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::event_stream::{create_assistant_message_event_stream, AssistantMessageEventStream};
use crate::identity::get_identity_headers;
use crate::json_parse::parse_json_with_repair;
use crate::models::{
    calculate_cost, ANTHROPIC_API_KEY_ENV, ANTHROPIC_AUTH_TOKEN_ENV, ANTHROPIC_OAUTH_TOKEN_ENV,
};
use crate::providers::openai_completions::constrained_sampling::{
    get_json_schema_tool_parameters, prefers_json_schema_strict_sampling,
    resolve_json_schema_strict_sampling,
};
use crate::providers::openai_completions::{apply_openrouter_reported_cost, is_openrouter_model};
use crate::providers::ApiProvider;
use crate::retry::{
    build_provider_http_client, compute_transport_retry_delay_ms, is_empty_stop_response,
    is_retryable_mid_stream_error, resolve_sse_idle_timeout_ms, retry_provider_request,
    sleep_abortable, OnErrorResponseFn, ProviderRetryError, ProviderRetryOptions,
    DEFAULT_EMPTY_RESPONSE_MAX_RETRIES,
};
use crate::sanitize::sanitize_surrogates;
use crate::simple_options::{
    adjust_max_tokens_for_thinking, build_base_options, clamp_max_tokens_to_context,
};
use crate::sse::SseDecoder;
use crate::streaming_json::ToolCallArgumentsStream;
use crate::strict_tool_limits::{
    has_exceeded_strict_tool_limits, is_strict_tool_limit_error_message,
    mark_strict_tool_limits_exceeded,
};
use crate::transcript::{
    get_current_tools, get_initial_system_message, get_system_message_text,
    render_system_message_update, resolve_transcript,
};
use crate::transform_messages::{
    normalize_anthropic_tool_call_id, short_hash, split_error_tool_result_images,
    transform_messages,
};
use crate::types::{
    known_api, now_millis, AssistantMessage, AssistantMessageDiagnostic, AssistantMessageEvent,
    CacheRetention, ContentBlock, DiagnosticErrorInfo, ImageContent, JsonObject, JsonValue,
    Message, Model, ModelThinkingLevel, ProviderEnv, ProviderHeaders, ProviderResponse,
    SimpleStreamOptions, StopReason, StreamOptions, TextContent, ThinkingContent, ThinkingLevel,
    Tool, ToolCall, ToolChoice, ToolResultMessage, TranscriptContext, Usage, UserContent,
    UserContentBlock,
};

pub const CLAUDE_CODE_VERSION: &str = "2.1.322";
pub const ANTHROPIC_API_VERSION: &str = "2023-06-01";
pub const ANTHROPIC_MAX_CACHE_BREAKPOINTS: usize = 4;

const FINE_GRAINED_TOOL_STREAMING_BETA: &str = "fine-grained-tool-streaming-2025-05-14";
const INTERLEAVED_THINKING_BETA: &str = "interleaved-thinking-2025-05-14";
const SERVER_SIDE_FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";
const MID_CONVERSATION_OUTPUT_CONFIG_BETA: &str = "mid-conversation-output-config-2026-07-01";
const THINKING_BINDING_CONTROLS_BETA: &str = "thinking-binding-controls-2026-08-01";
const INLINE_TOOLS_BETA: &str = "inline-tools-2026-09-15";
const MESSAGE_THREADS_BETA: &str = "message-threads-2026-08-12";

const CLAUDE_CODE_TOOLS: [&str; 17] = [
    "Read",
    "Write",
    "Edit",
    "Bash",
    "Grep",
    "Glob",
    "AskUserQuestion",
    "EnterPlanMode",
    "ExitPlanMode",
    "KillShell",
    "NotebookEdit",
    "Skill",
    "Task",
    "TaskOutput",
    "TodoWrite",
    "WebFetch",
    "WebSearch",
];

const ANTHROPIC_MESSAGE_EVENTS: [&str; 6] = [
    "message_start",
    "message_delta",
    "message_stop",
    "content_block_start",
    "content_block_delta",
    "content_block_stop",
];

const ANTHROPIC_STRICT_UNSUPPORTED_KEYWORDS: [&str; 11] = [
    "minimum",
    "maximum",
    "exclusiveMinimum",
    "exclusiveMaximum",
    "multipleOf",
    "maxItems",
    "uniqueItems",
    "minContains",
    "maxContains",
    "minProperties",
    "maxProperties",
];

const ANTHROPIC_STRICT_STRING_FORMATS: [&str; 10] = [
    "date-time",
    "time",
    "date",
    "duration",
    "email",
    "hostname",
    "uri",
    "ipv4",
    "ipv6",
    "uuid",
];

const NEW_THREAD_ERRORS: [&str; 4] = [
    "thread_not_found",
    "thread_already_continued",
    "thread_continue_in_flight",
    "thread_fingerprint_mismatch",
];

const MAX_THREAD_STATE_ENTRIES: usize = 10_000;

#[derive(Debug, Clone)]
struct ThreadEntry {
    prefix_count: usize,
    prefix_hash: String,
    reply_id: String,
}

#[derive(Debug, Clone)]
enum ThreadSessionState {
    Active(ThreadEntry),
    Off,
}

static THREAD_STATE: LazyLock<Mutex<IndexMap<String, ThreadSessionState>>> =
    LazyLock::new(|| Mutex::new(IndexMap::new()));

fn set_thread_state(session_id: &str, value: ThreadSessionState) {
    let mut map = THREAD_STATE.lock().expect("thread state lock");
    map.shift_remove(session_id);
    map.insert(session_id.to_string(), value);
    if map.len() > MAX_THREAD_STATE_ENTRIES {
        map.shift_remove_index(0);
    }
}

pub fn cleanup_anthropic_thread_state(session_id: Option<&str>) {
    let mut map = THREAD_STATE.lock().expect("thread state lock");
    match session_id {
        Some(sid) => {
            map.shift_remove(sid);
        }
        None => {
            map.clear();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AnthropicEffort {
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl AnthropicEffort {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }

    fn parse_str(s: &str) -> Option<Self> {
        match s {
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            "xhigh" => Some(Self::Xhigh),
            "max" => Some(Self::Max),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AnthropicThinkingDisplay {
    Summarized,
    Omitted,
}

impl AnthropicThinkingDisplay {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Summarized => "summarized",
            Self::Omitted => "omitted",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct AnthropicOptions {
    pub base: StreamOptions,
    pub thinking_enabled: Option<bool>,
    pub thinking_budget_tokens: Option<u64>,
    pub effort: Option<AnthropicEffort>,
    pub thinking_display: Option<AnthropicThinkingDisplay>,
    pub interleaved_thinking: Option<bool>,
    pub tool_choice: Option<JsonValue>,
    pub claude_code_tool_names: Option<bool>,
    pub sse_idle_timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedAnthropicCompat {
    pub supports_eager_tool_input_streaming: bool,
    pub supports_long_cache_retention: bool,
    pub send_session_affinity_headers: bool,
    pub session_affinity_format: Option<String>,
    pub supports_cache_control_on_tools: bool,
    pub supports_temperature: bool,
    pub allow_empty_signature: bool,
    pub supports_strict_tools: bool,
    pub supports_mid_convo_system_messages: bool,
    pub supports_mid_convo_tool_changes: bool,
    pub supports_message_threads: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BuiltAnthropicParams {
    pub params: JsonValue,
    pub has_preferred_strict_tools: bool,
    pub provider_thinking_level: Option<AnthropicEffort>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnthropicResolvedAuth {
    AuthTokenHeader { token: String, source: String },
    ApiKey { api_key: String, source: String },
}

pub struct AnthropicMessagesProvider;

impl ApiProvider for AnthropicMessagesProvider {
    fn api(&self) -> &str {
        known_api::ANTHROPIC_MESSAGES
    }

    fn stream(
        &self,
        model: &Model,
        context: &TranscriptContext,
        options: Option<&StreamOptions>,
    ) -> AssistantMessageEventStream {
        let opts = options.map(|base| AnthropicOptions {
            base: base.clone(),
            ..Default::default()
        });
        stream_anthropic(model, context, opts.as_ref())
    }

    fn stream_simple(
        &self,
        model: &Model,
        context: &TranscriptContext,
        options: Option<&SimpleStreamOptions>,
    ) -> AssistantMessageEventStream {
        stream_anthropic_simple(model, context, options)
    }
}

/// Configurable Anthropic Messages provider allowing provider-level defaults (e.g. `claude_code_tool_names: false`).
#[derive(Debug, Clone, Default)]
pub struct ConfigurableAnthropicProvider {
    pub claude_code_tool_names: Option<bool>,
}

impl ApiProvider for ConfigurableAnthropicProvider {
    fn api(&self) -> &str {
        known_api::ANTHROPIC_MESSAGES
    }

    fn stream(
        &self,
        model: &Model,
        context: &TranscriptContext,
        options: Option<&StreamOptions>,
    ) -> AssistantMessageEventStream {
        let opts = AnthropicOptions {
            base: options.cloned().unwrap_or_default(),
            claude_code_tool_names: self.claude_code_tool_names,
            ..Default::default()
        };
        stream_anthropic(model, context, Some(&opts))
    }

    fn stream_simple(
        &self,
        model: &Model,
        context: &TranscriptContext,
        options: Option<&SimpleStreamOptions>,
    ) -> AssistantMessageEventStream {
        stream_anthropic_simple_with_settings(model, context, self.claude_code_tool_names, options)
    }
}

pub fn is_oauth_token(api_key: &str) -> bool {
    api_key.contains("sk-ant-oat")
}

pub fn to_claude_code_name(name: &str) -> String {
    let lower = name.to_lowercase();
    for &canonical in &CLAUDE_CODE_TOOLS {
        if canonical.to_lowercase() == lower {
            return canonical.to_string();
        }
    }
    name.to_string()
}

pub fn from_claude_code_name(name: &str, tools: &[Tool]) -> String {
    if !tools.is_empty() {
        let lower = name.to_lowercase();
        if let Some(matched) = tools.iter().find(|t| t.name.to_lowercase() == lower) {
            return matched.name.clone();
        }
    }
    name.to_string()
}

pub fn get_anthropic_compat(model: &Model) -> ResolvedAnthropicCompat {
    let is_openrouter = is_openrouter_model(model);
    let c = model.anthropic_compat.as_ref();
    ResolvedAnthropicCompat {
        supports_eager_tool_input_streaming: c
            .and_then(|x| x.supports_eager_tool_input_streaming)
            .unwrap_or(true),
        supports_long_cache_retention: c
            .and_then(|x| x.supports_long_cache_retention)
            .unwrap_or(true),
        send_session_affinity_headers: c
            .and_then(|x| x.send_session_affinity_headers)
            .unwrap_or(is_openrouter),
        session_affinity_format: c
            .and_then(|x| x.session_affinity_format.clone())
            .or_else(|| is_openrouter.then(|| "openrouter".to_string())),
        supports_cache_control_on_tools: c
            .and_then(|x| x.supports_cache_control_on_tools)
            .unwrap_or(true),
        supports_temperature: c.and_then(|x| x.supports_temperature).unwrap_or(true),
        allow_empty_signature: c.and_then(|x| x.allow_empty_signature).unwrap_or(false),
        supports_strict_tools: c.and_then(|x| x.supports_strict_tools).unwrap_or(false),
        supports_mid_convo_system_messages: c
            .and_then(|x| x.supports_mid_convo_system_messages)
            .unwrap_or(false),
        supports_mid_convo_tool_changes: c
            .and_then(|x| x.supports_mid_convo_tool_changes)
            .unwrap_or(false),
        supports_message_threads: c
            .and_then(|x| x.supports_message_threads)
            .unwrap_or_else(|| model.base_url.contains("api.anthropic.com")),
    }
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

pub fn resolve_anthropic_env_auth(env: Option<&ProviderEnv>) -> Option<AnthropicResolvedAuth> {
    if let Some(token) = get_env_value(ANTHROPIC_AUTH_TOKEN_ENV, env) {
        return Some(AnthropicResolvedAuth::AuthTokenHeader {
            token,
            source: ANTHROPIC_AUTH_TOKEN_ENV.to_string(),
        });
    }
    if let Some(oauth) = get_env_value(ANTHROPIC_OAUTH_TOKEN_ENV, env) {
        return Some(AnthropicResolvedAuth::ApiKey {
            api_key: oauth,
            source: ANTHROPIC_OAUTH_TOKEN_ENV.to_string(),
        });
    }
    if let Some(api_key) = get_env_value(ANTHROPIC_API_KEY_ENV, env) {
        return Some(AnthropicResolvedAuth::ApiKey {
            api_key,
            source: ANTHROPIC_API_KEY_ENV.to_string(),
        });
    }
    None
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

fn get_cache_control(
    model: &Model,
    cache_retention: Option<CacheRetention>,
    env: Option<&ProviderEnv>,
) -> (CacheRetention, Option<JsonValue>) {
    let retention = resolve_cache_retention(cache_retention, env);
    if retention == CacheRetention::None {
        return (retention, None);
    }
    let cc = if retention == CacheRetention::Long
        && get_anthropic_compat(model).supports_long_cache_retention
    {
        json!({ "type": "ephemeral", "ttl": "1h" })
    } else {
        json!({ "type": "ephemeral" })
    };
    (retention, Some(cc))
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

fn has_non_empty_header(headers: Option<&ProviderHeaders>, name: &str) -> bool {
    headers.is_some_and(|m| {
        m.iter().any(|(k, v)| {
            k.eq_ignore_ascii_case(name) && v.as_deref().is_some_and(|s| !s.trim().is_empty())
        })
    })
}

fn has_model_header(headers: Option<&IndexMap<String, String>>, name: &str) -> bool {
    headers.is_some_and(|m| {
        m.iter()
            .any(|(k, v)| k.eq_ignore_ascii_case(name) && !v.trim().is_empty())
    })
}

pub fn build_anthropic_headers(
    model: &Model,
    options: Option<&AnthropicOptions>,
    cache_session_id: Option<&str>,
) -> Result<(IndexMap<String, Option<String>>, bool), String> {
    let opt_headers = options.and_then(|o| o.base.headers.as_ref());
    let opt_env = options.and_then(|o| o.base.env.as_ref());
    let identity = options.and_then(|o| o.base.identity.as_ref());

    let mut resolved_api_key = options
        .and_then(|o| o.base.api_key.clone())
        .filter(|k| !k.is_empty());
    let mut env_bearer_token: Option<String> = None;

    if resolved_api_key.is_none() && model.provider == "anthropic" {
        if let Some(env_auth) = resolve_anthropic_env_auth(opt_env) {
            match env_auth {
                AnthropicResolvedAuth::AuthTokenHeader { token, .. } => {
                    env_bearer_token = Some(token);
                }
                AnthropicResolvedAuth::ApiKey { api_key, .. } => {
                    resolved_api_key = Some(api_key);
                }
            }
        }
    }

    let has_explicit_auth = has_non_empty_header(opt_headers, "authorization")
        || has_non_empty_header(opt_headers, "x-api-key")
        || has_non_empty_header(opt_headers, "cf-aig-authorization")
        || has_model_header(model.headers.as_ref(), "authorization")
        || has_model_header(model.headers.as_ref(), "x-api-key")
        || has_model_header(model.headers.as_ref(), "cf-aig-authorization");

    if resolved_api_key.is_none() && env_bearer_token.is_none() && !has_explicit_auth {
        return Err(format!("No API key for provider: {}", model.provider));
    }

    let mut headers: IndexMap<String, Option<String>> = IndexMap::new();
    let is_oauth = resolved_api_key
        .as_deref()
        .is_some_and(|k| model.provider != "github-copilot" && is_oauth_token(k));

    if model.provider == "github-copilot" {
        for (k, v) in get_identity_headers(&model.provider, &model.base_url, identity) {
            insert_header_ci(&mut headers, k, Some(v));
        }
        insert_header_ci(&mut headers, "accept".to_string(), Some("application/json".to_string()));
        insert_header_ci(
            &mut headers,
            "anthropic-dangerous-direct-browser-access".to_string(),
            Some("true".to_string()),
        );
        if let Some(key) = &resolved_api_key {
            insert_header_ci(
                &mut headers,
                "Authorization".to_string(),
                Some(format!("Bearer {key}")),
            );
        }
    } else if is_oauth {
        let key = resolved_api_key.as_deref().unwrap_or("");
        insert_header_ci(&mut headers, "accept".to_string(), Some("application/json".to_string()));
        insert_header_ci(
            &mut headers,
            "anthropic-dangerous-direct-browser-access".to_string(),
            Some("true".to_string()),
        );
        insert_header_ci(
            &mut headers,
            "user-agent".to_string(),
            Some(format!("claude-cli/{CLAUDE_CODE_VERSION}")),
        );
        insert_header_ci(&mut headers, "x-app".to_string(), Some("cli".to_string()));
        insert_header_ci(
            &mut headers,
            "Authorization".to_string(),
            Some(format!("Bearer {key}")),
        );
    } else {
        let compat = get_anthropic_compat(model);
        for (k, v) in get_identity_headers(&model.provider, &model.base_url, identity) {
            insert_header_ci(&mut headers, k, Some(v));
        }
        insert_header_ci(&mut headers, "accept".to_string(), Some("application/json".to_string()));
        insert_header_ci(
            &mut headers,
            "anthropic-dangerous-direct-browser-access".to_string(),
            Some("true".to_string()),
        );
        if let Some(sid) = cache_session_id {
            if compat.send_session_affinity_headers {
                let hdr = if compat.session_affinity_format.as_deref() == Some("openrouter") {
                    "x-session-id"
                } else {
                    "x-session-affinity"
                };
                insert_header_ci(&mut headers, hdr.to_string(), Some(sid.to_string()));
            }
        }
        if let Some(bearer) = env_bearer_token {
            insert_header_ci(
                &mut headers,
                "Authorization".to_string(),
                Some(format!("Bearer {bearer}")),
            );
        } else if let Some(key) = resolved_api_key {
            insert_header_ci(&mut headers, "x-api-key".to_string(), Some(key));
        }
    }

    insert_header_ci(
        &mut headers,
        "anthropic-version".to_string(),
        Some(ANTHROPIC_API_VERSION.to_string()),
    );

    if let Some(model_headers) = &model.headers {
        for (k, v) in model_headers {
            insert_header_ci(&mut headers, k.clone(), Some(v.clone()));
        }
    }
    if let Some(req_headers) = opt_headers {
        for (k, v) in req_headers {
            insert_header_ci(&mut headers, k.clone(), v.clone());
        }
    }

    Ok((headers, is_oauth))
}

pub fn get_beta_features(
    model: &Model,
    context: &TranscriptContext,
    options: Option<&AnthropicOptions>,
    is_oauth: bool,
    native_tool_changes: bool,
    message_threads: bool,
) -> Vec<String> {
    // Check explicit anthropic-beta in model.headers then options.headers
    let mut configured: Option<Option<String>> = None;
    if let Some(mh) = &model.headers {
        for (k, v) in mh {
            if k.eq_ignore_ascii_case("anthropic-beta") {
                configured = Some(Some(v.clone()));
            }
        }
    }
    if let Some(oh) = options.and_then(|o| o.base.headers.as_ref()) {
        for (k, v) in oh {
            if k.eq_ignore_ascii_case("anthropic-beta") {
                configured = Some(v.clone());
            }
        }
    }

    if let Some(cfg) = configured {
        return match cfg {
            None => Vec::new(),
            Some(s) => {
                let mut dedup = IndexSet::new();
                for part in s.split(',') {
                    let trimmed = part.trim();
                    if !trimmed.is_empty() {
                        dedup.insert(trimmed.to_string());
                    }
                }
                dedup.into_iter().collect()
            }
        };
    }

    let compat = get_anthropic_compat(model);
    let mut features = IndexSet::new();
    if is_oauth {
        features.insert("claude-code-20250219".to_string());
        features.insert("oauth-2025-04-20".to_string());
    }
    if !get_current_tools(&context.messages).is_empty()
        && !compat.supports_eager_tool_input_streaming
    {
        features.insert(FINE_GRAINED_TOOL_STREAMING_BETA.to_string());
    }
    let force_adaptive = model
        .anthropic_compat
        .as_ref()
        .and_then(|c| c.force_adaptive_thinking)
        == Some(true);
    if model.reasoning
        && options.and_then(|o| o.thinking_enabled) == Some(true)
        && options.and_then(|o| o.interleaved_thinking).unwrap_or(true)
        && !force_adaptive
    {
        features.insert(INTERLEAVED_THINKING_BETA.to_string());
    }
    if model
        .anthropic_compat
        .as_ref()
        .and_then(|c| c.allowed_fallback_models.as_ref())
        .is_some_and(|list| !list.is_empty())
    {
        features.insert(SERVER_SIDE_FALLBACK_BETA.to_string());
    }
    if model
        .anthropic_compat
        .as_ref()
        .and_then(|c| c.supports_mid_convo_effort)
        == Some(true)
    {
        features.insert(MID_CONVERSATION_OUTPUT_CONFIG_BETA.to_string());
        features.insert(THINKING_BINDING_CONTROLS_BETA.to_string());
    }
    if native_tool_changes {
        features.insert(INLINE_TOOLS_BETA.to_string());
    }
    if message_threads {
        features.insert(MESSAGE_THREADS_BETA.to_string());
    }
    features.into_iter().collect()
}

pub fn is_anthropic_strict_unsupported_keyword(key: &str, value: &JsonValue) -> bool {
    if ANTHROPIC_STRICT_UNSUPPORTED_KEYWORDS.contains(&key) {
        return true;
    }
    if key == "minItems" {
        return !matches!(value.as_u64(), Some(0) | Some(1));
    }
    if key == "format" {
        return !value
            .as_str()
            .is_some_and(|s| ANTHROPIC_STRICT_STRING_FORMATS.contains(&s));
    }
    false
}

fn convert_image_block(img: &ImageContent) -> JsonValue {
    json!({
        "type": "image",
        "source": {
            "type": "base64",
            "media_type": img.mime_type,
            "data": img.data
        }
    })
}

fn convert_content_blocks(content: &[UserContentBlock]) -> JsonValue {
    let has_images = content
        .iter()
        .any(|b| matches!(b, UserContentBlock::Image(_)));
    if !has_images {
        let joined = content
            .iter()
            .filter_map(|b| match b {
                UserContentBlock::Text(t) => Some(t.text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        return json!(sanitize_surrogates(&joined));
    }

    let mut blocks: Vec<JsonValue> = content
        .iter()
        .map(|b| match b {
            UserContentBlock::Text(t) => json!({
                "type": "text",
                "text": sanitize_surrogates(&t.text)
            }),
            UserContentBlock::Image(img) => convert_image_block(img),
        })
        .collect();

    let has_text = blocks
        .iter()
        .any(|b| b.get("type").and_then(Value::as_str) == Some("text"));
    if !has_text {
        blocks.insert(0, json!({ "type": "text", "text": "(see attached image)" }));
    }
    Value::Array(blocks)
}

fn convert_tool_result_block(
    msg: &ToolResultMessage,
    override_content: Option<&[TextContent]>,
) -> JsonValue {
    let content_val = match override_content {
        Some(texts) => {
            let blocks: Vec<UserContentBlock> = texts
                .iter()
                .cloned()
                .map(UserContentBlock::Text)
                .collect();
            convert_content_blocks(&blocks)
        }
        None => convert_content_blocks(&msg.content),
    };
    json!({
        "type": "tool_result",
        "tool_use_id": msg.tool_call_id,
        "content": content_val,
        "is_error": msg.is_error
    })
}

fn convert_tools_internal(
    tools: &[Tool],
    claude_code_tool_names: bool,
    supports_eager_tool_input_streaming: bool,
    supports_strict_tools: bool,
    cache_control: Option<&JsonValue>,
    disable_preferred_strict_tools: bool,
    has_preferred_strict_tools: &mut bool,
) -> Result<Vec<JsonValue>, String> {
    let mut sorted_tools: Vec<(&Tool, String)> = tools
        .iter()
        .map(|tool| {
            let wire_name = if claude_code_tool_names {
                to_claude_code_name(&tool.name)
            } else {
                tool.name.clone()
            };
            (tool, wire_name)
        })
        .collect();
    sorted_tools.sort_by(|(a_tool, a_wire), (b_tool, b_wire)| {
        a_wire.cmp(b_wire).then_with(|| a_tool.name.cmp(&b_tool.name))
    });

    let mut out = Vec::with_capacity(sorted_tools.len());
    for (idx, (tool, wire_name)) in sorted_tools.iter().enumerate() {
        let strict = if disable_preferred_strict_tools && prefers_json_schema_strict_sampling(tool)
        {
            None
        } else {
            resolve_json_schema_strict_sampling(
                tool,
                supports_strict_tools,
                Some(&is_anthropic_strict_unsupported_keyword),
            )?
        };

        if strict == Some(true) && prefers_json_schema_strict_sampling(tool) {
            *has_preferred_strict_tools = true;
        }

        let parameters = get_json_schema_tool_parameters(tool, strict)?;
        let schema_obj = parameters.as_object();

        let mut legacy_schema = JsonObject::new();
        legacy_schema.insert("type".to_string(), json!("object"));
        legacy_schema.insert(
            "properties".to_string(),
            schema_obj
                .and_then(|s| s.get("properties"))
                .cloned()
                .unwrap_or_else(|| json!({})),
        );
        legacy_schema.insert(
            "required".to_string(),
            schema_obj
                .and_then(|s| s.get("required"))
                .cloned()
                .unwrap_or_else(|| json!([])),
        );
        if let Some(s) = schema_obj {
            for key in ["additionalProperties", "$schema", "$defs", "definitions"] {
                if let Some(v) = s.get(key) {
                    legacy_schema.insert(key.to_string(), v.clone());
                }
            }
        }

        let input_schema = if strict == Some(true) {
            let mut merged = schema_obj.cloned().unwrap_or_default();
            for (k, v) in legacy_schema {
                merged.insert(k, v);
            }
            Value::Object(merged)
        } else {
            Value::Object(legacy_schema)
        };

        let mut tool_obj = JsonObject::new();
        tool_obj.insert("name".to_string(), json!(wire_name));
        tool_obj.insert("description".to_string(), json!(tool.description));
        if supports_eager_tool_input_streaming {
            tool_obj.insert("eager_input_streaming".to_string(), json!(true));
        }
        if strict == Some(true) {
            tool_obj.insert("strict".to_string(), json!(true));
        }
        tool_obj.insert("input_schema".to_string(), input_schema);
        if let Some(cc) = cache_control {
            if idx + 1 == sorted_tools.len() {
                tool_obj.insert("cache_control".to_string(), cc.clone());
            }
        }
        out.push(Value::Object(tool_obj));
    }
    Ok(out)
}

struct ConvertedAnthropicMessages {
    messages: Vec<JsonValue>,
    assistant_levels: HashMap<usize, AnthropicEffort>,
}

#[allow(clippy::too_many_arguments)]
fn convert_messages_internal(
    transformed: &[Message],
    claude_code_tool_names: bool,
    cache_control: Option<&JsonValue>,
    allow_empty_signature: bool,
    managed_provider: Option<&str>,
    native_tool_changes: bool,
    supports_eager_tool_input_streaming: bool,
    supports_strict_tools: bool,
    disable_preferred_strict_tools: bool,
    has_preferred_strict_tools: &mut bool,
) -> Result<ConvertedAnthropicMessages, String> {
    let mut params: Vec<JsonValue> = Vec::new();
    let mut assistant_levels: HashMap<usize, AnthropicEffort> = HashMap::new();
    let mut pending_system_messages: Vec<JsonValue> = Vec::new();

    let mut i = 0usize;
    while i < transformed.len() {
        let msg = &transformed[i];
        match msg {
            Message::System(sys) => {
                let text = render_system_message_update(sys);
                let mut blocks: Vec<JsonValue> = Vec::new();
                if !text.is_empty() {
                    blocks.push(json!({ "type": "text", "text": sanitize_surrogates(&text) }));
                }
                if native_tool_changes {
                    let added = sys.tools_added.as_deref().unwrap_or(&[]);
                    let redefined: HashSet<&str> = added.iter().map(|t| t.name.as_str()).collect();
                    for rem in sys.tools_removed.as_deref().unwrap_or(&[]) {
                        if redefined.contains(rem.name.as_str()) {
                            continue;
                        }
                        let rem_name = if claude_code_tool_names {
                            to_claude_code_name(&rem.name)
                        } else {
                            rem.name.clone()
                        };
                        blocks.push(json!({
                            "type": "tool_removal",
                            "tool": { "type": "tool_reference", "name": rem_name }
                        }));
                    }
                    let defs = convert_tools_internal(
                        added,
                        claude_code_tool_names,
                        supports_eager_tool_input_streaming,
                        supports_strict_tools,
                        None,
                        disable_preferred_strict_tools,
                        has_preferred_strict_tools,
                    )?;
                    for def in defs {
                        blocks.push(json!({
                            "type": "tool_addition",
                            "tool": { "type": "tool_definition", "definition": def }
                        }));
                    }
                }
                if !blocks.is_empty() {
                    pending_system_messages.push(json!({
                        "role": "system",
                        "content": blocks
                    }));
                }
            }
            Message::User(u) => match &u.content {
                UserContent::Text(s) => {
                    if !s.trim().is_empty() {
                        params.push(json!({
                            "role": "user",
                            "content": sanitize_surrogates(s)
                        }));
                    }
                }
                UserContent::Blocks(blocks) => {
                    let mut filtered: Vec<JsonValue> = Vec::new();
                    for item in blocks {
                        match item {
                            UserContentBlock::Text(t) => {
                                if !t.text.trim().is_empty() {
                                    filtered.push(json!({
                                        "type": "text",
                                        "text": sanitize_surrogates(&t.text)
                                    }));
                                }
                            }
                            UserContentBlock::Image(img) => {
                                filtered.push(convert_image_block(img));
                            }
                        }
                    }
                    if !filtered.is_empty() {
                        params.push(json!({
                            "role": "user",
                            "content": filtered
                        }));
                    }
                }
            },
            Message::Assistant(asst) => {
                let mut blocks: Vec<JsonValue> = Vec::new();
                for block in &asst.content {
                    match block {
                        ContentBlock::Text(t) => {
                            if !t.text.trim().is_empty() {
                                blocks.push(json!({
                                    "type": "text",
                                    "text": sanitize_surrogates(&t.text)
                                }));
                            }
                        }
                        ContentBlock::Thinking(th) => {
                            if th.redacted == Some(true) {
                                blocks.push(json!({
                                    "type": "redacted_thinking",
                                    "data": th.thinking_signature.as_deref().unwrap_or("")
                                }));
                                continue;
                            }
                            let has_sig = th
                                .thinking_signature
                                .as_deref()
                                .is_some_and(|s| !s.trim().is_empty());
                            if th.thinking.trim().is_empty() && !has_sig {
                                continue;
                            }
                            if !has_sig {
                                if allow_empty_signature {
                                    blocks.push(json!({
                                        "type": "thinking",
                                        "thinking": sanitize_surrogates(&th.thinking),
                                        "signature": ""
                                    }));
                                } else {
                                    blocks.push(json!({
                                        "type": "text",
                                        "text": sanitize_surrogates(&th.thinking)
                                    }));
                                }
                            } else {
                                blocks.push(json!({
                                    "type": "thinking",
                                    "thinking": sanitize_surrogates(&th.thinking),
                                    "signature": th.thinking_signature.as_deref().unwrap_or("")
                                }));
                            }
                        }
                        ContentBlock::ToolCall(tc) => {
                            blocks.push(json!({
                                "type": "tool_use",
                                "id": tc.id,
                                "name": if claude_code_tool_names {
                                    to_claude_code_name(&tc.name)
                                } else {
                                    tc.name.clone()
                                },
                                "input": tc.arguments
                            }));
                        }
                        ContentBlock::Image(_) => {}
                    }
                }
                if blocks.is_empty() {
                    i += 1;
                    continue;
                }
                params.append(&mut pending_system_messages);
                let msg_index = params.len();
                params.push(json!({
                    "role": "assistant",
                    "content": blocks
                }));
                if let Some(mp) = managed_provider {
                    if asst.api == known_api::ANTHROPIC_MESSAGES && asst.provider == mp {
                        if let Some(effort) = asst
                            .provider_thinking_level
                            .as_deref()
                            .and_then(AnthropicEffort::parse_str)
                        {
                            assistant_levels.insert(msg_index, effort);
                        }
                    }
                }
            }
            Message::ToolResult(_) => {
                let mut tool_results: Vec<JsonValue> = Vec::new();
                let mut error_images: Vec<JsonValue> = Vec::new();
                let mut j = i;
                while j < transformed.len() {
                    let Message::ToolResult(tr) = &transformed[j] else {
                        break;
                    };
                    if let Some(split) = split_error_tool_result_images(tr) {
                        tool_results.push(convert_tool_result_block(tr, Some(&split.content)));
                        error_images.push(json!({ "type": "text", "text": split.caption }));
                        for img in &split.images {
                            error_images.push(convert_image_block(img));
                        }
                    } else {
                        tool_results.push(convert_tool_result_block(tr, None));
                    }
                    j += 1;
                }
                i = j - 1;
                tool_results.extend(error_images);
                params.push(json!({
                    "role": "user",
                    "content": tool_results
                }));
            }
        }
        i += 1;
    }

    params.append(&mut pending_system_messages);

    if let Some(cc) = cache_control {
        if let Some(target_msg) = params.iter_mut().rev().find_map(|m| {
            let obj = m.as_object_mut()?;
            let role = obj.get("role").and_then(Value::as_str);
            matches!(role, Some("user") | Some("system")).then_some(obj)
        }) {
            match target_msg.get_mut("content") {
                Some(Value::Array(arr)) => {
                    if let Some(last_block) = arr.last_mut().and_then(Value::as_object_mut) {
                        let bt = last_block.get("type").and_then(Value::as_str);
                        if matches!(
                            bt,
                            Some("text")
                                | Some("image")
                                | Some("tool_result")
                                | Some("tool_addition")
                                | Some("tool_removal")
                        ) {
                            last_block.insert("cache_control".to_string(), cc.clone());
                        }
                    }
                }
                Some(Value::String(s)) => {
                    let text = s.clone();
                    target_msg.insert(
                        "content".to_string(),
                        json!([{ "type": "text", "text": text, "cache_control": cc }]),
                    );
                }
                _ => {}
            }
        }
    }

    Ok(ConvertedAnthropicMessages {
        messages: params,
        assistant_levels,
    })
}

fn insert_thinking_level_messages(
    converted: ConvertedAnthropicMessages,
    active_effort: AnthropicEffort,
) -> Vec<JsonValue> {
    let mut out = Vec::with_capacity(converted.messages.len() + converted.assistant_levels.len() + 1);
    for (idx, msg) in converted.messages.into_iter().enumerate() {
        if let Some(hist) = converted.assistant_levels.get(&idx) {
            out.push(json!({
                "role": "system",
                "content": [],
                "output_config": { "effort": hist.as_str() }
            }));
        }
        out.push(msg);
    }
    out.push(json!({
        "role": "system",
        "content": [],
        "output_config": { "effort": active_effort.as_str() }
    }));
    out
}

pub fn build_params(
    model: &Model,
    context: &TranscriptContext,
    is_oauth: bool,
    options: Option<&AnthropicOptions>,
    disable_preferred_strict_tools: bool,
    message_threads: bool,
) -> Result<BuiltAnthropicParams, String> {
    let compat = get_anthropic_compat(model);
    let normalized_context = resolve_transcript(context, compat.supports_mid_convo_system_messages);
    let (_, cache_control) = get_cache_control(
        model,
        options.and_then(|o| o.base.cache_retention),
        options.and_then(|o| o.base.env.as_ref()),
    );
    let claude_code_tool_names =
        is_oauth && options.and_then(|o| o.claude_code_tool_names) != Some(false);

    let initial_sys = get_initial_system_message(&normalized_context.messages);
    let initial_sys_text = initial_sys
        .map(get_system_message_text)
        .unwrap_or_default();

    let transformed = transform_messages(
        &normalized_context.messages,
        model,
        Some(&normalize_anthropic_tool_call_id),
    );
    let conversation_slice = if initial_sys.is_some() && !transformed.is_empty() {
        &transformed[1..]
    } else {
        &transformed[..]
    };

    let initial_tools = initial_sys
        .and_then(|s| s.tools_added.as_deref())
        .unwrap_or(&[]);
    let native_tool_changes = compat.supports_mid_convo_system_messages
        && compat.supports_mid_convo_tool_changes
        && !initial_tools.is_empty();

    let off_explicit_null = model
        .thinking_level_map
        .as_ref()
        .and_then(|m| m.get(&ModelThinkingLevel::Off))
        .is_some_and(Option::is_none);
    let thinking_disabled = model.reasoning
        && options.and_then(|o| o.thinking_enabled) == Some(false)
        && !off_explicit_null;

    let supports_mid_convo_effort = model
        .anthropic_compat
        .as_ref()
        .and_then(|c| c.supports_mid_convo_effort)
        == Some(true);
    let effort_messages = supports_mid_convo_effort && !thinking_disabled;

    let mut has_preferred_strict_tools = false;
    let converted = convert_messages_internal(
        conversation_slice,
        claude_code_tool_names,
        cache_control.as_ref(),
        compat.allow_empty_signature,
        effort_messages.then_some(model.provider.as_str()),
        native_tool_changes,
        compat.supports_eager_tool_input_streaming,
        compat.supports_strict_tools,
        disable_preferred_strict_tools,
        &mut has_preferred_strict_tools,
    )?;

    let active_effort = options
        .and_then(|o| o.effort)
        .unwrap_or(AnthropicEffort::High);
    let betas = get_beta_features(
        model,
        &normalized_context,
        options,
        is_oauth,
        native_tool_changes,
        message_threads,
    );

    let messages = if effort_messages {
        insert_thinking_level_messages(converted, active_effort)
    } else {
        converted.messages
    };

    let mut params = JsonObject::new();
    params.insert("model".to_string(), json!(model.id));
    params.insert("messages".to_string(), Value::Array(messages));
    params.insert(
        "max_tokens".to_string(),
        json!(options.and_then(|o| o.base.max_tokens).unwrap_or(model.max_tokens)),
    );
    params.insert("stream".to_string(), json!(true));
    if !betas.is_empty() {
        params.insert("betas".to_string(), json!(betas));
    }

    // System prompt (with Claude Code identity block for OAuth); place cache_control
    // strictly on the last system block to maximize prefix KV reuse within Anthropic's 4-breakpoint cap.
    if is_oauth {
        let mut sys_blocks = Vec::new();
        let mut cc_block = JsonObject::new();
        cc_block.insert("type".to_string(), json!("text"));
        cc_block.insert(
            "text".to_string(),
            json!("You are Claude Code, Anthropic's official CLI for Claude."),
        );
        if initial_sys_text.is_empty() {
            if let Some(cc) = &cache_control {
                cc_block.insert("cache_control".to_string(), cc.clone());
            }
        }
        sys_blocks.push(Value::Object(cc_block));

        if !initial_sys_text.is_empty() {
            let mut user_sys = JsonObject::new();
            user_sys.insert("type".to_string(), json!("text"));
            user_sys.insert("text".to_string(), json!(sanitize_surrogates(&initial_sys_text)));
            if let Some(cc) = &cache_control {
                user_sys.insert("cache_control".to_string(), cc.clone());
            }
            sys_blocks.push(Value::Object(user_sys));
        }
        params.insert("system".to_string(), Value::Array(sys_blocks));
    } else if !initial_sys_text.is_empty() {
        let mut sys_block = JsonObject::new();
        sys_block.insert("type".to_string(), json!("text"));
        sys_block.insert("text".to_string(), json!(sanitize_surrogates(&initial_sys_text)));
        if let Some(cc) = &cache_control {
            sys_block.insert("cache_control".to_string(), cc.clone());
        }
        params.insert("system".to_string(), Value::Array(vec![Value::Object(sys_block)]));
    }

    let is_deepseek = is_deepseek_anthropic(model);
    let deepseek_thinking_enabled = is_deepseek
        && !thinking_disabled
        && (options.and_then(|o| o.thinking_enabled) == Some(true)
            || (options.and_then(|o| o.thinking_enabled).is_none()
                && is_deepseek_flash_model(model)));

    // Temperature
    if let Some(temp) = options.and_then(|o| o.base.temperature) {
        if options.and_then(|o| o.thinking_enabled) != Some(true)
            && !deepseek_thinking_enabled
            && !supports_mid_convo_effort
            && compat.supports_temperature
        {
            params.insert("temperature".to_string(), json!(temp));
        }
    }

    // Tools
    let tool_cache_control = if compat.supports_cache_control_on_tools {
        cache_control.as_ref()
    } else {
        None
    };
    if native_tool_changes {
        let mut defs = convert_tools_internal(
            initial_tools,
            claude_code_tool_names,
            compat.supports_eager_tool_input_streaming,
            compat.supports_strict_tools,
            tool_cache_control,
            disable_preferred_strict_tools,
            &mut has_preferred_strict_tools,
        )?;
        defs.push(json!({
            "name": "__pi_deferred_placeholder__",
            "description": "Reserved placeholder. Never available. Never call this.",
            "input_schema": { "type": "object", "properties": {}, "required": [] },
            "defer_loading": true
        }));
        params.insert("tools".to_string(), Value::Array(defs));
    } else {
        let current_tools = get_current_tools(&normalized_context.messages);
        if !current_tools.is_empty() {
            let defs = convert_tools_internal(
                &current_tools,
                claude_code_tool_names,
                compat.supports_eager_tool_input_streaming,
                compat.supports_strict_tools,
                tool_cache_control,
                disable_preferred_strict_tools,
                &mut has_preferred_strict_tools,
            )?;
            params.insert("tools".to_string(), Value::Array(defs));
        }
    }

    // Thinking configuration
    let force_adaptive = model
        .anthropic_compat
        .as_ref()
        .and_then(|c| c.force_adaptive_thinking)
        == Some(true);
    let display = options
        .and_then(|o| o.thinking_display)
        .unwrap_or(AnthropicThinkingDisplay::Summarized)
        .as_str();

    if is_deepseek {
        // DeepSeek Anthropic thinking wire format (matching deepseek-harness serialize.ts):
        // - Off: `thinking: { "type": "disabled" }` (omitting `output_config`)
        // - Enabled: `thinking: { "type": "enabled" }` + `output_config: { "effort": "low"|"high"|"max" }`
        if thinking_disabled {
            params.insert("thinking".to_string(), json!({ "type": "disabled" }));
        } else if deepseek_thinking_enabled {
            let effort_str = normalize_deepseek_effort(options.and_then(|o| o.effort));
            params.insert("thinking".to_string(), json!({ "type": "enabled" }));
            params.insert("output_config".to_string(), json!({ "effort": effort_str }));
        }
    } else if thinking_disabled {
        params.insert("thinking".to_string(), json!({ "type": "disabled" }));
    } else if effort_messages {
        params.insert(
            "thinking".to_string(),
            json!({
                "type": "adaptive",
                "display": display,
                "block_binding": { "prefix_mismatch_behavior": "drop_block" }
            }),
        );
        params.insert("output_config".to_string(), json!({ "effort": "low" }));
    } else if model.reasoning && options.and_then(|o| o.thinking_enabled) == Some(true) {
        if force_adaptive {
            params.insert(
                "thinking".to_string(),
                json!({ "type": "adaptive", "display": display }),
            );
            if let Some(eff) = options.and_then(|o| o.effort) {
                params.insert("output_config".to_string(), json!({ "effort": eff.as_str() }));
            }
        } else {
            let budget = options
                .and_then(|o| o.thinking_budget_tokens)
                .filter(|&b| b > 0)
                .unwrap_or(1024);
            params.insert(
                "thinking".to_string(),
                json!({ "type": "enabled", "budget_tokens": budget, "display": display }),
            );
        }
    }

    if let Some(meta) = options.and_then(|o| o.base.metadata.as_ref()) {
        if let Some(user_id) = meta.get("user_id").and_then(Value::as_str) {
            params.insert("metadata".to_string(), json!({ "user_id": user_id }));
        }
    }

    if let Some(tc) = options.and_then(|o| o.tool_choice.as_ref()) {
        if let Some(s) = tc.as_str() {
            params.insert("tool_choice".to_string(), json!({ "type": s }));
        } else {
            params.insert("tool_choice".to_string(), tc.clone());
        }
    }

    if let Some(fallbacks) = model
        .anthropic_compat
        .as_ref()
        .and_then(|c| c.allowed_fallback_models.as_ref())
    {
        if !fallbacks.is_empty() {
            let fb: Vec<JsonValue> = fallbacks
                .iter()
                .map(|f| json!({ "model": f.model }))
                .collect();
            params.insert("fallbacks".to_string(), Value::Array(fb));
        }
    }

    enforce_max_cache_breakpoints(&mut params, ANTHROPIC_MAX_CACHE_BREAKPOINTS);

    Ok(BuiltAnthropicParams {
        params: Value::Object(params),
        has_preferred_strict_tools,
        provider_thinking_level: effort_messages.then_some(active_effort),
    })
}

fn count_cache_control_in_value(value: &JsonValue) -> usize {
    match value {
        Value::Array(arr) => arr.iter().map(count_cache_control_in_value).sum(),
        Value::Object(map) => {
            usize::from(map.contains_key("cache_control"))
                + map.values().map(count_cache_control_in_value).sum::<usize>()
        }
        _ => 0,
    }
}

fn trim_excess_cache_control(value: &mut JsonValue, to_remove: &mut usize) {
    if *to_remove == 0 {
        return;
    }
    match value {
        Value::Array(arr) => {
            for item in arr.iter_mut() {
                if *to_remove == 0 {
                    break;
                }
                trim_excess_cache_control(item, to_remove);
            }
        }
        Value::Object(map) => {
            if map.remove("cache_control").is_some() {
                *to_remove = to_remove.saturating_sub(1);
                if *to_remove == 0 {
                    return;
                }
            }
            for val in map.values_mut() {
                if *to_remove == 0 {
                    break;
                }
                trim_excess_cache_control(val, to_remove);
            }
        }
        _ => {}
    }
}

fn enforce_max_cache_breakpoints(params: &mut JsonObject, max_breakpoints: usize) {
    let total: usize = ["system", "tools", "messages"]
        .iter()
        .filter_map(|k| params.get(*k))
        .map(count_cache_control_in_value)
        .sum();
    if total <= max_breakpoints {
        return;
    }
    let mut excess = total - max_breakpoints;
    for section in ["messages", "tools", "system"] {
        if excess == 0 {
            break;
        }
        if let Some(val) = params.get_mut(section) {
            trim_excess_cache_control(val, &mut excess);
        }
    }
}

pub fn map_stop_reason(
    reason: &str,
    stop_details: Option<&JsonValue>,
) -> Result<(StopReason, Option<String>), String> {
    match reason {
        "end_turn" | "pause_turn" | "stop_sequence" => Ok((StopReason::Stop, None)),
        "max_tokens" => Ok((StopReason::Length, None)),
        "tool_use" => Ok((StopReason::ToolUse, None)),
        "refusal" => {
            let explanation = stop_details
                .and_then(|d| d.get("explanation"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("The model refused to complete the request");
            Ok((StopReason::Error, Some(explanation.to_string())))
        }
        "sensitive" => Ok((
            StopReason::Error,
            Some("Provider stopped with: sensitive".to_string()),
        )),
        other => Err(format!("Unhandled stop reason: {other}")),
    }
}

pub fn parse_anthropic_sse_events(bytes: &[u8]) -> Result<Vec<JsonValue>, String> {
    let mut decoder = SseDecoder::new();
    let mut sse_events = decoder.push(bytes);
    sse_events.extend(decoder.end());

    let mut out = Vec::new();
    let mut saw_message_start = false;
    let mut saw_message_end = false;

    for sse in sse_events {
        if sse.event.as_deref() == Some("error") {
            return Err(sse.data);
        }
        let ev_name = sse.event.as_deref().unwrap_or("");
        if !ANTHROPIC_MESSAGE_EVENTS.contains(&ev_name) {
            continue;
        }
        let parsed = parse_json_with_repair(&sse.data).map_err(|err| {
            format!(
                "Could not parse Anthropic SSE event {ev_name}: {err}; data={}; raw={}",
                sse.data,
                sse.raw.join("\\n")
            )
        })?;
        match parsed.get("type").and_then(Value::as_str) {
            Some("message_start") => saw_message_start = true,
            Some("message_stop") => saw_message_end = true,
            _ => {}
        }
        out.push(parsed);
    }

    if saw_message_start && !saw_message_end {
        return Err("Anthropic stream ended before message_stop".to_string());
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Message Threads Helpers
// ---------------------------------------------------------------------------

fn normalize_thread_json(value: &JsonValue) -> JsonValue {
    match value {
        Value::Array(arr) => Value::Array(arr.iter().map(normalize_thread_json).collect()),
        Value::Object(map) => {
            let mut out = JsonObject::new();
            for (k, v) in map {
                if k == "cache_control" {
                    continue;
                }
                if k == "content" {
                    if let Some(s) = v.as_str() {
                        out.insert(k.clone(), json!([{ "type": "text", "text": s }]));
                        continue;
                    }
                }
                out.insert(k.clone(), normalize_thread_json(v));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

fn hash_thread_prefix(model: &Model, params: &JsonValue, messages: &[JsonValue]) -> String {
    let settings = json!([
        model.provider,
        model.base_url,
        params.get("model"),
        params.get("system"),
        params.get("tools"),
        params.get("thinking"),
        params.get("output_config"),
        params.get("tool_choice"),
        params.get("betas"),
        params.get("fallbacks"),
    ]);
    let normalized_msgs = Value::Array(messages.iter().map(normalize_thread_json).collect());
    short_hash(&format!("{settings}{normalized_msgs}"))
}

#[derive(Debug, Clone)]
struct PreparedThreadRequest {
    session_id: String,
    body: JsonValue,
}

fn create_thread_request(session_id: &str, params: &JsonValue) -> PreparedThreadRequest {
    let mut body = params.clone();
    if let Some(obj) = body.as_object_mut() {
        obj.insert("thread".to_string(), json!({ "type": "create" }));
    }
    PreparedThreadRequest {
        session_id: session_id.to_string(),
        body,
    }
}

fn prepare_thread_request(
    model: &Model,
    session_id: &str,
    params: &JsonValue,
) -> Option<PreparedThreadRequest> {
    let mut map = THREAD_STATE.lock().expect("thread state lock");
    let state = map.get(session_id).cloned();
    if matches!(state, Some(ThreadSessionState::Off)) {
        return None;
    }
    if let Some(ThreadSessionState::Active(entry)) = state {
        let messages = params
            .get("messages")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        if messages.len() > entry.prefix_count
            && hash_thread_prefix(model, params, &messages[..entry.prefix_count])
                == entry.prefix_hash
        {
            map.shift_remove(session_id);
            let mut body_obj = params.as_object().cloned().unwrap_or_default();
            body_obj.remove("system");
            body_obj.remove("tools");
            body_obj.insert(
                "messages".to_string(),
                Value::Array(messages[entry.prefix_count..].to_vec()),
            );
            body_obj.insert(
                "thread".to_string(),
                json!({
                    "type": "continue",
                    "previous_message_id": entry.reply_id
                }),
            );
            return Some(PreparedThreadRequest {
                session_id: session_id.to_string(),
                body: Value::Object(body_obj),
            });
        }
    }
    drop(map);
    Some(create_thread_request(session_id, params))
}

fn record_thread_reply(
    model: &Model,
    thread: &PreparedThreadRequest,
    params: &JsonValue,
    output: &AssistantMessage,
    claude_code_tool_names: bool,
    allow_empty_signature: bool,
) {
    let Some(reply_id) = output.response_id.as_deref() else {
        return;
    };
    if output.response_model.is_some() {
        return;
    }
    let transformed = transform_messages(
        &[Message::Assistant(output.clone())],
        model,
        Some(&normalize_anthropic_tool_call_id),
    );
    let mut dummy_pref = false;
    let Ok(converted) = convert_messages_internal(
        &transformed,
        claude_code_tool_names,
        None,
        allow_empty_signature,
        None,
        false,
        true,
        false,
        false,
        &mut dummy_pref,
    ) else {
        return;
    };
    let reply_msgs: Vec<JsonValue> = converted
        .messages
        .into_iter()
        .filter(|m| m.get("role").and_then(Value::as_str) == Some("assistant"))
        .collect();

    let mut prefix = params
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    prefix.extend(reply_msgs);
    let prefix_count = prefix.len();
    let prefix_hash = hash_thread_prefix(model, params, &prefix);

    set_thread_state(
        &thread.session_id,
        ThreadSessionState::Active(ThreadEntry {
            prefix_count,
            prefix_hash,
            reply_id: reply_id.to_string(),
        }),
    );
}

// ---------------------------------------------------------------------------
// HTTP Error Parsing & Streaming
// ---------------------------------------------------------------------------

struct AnthropicHttpError {
    error_type: Option<String>,
    error_code: Option<String>,
    message: String,
    raw_message: String,
}

fn parse_anthropic_error_details(status: Option<u16>, body: &str) -> AnthropicHttpError {
    if let Ok(parsed) = serde_json::from_str::<JsonValue>(body) {
        if let Some(err_obj) = parsed.get("error").and_then(Value::as_object) {
            let err_type = err_obj
                .get("type")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let err_msg = err_obj
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or(body)
                .to_string();
            let err_code = err_obj
                .get("details")
                .and_then(|d| d.get("error_code"))
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let raw = match status {
                Some(code) => format!("{code} {body}"),
                None => body.to_string(),
            };
            return AnthropicHttpError {
                error_type: err_type,
                error_code: err_code,
                message: err_msg,
                raw_message: raw,
            };
        }
    }
    let trimmed = body.trim();
    let raw = match status {
        Some(code) if !trimmed.is_empty() => format!("{code}: {trimmed}"),
        Some(code) => format!("HTTP {code}"),
        None => trimmed.to_string(),
    };
    AnthropicHttpError {
        error_type: None,
        error_code: None,
        message: raw.clone(),
        raw_message: raw,
    }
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

fn append_diagnostic(output: &mut AssistantMessage, diag: AssistantMessageDiagnostic) {
    output.diagnostics.get_or_insert_with(Vec::new).push(diag);
}

fn reset_assistant_output(output: &mut AssistantMessage) {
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

fn anthropic_endpoint_url(base_url: &str) -> String {
    let trimmed = base_url.trim_end_matches('/');
    if trimmed.ends_with("/v1") {
        format!("{trimmed}/messages")
    } else {
        format!("{trimmed}/v1/messages")
    }
}

struct OpenAnthropicBlock {
    content_index: usize,
    arguments: Option<ToolCallArgumentsStream>,
    saw_input_delta: bool,
}

pub fn stream_anthropic(
    model: &Model,
    context: &TranscriptContext,
    options: Option<&AnthropicOptions>,
) -> AssistantMessageEventStream {
    let stream = create_assistant_message_event_stream();
    let model = model.clone();
    let compat = get_anthropic_compat(&model);
    let normalized_context = resolve_transcript(context, compat.supports_mid_convo_system_messages);
    let current_tools = get_current_tools(&normalized_context.messages);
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
            let cache_retention = resolve_cache_retention(
                options.base.cache_retention,
                options.base.env.as_ref(),
            );
            let cache_session_id = if cache_retention == CacheRetention::None {
                None
            } else {
                options.base.session_id.as_deref()
            };
            let thread_session_id = if compat.supports_message_threads {
                cache_session_id.map(ToString::to_string)
            } else {
                None
            };

            let (req_headers, is_oauth) =
                build_anthropic_headers(&model, Some(&options), cache_session_id)?;
            let claude_code_tool_names =
                is_oauth && options.claude_code_tool_names != Some(false);

            let initial_client = build_provider_http_client(options.base.timeout_ms)?;
            let max_transport_retries = options
                .base
                .max_retries
                .unwrap_or(DEFAULT_EMPTY_RESPONSE_MAX_RETRIES);
            let mut transport_attempt = 0u32;
            let mut emitted_start = false;

            let url = anthropic_endpoint_url(&model.base_url);
            let beta_suppressed = req_headers
                .iter()
                .any(|(k, v)| k.eq_ignore_ascii_case("anthropic-beta") && v.is_none());

            let send_once = |body: JsonValue,
                             remaining_retries: u32,
                             force_fresh_client: bool,
                             http_retries_used: Arc<AtomicU32>| {
                let initial_client = initial_client.clone();
                let url = url.clone();
                let base_headers = req_headers.clone();
                let options = options.clone();
                let model = model.clone();
                async move {
                    let mut wire_body = body;
                    let mut wire_betas: Option<String> = None;
                    if let Some(obj) = wire_body.as_object_mut() {
                        if let Some(betas_val) = obj.remove("betas") {
                            if let Some(arr) = betas_val.as_array() {
                                let joined: Vec<&str> =
                                    arr.iter().filter_map(Value::as_str).collect();
                                if !joined.is_empty() {
                                    wire_betas = Some(joined.join(","));
                                }
                            }
                        }
                    }

                    let mut http_headers = HeaderMap::new();
                    for (k, v_opt) in &base_headers {
                        if k.eq_ignore_ascii_case("anthropic-beta") {
                            continue;
                        }
                        if let Some(v) = v_opt {
                            if let (Ok(name), Ok(val)) = (
                                HeaderName::from_bytes(k.as_bytes()),
                                HeaderValue::from_str(v),
                            ) {
                                http_headers.insert(name, val);
                            }
                        }
                    }
                    if !beta_suppressed {
                        if let Some(beta_hdr) = wire_betas {
                            if let Ok(val) = HeaderValue::from_str(&beta_hdr) {
                                http_headers.insert(
                                    HeaderName::from_static("anthropic-beta"),
                                    val,
                                );
                            }
                        }
                    }
                    http_headers.insert(
                        reqwest::header::CONTENT_TYPE,
                        HeaderValue::from_static("application/json"),
                    );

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
                                        Box<
                                            dyn std::future::Future<Output = Result<(), String>>
                                                + Send,
                                        >,
                                    >
                            }) as OnErrorResponseFn
                        });

                    let retry_opts = ProviderRetryOptions {
                        max_retries: Some(remaining_retries),
                        max_retry_delay_ms: options.base.max_retry_delay_ms,
                        signal: options.base.signal.clone(),
                        no_retry_statuses: None,
                        on_error_response,
                    };

                    let signal_for_req = options.base.signal.clone();
                    let raw_body_str = wire_body.to_string();
                    let timeout_ms = options.base.timeout_ms;
                    let local_attempt = Arc::new(AtomicU32::new(0));
                    retry_provider_request(
                        || {
                            let attempt_idx = local_attempt.fetch_add(1, Ordering::SeqCst);
                            if attempt_idx > 0 {
                                http_retries_used.fetch_add(1, Ordering::SeqCst);
                            }
                            let use_fresh = force_fresh_client || attempt_idx > 0;
                            let initial_client = initial_client.clone();
                            let url = url.clone();
                            let headers = http_headers.clone();
                            let body_str = raw_body_str.clone();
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
                                let send_fut =
                                    client.post(&url).headers(headers).body(body_str).send();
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
                                    return Err(ProviderRetryError::http(
                                        Some(status.as_u16()),
                                        resp_headers,
                                        body_text,
                                    ));
                                }
                                Ok(resp)
                            }
                        },
                        retry_opts,
                    )
                    .await
                }
            };

            let mut disable_preferred_strict_tools =
                has_exceeded_strict_tool_limits(options.base.session_id.as_deref());

            loop {
                let response: reqwest::Response;
                let mut final_params: JsonValue;
                let active_thread: Option<PreparedThreadRequest>;

                loop {
                    if options.base.signal.as_ref().is_some_and(|s| s.is_aborted()) {
                        return Err("Request was aborted".to_string());
                    }

                    let built = build_params(
                        &model,
                        &normalized_context,
                        is_oauth,
                        Some(&options),
                        disable_preferred_strict_tools,
                        thread_session_id.is_some(),
                    )?;
                    if let Some(level) = built.provider_thinking_level {
                        output.provider_thinking_level = Some(level.as_str().to_string());
                    }
                    final_params = built.params;
                    if let Some(on_payload) = &options.base.on_payload {
                        if let Some(mut next_params) = on_payload(final_params.clone(), &model) {
                            if let Some(obj) = next_params.as_object_mut() {
                                obj.insert("stream".to_string(), json!(true));
                            }
                            final_params = next_params;
                        }
                    }

                    let prepared_thread = if options.base.disable_continuation != Some(true) {
                        thread_session_id
                            .as_deref()
                            .and_then(|sid| prepare_thread_request(&model, sid, &final_params))
                    } else {
                        None
                    };

                    let remaining = max_transport_retries.saturating_sub(transport_attempt);
                    let force_fresh = transport_attempt > 0;
                    let http_retries_used = Arc::new(AtomicU32::new(0));

                    let attempt_res: Result<
                        (reqwest::Response, Option<PreparedThreadRequest>),
                        ProviderRetryError,
                    > = if let Some(pt) = prepared_thread {
                        match send_once(
                            pt.body.clone(),
                            remaining,
                            force_fresh,
                            Arc::clone(&http_retries_used),
                        )
                        .await
                        {
                            Ok(resp) => Ok((resp, Some(pt))),
                            Err(err) => {
                                if options.base.signal.as_ref().is_some_and(|s| s.is_aborted()) {
                                    Err(err)
                                } else if let ProviderRetryError::Http {
                                    status,
                                    ref message,
                                    ..
                                } = err
                                {
                                    let parsed_err = parse_anthropic_error_details(status, message);
                                    let start_new_thread = parsed_err
                                        .error_code
                                        .as_deref()
                                        .is_some_and(|c| NEW_THREAD_ERRORS.contains(&c));
                                    let threads_unsupported = parsed_err.error_code.as_deref()
                                        == Some("thread_unsupported_request")
                                        || (parsed_err.error_code.is_none()
                                            && status == Some(400)
                                            && parsed_err.message.contains("thread"));
                                    // A managed caller can require exactly one HTTP dispatch.
                                    if max_transport_retries == 0 || (!start_new_thread && !threads_unsupported) {
                                        Err(err)
                                    } else {
                                        let mut details = JsonObject::new();
                                        details.insert(
                                            "reason".to_string(),
                                            json!(parsed_err
                                                .error_code
                                                .clone()
                                                .unwrap_or_else(|| status
                                                    .map(|s| s.to_string())
                                                    .unwrap_or_default())),
                                        );
                                        append_diagnostic(
                                            &mut output,
                                            AssistantMessageDiagnostic {
                                                diagnostic_type: "anthropic_thread_fallback"
                                                    .to_string(),
                                                timestamp: now_millis(),
                                                error: Some(DiagnosticErrorInfo {
                                                    name: None,
                                                    message: parsed_err.message,
                                                    stack: None,
                                                    code: None,
                                                }),
                                                details: Some(details),
                                            },
                                        );
                                        if start_new_thread {
                                            let created = create_thread_request(
                                                &pt.session_id,
                                                &final_params,
                                            );
                                            send_once(
                                                created.body.clone(),
                                                remaining,
                                                true,
                                                Arc::clone(&http_retries_used),
                                            )
                                            .await
                                            .map(|r| (r, Some(created)))
                                        } else {
                                            match send_once(
                                                final_params.clone(),
                                                remaining,
                                                true,
                                                Arc::clone(&http_retries_used),
                                            )
                                            .await
                                            {
                                                Ok(resp) => {
                                                    set_thread_state(
                                                        &pt.session_id,
                                                        ThreadSessionState::Off,
                                                    );
                                                    Ok((resp, None))
                                                }
                                                Err(e) => Err(e),
                                            }
                                        }
                                    }
                                } else {
                                    Err(err)
                                }
                            }
                        }
                    } else {
                        send_once(
                            final_params.clone(),
                            remaining,
                            force_fresh,
                            Arc::clone(&http_retries_used),
                        )
                        .await
                        .map(|r| (r, None))
                    };

                    transport_attempt =
                        transport_attempt.saturating_add(http_retries_used.load(Ordering::SeqCst));

                    match attempt_res {
                        Ok((resp, th)) => {
                            response = resp;
                            active_thread = th;
                            break;
                        }
                        Err(ProviderRetryError::Http {
                            status,
                            ref message,
                            ..
                        }) => {
                            let parsed_err = parse_anthropic_error_details(status, message);
                            let can_downgrade = max_transport_retries > 0 && !options
                                .base
                                .signal
                                .as_ref()
                                .is_some_and(|s| s.is_aborted())
                                && !disable_preferred_strict_tools
                                && built.has_preferred_strict_tools
                                && status == Some(400)
                                && parsed_err.error_type.as_deref()
                                    == Some("invalid_request_error")
                                && is_strict_tool_limit_error_message(&parsed_err.message);
                            if !can_downgrade {
                                return Err(parsed_err.raw_message);
                            }
                            disable_preferred_strict_tools = true;
                            mark_strict_tool_limits_exceeded(options.base.session_id.as_deref());
                            let mut details = JsonObject::new();
                            details.insert(
                                "reason".to_string(),
                                json!("strict_tool_limits_exceeded"),
                            );
                            append_diagnostic(
                                &mut output,
                                AssistantMessageDiagnostic {
                                    diagnostic_type: "anthropic_strict_tools_fallback".to_string(),
                                    timestamp: now_millis(),
                                    error: Some(DiagnosticErrorInfo {
                                        name: None,
                                        message: parsed_err.message,
                                        stack: None,
                                        code: None,
                                    }),
                                    details: Some(details),
                                },
                            );
                        }
                        Err(other) => return Err(other.to_string()),
                    }
                }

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

                let mut usage_model = model.clone();
                let mut input_transformations: Option<Vec<JsonValue>> = None;
                let mut open_blocks: HashMap<i64, OpenAnthropicBlock> = HashMap::new();
                let mut saw_message_start = false;
                let mut saw_message_end = false;

                let mut sse = SseDecoder::new();
                let mut byte_stream = response.bytes_stream();

                let stream_res: Result<(), String> = async {
                    let mut handle_event = |event: JsonValue| -> Result<(), String> {
                if let Some(cb) = &options.base.on_provider_stream_event {
                    cb(event.clone(), &model);
                }
                let ev_type = event.get("type").and_then(Value::as_str).unwrap_or("");
                match ev_type {
                    "message_start" => {
                        saw_message_start = true;
                        if let Some(msg_obj) = event.get("message").and_then(Value::as_object) {
                            if let Some(id) = msg_obj.get("id").and_then(Value::as_str) {
                                output.response_id = Some(id.to_string());
                            }
                            if let Some(arr) = msg_obj
                                .get("input_transformations")
                                .and_then(Value::as_array)
                            {
                                input_transformations = Some(arr.clone());
                            }
                            if let Some(rm) = msg_obj.get("model").and_then(Value::as_str) {
                                if !rm.is_empty() && rm != model.id {
                                    output.response_model = Some(rm.to_string());
                                    if let Some(fb) = model
                                        .anthropic_compat
                                        .as_ref()
                                        .and_then(|c| c.allowed_fallback_models.as_ref())
                                        .and_then(|list| {
                                            list.iter().find(|f| {
                                                f.provider == model.provider && f.model == rm
                                            })
                                        })
                                    {
                                        usage_model = model.clone();
                                        usage_model.id = rm.to_string();
                                        usage_model.cost = fb.cost.clone();
                                    }
                                }
                            }
                            if let Some(u) = msg_obj.get("usage").and_then(Value::as_object) {
                                output.usage.input =
                                    u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
                                output.usage.output =
                                    u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
                                output.usage.cache_read = u
                                    .get("cache_read_input_tokens")
                                    .and_then(Value::as_u64)
                                    .unwrap_or(0);
                                output.usage.cache_write = u
                                    .get("cache_creation_input_tokens")
                                    .and_then(Value::as_u64)
                                    .unwrap_or(0);
                                output.usage.cache_write_1h = Some(
                                    u.get("cache_creation")
                                        .and_then(|cc| cc.get("ephemeral_1h_input_tokens"))
                                        .and_then(Value::as_u64)
                                        .unwrap_or(0),
                                );
                                output.usage.total_tokens = output
                                    .usage
                                    .input
                                    .saturating_add(output.usage.output)
                                    .saturating_add(output.usage.cache_read)
                                    .saturating_add(output.usage.cache_write);
                                calculate_cost(&usage_model, &mut output.usage);
                            }
                        }
                    }
                    "content_block_start" => {
                        let anthropic_idx = event.get("index").and_then(Value::as_i64).unwrap_or(0);
                        let Some(cb) = event.get("content_block").and_then(Value::as_object) else {
                            return Ok(());
                        };
                        match cb.get("type").and_then(Value::as_str).unwrap_or("") {
                            "fallback" => {
                                if !output.content.is_empty() {
                                    return Err(
                                        "Anthropic performed an unsupported mid-output model fallback"
                                            .to_string(),
                                    );
                                }
                            }
                            "text" => {
                                let initial_text =
                                    cb.get("text").and_then(Value::as_str).unwrap_or("");
                                let idx = output.content.len();
                                output.content.push(ContentBlock::Text(TextContent::new(
                                    initial_text,
                                )));
                                open_blocks.insert(
                                    anthropic_idx,
                                    OpenAnthropicBlock {
                                        content_index: idx,
                                        arguments: None,
                                        saw_input_delta: false,
                                    },
                                );
                                stream_out.push(AssistantMessageEvent::TextStart {
                                    content_index: idx,
                                    partial: output.clone(),
                                });
                            }
                            "thinking" => {
                                let initial_thinking =
                                    cb.get("thinking").and_then(Value::as_str).unwrap_or("");
                                let initial_sig =
                                    cb.get("signature").and_then(Value::as_str).unwrap_or("");
                                let idx = output.content.len();
                                output.content.push(ContentBlock::Thinking(ThinkingContent {
                                    thinking: initial_thinking.to_string(),
                                    thinking_signature: Some(initial_sig.to_string()),
                                    redacted: None,
                                }));
                                open_blocks.insert(
                                    anthropic_idx,
                                    OpenAnthropicBlock {
                                        content_index: idx,
                                        arguments: None,
                                        saw_input_delta: false,
                                    },
                                );
                                stream_out.push(AssistantMessageEvent::ThinkingStart {
                                    content_index: idx,
                                    partial: output.clone(),
                                });
                            }
                            "redacted_thinking" => {
                                let data = cb.get("data").and_then(Value::as_str).unwrap_or("");
                                let idx = output.content.len();
                                output.content.push(ContentBlock::Thinking(ThinkingContent {
                                    thinking: "[Reasoning redacted]".to_string(),
                                    thinking_signature: Some(data.to_string()),
                                    redacted: Some(true),
                                }));
                                open_blocks.insert(
                                    anthropic_idx,
                                    OpenAnthropicBlock {
                                        content_index: idx,
                                        arguments: None,
                                        saw_input_delta: false,
                                    },
                                );
                                stream_out.push(AssistantMessageEvent::ThinkingStart {
                                    content_index: idx,
                                    partial: output.clone(),
                                });
                            }
                            "tool_use" => {
                                let id = cb.get("id").and_then(Value::as_str).unwrap_or("");
                                let raw_name = cb.get("name").and_then(Value::as_str).unwrap_or("");
                                let name = if claude_code_tool_names {
                                    from_claude_code_name(raw_name, &current_tools)
                                } else {
                                    raw_name.to_string()
                                };
                                let input = cb
                                    .get("input")
                                    .and_then(Value::as_object)
                                    .cloned()
                                    .unwrap_or_default();
                                let idx = output.content.len();
                                output.content.push(ContentBlock::ToolCall(ToolCall::new(
                                    id, name, input,
                                )));
                                open_blocks.insert(
                                    anthropic_idx,
                                    OpenAnthropicBlock {
                                        content_index: idx,
                                        arguments: Some(ToolCallArgumentsStream::new()),
                                        saw_input_delta: false,
                                    },
                                );
                                stream_out.push(AssistantMessageEvent::ToolcallStart {
                                    content_index: idx,
                                    partial: output.clone(),
                                });
                            }
                            _ => {}
                        }
                    }
                    "content_block_delta" => {
                        let anthropic_idx = event.get("index").and_then(Value::as_i64).unwrap_or(0);
                        let Some(delta) = event.get("delta").and_then(Value::as_object) else {
                            return Ok(());
                        };
                        let Some(open) = open_blocks.get_mut(&anthropic_idx) else {
                            return Ok(());
                        };
                        let content_idx = open.content_index;
                        match delta.get("type").and_then(Value::as_str).unwrap_or("") {
                            "text_delta" => {
                                if let Some(text) = delta.get("text").and_then(Value::as_str) {
                                    if let Some(ContentBlock::Text(t)) =
                                        output.content.get_mut(content_idx)
                                    {
                                        t.text.push_str(text);
                                        stream_out.push(AssistantMessageEvent::TextDelta {
                                            content_index: content_idx,
                                            delta: text.to_string(),
                                            partial: output.clone(),
                                        });
                                    }
                                }
                            }
                            "thinking_delta" => {
                                if let Some(th) = delta.get("thinking").and_then(Value::as_str) {
                                    if let Some(ContentBlock::Thinking(b)) =
                                        output.content.get_mut(content_idx)
                                    {
                                        b.thinking.push_str(th);
                                        stream_out.push(AssistantMessageEvent::ThinkingDelta {
                                            content_index: content_idx,
                                            delta: th.to_string(),
                                            partial: output.clone(),
                                        });
                                    }
                                }
                            }
                            "input_json_delta" => {
                                if let Some(pj) = delta.get("partial_json").and_then(Value::as_str)
                                {
                                    if let (
                                        Some(ContentBlock::ToolCall(tc)),
                                        Some(args_stream),
                                    ) = (
                                        output.content.get_mut(content_idx),
                                        open.arguments.as_mut(),
                                    ) {
                                        open.saw_input_delta = true;
                                        tc.arguments = args_stream.append(pj).clone();
                                        stream_out.push(AssistantMessageEvent::ToolcallDelta {
                                            content_index: content_idx,
                                            delta: pj.to_string(),
                                            partial: output.clone(),
                                        });
                                    }
                                }
                            }
                            "signature_delta" => {
                                if let Some(sig) = delta.get("signature").and_then(Value::as_str) {
                                    if let Some(ContentBlock::Thinking(b)) =
                                        output.content.get_mut(content_idx)
                                    {
                                        b.thinking_signature
                                            .get_or_insert_with(String::new)
                                            .push_str(sig);
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    "content_block_stop" => {
                        let anthropic_idx = event.get("index").and_then(Value::as_i64).unwrap_or(0);
                        if let Some(open) = open_blocks.remove(&anthropic_idx) {
                            let idx = open.content_index;
                            match output.content.get_mut(idx) {
                                Some(ContentBlock::Text(t)) => {
                                    let text = t.text.clone();
                                    stream_out.push(AssistantMessageEvent::TextEnd {
                                        content_index: idx,
                                        content: text,
                                        partial: output.clone(),
                                    });
                                }
                                Some(ContentBlock::Thinking(th)) => {
                                    let thinking = th.thinking.clone();
                                    stream_out.push(AssistantMessageEvent::ThinkingEnd {
                                        content_index: idx,
                                        content: thinking,
                                        partial: output.clone(),
                                    });
                                }
                                Some(ContentBlock::ToolCall(tc)) => {
                                    if let Some(args_stream) = open.arguments {
                                        if open.saw_input_delta || tc.arguments.is_empty() {
                                            let finished = args_stream.finish();
                                            tc.arguments = finished.arguments;
                                            tc.arguments_error = finished.arguments_error;
                                        }
                                    }
                                    let tc_clone = tc.clone();
                                    stream_out.push(AssistantMessageEvent::ToolcallEnd {
                                        content_index: idx,
                                        tool_call: tc_clone,
                                        partial: output.clone(),
                                    });
                                }
                                _ => {}
                            }
                        }
                    }
                    "message_delta" => {
                        if let Some(arr) = event
                            .get("input_transformations")
                            .and_then(Value::as_array)
                        {
                            input_transformations = Some(arr.clone());
                        }
                        if let Some(delta) = event.get("delta").and_then(Value::as_object) {
                            if let Some(stop_reason) = delta
                                .get("stop_reason")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                            {
                                output.raw_stop_reason = Some(stop_reason.to_string());
                                let (mapped, err_msg) =
                                    map_stop_reason(stop_reason, delta.get("stop_details"))?;
                                output.stop_reason = mapped;
                                if err_msg.is_some() {
                                    output.error_message = err_msg;
                                }
                            }
                        }
                        if let Some(usage_val) = event.get("usage").filter(|v| v.is_object()) {
                            if let Some(u) = usage_val.as_object() {
                                if let Some(v) = u.get("input_tokens").and_then(Value::as_u64) {
                                    output.usage.input = v;
                                }
                                if let Some(v) = u.get("output_tokens").and_then(Value::as_u64) {
                                    output.usage.output = v;
                                }
                                if let Some(v) =
                                    u.get("cache_read_input_tokens").and_then(Value::as_u64)
                                {
                                    output.usage.cache_read = v;
                                }
                                if let Some(v) =
                                    u.get("cache_creation_input_tokens").and_then(Value::as_u64)
                                {
                                    output.usage.cache_write = v;
                                }
                                if let Some(v) = u
                                    .get("cache_creation")
                                    .and_then(|cc| cc.get("ephemeral_1h_input_tokens"))
                                    .and_then(Value::as_u64)
                                {
                                    output.usage.cache_write_1h = Some(v);
                                }
                                if let Some(v) = u
                                    .get("output_tokens_details")
                                    .and_then(|d| d.get("thinking_tokens"))
                                    .and_then(Value::as_u64)
                                {
                                    output.usage.reasoning = Some(v);
                                }
                            }
                            output.usage.total_tokens = output
                                .usage
                                .input
                                .saturating_add(output.usage.output)
                                .saturating_add(output.usage.cache_read)
                                .saturating_add(output.usage.cache_write);
                            calculate_cost(&usage_model, &mut output.usage);
                            if is_openrouter_model(&model) {
                                apply_openrouter_reported_cost(&mut output.usage, usage_val);
                            }
                        }
                    }
                    "message_stop" => {
                        saw_message_end = true;
                    }
                    _ => {}
                }
                Ok(())
            };

            let process_sse = |sse_ev: crate::sse::ServerSentEvent,
                               handle: &mut dyn FnMut(JsonValue) -> Result<(), String>|
             -> Result<(), String> {
                if sse_ev.event.as_deref() == Some("error") {
                    return Err(sse_ev.data);
                }
                let ev_name = sse_ev.event.as_deref().unwrap_or("");
                if !ANTHROPIC_MESSAGE_EVENTS.contains(&ev_name) {
                    return Ok(());
                }
                let parsed = parse_json_with_repair(&sse_ev.data).map_err(|err| {
                    format!(
                        "Could not parse Anthropic SSE event {ev_name}: {err}; data={}; raw={}",
                        sse_ev.data,
                        sse_ev.raw.join("\\n")
                    )
                })?;
                handle(parsed)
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
                        for sse_ev in sse.push(&bytes) {
                            process_sse(sse_ev, &mut handle_event)?;
                        }
                    }
                    Some(Err(e)) => return Err(format!("Stream read error: {e}")),
                    None => break,
                }
            }

            for sse_ev in sse.end() {
                process_sse(sse_ev, &mut handle_event)?;
            }

                    if saw_message_start && !saw_message_end {
                        return Err("Anthropic stream ended before message_stop".to_string());
                    }
                    if options.base.signal.as_ref().is_some_and(|s| s.is_aborted()) {
                        return Err("Request was aborted".to_string());
                    }
                    if output.stop_reason == StopReason::Pending {
                        return Err("Anthropic stream ended without a stop reason".to_string());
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
                            reset_assistant_output(&mut output);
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
                            reset_assistant_output(&mut output);
                            continue;
                        }
                        return Err(err_msg);
                    }
                }

                if let Some(th) = active_thread.as_ref() {
                    record_thread_reply(
                        &model,
                        th,
                        &final_params,
                        &output,
                        claude_code_tool_names,
                        compat.allow_empty_signature,
                    );
                }

                if let Some(transforms) = input_transformations {
                    if !transforms.is_empty() {
                        let mapped: Vec<JsonValue> = transforms
                            .into_iter()
                            .map(|t| {
                                let mut m = JsonObject::new();
                                if let Some(v) = t.get("type") {
                                    m.insert("type".to_string(), v.clone());
                                }
                                if let Some(v) = t.get("path") {
                                    m.insert("path".to_string(), v.clone());
                                }
                                if let Some(v) = t.get("reason") {
                                    m.insert("reason".to_string(), v.clone());
                                }
                                Value::Object(m)
                            })
                            .collect();
                        let mut details = JsonObject::new();
                        details.insert("transformations".to_string(), Value::Array(mapped));
                        append_diagnostic(
                            &mut output,
                            AssistantMessageDiagnostic {
                                diagnostic_type: "anthropic_input_transformations".to_string(),
                                timestamp: now_millis(),
                                error: None,
                                details: Some(details),
                            },
                        );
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

fn map_thinking_level_to_effort(model: &Model, level: ThinkingLevel) -> AnthropicEffort {
    let model_level = ModelThinkingLevel::from(level);
    if let Some(Some(mapped)) = model
        .thinking_level_map
        .as_ref()
        .and_then(|m| m.get(&model_level))
    {
        if let Some(eff) = AnthropicEffort::parse_str(mapped) {
            return eff;
        }
    }
    match level {
        ThinkingLevel::Minimal | ThinkingLevel::Low => AnthropicEffort::Low,
        ThinkingLevel::Medium => AnthropicEffort::Medium,
        ThinkingLevel::High => AnthropicEffort::High,
        ThinkingLevel::Xhigh => AnthropicEffort::Xhigh,
        ThinkingLevel::Max => AnthropicEffort::Max,
    }
}

pub fn stream_anthropic_simple(
    model: &Model,
    context: &TranscriptContext,
    options: Option<&SimpleStreamOptions>,
) -> AssistantMessageEventStream {
    stream_anthropic_simple_with_settings(model, context, None, options)
}

fn is_deepseek_anthropic(model: &Model) -> bool {
    model.provider == "deepseek"
}

fn is_deepseek_flash_model(model: &Model) -> bool {
    is_deepseek_anthropic(model) && model.id.contains("flash")
}

fn normalize_deepseek_effort(effort: Option<AnthropicEffort>) -> &'static str {
    match effort {
        Some(AnthropicEffort::Low) => "low",
        Some(AnthropicEffort::Max) => "max",
        Some(AnthropicEffort::Medium | AnthropicEffort::High | AnthropicEffort::Xhigh) | None => {
            "high"
        }
    }
}

/// Maps a `ThinkingLevel` to DeepSeek's Anthropic `output_config.effort` tier
/// (`Minimal|Low -> Low`, `Medium|High|Xhigh -> High`, `Max -> Max`).
pub fn map_deepseek_thinking_effort(level: ThinkingLevel) -> AnthropicEffort {
    match level {
        ThinkingLevel::Minimal | ThinkingLevel::Low => AnthropicEffort::Low,
        ThinkingLevel::Medium | ThinkingLevel::High | ThinkingLevel::Xhigh => AnthropicEffort::High,
        ThinkingLevel::Max => AnthropicEffort::Max,
    }
}

/// Converts `SimpleStreamOptions` into provider-specific `AnthropicOptions`.
pub fn build_simple_anthropic_options(
    model: &Model,
    context: &TranscriptContext,
    claude_code_tool_names: Option<bool>,
    options: Option<&SimpleStreamOptions>,
) -> AnthropicOptions {
    let base = build_base_options(
        model,
        context,
        options,
        options.and_then(|o| o.base.api_key.as_deref()),
    );
    let tool_choice = options.and_then(|o| o.tool_choice).map(|tc| match tc {
        ToolChoice::Auto => json!("auto"),
        ToolChoice::None => json!("none"),
    });

    if is_deepseek_anthropic(model) {
        return match options.and_then(|o| o.reasoning) {
            Some(level) => AnthropicOptions {
                base,
                tool_choice,
                thinking_enabled: Some(true),
                effort: Some(map_deepseek_thinking_effort(level)),
                claude_code_tool_names,
                ..Default::default()
            },
            None if is_deepseek_flash_model(model) => AnthropicOptions {
                base,
                tool_choice,
                thinking_enabled: Some(true),
                effort: Some(AnthropicEffort::High),
                claude_code_tool_names,
                ..Default::default()
            },
            None => AnthropicOptions {
                base,
                tool_choice,
                thinking_enabled: Some(false),
                claude_code_tool_names,
                ..Default::default()
            },
        };
    }

    let Some(reasoning) = options.and_then(|o| o.reasoning) else {
        return AnthropicOptions {
            base,
            tool_choice,
            thinking_enabled: Some(false),
            claude_code_tool_names,
            ..Default::default()
        };
    };

    let force_adaptive = model
        .anthropic_compat
        .as_ref()
        .and_then(|c| c.force_adaptive_thinking)
        == Some(true);
    if force_adaptive {
        let effort = map_thinking_level_to_effort(model, reasoning);
        return AnthropicOptions {
            base,
            tool_choice,
            thinking_enabled: Some(true),
            effort: Some(effort),
            claude_code_tool_names,
            ..Default::default()
        };
    }

    let (adj_max, adj_budget) = adjust_max_tokens_for_thinking(
        base.max_tokens,
        model.max_tokens,
        reasoning,
        options.and_then(|o| o.thinking_budgets.as_ref()),
    );
    let max_tokens = clamp_max_tokens_to_context(model, context, adj_max);
    let mut final_base = base;
    final_base.max_tokens = Some(max_tokens);
    AnthropicOptions {
        base: final_base,
        tool_choice,
        thinking_enabled: Some(true),
        thinking_budget_tokens: Some(adj_budget.min(max_tokens.saturating_sub(1024))),
        claude_code_tool_names,
        ..Default::default()
    }
}

pub fn stream_anthropic_simple_with_settings(
    model: &Model,
    context: &TranscriptContext,
    claude_code_tool_names: Option<bool>,
    options: Option<&SimpleStreamOptions>,
) -> AssistantMessageEventStream {
    let opts = build_simple_anthropic_options(model, context, claude_code_tool_names, options);
    stream_anthropic(model, context, Some(&opts))
}
