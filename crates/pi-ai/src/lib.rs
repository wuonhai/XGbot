//! Pure Rust port of Pi-Mono's `packages/ai` core library.

pub mod event_stream;
pub mod faux;
pub mod identity;
pub mod json_parse;
pub mod models;
pub mod overflow;
pub mod providers;
pub mod retry;
pub mod sanitize;
pub mod simple_options;
pub mod sse;
pub mod streaming_json;
pub mod strict_tool_limits;
pub mod transcript;
pub mod transform_messages;
pub mod types;
pub mod validation;

pub use event_stream::{
    create_assistant_message_event_stream, AssistantMessageEventStream, EventStream,
};
pub use faux::{
    faux_assistant_message, faux_assistant_text, faux_text, faux_thinking, faux_tool_call,
    register_faux_provider, FauxAssistantMessageOptions, FauxDeferredConfig, FauxModelDefinition,
    FauxProviderRegistration, FauxProviderState, FauxResponseStep, FauxTokenSize,
    RegisterFauxProviderOptions,
};
pub use identity::{
    format_user_agent, get_attribution_headers, get_identity_headers,
    get_open_code_session_headers, merge_client_identity, pi_attribution, PI_AI_VERSION,
};
pub use json_parse::{
    parse_json_with_repair, parse_streaming_json, parse_tool_call_arguments, repair_json,
    JsonChange, JsonPath, JsonPathSegment, ParsedToolCallArguments, ReplaceResult,
    StreamingJsonParser, ToolCallArgumentsStream,
};
pub use models::{
    build_openrouter_cost, calculate_cost, clamp_thinking_level, deepseek_anthropic_model,
    find_env_keys, get_ai_gateway_cost, get_builtin_models, get_env_api_key, get_model,
    get_providers, get_supported_thinking_levels, models_are_equal, AiGatewayPricing,
    AiGatewayTier, OpenRouterPricing, OpenRouterPricingOverride, ANTHROPIC_API_KEY_ENV,
    ANTHROPIC_AUTH_TOKEN_ENV, ANTHROPIC_OAUTH_TOKEN_ENV, DEEPSEEK_ANTHROPIC_BASE_URL,
    DEEPSEEK_ANTHROPIC_CONTEXT_WINDOW, DEEPSEEK_ANTHROPIC_DEFAULT_MODEL,
    DEEPSEEK_ANTHROPIC_MAX_TOKENS,
};
pub use overflow::{
    calculate_context_tokens, estimate_context_tokens, estimate_message_tokens,
    estimate_messages_tokens, estimate_text_and_image_content_tokens, estimate_text_tokens,
    get_overflow_patterns, is_context_overflow, is_recoverable_length, ContextUsageEstimate,
};
pub use providers::{
    complete, complete_simple, get_api_provider, get_api_providers, register_api_provider,
    register_built_in_api_providers, reset_api_providers, stream, stream_simple,
    unregister_api_providers, ApiProvider,
};
pub use retry::{
    build_provider_http_client, compute_transport_retry_delay_ms, deepseek_retry_delay_ms,
    deepseek_retry_policy, format_provider_error, is_empty_stop_response,
    is_retryable_assistant_error, is_retryable_mid_stream_error, is_retryable_provider_error,
    normalize_provider_error, parse_retry_after_ms, resolve_sse_idle_timeout_ms,
    retry_assistant_call, retry_delay_ms, retry_delay_ms_with_jitter, retry_provider_request,
    truncate_error_text, with_cause_detail, NormalizedProviderError, ProviderRetryError,
    ProviderRetryOptions, RawSdkError, RetryCallbacks, RetryPolicy, DEEPSEEK_RETRY_BASE_DELAY_MS,
    DEEPSEEK_RETRY_JITTER_RATIO, DEEPSEEK_RETRY_MAX_DELAY_MS, DEFAULT_EMPTY_RESPONSE_MAX_RETRIES,
    DEFAULT_HTTP_CONNECT_TIMEOUT_SECS, DEFAULT_HTTP_POOL_IDLE_TIMEOUT_SECS,
    DEFAULT_HTTP_TCP_KEEPALIVE_SECS, DEFAULT_MAX_AGENT_RETRY_DELAY_MS, DEFAULT_MAX_RETRY_DELAY_MS,
    DEFAULT_SSE_IDLE_TIMEOUT_MS, MAX_PROVIDER_ERROR_BODY_CHARS,
};
pub use sanitize::{sanitize_surrogates, sanitize_utf16_surrogates};
pub use simple_options::{
    adjust_max_tokens_for_thinking, build_base_options, clamp_max_tokens_to_context,
    clamp_reasoning, clamp_thinking_budget_to_answer_room, resolve_sampling_params,
    thinking_budget_for_level, DEFAULT_HIGH_BUDGET, DEFAULT_LOW_BUDGET, DEFAULT_MEDIUM_BUDGET,
    DEFAULT_MINIMAL_BUDGET, MIN_ANSWER_TOKENS,
};
pub use sse::{ServerSentEvent, SseDecoder};
pub use strict_tool_limits::{
    cleanup_session_resources, has_exceeded_strict_tool_limits, is_strict_tool_limit_error_message,
    mark_strict_tool_limits_exceeded,
};
pub use transcript::{
    collapse_system_messages, content_text_system, create_initial_system_message,
    declarations_equal, get_current_system_message, get_current_system_prompt, get_current_tools,
    get_declared_tools, get_initial_system_message, get_system_message_text,
    get_tool_state_changes, has_non_additive_tool_changes, has_tool_redefinitions,
    normalize_context, render_system_message_update, resolve_transcript, resolve_transcript_tools,
    to_tool_declaration, without_initial_system_message, ToolStateChanges, TranscriptToolSupport,
    TranscriptTools,
};
pub use transform_messages::{
    normalize_anthropic_tool_call_id, normalize_openai_tool_call_id, short_hash,
    split_error_tool_result_images, transform_messages, SplitErrorToolResult, ToolCallIdNormalizer,
};
pub use types::*;
pub use validation::{validate_tool_arguments, validate_tool_call};
