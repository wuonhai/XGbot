//! Comprehensive TDD test suite for OpenAI-Compatible (including DeepSeek) Chat Completions
//! provider, ported from `pi-mono/packages/ai/test/openai-completions-*.test.ts`.

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::Router;
use futures_util::StreamExt;
use indexmap::IndexMap;
use serde_json::{json, Value};

use pi_ai::providers::openai_completions::reasoning::{
    decode_legacy_tool_call_reasoning_detail, decode_thinking_signature, encode_thinking_signature,
    CompletionsThinkingSignature,
};
use pi_ai::providers::openai_completions::{
    build_headers, build_params, clamp_openai_prompt_cache_key, convert_messages, detect_compat,
    get_compat, map_stop_reason, parse_chunk_usage, stream_openai_completions,
    stream_openai_completions_simple, OpenAICompletionsOptions,
};
use pi_ai::{
    get_model, is_retryable_assistant_error, normalize_context, stream, stream_simple,
    AbortController, AssistantMessage, AssistantMessageEvent, CacheRetention,
    ConstrainedSamplingConfig, ContentBlock, Context, GrammarVariants, ImageContent, Message,
    Model, ModelCost, ModelInputModality, ModelThinkingLevel, OpenAICompletionsCompat,
    SimpleStreamOptions, StopReason, StreamOptions, StrictMode, TextContent, ThinkingBudgets,
    ThinkingContent, ThinkingLevel, Tool, ToolCall, ToolChoice, ToolConstrainedSampling,
    ToolResultMessage, TranscriptContext, Usage, UserContent, UserContentBlock, UserMessage,
};

// ---------------------------------------------------------------------------
// Local Axum Mock HTTP Server Harness
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct MockResponse {
    status: StatusCode,
    headers: Vec<(String, String)>,
    body: String,
    delay_ms: Option<u64>,
}

impl MockResponse {
    fn sse_chunks(chunks: &[Value]) -> Self {
        let mut body = String::new();
        for chunk in chunks {
            body.push_str("data: ");
            body.push_str(&chunk.to_string());
            body.push_str("\n\n");
        }
        body.push_str("data: [DONE]\n\n");
        Self {
            status: StatusCode::OK,
            headers: vec![("content-type".to_string(), "text/event-stream".to_string())],
            body,
            delay_ms: None,
        }
    }

    fn error(status: StatusCode, headers: Vec<(&str, &str)>, body: impl Into<String>) -> Self {
        Self {
            status,
            headers: headers
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            body: body.into(),
            delay_ms: None,
        }
    }
}

#[derive(Clone, Debug)]
struct CapturedRequest {
    headers: HashMap<String, String>,
    body: Value,
}

#[derive(Clone, Default)]
struct MockServerState {
    responses: Arc<Mutex<VecDeque<MockResponse>>>,
    captured: Arc<Mutex<Vec<CapturedRequest>>>,
}

async fn mock_chat_completions_handler(
    State(state): State<MockServerState>,
    headers: HeaderMap,
    body_text: String,
) -> Response {
    let mut header_map = HashMap::new();
    for (k, v) in &headers {
        if let Ok(s) = v.to_str() {
            header_map.insert(k.as_str().to_lowercase(), s.to_string());
        }
    }
    let parsed_body: Value = serde_json::from_str(&body_text).unwrap_or(Value::Null);
    state.captured.lock().unwrap().push(CapturedRequest {
        headers: header_map,
        body: parsed_body,
    });

    let next = state
        .responses
        .lock()
        .unwrap()
        .pop_front()
        .unwrap_or_else(|| {
            MockResponse::sse_chunks(&[json!({
                "id": "chatcmpl-default",
                "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }]
            })])
        });

    if let Some(delay) = next.delay_ms {
        tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
    }

    let mut resp = (next.status, next.body).into_response();
    for (k, v) in next.headers {
        if let (Ok(name), Ok(val)) = (
            axum::http::header::HeaderName::from_bytes(k.as_bytes()),
            axum::http::header::HeaderValue::from_str(&v),
        ) {
            resp.headers_mut().insert(name, val);
        }
    }
    resp
}

async fn start_mock_server(responses: Vec<MockResponse>) -> (String, MockServerState) {
    let state = MockServerState {
        responses: Arc::new(Mutex::new(responses.into_iter().collect())),
        captured: Arc::new(Mutex::new(Vec::new())),
    };
    let app = Router::new()
        .route("/v1/chat/completions", post(mock_chat_completions_handler))
        .route("/chat/completions", post(mock_chat_completions_handler))
        .with_state(state.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock server");
    let addr: SocketAddr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}/v1"), state)
}

fn openai_model_at(base_url: String) -> Model {
    let mut m = get_model("openai", "gpt-4o-mini").expect("gpt-4o-mini");
    m.base_url = base_url;
    m
}

fn deepseek_reasoner_at(base_url: String) -> Model {
    let mut m = get_model("deepseek", "deepseek-reasoner").expect("deepseek-reasoner");
    m.base_url = base_url;
    m
}

fn simple_user_context(text: &str) -> TranscriptContext {
    normalize_context(&Context {
        system_prompt: None,
        messages: vec![Message::User(UserMessage::text(text, 1))],
        tools: None,
    })
}

fn read_tool() -> Tool {
    Tool::new(
        "read",
        "Read a file",
        json!({
            "type": "object",
            "properties": { "path": { "type": "string" } },
            "required": ["path"]
        }),
    )
}

fn chunk_delta(delta: Value, finish_reason: Option<&str>) -> Value {
    json!({
        "id": "chatcmpl-test",
        "model": "google/gemini-test",
        "choices": [{ "index": 0, "delta": delta, "finish_reason": finish_reason }]
    })
}

// ===========================================================================
// 1. Compat Resolution & DeepSeek Rules
// ===========================================================================

#[test]
fn detect_compat_distinguishes_openai_deepseek_and_generic_hosts() {
    let openai = get_model("openai", "gpt-4o-mini").unwrap();
    let openai_compat = detect_compat(&openai);
    assert!(openai_compat.supports_store);
    assert!(openai_compat.supports_developer_role);
    assert!(openai_compat.supports_reasoning_effort);
    assert!(openai_compat.supports_usage_in_streaming);
    assert!(openai_compat.supports_finish_reason);
    assert_eq!(openai_compat.max_tokens_field, "max_completion_tokens");
    assert_eq!(openai_compat.thinking_format, "openai");
    assert!(!openai_compat.requires_reasoning_content_on_assistant_messages);

    let deepseek = Model {
        id: "deepseek-reasoner".to_string(),
        name: "DeepSeek Custom".to_string(),
        api: "openai-completions".to_string(),
        provider: "custom".to_string(),
        base_url: "https://api.deepseek.com".to_string(),
        reasoning: true,
        input: vec![ModelInputModality::Text],
        context_window: 128_000,
        max_tokens: 64_000,
        ..Default::default()
    };
    let ds_compat = detect_compat(&deepseek);
    assert!(!ds_compat.supports_store);
    assert!(!ds_compat.supports_developer_role);
    assert!(ds_compat.supports_reasoning_effort);
    assert!(ds_compat.supports_usage_in_streaming);
    assert_eq!(ds_compat.max_tokens_field, "max_tokens");
    assert_eq!(ds_compat.thinking_format, "deepseek");
    assert!(ds_compat.requires_reasoning_content_on_assistant_messages);

    let generic = Model {
        id: "my-local-model".to_string(),
        name: "Local".to_string(),
        api: "openai-completions".to_string(),
        provider: "local".to_string(),
        base_url: "http://localhost:8000/v1".to_string(),
        reasoning: true,
        input: vec![ModelInputModality::Text],
        context_window: 32_000,
        max_tokens: 4096,
        ..Default::default()
    };
    let generic_compat = detect_compat(&generic);
    assert!(generic_compat.supports_store);
    assert!(!generic_compat.supports_developer_role);
    assert_eq!(generic_compat.max_tokens_field, "max_completion_tokens");
    assert!(!generic_compat.supports_strict_mode);
}

#[test]
fn deepseek_payload_uses_max_tokens_system_role_thinking_toggle_and_reasoning_content_replay() {
    let model = get_model("deepseek", "deepseek-reasoner").unwrap();
    let compat = get_compat(&model);

    let assistant_without_reasoning = AssistantMessage {
        content: vec![ContentBlock::text("Earlier reply")],
        api: model.api.clone(),
        provider: model.provider.clone(),
        model: model.id.clone(),
        response_model: None,
        response_id: None,
        provider_thinking_level: None,
        thinking_level: None,
        diagnostics: None,
        usage: Usage::default(),
        stop_reason: StopReason::Stop,
        deferred: None,
        error_message: None,
        raw_stop_reason: None,
        end_turn: None,
        timestamp: 2,
        duration_ms: None,
    };

    let ctx = normalize_context(&Context {
        system_prompt: Some("You are helpful.".to_string()),
        messages: vec![
            Message::User(UserMessage::text("Hi", 1)),
            Message::Assistant(assistant_without_reasoning),
            Message::User(UserMessage::text("Next", 3)),
        ],
        tools: None,
    });

    // Reasoning enabled
    let opts_on = OpenAICompletionsOptions {
        base: StreamOptions {
            max_tokens: Some(2048),
            ..Default::default()
        },
        reasoning_effort: Some(ThinkingLevel::High),
        ..Default::default()
    };
    let params_on = build_params(&model, &ctx, Some(&opts_on), &compat).unwrap();
    assert_eq!(params_on["max_tokens"], json!(2048));
    assert!(params_on.get("max_completion_tokens").is_none());
    assert!(params_on.get("store").is_none());
    assert_eq!(params_on["stream_options"]["include_usage"], json!(true));
    assert_eq!(params_on["messages"][0]["role"], json!("system"));
    assert_eq!(params_on["messages"][2]["reasoning_content"], json!(""));
    assert_eq!(params_on["thinking"], json!({ "type": "enabled" }));
    assert_eq!(params_on["reasoning_effort"], json!("high"));

    // Reasoning off -> thinking disabled
    let opts_off = OpenAICompletionsOptions {
        base: StreamOptions {
            max_tokens: Some(1024),
            ..Default::default()
        },
        reasoning_effort: None,
        ..Default::default()
    };
    let params_off = build_params(&model, &ctx, Some(&opts_off), &compat).unwrap();
    assert_eq!(params_off["thinking"], json!({ "type": "disabled" }));
    assert!(params_off.get("reasoning_effort").is_none());
}

#[test]
fn openai_reasoning_model_uses_developer_role_while_non_openai_uses_system() {
    let o3 = get_model("openai", "o3-mini").unwrap();
    let ctx = normalize_context(&Context {
        system_prompt: Some("Be precise.".to_string()),
        messages: vec![Message::User(UserMessage::text("Hi", 1))],
        tools: None,
    });
    let o3_msgs = convert_messages(&o3, &ctx, &get_compat(&o3)).unwrap();
    assert_eq!(o3_msgs[0]["role"], json!("developer"));

    let mut proxy_o3 = o3.clone();
    proxy_o3.provider = "custom".to_string();
    proxy_o3.base_url = "https://proxy.example.com/v1".to_string();
    proxy_o3.compat = None;
    let proxy_msgs = convert_messages(&proxy_o3, &ctx, &get_compat(&proxy_o3)).unwrap();
    assert_eq!(proxy_msgs[0]["role"], json!("system"));
}

// ===========================================================================
// 2. Reasoning Signature Codec (openai-completions-reasoning.test.ts)
// ===========================================================================

#[test]
fn thinking_signature_round_trips_and_rejects_invalid_formats() {
    let encrypted = json!({
        "type": "reasoning.encrypted",
        "id": "call_1",
        "data": "encrypted"
    });

    let cases = vec![
        CompletionsThinkingSignature::Field("reasoning_content".to_string()),
        CompletionsThinkingSignature::Details(vec![encrypted.clone()]),
        CompletionsThinkingSignature::Opaque {
            field: Some("reasoning_text".to_string()),
            opaque: "opaque-1".to_string(),
        },
        CompletionsThinkingSignature::Opaque {
            field: None,
            opaque: "opaque-1".to_string(),
        },
    ];
    for sig in cases {
        let encoded = encode_thinking_signature(&sig);
        assert_eq!(decode_thinking_signature(Some(&encoded)), Some(sig));
    }

    assert_eq!(
        decode_thinking_signature(Some("reasoning")),
        Some(CompletionsThinkingSignature::Field("reasoning".to_string()))
    );

    let invalid = [
        None,
        Some(""),
        Some("anthropic-signature"),
        Some("[]"),
        Some("[not json"),
        Some(r#"[{"type":"unknown"}]"#),
        Some(r#"{"reasoning_opaque":""}"#),
        Some(r#"{"field":"content","reasoning_opaque":"o"}"#),
        Some("{not json"),
    ];
    for raw in invalid {
        assert_eq!(decode_thinking_signature(raw), None, "expected None for {raw:?}");
    }

    assert_eq!(
        decode_legacy_tool_call_reasoning_detail(Some(&encrypted.to_string())),
        Some(encrypted.clone())
    );
    let empty_id = json!({ "type": "reasoning.encrypted", "id": "", "data": "encrypted" });
    assert_eq!(
        decode_legacy_tool_call_reasoning_detail(Some(&empty_id.to_string())),
        None
    );
    assert_eq!(
        decode_legacy_tool_call_reasoning_detail(Some("google-thought-signature")),
        None
    );
}

// ===========================================================================
// 3. Payload Building: Empty Tools, Assistant Content, Thinking-as-Text,
//    Tool Choice, Thinking Token Budget, Prompt Cache, Cache Control, Images
// ===========================================================================

#[test]
fn empty_tools_omitted_by_default_and_sent_only_when_compat_requires_with_history() {
    let model = get_model("openai", "gpt-4o-mini").unwrap();
    let compat = get_compat(&model);

    let ctx_empty = normalize_context(&Context {
        system_prompt: None,
        messages: vec![Message::User(UserMessage::text("hi", 1))],
        tools: Some(vec![]),
    });
    let p_empty = build_params(&model, &ctx_empty, None, &compat).unwrap();
    assert!(p_empty.get("tools").is_none());

    let tool_history = normalize_context(&Context {
        system_prompt: None,
        messages: vec![
            Message::User(UserMessage::text("use tool", 1)),
            Message::Assistant(AssistantMessage {
                content: vec![ContentBlock::tool_call("t1", "noop", serde_json::Map::new())],
                api: model.api.clone(),
                provider: model.provider.clone(),
                model: model.id.clone(),
                response_model: None,
                response_id: None,
                provider_thinking_level: None,
                thinking_level: None,
                diagnostics: None,
                usage: Usage::default(),
                stop_reason: StopReason::ToolUse,
                deferred: None,
                error_message: None,
                raw_stop_reason: None,
                end_turn: None,
                timestamp: 2,
                duration_ms: None,
            }),
            Message::ToolResult(ToolResultMessage {
                tool_call_id: "t1".to_string(),
                tool_name: "noop".to_string(),
                content: vec![UserContentBlock::text("done")],
                details: None,
                usage: None,
                is_error: false,
                timestamp: 3,
                duration_ms: None,
            }),
        ],
        tools: Some(vec![]),
    });

    let p_default = build_params(&model, &tool_history, None, &compat).unwrap();
    assert!(p_default.get("tools").is_none());

    let mut compat_req = compat.clone();
    compat_req.requires_tools_with_tool_history = true;
    let p_req = build_params(&model, &tool_history, None, &compat_req).unwrap();
    assert_eq!(p_req["tools"], json!([]));
}

#[test]
fn non_null_assistant_content_and_assistant_after_tool_result_and_tool_result_name() {
    let model = get_model("openai", "gpt-4o-mini").unwrap();
    let ctx = normalize_context(&Context {
        system_prompt: None,
        messages: vec![
            Message::User(UserMessage::text("Run", 1)),
            Message::Assistant(AssistantMessage {
                content: vec![ContentBlock::tool_call(
                    "tool-1",
                    "bash",
                    json!({ "command": "true" }).as_object().unwrap().clone(),
                )],
                api: model.api.clone(),
                provider: model.provider.clone(),
                model: model.id.clone(),
                response_model: None,
                response_id: None,
                provider_thinking_level: None,
                thinking_level: None,
                diagnostics: None,
                usage: Usage::default(),
                stop_reason: StopReason::ToolUse,
                deferred: None,
                error_message: None,
                raw_stop_reason: None,
                end_turn: None,
                timestamp: 2,
                duration_ms: None,
            }),
            Message::ToolResult(ToolResultMessage {
                tool_call_id: "tool-1".to_string(),
                tool_name: "bash".to_string(),
                content: vec![UserContentBlock::text("ok")],
                details: None,
                usage: None,
                is_error: false,
                timestamp: 3,
                duration_ms: None,
            }),
            Message::User(UserMessage::text("Thanks", 4)),
        ],
        tools: None,
    });

    // Default: null content on tool-call-only assistant
    let base_compat = get_compat(&model);
    let msgs_default = convert_messages(&model, &ctx, &base_compat).unwrap();
    assert_eq!(msgs_default[1]["content"], Value::Null);
    assert!(msgs_default[2].get("name").is_none());

    // requires_non_null_assistant_content: "" without synthetic assistant
    let mut non_null_compat = base_compat.clone();
    non_null_compat.requires_non_null_assistant_content = true;
    non_null_compat.requires_tool_result_name = true;
    let msgs_non_null = convert_messages(&model, &ctx, &non_null_compat).unwrap();
    let roles: Vec<&str> = msgs_non_null
        .iter()
        .map(|m| m["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, vec!["user", "assistant", "tool", "user"]);
    assert_eq!(msgs_non_null[1]["content"], json!(""));
    assert_eq!(msgs_non_null[2]["name"], json!("bash"));

    // requires_assistant_after_tool_result: "" AND synthetic assistant bridge
    let mut bridge_compat = base_compat.clone();
    bridge_compat.requires_assistant_after_tool_result = true;
    let msgs_bridge = convert_messages(&model, &ctx, &bridge_compat).unwrap();
    let bridge_roles: Vec<&str> = msgs_bridge
        .iter()
        .map(|m| m["role"].as_str().unwrap())
        .collect();
    assert_eq!(
        bridge_roles,
        vec!["user", "assistant", "tool", "assistant", "user"]
    );
    assert_eq!(msgs_bridge[1]["content"], json!(""));
    assert_eq!(
        msgs_bridge[3]["content"],
        json!("I have processed the tool results.")
    );
}

#[test]
fn requires_thinking_as_text_serializes_thinking_and_text_as_text_parts() {
    let model = get_model("deepseek", "deepseek-reasoner").unwrap();
    let mut compat = get_compat(&model);
    compat.requires_thinking_as_text = true;

    let ctx = normalize_context(&Context {
        system_prompt: None,
        messages: vec![
            Message::User(UserMessage::text("Solve", 1)),
            Message::Assistant(AssistantMessage {
                content: vec![
                    ContentBlock::Thinking(ThinkingContent {
                        thinking: "Step 1".to_string(),
                        thinking_signature: Some("reasoning_content".to_string()),
                        redacted: None,
                    }),
                    ContentBlock::text("Final answer"),
                ],
                api: model.api.clone(),
                provider: model.provider.clone(),
                model: model.id.clone(),
                response_model: None,
                response_id: None,
                provider_thinking_level: None,
                thinking_level: None,
                diagnostics: None,
                usage: Usage::default(),
                stop_reason: StopReason::Stop,
                deferred: None,
                error_message: None,
                raw_stop_reason: None,
                end_turn: None,
                timestamp: 2,
                duration_ms: None,
            }),
        ],
        tools: None,
    });

    let msgs = convert_messages(&model, &ctx, &compat).unwrap();
    assert_eq!(
        msgs[1]["content"],
        json!([
            { "type": "text", "text": "Step 1" },
            { "type": "text", "text": "Final answer" }
        ])
    );
}

#[test]
fn thinking_token_budget_fields_clamping_and_chat_template_var() {
    let mut vllm = Model {
        id: "zai-org/glm-5.2".to_string(),
        name: "GLM 5.2".to_string(),
        api: "openai-completions".to_string(),
        provider: "local-vllm".to_string(),
        base_url: "http://localhost:8000/v1".to_string(),
        reasoning: true,
        input: vec![ModelInputModality::Text],
        context_window: 262_144,
        max_tokens: 16_384,
        compat: Some(OpenAICompletionsCompat {
            thinking_format: Some("zai".to_string()),
            supports_thinking_token_budget: Some(true),
            ..Default::default()
        }),
        ..Default::default()
    };

    let ctx = simple_user_context("Hi");
    let opts = OpenAICompletionsOptions {
        reasoning_effort: Some(ThinkingLevel::Medium),
        thinking_budgets: Some(ThinkingBudgets {
            medium: Some(4096),
            ..Default::default()
        }),
        ..Default::default()
    };
    let p = build_params(&vllm, &ctx, Some(&opts), &get_compat(&vllm)).unwrap();
    assert_eq!(p["thinking_token_budget"], json!(4096));
    assert_eq!(
        p["thinking"],
        json!({ "type": "enabled", "clear_thinking": false })
    );

    // Clamps to answer room (16384 - 1024 = 15360) for default high budget (16384)
    let opts_high = OpenAICompletionsOptions {
        reasoning_effort: Some(ThinkingLevel::High),
        ..Default::default()
    };
    let p_high = build_params(&vllm, &ctx, Some(&opts_high), &get_compat(&vllm)).unwrap();
    assert_eq!(p_high["thinking_token_budget"], json!(16_384 - 1024));

    // Caller max_tokens lower than model cap clamps budget further (4096 - 1024 = 3072)
    let opts_capped = OpenAICompletionsOptions {
        base: StreamOptions {
            max_tokens: Some(4096),
            ..Default::default()
        },
        reasoning_effort: Some(ThinkingLevel::High),
        thinking_budgets: Some(ThinkingBudgets {
            high: Some(8192),
            ..Default::default()
        }),
        ..Default::default()
    };
    let p_capped = build_params(&vllm, &ctx, Some(&opts_capped), &get_compat(&vllm)).unwrap();
    assert_eq!(p_capped["thinking_token_budget"], json!(4096 - 1024));

    // Custom thinking_token_budget_field wins over boolean alias
    vllm.compat.as_mut().unwrap().thinking_token_budget_field =
        Some("thinking_budget".to_string());
    let p_custom = build_params(&vllm, &ctx, Some(&opts), &get_compat(&vllm)).unwrap();
    assert_eq!(p_custom["thinking_budget"], json!(4096));
    assert!(p_custom.get("thinking_token_budget").is_none());

    // chat-template with $var: "thinking.enabled" and $var: "thinking.budget"
    let mut kwargs = serde_json::Map::new();
    kwargs.insert(
        "enable_thinking".to_string(),
        json!({ "$var": "thinking.enabled" }),
    );
    kwargs.insert(
        "thinking_budget".to_string(),
        json!({ "$var": "thinking.budget" }),
    );
    vllm.compat = Some(OpenAICompletionsCompat {
        thinking_format: Some("chat-template".to_string()),
        chat_template_kwargs: Some(kwargs),
        ..Default::default()
    });
    let p_tmpl_on = build_params(&vllm, &ctx, Some(&opts_high), &get_compat(&vllm)).unwrap();
    assert_eq!(
        p_tmpl_on["chat_template_kwargs"],
        json!({ "enable_thinking": true, "thinking_budget": 16_384 - 1024 })
    );
    let p_tmpl_off = build_params(&vllm, &ctx, None, &get_compat(&vllm)).unwrap();
    assert_eq!(
        p_tmpl_off["chat_template_kwargs"],
        json!({ "enable_thinking": false })
    );
}

#[test]
fn prompt_cache_key_retention_session_affinity_and_anthropic_cache_control_format() {
    // 64 Unicode char clamp
    let emoji_key = "𐐀".repeat(67);
    assert_eq!(
        clamp_openai_prompt_cache_key(Some(&emoji_key)),
        Some("𐐀".repeat(64))
    );

    let openai = get_model("openai", "gpt-4o-mini").unwrap();
    let ctx = normalize_context(&Context {
        system_prompt: Some("System prompt".to_string()),
        messages: vec![Message::User(UserMessage::text("Hello", 1))],
        tools: Some(vec![read_tool()]),
    });

    // Direct OpenAI short retention -> prompt_cache_key, no retention
    let opts_short = OpenAICompletionsOptions {
        base: StreamOptions {
            session_id: Some("session-123".to_string()),
            ..Default::default()
        },
        ..Default::default()
    };
    let p_short = build_params(&openai, &ctx, Some(&opts_short), &get_compat(&openai)).unwrap();
    assert_eq!(p_short["prompt_cache_key"], json!("session-123"));
    assert!(p_short.get("prompt_cache_retention").is_none());

    // Long retention -> prompt_cache_retention = "24h"
    let opts_long = OpenAICompletionsOptions {
        base: StreamOptions {
            session_id: Some("session-456".to_string()),
            cache_retention: Some(CacheRetention::Long),
            ..Default::default()
        },
        ..Default::default()
    };
    let p_long = build_params(&openai, &ctx, Some(&opts_long), &get_compat(&openai)).unwrap();
    assert_eq!(p_long["prompt_cache_key"], json!("session-456"));
    assert_eq!(p_long["prompt_cache_retention"], json!("24h"));

    // cacheRetention: none -> omits both
    let opts_none = OpenAICompletionsOptions {
        base: StreamOptions {
            session_id: Some("session-789".to_string()),
            cache_retention: Some(CacheRetention::None),
            ..Default::default()
        },
        ..Default::default()
    };
    let p_none = build_params(&openai, &ctx, Some(&opts_none), &get_compat(&openai)).unwrap();
    assert!(p_none.get("prompt_cache_key").is_none());
    assert!(p_none.get("prompt_cache_retention").is_none());

    // Session affinity headers (openai vs openai-nosession vs openrouter)
    let mut aff_model = openai.clone();
    aff_model.compat = Some(OpenAICompletionsCompat {
        send_session_affinity_headers: Some(true),
        session_affinity_format: Some("openai".to_string()),
        ..Default::default()
    });
    let hdrs_openai = build_headers(
        &aff_model,
        &ctx,
        "test-key",
        Some(&opts_short),
        &get_compat(&aff_model),
        Some("session-123"),
    );
    assert_eq!(
        hdrs_openai.get("session_id").and_then(|v| v.as_deref()),
        Some("session-123")
    );
    assert_eq!(
        hdrs_openai
            .get("x-client-request-id")
            .and_then(|v| v.as_deref()),
        Some("session-123")
    );
    assert_eq!(
        hdrs_openai
            .get("x-session-affinity")
            .and_then(|v| v.as_deref()),
        Some("session-123")
    );

    aff_model.compat.as_mut().unwrap().session_affinity_format =
        Some("openai-nosession".to_string());
    let hdrs_nosess = build_headers(
        &aff_model,
        &ctx,
        "test-key",
        Some(&opts_short),
        &get_compat(&aff_model),
        Some("session-123"),
    );
    assert!(hdrs_nosess.get("session_id").is_none());
    assert_eq!(
        hdrs_nosess
            .get("x-session-affinity")
            .and_then(|v| v.as_deref()),
        Some("session-123")
    );

    // cacheControlFormat: "anthropic" adds ephemeral markers to system, last tool, last message
    let mut or_anthropic = Model {
        id: "anthropic/claude-sonnet-4".to_string(),
        name: "Claude via OpenRouter".to_string(),
        api: "openai-completions".to_string(),
        provider: "openrouter".to_string(),
        base_url: "https://openrouter.ai/api/v1".to_string(),
        reasoning: false,
        input: vec![ModelInputModality::Text],
        context_window: 200_000,
        max_tokens: 8192,
        ..Default::default()
    };
    let or_compat = get_compat(&or_anthropic);
    assert_eq!(or_compat.cache_control_format.as_deref(), Some("anthropic"));
    let p_cc = build_params(&or_anthropic, &ctx, None, &or_compat).unwrap();
    assert_eq!(
        p_cc["messages"][0]["content"][0]["cache_control"],
        json!({ "type": "ephemeral" })
    );
    assert_eq!(
        p_cc["tools"][0]["cache_control"],
        json!({ "type": "ephemeral" })
    );
    assert_eq!(
        p_cc["messages"][1]["content"][0]["cache_control"],
        json!({ "type": "ephemeral" })
    );

    // Omitted when cacheRetention is none
    or_anthropic.compat = Some(OpenAICompletionsCompat {
        cache_control_format: Some("anthropic".to_string()),
        ..Default::default()
    });
    let p_cc_none = build_params(&or_anthropic, &ctx, Some(&opts_none), &get_compat(&or_anthropic)).unwrap();
    assert!(p_cc_none["messages"][0]["content"].is_string());
    assert!(p_cc_none["tools"][0].get("cache_control").is_none());
}

#[test]
fn strict_tool_schema_and_tool_choice_and_vllm_priority_and_sampling_params() {
    let mut model = get_model("openai", "gpt-4o-mini").unwrap();
    model.compat = Some(OpenAICompletionsCompat {
        supports_strict_mode: Some(true),
        vllm_priority: Some(2.0),
        ..Default::default()
    });
    let mut sampling = serde_json::Map::new();
    sampling.insert("top_p".to_string(), json!(0.85));

    let strict_tool = Tool {
        name: "lookup".to_string(),
        description: "Lookup".to_string(),
        parameters: json!({
            "type": "object",
            "properties": {
                "query": { "type": "string" },
                "limit": { "type": "integer" }
            },
            "required": ["query"]
        }),
        constrained_sampling: Some(ToolConstrainedSampling::Config(
            ConstrainedSamplingConfig::JsonSchema {
                strict: StrictMode::Prefer,
            },
        )),
    };
    let ordinary_tool = read_tool();

    let ctx = normalize_context(&Context {
        system_prompt: None,
        messages: vec![Message::User(UserMessage::text("Find it", 1))],
        tools: Some(vec![strict_tool, ordinary_tool]),
    });

    let opts = OpenAICompletionsOptions {
        base: StreamOptions {
            temperature: Some(0.3),
            sampling_params: Some(sampling),
            ..Default::default()
        },
        tool_choice: Some(json!("auto")),
        ..Default::default()
    };

    let params = build_params(&model, &ctx, Some(&opts), &get_compat(&model)).unwrap();
    assert_eq!(params["tool_choice"], json!("auto"));
    assert_eq!(params["priority"], json!(2.0));
    assert_eq!(params["temperature"], json!(0.3));
    assert_eq!(params["top_p"], json!(0.85));

    assert_eq!(params["tools"][0]["function"]["strict"], json!(true));
    assert_eq!(
        params["tools"][0]["function"]["parameters"]["additionalProperties"],
        json!(false)
    );
    assert_eq!(
        params["tools"][0]["function"]["parameters"]["required"],
        json!(["query", "limit"])
    );
    assert_eq!(
        params["tools"][0]["function"]["parameters"]["properties"]["limit"],
        json!({ "anyOf": [{ "type": "integer" }, { "type": "null" }] })
    );
    assert_eq!(params["tools"][1]["function"]["strict"], json!(false));

    // When supports_strict_mode is false, strict field is omitted and require errors
    model.compat.as_mut().unwrap().supports_strict_mode = Some(false);
    let params_no_strict = build_params(&model, &ctx, Some(&opts), &get_compat(&model)).unwrap();
    assert!(params_no_strict["tools"][0]["function"].get("strict").is_none());
    assert!(params_no_strict["tools"][1]["function"].get("strict").is_none());

    let req_tool = Tool {
        name: "must_strict".to_string(),
        description: "Must be strict".to_string(),
        parameters: json!({ "type": "object", "properties": { "a": { "type": "string" } }, "required": ["a"] }),
        constrained_sampling: Some(ToolConstrainedSampling::Config(
            ConstrainedSamplingConfig::JsonSchema {
                strict: StrictMode::Require,
            },
        )),
    };
    let req_ctx = normalize_context(&Context {
        system_prompt: None,
        messages: vec![Message::User(UserMessage::text("x", 1))],
        tools: Some(vec![req_tool]),
    });
    let err = build_params(&model, &req_ctx, None, &get_compat(&model)).unwrap_err();
    assert!(err.contains("requires JSON-schema constrained sampling"));
}

#[test]
fn tool_result_images_batched_after_consecutive_tool_results_and_empty_user_text_omitted() {
    let model = get_model("openai", "gpt-4o-mini").unwrap();
    let ctx = normalize_context(&Context {
        system_prompt: None,
        messages: vec![
            Message::User(UserMessage {
                content: UserContent::Blocks(vec![
                    UserContentBlock::Text(TextContent::new("")),
                    UserContentBlock::Image(ImageContent::new("AAAA", "image/png")),
                ]),
                timestamp: 1,
            }),
            Message::Assistant(AssistantMessage {
                content: vec![
                    ContentBlock::tool_call("c1", "screenshot", serde_json::Map::new()),
                    ContentBlock::tool_call("c2", "noop", serde_json::Map::new()),
                ],
                api: model.api.clone(),
                provider: model.provider.clone(),
                model: model.id.clone(),
                response_model: None,
                response_id: None,
                provider_thinking_level: None,
                thinking_level: None,
                diagnostics: None,
                usage: Usage::default(),
                stop_reason: StopReason::ToolUse,
                deferred: None,
                error_message: None,
                raw_stop_reason: None,
                end_turn: None,
                timestamp: 2,
                duration_ms: None,
            }),
            Message::ToolResult(ToolResultMessage {
                tool_call_id: "c1".to_string(),
                tool_name: "screenshot".to_string(),
                content: vec![UserContentBlock::image("BBBB", "image/png")],
                details: None,
                usage: None,
                is_error: false,
                timestamp: 3,
                duration_ms: None,
            }),
            Message::ToolResult(ToolResultMessage {
                tool_call_id: "c2".to_string(),
                tool_name: "noop".to_string(),
                content: vec![UserContentBlock::text("   ")],
                details: None,
                usage: None,
                is_error: false,
                timestamp: 4,
                duration_ms: None,
            }),
        ],
        tools: None,
    });

    let msgs = convert_messages(&model, &ctx, &get_compat(&model)).unwrap();
    // User message omits empty text part
    assert_eq!(msgs[0]["content"].as_array().unwrap().len(), 1);
    assert_eq!(msgs[0]["content"][0]["type"], json!("image_url"));
    // Consecutive tool results
    assert_eq!(msgs[2]["role"], json!("tool"));
    assert_eq!(msgs[2]["content"], json!("(see attached image)"));
    assert_eq!(msgs[3]["role"], json!("tool"));
    assert_eq!(msgs[3]["content"], json!("(no tool output)"));
    // Trailing batched image user message
    assert_eq!(msgs[4]["role"], json!("user"));
    assert_eq!(
        msgs[4]["content"][0]["text"],
        json!("Attached image(s) from tool result:")
    );
    assert_eq!(
        msgs[4]["content"][1]["image_url"]["url"],
        json!("data:image/png;base64,BBBB")
    );
}

#[test]
fn usage_parsing_handles_deepseek_cache_hit_and_no_reasoning_double_count_and_openrouter_cost() {
    let ds = get_model("deepseek", "deepseek-reasoner").unwrap();
    let ds_usage = parse_chunk_usage(
        &json!({
            "prompt_tokens": 1000,
            "completion_tokens": 500,
            "prompt_cache_hit_tokens": 400,
            "completion_tokens_details": { "reasoning_tokens": 300 }
        }),
        &ds,
    );
    assert_eq!(ds_usage.input, 600);
    assert_eq!(ds_usage.cache_read, 400);
    assert_eq!(ds_usage.output, 500); // includes reasoning, not 800!
    assert_eq!(ds_usage.reasoning, Some(300));
    assert_eq!(ds_usage.total_tokens, 1500);
    assert!(ds_usage.cost.total > 0.0);

    // OpenRouter reported cost (non-BYOK and BYOK)
    let or_model = Model {
        id: "openai/gpt-4o".to_string(),
        name: "OR GPT-4o".to_string(),
        api: "openai-completions".to_string(),
        provider: "openrouter".to_string(),
        base_url: "https://openrouter.ai/api/v1".to_string(),
        cost: ModelCost {
            input: 2.5,
            output: 10.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let or_non_byok = parse_chunk_usage(
        &json!({
            "prompt_tokens": 100,
            "completion_tokens": 50,
            "cost": 0.0123,
            "is_byok": false
        }),
        &or_model,
    );
    assert_eq!(or_non_byok.cost.total, 0.0123);
    assert_eq!(or_non_byok.cost.total_from_provider, Some(true));

    let or_byok = parse_chunk_usage(
        &json!({
            "prompt_tokens": 100,
            "completion_tokens": 50,
            "cost": 0.001,
            "is_byok": true,
            "cost_details": {
                "upstream_inference_cost": 0.005,
                "upstream_inference_prompt_cost": 0.002,
                "upstream_inference_completions_cost": 0.003
            }
        }),
        &or_model,
    );
    assert!((or_byok.cost.total - 0.006).abs() < 1e-12);
    assert_eq!(or_byok.cost.total_from_provider, Some(true));
}

#[test]
fn map_stop_reason_covers_standard_and_error_reasons() {
    assert_eq!(map_stop_reason(Some("stop")), (StopReason::Stop, None));
    assert_eq!(map_stop_reason(Some("end")), (StopReason::Stop, None));
    assert_eq!(map_stop_reason(None), (StopReason::Stop, None));
    assert_eq!(map_stop_reason(Some("length")), (StopReason::Length, None));
    assert_eq!(
        map_stop_reason(Some("tool_calls")),
        (StopReason::ToolUse, None)
    );
    assert_eq!(
        map_stop_reason(Some("function_call")),
        (StopReason::ToolUse, None)
    );
    assert_eq!(
        map_stop_reason(Some("content_filter")),
        (
            StopReason::Error,
            Some("Provider finish_reason: content_filter".to_string())
        )
    );
    assert_eq!(
        map_stop_reason(Some("error")),
        (
            StopReason::Error,
            Some("Provider finish_reason: error".to_string())
        )
    );
}

// ===========================================================================
// 4. Full HTTP SSE Streaming over Local Axum Mock Server
// ===========================================================================

#[tokio::test]
async fn sse_streaming_deepseek_reasoning_content_text_usage_and_response_model() {
    let chunks = vec![
        json!({
            "id": "chatcmpl-ds-1",
            "model": "deepseek-reasoner-0528",
            "choices": [{
                "index": 0,
                "delta": { "reasoning_content": "Let me think", "reasoning": "Let me think" },
                "finish_reason": null
            }]
        }),
        json!({
            "id": "chatcmpl-ds-1",
            "model": "deepseek-reasoner-0528",
            "choices": [{
                "index": 0,
                "delta": { "reasoning_content": " carefully." },
                "finish_reason": null
            }]
        }),
        json!({
            "id": "chatcmpl-ds-1",
            "model": "deepseek-reasoner-0528",
            "choices": [{
                "index": 0,
                "delta": { "content": "The answer is 42." },
                "finish_reason": null
            }]
        }),
        json!({
            "id": "chatcmpl-ds-1",
            "model": "deepseek-reasoner-0528",
            "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }],
            "usage": {
                "prompt_tokens": 100,
                "completion_tokens": 40,
                "prompt_cache_hit_tokens": 20,
                "completion_tokens_details": { "reasoning_tokens": 25 }
            }
        }),
    ];

    let (base_url, state) = start_mock_server(vec![MockResponse::sse_chunks(&chunks)]).await;
    let model = deepseek_reasoner_at(base_url);
    let ctx = Context {
        system_prompt: Some("Be helpful.".to_string()),
        messages: vec![Message::User(UserMessage::text("What is 6 * 7?", 1))],
        tools: None,
    };

    let s = stream_simple(
        &model,
        &ctx,
        Some(&SimpleStreamOptions::default().with_api_key("ds-key").with_reasoning(ThinkingLevel::High)),
    )
    .expect("stream_simple");

    let mut event_types = Vec::new();
    let mut s_stream = s.clone();
    while let Some(ev) = s_stream.next().await {
        event_types.push(ev.event_type().to_string());
    }
    let msg = s.result().await;

    assert_eq!(msg.stop_reason, StopReason::Stop);
    assert_eq!(msg.raw_stop_reason.as_deref(), Some("stop"));
    assert_eq!(msg.response_id.as_deref(), Some("chatcmpl-ds-1"));
    assert_eq!(msg.response_model.as_deref(), Some("deepseek-reasoner-0528"));
    assert_eq!(msg.usage.input, 80);
    assert_eq!(msg.usage.cache_read, 20);
    assert_eq!(msg.usage.output, 40);
    assert_eq!(msg.usage.reasoning, Some(25));
    assert_eq!(
        event_types,
        vec![
            "start",
            "thinking_start",
            "thinking_delta",
            "thinking_delta",
            "text_start",
            "text_delta",
            "thinking_end",
            "text_end",
            "done"
        ]
    );
    // Deduplicated reasoning_content (did NOT duplicate from `reasoning` field!)
    assert_eq!(
        msg.content,
        vec![
            ContentBlock::Thinking(ThinkingContent {
                thinking: "Let me think carefully.".to_string(),
                thinking_signature: Some("reasoning_content".to_string()),
                redacted: None,
            }),
            ContentBlock::Text(TextContent::new("The answer is 42.")),
        ]
    );

    let captured = state.captured.lock().unwrap();
    assert_eq!(captured.len(), 1);
    assert_eq!(
        captured[0].headers.get("authorization").map(String::as_str),
        Some("Bearer ds-key")
    );
    assert_eq!(captured[0].body["thinking"], json!({ "type": "enabled" }));
    assert!(captured[0].body.get("max_tokens").is_some());
    assert!(captured[0].body.get("max_completion_tokens").is_none());
}

#[tokio::test]
async fn sse_streaming_incremental_tool_calls_coalesces_mutated_id_by_index_and_ignores_empty_custom() {
    let chunks = vec![
        json!({
            "id": "chatcmpl-tc-1",
            "model": "gpt-4o-mini",
            "choices": [{
                "index": 0,
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": "call_original",
                        "type": "function",
                        "function": { "name": "read", "arguments": "{\"path\":" },
                        "custom": {}
                    }]
                },
                "finish_reason": null
            }]
        }),
        json!({
            "id": "chatcmpl-tc-1",
            "model": "gpt-4o-mini",
            "choices": [{
                "index": 0,
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": "call_mutated_mid_stream",
                        "type": "function",
                        "function": { "arguments": "\"README.md\"}" }
                    }]
                },
                "finish_reason": null
            }]
        }),
        json!({
            "id": "chatcmpl-tc-1",
            "model": "gpt-4o-mini",
            "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }]
        }),
    ];

    let (base_url, _) = start_mock_server(vec![MockResponse::sse_chunks(&chunks)]).await;
    let model = openai_model_at(base_url);
    let ctx = Context {
        system_prompt: None,
        messages: vec![Message::User(UserMessage::text("Read README", 1))],
        tools: Some(vec![read_tool()]),
    };

    let s = stream(
        &model,
        &ctx,
        Some(&StreamOptions {
            api_key: Some("test-key".to_string()),
            ..Default::default()
        }),
    )
    .unwrap();

    let mut partial_args_seen = Vec::new();
    let mut s_iter = s.clone();
    while let Some(ev) = s_iter.next().await {
        if let AssistantMessageEvent::ToolcallDelta { partial, .. } = ev {
            if let Some(ContentBlock::ToolCall(tc)) = partial.content.first() {
                partial_args_seen.push(tc.arguments.clone());
            }
        }
    }
    let msg = s.result().await;

    assert_eq!(msg.stop_reason, StopReason::ToolUse);
    assert_eq!(msg.response_model, None); // equal to model.id
    assert_eq!(msg.content.len(), 1);
    assert_eq!(
        msg.content[0],
        ContentBlock::ToolCall(ToolCall::new(
            "call_original",
            "read",
            json!({ "path": "README.md" }).as_object().unwrap().clone(),
        ))
    );
    assert_eq!(partial_args_seen.len(), 2);
}

#[tokio::test]
async fn sse_streaming_reasoning_details_merge_distinct_indexes_and_replay_roundtrip() {
    let text_d1 = json!({ "type": "reasoning.text", "index": 0, "text": "The" });
    let text_d2 = json!({
        "type": "reasoning.text",
        "index": 0,
        "text": " plan.",
        "signature": "S0",
        "format": "anthropic-claude-v1"
    });
    let text_d3 = json!({
        "type": "reasoning.text",
        "index": 1,
        "text": null,
        "signature": "S1",
        "format": "anthropic-claude-v1"
    });
    let encrypted = json!({ "type": "reasoning.encrypted", "id": "call_1", "data": "enc-data" });

    let turn1_chunks = vec![
        chunk_delta(json!({ "reasoning_details": [text_d1] }), None),
        chunk_delta(json!({ "reasoning_details": [text_d2] }), None),
        chunk_delta(json!({ "reasoning_details": [text_d3] }), None),
        chunk_delta(json!({ "reasoning_details": [encrypted], "content": "Done" }), Some("stop")),
    ];
    let turn2_chunks = vec![chunk_delta(json!({ "content": "ok" }), Some("stop"))];

    let (base_url, state) = start_mock_server(vec![
        MockResponse::sse_chunks(&turn1_chunks),
        MockResponse::sse_chunks(&turn2_chunks),
    ])
    .await;

    let model = Model {
        id: "google/gemini-test".to_string(),
        name: "Gemini Test".to_string(),
        api: "openai-completions".to_string(),
        provider: "openrouter".to_string(),
        base_url,
        reasoning: true,
        input: vec![ModelInputModality::Text],
        context_window: 100_000,
        max_tokens: 4096,
        ..Default::default()
    };

    let opts = OpenAICompletionsOptions {
        base: StreamOptions {
            api_key: Some("or-key".to_string()),
            ..Default::default()
        },
        ..Default::default()
    };

    let first = stream_openai_completions(&model, &simple_user_context("hi"), Some(&opts))
        .result()
        .await;
    assert_eq!(first.stop_reason, StopReason::Stop);
    // Thinking precedes text when combined in one delta
    assert_eq!(first.content.len(), 2);
    assert!(matches!(first.content[0], ContentBlock::Thinking(_)));
    assert!(matches!(first.content[1], ContentBlock::Text(_)));

    // Replay turn 1 assistant message in turn 2
    let ctx2 = normalize_context(&Context {
        system_prompt: None,
        messages: vec![
            Message::User(UserMessage::text("hi", 1)),
            Message::Assistant(first),
            Message::User(UserMessage::text("next", 3)),
        ],
        tools: None,
    });
    let second = stream_openai_completions(&model, &ctx2, Some(&opts))
        .result()
        .await;
    assert_eq!(second.stop_reason, StopReason::Stop);

    let captured = state.captured.lock().unwrap();
    let replayed = &captured[1].body["messages"][1];
    assert_eq!(
        replayed["reasoning_details"],
        json!([
            {
                "type": "reasoning.text",
                "index": 0,
                "text": "The plan.",
                "signature": "S0",
                "format": "anthropic-claude-v1"
            },
            {
                "type": "reasoning.text",
                "index": 1,
                "text": "",
                "signature": "S1",
                "format": "anthropic-claude-v1"
            },
            {
                "type": "reasoning.encrypted",
                "id": "call_1",
                "data": "enc-data"
            }
        ])
    );
}

#[tokio::test]
async fn sse_streaming_reasoning_opaque_keeps_latest_replays_and_drops_cross_model() {
    let turn1_chunks = vec![
        chunk_delta(json!({ "reasoning_text": "Part 1." }), None),
        chunk_delta(json!({ "reasoning_opaque": "opaque-first" }), None),
        chunk_delta(json!({ "reasoning_text": " Part 2." }), None),
        chunk_delta(json!({ "reasoning_opaque": "opaque-second", "content": "Answer" }), Some("stop")),
    ];
    let turn2_chunks = vec![chunk_delta(json!({ "content": "ok" }), Some("stop"))];
    let turn3_chunks = vec![chunk_delta(json!({ "content": "ok" }), Some("stop"))];

    let (base_url, state) = start_mock_server(vec![
        MockResponse::sse_chunks(&turn1_chunks),
        MockResponse::sse_chunks(&turn2_chunks),
        MockResponse::sse_chunks(&turn3_chunks),
    ])
    .await;

    let model = Model {
        id: "gemini-test".to_string(),
        name: "Gemini Test".to_string(),
        api: "openai-completions".to_string(),
        provider: "github-copilot".to_string(),
        base_url,
        reasoning: true,
        input: vec![ModelInputModality::Text],
        context_window: 100_000,
        max_tokens: 4096,
        ..Default::default()
    };

    let opts = OpenAICompletionsOptions {
        base: StreamOptions {
            api_key: Some("gh-key".to_string()),
            ..Default::default()
        },
        ..Default::default()
    };

    let first = stream_openai_completions(&model, &simple_user_context("hi"), Some(&opts))
        .result()
        .await;
    let ctx2 = normalize_context(&Context {
        system_prompt: None,
        messages: vec![
            Message::User(UserMessage::text("hi", 1)),
            Message::Assistant(first.clone()),
        ],
        tools: None,
    });
    stream_openai_completions(&model, &ctx2, Some(&opts))
        .result()
        .await;

    // Cross-model should drop reasoning_opaque and reasoning_text
    let mut other_asst = first;
    other_asst.model = "other-model".to_string();
    let ctx3 = normalize_context(&Context {
        system_prompt: None,
        messages: vec![
            Message::User(UserMessage::text("hi", 1)),
            Message::Assistant(other_asst),
        ],
        tools: None,
    });
    stream_openai_completions(&model, &ctx3, Some(&opts))
        .result()
        .await;

    let captured = state.captured.lock().unwrap();
    let replayed_same = &captured[1].body["messages"][1];
    assert_eq!(replayed_same["reasoning_text"], json!("Part 1. Part 2."));
    assert_eq!(replayed_same["reasoning_opaque"], json!("opaque-second"));

    let replayed_cross = &captured[2].body["messages"][1];
    assert_eq!(replayed_cross["content"], json!("Answer"));
    assert!(replayed_cross.get("reasoning_opaque").is_none());
    assert!(replayed_cross.get("reasoning_text").is_none());
}

#[tokio::test]
async fn openrouter_native_finish_reason_malformed_empty_stop_and_missing_finish_reason() {
    let malformed_empty = vec![
        json!({ "id": "gen-8", "choices": [{ "index": 0, "delta": { "reasoning": "Thinking..." }, "finish_reason": null }] }),
        json!({ "id": "gen-8", "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop", "native_finish_reason": "MALFORMED_RESPONSE" }] }),
    ];
    let malformed_with_text = vec![
        json!({ "id": "gen-1", "choices": [{ "index": 0, "delta": { "content": "Done." }, "finish_reason": null }] }),
        json!({ "id": "gen-1", "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop", "native_finish_reason": "MALFORMED_RESPONSE" }] }),
    ];
    let missing_finish = vec![
        json!({ "id": "gen-9", "choices": [{ "index": 0, "delta": { "content": "Cut short" }, "finish_reason": null }] }),
    ];

    let (base_url, _) = start_mock_server(vec![
        MockResponse::sse_chunks(&malformed_empty),
        MockResponse::sse_chunks(&malformed_with_text),
        MockResponse::sse_chunks(&missing_finish),
        MockResponse::sse_chunks(&missing_finish),
    ])
    .await;

    let mut or_model = Model {
        id: "google/gemini-4".to_string(),
        name: "Gemini".to_string(),
        api: "openai-completions".to_string(),
        provider: "openrouter".to_string(),
        base_url,
        reasoning: true,
        input: vec![ModelInputModality::Text],
        context_window: 100_000,
        max_tokens: 4096,
        ..Default::default()
    };
    let opts = OpenAICompletionsOptions {
        base: StreamOptions {
            api_key: Some("or-key".to_string()),
            ..Default::default()
        },
        ..Default::default()
    };

    let m1 = stream_openai_completions(&or_model, &simple_user_context("hi"), Some(&opts))
        .result()
        .await;
    assert_eq!(m1.stop_reason, StopReason::Error);
    assert_eq!(m1.raw_stop_reason.as_deref(), Some("stop.MALFORMED_RESPONSE"));
    assert_eq!(
        m1.error_message.as_deref(),
        Some("OpenRouter returned an empty response (native_finish_reason: MALFORMED_RESPONSE)")
    );
    assert!(is_retryable_assistant_error(&m1));

    let m2 = stream_openai_completions(&or_model, &simple_user_context("hi"), Some(&opts))
        .result()
        .await;
    assert_eq!(m2.stop_reason, StopReason::Stop);
    assert_eq!(m2.raw_stop_reason.as_deref(), Some("stop.MALFORMED_RESPONSE"));
    assert!(m2.error_message.is_none());

    // Stream ending without finish_reason errors by default
    let m3 = stream_openai_completions(&or_model, &simple_user_context("hi"), Some(&opts))
        .result()
        .await;
    assert_eq!(m3.stop_reason, StopReason::Error);
    assert!(m3
        .error_message
        .as_deref()
        .unwrap_or("")
        .contains("Stream ended without finish_reason"));

    // Succeeds when supports_finish_reason is false
    or_model.compat = Some(OpenAICompletionsCompat {
        supports_finish_reason: Some(false),
        ..Default::default()
    });
    let m4 = stream_openai_completions(&or_model, &simple_user_context("hi"), Some(&opts))
        .result()
        .await;
    assert_eq!(m4.stop_reason, StopReason::Stop);
}

#[tokio::test]
async fn http_retry_on_429_and_500_and_delay_cap_and_abort_signal() {
    let ok_chunks = vec![json!({
        "id": "chatcmpl-retry-ok",
        "choices": [{ "index": 0, "delta": { "content": "recovered" }, "finish_reason": "stop" }]
    })];

    let (base_url, state) = start_mock_server(vec![
        MockResponse::error(
            StatusCode::TOO_MANY_REQUESTS,
            vec![("retry-after-ms", "15")],
            r#"{"error":{"message":"rate limited"}}"#,
        ),
        MockResponse::error(
            StatusCode::INTERNAL_SERVER_ERROR,
            vec![("retry-after-ms", "15")],
            r#"{"error":{"message":"server error"}}"#,
        ),
        MockResponse::sse_chunks(&ok_chunks),
        MockResponse::error(
            StatusCode::TOO_MANY_REQUESTS,
            vec![("retry-after", "277403")],
            "rate limited",
        ),
        MockResponse {
            status: StatusCode::OK,
            headers: vec![("content-type".to_string(), "text/event-stream".to_string())],
            body: format!("data: {}\n\ndata: [DONE]\n\n", ok_chunks[0]),
            delay_ms: Some(400),
        },
    ])
    .await;

    let model = openai_model_at(base_url);

    // 1. Retries 429 & 500 up to max_retries = 2
    let msg = stream_openai_completions_simple(
        &model,
        &simple_user_context("hi"),
        Some(&SimpleStreamOptions {
            base: StreamOptions {
                api_key: Some("test-key".to_string()),
                max_retries: Some(2),
                max_retry_delay_ms: Some(1000),
                ..Default::default()
            },
            ..Default::default()
        }),
    )
    .result()
    .await;
    assert_eq!(msg.stop_reason, StopReason::Stop);
    assert_eq!(msg.content, vec![ContentBlock::text("recovered")]);
    assert_eq!(state.captured.lock().unwrap().len(), 3);

    // 2. Fails immediately when server retry-after exceeds max_retry_delay_ms
    let msg_delay = stream_openai_completions_simple(
        &model,
        &simple_user_context("hi"),
        Some(&SimpleStreamOptions {
            base: StreamOptions {
                api_key: Some("test-key".to_string()),
                max_retries: Some(2),
                max_retry_delay_ms: Some(1000),
                ..Default::default()
            },
            ..Default::default()
        }),
    )
    .result()
    .await;
    assert_eq!(msg_delay.stop_reason, StopReason::Error);
    let err_str = msg_delay.error_message.as_deref().unwrap_or("");
    assert!(
        err_str.contains("Server requested 277403s retry delay (max: 1s)"),
        "unexpected error: {err_str}"
    );
    assert_eq!(state.captured.lock().unwrap().len(), 4);

    // 3. AbortSignal cancels in-flight request cleanly
    let controller = AbortController::new();
    let signal = controller.signal();
    let abort_stream = stream_openai_completions_simple(
        &model,
        &simple_user_context("hi"),
        Some(&SimpleStreamOptions {
            base: StreamOptions {
                api_key: Some("test-key".to_string()),
                signal: Some(signal),
                ..Default::default()
            },
            ..Default::default()
        }),
    );
    tokio::time::sleep(std::time::Duration::from_millis(40)).await;
    controller.abort();
    let aborted = abort_stream.result().await;
    assert_eq!(aborted.stop_reason, StopReason::Aborted);
}

#[tokio::test]
async fn grammar_tool_streaming_and_callback_forwarding() {
    let chunks = vec![
        json!({
            "id": "chatcmpl-gram-1",
            "choices": [{
                "index": 0,
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": "call_g1",
                        "type": "custom",
                        "custom": { "name": "sql_query", "input": "SELECT " }
                    }]
                },
                "finish_reason": null
            }]
        }),
        json!({
            "id": "chatcmpl-gram-1",
            "choices": [{
                "index": 0,
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "type": "custom",
                        "custom": { "input": "1" }
                    }]
                },
                "finish_reason": null
            }]
        }),
        json!({
            "id": "chatcmpl-gram-1",
            "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }]
        }),
    ];

    let (base_url, _) = start_mock_server(vec![MockResponse::sse_chunks(&chunks)]).await;
    let mut model = openai_model_at(base_url);
    model.compat = Some(OpenAICompletionsCompat {
        supports_open_ai_grammar_tools: Some(true),
        ..Default::default()
    });

    let sql_tool = Tool {
        name: "sql_query".to_string(),
        description: "Run SQL".to_string(),
        parameters: json!({
            "type": "object",
            "properties": { "sql": { "type": "string" } },
            "required": ["sql"]
        }),
        constrained_sampling: Some(ToolConstrainedSampling::Config(
            ConstrainedSamplingConfig::Grammar {
                variants: GrammarVariants {
                    openai_lark: Some("start: \"SELECT \" /[0-9]+/".to_string()),
                    openai_regex: None,
                },
            },
        )),
    };

    let raw_events = Arc::new(Mutex::new(Vec::<Value>::new()));
    let raw_events_cb = Arc::clone(&raw_events);
    let statuses = Arc::new(Mutex::new(Vec::<u16>::new()));
    let statuses_cb = Arc::clone(&statuses);

    let ctx = normalize_context(&Context {
        system_prompt: None,
        messages: vec![Message::User(UserMessage::text("query", 1))],
        tools: Some(vec![sql_tool]),
    });

    let msg = stream_openai_completions(
        &model,
        &ctx,
        Some(&OpenAICompletionsOptions {
            base: StreamOptions {
                api_key: Some("test-key".to_string()),
                on_provider_stream_event: Some(Arc::new(move |ev, _| {
                    raw_events_cb.lock().unwrap().push(ev);
                })),
                on_response: Some(Arc::new(move |resp, _| {
                    statuses_cb.lock().unwrap().push(resp.status);
                })),
                ..Default::default()
            },
            ..Default::default()
        }),
    )
    .result()
    .await;

    assert_eq!(msg.stop_reason, StopReason::ToolUse);
    assert_eq!(raw_events.lock().unwrap().len(), 3);
    assert_eq!(*statuses.lock().unwrap(), vec![200]);
    assert_eq!(
        msg.content,
        vec![ContentBlock::ToolCall(ToolCall::new(
            "call_g1",
            "sql_query",
            json!({ "sql": "SELECT 1" }).as_object().unwrap().clone(),
        ))]
    );
}

#[test]
fn openai_simple_stream_options_maps_tool_choice_and_reasoning_clamping() {
    let mut model = get_model("deepseek", "deepseek-flash").unwrap();
    model.base_url = "http://127.0.0.1:9".to_string();
    let captured = Arc::new(Mutex::new(None::<Value>));
    let captured_cb = Arc::clone(&captured);

    let ctx = normalize_context(&Context {
        system_prompt: Some("sys".to_string()),
        messages: vec![Message::User(UserMessage::text("hi", 1))],
        tools: Some(vec![read_tool()]),
    });

    let ctrl = AbortController::new();
    let sig = ctrl.signal();
    let ctrl_cb = ctrl.clone();

    let opts = SimpleStreamOptions {
        base: StreamOptions {
            api_key: Some("ds-key".to_string()),
            signal: Some(sig),
            on_payload: Some(Arc::new(move |payload, _| {
                *captured_cb.lock().unwrap() = Some(payload);
                ctrl_cb.abort();
                None
            })),
            ..Default::default()
        },
        tool_choice: Some(ToolChoice::None),
        reasoning: Some(ThinkingLevel::Medium), // deepseek-flash maps minimal/medium -> None, clamps upward to high!
        ..Default::default()
    };

    let rt = tokio::runtime::Runtime::new().unwrap();
    let msg = rt.block_on(async { stream_openai_completions_simple(&model, &ctx, Some(&opts)).result().await });
    assert_eq!(msg.stop_reason, StopReason::Aborted);

    let payload = captured.lock().unwrap().clone().expect("payload captured");
    assert_eq!(payload["tool_choice"], json!("none"));
    assert_eq!(payload["thinking"], json!({ "type": "enabled" }));
    assert_eq!(payload["reasoning_effort"], json!("high"));

    // Verify thinking_level_map with explicit off: null suppresses thinking: disabled
    let mut no_off_model = model.clone();
    let mut map = IndexMap::new();
    map.insert(ModelThinkingLevel::Off, None);
    map.insert(ModelThinkingLevel::High, Some("high".to_string()));
    no_off_model.thinking_level_map = Some(map);
    let params_off = build_params(&no_off_model, &ctx, None, &get_compat(&no_off_model)).unwrap();
    assert!(params_off.get("thinking").is_none());
}

// ===========================================================================
// 5. Tier B: Opt-in Live Cloud API Tests (#[ignore])
// ===========================================================================

#[tokio::test]
#[ignore = "requires live OPENAI_API_KEY"]
async fn live_openai_completions_streaming() {
    let api_key = std::env::var("OPENAI_API_KEY").expect("OPENAI_API_KEY must be set");
    let model = get_model("openai", "gpt-4o-mini").expect("gpt-4o-mini");
    let ctx = Context {
        system_prompt: Some("Reply concisely.".to_string()),
        messages: vec![Message::User(UserMessage::text("Reply with the single word pong.", 1))],
        tools: None,
    };
    let msg = stream_simple(
        &model,
        &ctx,
        Some(&SimpleStreamOptions::default().with_api_key(api_key)),
    )
    .unwrap()
    .result()
    .await;
    assert_eq!(msg.stop_reason, StopReason::Stop, "error: {:?}", msg.error_message);
    assert!(msg.usage.total_tokens > 0);
}

#[tokio::test]
#[ignore = "requires live DEEPSEEK_API_KEY"]
async fn live_deepseek_chat_and_reasoner() {
    let api_key = std::env::var("DEEPSEEK_API_KEY").expect("DEEPSEEK_API_KEY must be set");
    let model = get_model("deepseek", "deepseek-chat").expect("deepseek-chat");
    let ctx = Context {
        system_prompt: Some("Reply concisely.".to_string()),
        messages: vec![Message::User(UserMessage::text("Reply with pong.", 1))],
        tools: None,
    };
    let msg = stream_simple(
        &model,
        &ctx,
        Some(&SimpleStreamOptions::default().with_api_key(api_key)),
    )
    .unwrap()
    .result()
    .await;
    assert_eq!(msg.stop_reason, StopReason::Stop, "error: {:?}", msg.error_message);
    assert!(msg.usage.total_tokens > 0);
}

#[tokio::test]
async fn openai_completions_retries_pre_header_drop_and_mid_stream_truncation() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_srv = Arc::clone(&attempts);

    tokio::spawn(async move {
        for _ in 0..5 {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let n = attempts_srv.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 4096];
            let _ = tokio::time::timeout(
                std::time::Duration::from_millis(100),
                socket.read(&mut buf),
            )
            .await;

            if n == 0 {
                // Attempt 1: abrupt pre-header TCP drop
                drop(socket);
                continue;
            }
            if n == 1 {
                // Attempt 2: HTTP 200 chunked + partial text delta, then abrupt TCP truncation
                let chunk1 = json!({
                    "id": "chatcmpl_part",
                    "choices": [{ "index": 0, "delta": { "content": "LEAKED-PARTIAL" }, "finish_reason": null }]
                });
                let partial = format!("data: {chunk1}\n\n");
                let chunked = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{}\r\n",
                    partial.len(),
                    partial
                );
                let _ = socket.write_all(chunked.as_bytes()).await;
                let _ = socket.flush().await;
                drop(socket);
                continue;
            }

            // Attempt 3: clean complete chat completions SSE stream
            let c1 = json!({
                "id": "chatcmpl_ok",
                "choices": [{ "index": 0, "delta": { "content": "completions recovered" }, "finish_reason": null }]
            });
            let c2 = json!({
                "id": "chatcmpl_ok",
                "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }]
            });
            let body = format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n");
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = socket.write_all(resp.as_bytes()).await;
            let _ = socket.shutdown().await;
            break;
        }
    });

    let model = openai_model_at(format!("http://{addr}"));
    let s = stream_openai_completions(
        &model,
        &simple_user_context("hi"),
        Some(&OpenAICompletionsOptions {
            base: StreamOptions {
                api_key: Some("test-key".to_string()),
                max_retry_delay_ms: Some(15),
                ..Default::default()
            },
            ..Default::default()
        }),
    );

    let mut start_count = 0usize;
    let mut error_events = 0usize;
    let mut iter = s.clone();
    while let Some(ev) = iter.next().await {
        match ev {
            AssistantMessageEvent::Start { .. } => start_count += 1,
            AssistantMessageEvent::Error { .. } => error_events += 1,
            _ => {}
        }
    }
    let msg = s.result().await;

    assert_eq!(
        msg.stop_reason,
        StopReason::Stop,
        "expected Completions recovery, got err: {:?}",
        msg.error_message
    );
    assert_eq!(msg.content, vec![ContentBlock::text("completions recovered")]);
    assert_eq!(start_count, 1);
    assert_eq!(error_events, 0);
    assert_eq!(attempts.load(Ordering::SeqCst), 3);
}
