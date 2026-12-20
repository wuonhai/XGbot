//! Comprehensive TDD test suite for Anthropic Messages API provider,
//! ported from `pi-mono/packages/ai/test/anthropic-*.test.ts`.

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

use pi_ai::providers::anthropic::{
    build_anthropic_headers, build_params, build_simple_anthropic_options,
    cleanup_anthropic_thread_state, from_claude_code_name, get_anthropic_compat, get_beta_features,
    is_oauth_token, map_deepseek_thinking_effort, map_stop_reason, parse_anthropic_sse_events,
    resolve_anthropic_env_auth, stream_anthropic, stream_anthropic_simple, to_claude_code_name,
    AnthropicEffort, AnthropicOptions, AnthropicResolvedAuth, ConfigurableAnthropicProvider,
    ANTHROPIC_MAX_CACHE_BREAKPOINTS,
};
use pi_ai::{
    cleanup_session_resources, deepseek_anthropic_model, format_user_agent, get_model,
    is_retryable_assistant_error, known_api, normalize_context, stream_simple, transform_messages,
    AbortController, AnthropicAllowedFallbackModel, AnthropicMessagesCompat, ApiProvider,
    AssistantMessage, AssistantMessageEvent, CacheRetention, ConstrainedSamplingConfig,
    ContentBlock, Context, Message, Model, ModelCost, ModelThinkingLevel, SimpleStreamOptions,
    StopReason, StreamOptions, StrictMode, SystemContent, SystemMessage, ThinkingContent,
    ThinkingLevel, Tool, ToolCall, ToolConstrainedSampling, ToolResultMessage, TranscriptContext,
    Usage, UserContentBlock, UserMessage, DEEPSEEK_ANTHROPIC_BASE_URL,
    DEEPSEEK_ANTHROPIC_CONTEXT_WINDOW, DEEPSEEK_ANTHROPIC_DEFAULT_MODEL,
    DEEPSEEK_ANTHROPIC_MAX_TOKENS,
};

// ---------------------------------------------------------------------------
// Local Axum Mock HTTP Server Harness
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct MockAnthropicResponse {
    status: StatusCode,
    headers: Vec<(String, String)>,
    body: String,
    delay_ms: Option<u64>,
}

impl MockAnthropicResponse {
    fn sse(events: &[(&str, Value)]) -> Self {
        let mut body = String::new();
        for (ev, data) in events {
            body.push_str(&format!("event: {ev}\ndata: {data}\n\n"));
        }
        Self {
            status: StatusCode::OK,
            headers: vec![("content-type".to_string(), "text/event-stream".to_string())],
            body,
            delay_ms: None,
        }
    }

    fn raw_sse(events: &[(&str, &str)]) -> Self {
        let mut body = String::new();
        for (ev, data) in events {
            body.push_str(&format!("event: {ev}\ndata: {data}\n\n"));
        }
        Self {
            status: StatusCode::OK,
            headers: vec![("content-type".to_string(), "text/event-stream".to_string())],
            body,
            delay_ms: None,
        }
    }

    fn json_error(status: StatusCode, err_type: &str, message: &str) -> Self {
        Self {
            status,
            headers: vec![("content-type".to_string(), "application/json".to_string())],
            body: json!({
                "type": "error",
                "error": { "type": err_type, "message": message }
            })
            .to_string(),
            delay_ms: None,
        }
    }

    fn thread_error(status: StatusCode, err_code: &str, message: &str) -> Self {
        Self {
            status,
            headers: vec![("content-type".to_string(), "application/json".to_string())],
            body: json!({
                "type": "error",
                "error": {
                    "type": "invalid_request_error",
                    "message": message,
                    "details": { "error_code": err_code }
                }
            })
            .to_string(),
            delay_ms: None,
        }
    }
}

#[derive(Clone, Debug)]
struct CapturedAnthropicRequest {
    headers: HashMap<String, String>,
    body: Value,
}

#[derive(Clone, Default)]
struct MockAnthropicState {
    responses: Arc<Mutex<VecDeque<MockAnthropicResponse>>>,
    captured: Arc<Mutex<Vec<CapturedAnthropicRequest>>>,
}

async fn mock_anthropic_handler(
    State(state): State<MockAnthropicState>,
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
    state.captured.lock().unwrap().push(CapturedAnthropicRequest {
        headers: header_map,
        body: parsed_body,
    });

    let next = state
        .responses
        .lock()
        .unwrap()
        .pop_front()
        .unwrap_or_else(minimal_sse_response);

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

async fn start_mock_anthropic_server(
    responses: Vec<MockAnthropicResponse>,
) -> (String, MockAnthropicState) {
    let state = MockAnthropicState {
        responses: Arc::new(Mutex::new(responses.into_iter().collect())),
        captured: Arc::new(Mutex::new(Vec::new())),
    };
    let app = Router::new()
        .route("/v1/messages", post(mock_anthropic_handler))
        .route("/messages", post(mock_anthropic_handler))
        .with_state(state.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock anthropic server");
    let addr: SocketAddr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), state)
}

fn minimal_sse_events() -> Vec<(&'static str, Value)> {
    vec![
        (
            "message_start",
            json!({
                "type": "message_start",
                "message": {
                    "id": "msg_test",
                    "model": "claude-sonnet-4-6",
                    "usage": {
                        "input_tokens": 12,
                        "output_tokens": 0,
                        "cache_read_input_tokens": 0,
                        "cache_creation_input_tokens": 0
                    }
                }
            }),
        ),
        (
            "content_block_start",
            json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": { "type": "text", "text": "" }
            }),
        ),
        (
            "content_block_delta",
            json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": { "type": "text_delta", "text": "Hello" }
            }),
        ),
        (
            "content_block_stop",
            json!({ "type": "content_block_stop", "index": 0 }),
        ),
        (
            "message_delta",
            json!({
                "type": "message_delta",
                "delta": { "stop_reason": "end_turn" },
                "usage": {
                    "input_tokens": 12,
                    "output_tokens": 5,
                    "cache_read_input_tokens": 0,
                    "cache_creation_input_tokens": 0
                }
            }),
        ),
        ("message_stop", json!({ "type": "message_stop" })),
    ]
}

fn minimal_sse_response() -> MockAnthropicResponse {
    MockAnthropicResponse::sse(&minimal_sse_events())
}

fn sonnet_model_at(base_url: String) -> Model {
    let mut m = get_model("anthropic", "claude-sonnet-4-6").expect("claude-sonnet-4-6");
    m.base_url = base_url;
    m
}

fn user_transcript(text: &str) -> TranscriptContext {
    normalize_context(&Context {
        system_prompt: None,
        messages: vec![Message::User(UserMessage::text(text, 1))],
        tools: None,
    })
}

fn make_tool(name: &str, strict: Option<StrictMode>) -> Tool {
    Tool {
        name: name.to_string(),
        description: "Look up a value".to_string(),
        parameters: json!({
            "type": "object",
            "properties": {
                "value": { "type": "string" },
                "optional": { "type": "number" }
            },
            "required": ["value"]
        }),
        constrained_sampling: strict.map(|s| {
            ToolConstrainedSampling::Config(ConstrainedSamplingConfig::JsonSchema { strict: s })
        }),
    }
}

// ===========================================================================
// 1. Tool Name Normalization & Claude Code Tool Names
// ===========================================================================

#[test]
fn claude_code_tool_name_normalization_round_trips_and_never_maps_find_to_glob() {
    assert!(is_oauth_token("sk-ant-oat01-abcdef"));
    assert!(!is_oauth_token("sk-ant-api03-abcdef"));

    // Case-insensitive CC canonical casing
    assert_eq!(to_claude_code_name("todowrite"), "TodoWrite");
    assert_eq!(to_claude_code_name("read"), "Read");
    assert_eq!(to_claude_code_name("write"), "Write");
    assert_eq!(to_claude_code_name("edit"), "Edit");
    assert_eq!(to_claude_code_name("bash"), "Bash");
    assert_eq!(to_claude_code_name("grep"), "Grep");
    assert_eq!(to_claude_code_name("glob"), "Glob");

    // Critical regression: `find` MUST NOT map to `Glob`!
    assert_eq!(to_claude_code_name("find"), "find");
    assert_eq!(to_claude_code_name("my_custom_tool"), "my_custom_tool");

    let tools = vec![
        Tool::new("todowrite", "todo", json!({ "type": "object", "properties": {} })),
        Tool::new("read", "read", json!({ "type": "object", "properties": {} })),
        Tool::new("find", "find", json!({ "type": "object", "properties": {} })),
        Tool::new("my_custom_tool", "custom", json!({ "type": "object", "properties": {} })),
    ];

    assert_eq!(from_claude_code_name("TodoWrite", &tools), "todowrite");
    assert_eq!(from_claude_code_name("Read", &tools), "read");
    assert_eq!(from_claude_code_name("find", &tools), "find");
    assert_eq!(from_claude_code_name("my_custom_tool", &tools), "my_custom_tool");
    assert_eq!(from_claude_code_name("UnknownTool", &tools), "UnknownTool");
}

#[tokio::test]
async fn oauth_claude_code_tool_names_default_opt_out_and_inbound_roundtrip() {
    let tool_use_sse = MockAnthropicResponse::sse(&[
        (
            "message_start",
            json!({
                "type": "message_start",
                "message": { "id": "msg_cc", "model": "claude-sonnet-4-6", "usage": { "input_tokens": 10, "output_tokens": 0 } }
            }),
        ),
        (
            "content_block_start",
            json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": { "type": "tool_use", "id": "toolu_cc1", "name": "TodoWrite", "input": {} }
            }),
        ),
        (
            "content_block_delta",
            json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": { "type": "input_json_delta", "partial_json": "{\"task\":\"buy milk\"}" }
            }),
        ),
        (
            "content_block_stop",
            json!({ "type": "content_block_stop", "index": 0 }),
        ),
        (
            "message_delta",
            json!({ "type": "message_delta", "delta": { "stop_reason": "tool_use" }, "usage": { "output_tokens": 12 } }),
        ),
        ("message_stop", json!({ "type": "message_stop" })),
    ]);

    let (base_url, state) = start_mock_anthropic_server(vec![
        tool_use_sse,
        minimal_sse_response(),
        minimal_sse_response(),
    ])
    .await;
    let model = sonnet_model_at(base_url);

    let ctx = normalize_context(&Context {
        system_prompt: None,
        messages: vec![
            Message::User(UserMessage::text("Add todo and read a.txt", 1)),
            Message::Assistant(AssistantMessage {
                content: vec![ContentBlock::tool_call(
                    "toolu_prev",
                    "read",
                    json!({ "path": "a.txt" }).as_object().unwrap().clone(),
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
                tool_call_id: "toolu_prev".to_string(),
                tool_name: "read".to_string(),
                content: vec![UserContentBlock::text("hello")],
                details: None,
                usage: None,
                is_error: false,
                timestamp: 3,
                duration_ms: None,
            }),
        ],
        tools: Some(vec![
            Tool::new("read", "Read", json!({ "type": "object", "properties": { "path": { "type": "string" } }, "required": ["path"] })),
            Tool::new("todowrite", "Todo", json!({ "type": "object", "properties": { "task": { "type": "string" } }, "required": ["task"] })),
            Tool::new("find", "Find", json!({ "type": "object", "properties": { "pattern": { "type": "string" } }, "required": ["pattern"] })),
        ]),
    });

    // 1. Default OAuth: sends Read, TodoWrite, find; maps inbound TodoWrite back to todowrite!
    let msg = stream_anthropic(
        &model,
        &ctx,
        Some(&AnthropicOptions {
            base: StreamOptions {
                api_key: Some("sk-ant-oat-test".to_string()),
                ..Default::default()
            },
            ..Default::default()
        }),
    )
    .result()
    .await;

    assert_eq!(msg.stop_reason, StopReason::ToolUse);
    assert_eq!(
        msg.content[0],
        ContentBlock::ToolCall(ToolCall::new(
            "toolu_cc1",
            "todowrite",
            json!({ "task": "buy milk" }).as_object().unwrap().clone(),
        ))
    );

    // 2. Per-request claude_code_tool_names: false keeps original names & Claude Code identity
    stream_anthropic(
        &model,
        &ctx,
        Some(&AnthropicOptions {
            base: StreamOptions {
                api_key: Some("sk-ant-oat-test".to_string()),
                ..Default::default()
            },
            claude_code_tool_names: Some(false),
            ..Default::default()
        }),
    )
    .result()
    .await;

    // 3. Provider-level ConfigurableAnthropicProvider { claude_code_tool_names: Some(false) }
    let provider = ConfigurableAnthropicProvider {
        claude_code_tool_names: Some(false),
    };
    provider
        .stream_simple(
            &model,
            &ctx,
            Some(&SimpleStreamOptions::default().with_api_key("sk-ant-oat-test")),
        )
        .result()
        .await;

    let captured = state.captured.lock().unwrap();
    // Request 1: renamed outbound tools & history tool_use
    let req1_tools: Vec<&str> = captured[0].body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(req1_tools, vec!["Read", "TodoWrite", "find"]);
    assert_eq!(captured[0].body["messages"][1]["content"][0]["name"], json!("Read"));

    // Request 2: original tool names (lexicographically sorted), Claude Code identity preserved in system
    let req2_tools: Vec<&str> = captured[1].body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(req2_tools, vec!["find", "read", "todowrite"]);
    assert_eq!(captured[1].body["messages"][1]["content"][0]["name"], json!("read"));
    assert_eq!(
        captured[1].body["system"][0]["text"],
        json!("You are Claude Code, Anthropic's official CLI for Claude.")
    );

    // Request 3: provider-level opt-out (lexicographically sorted)
    let req3_tools: Vec<&str> = captured[2].body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(req3_tools, vec!["find", "read", "todowrite"]);
}

// ===========================================================================
// 2. Auth Token vs API Key vs OAuth Headers & Betas (anthropic-auth-token.test.ts)
// ===========================================================================

#[test]
fn anthropic_auth_precedence_headers_user_agent_and_beta_overrides() {
    let mut env_all = HashMap::new();
    env_all.insert("ANTHROPIC_AUTH_TOKEN".to_string(), "auth-token".to_string());
    env_all.insert("ANTHROPIC_OAUTH_TOKEN".to_string(), "oauth-token".to_string());
    env_all.insert("ANTHROPIC_API_KEY".to_string(), "api-key".to_string());
    assert_eq!(
        resolve_anthropic_env_auth(Some(&env_all)),
        Some(AnthropicResolvedAuth::AuthTokenHeader {
            token: "auth-token".to_string(),
            source: "ANTHROPIC_AUTH_TOKEN".to_string(),
        })
    );

    let mut env_oauth = HashMap::new();
    env_oauth.insert("ANTHROPIC_OAUTH_TOKEN".to_string(), "sk-ant-oat-123".to_string());
    env_oauth.insert("ANTHROPIC_API_KEY".to_string(), "api-key".to_string());
    assert_eq!(
        resolve_anthropic_env_auth(Some(&env_oauth)),
        Some(AnthropicResolvedAuth::ApiKey {
            api_key: "sk-ant-oat-123".to_string(),
            source: "ANTHROPIC_OAUTH_TOKEN".to_string(),
        })
    );

    let model = get_model("anthropic", "claude-sonnet-4-6").unwrap();
    let ctx = normalize_context(&Context {
        system_prompt: Some("System prompt.".to_string()),
        messages: vec![Message::User(UserMessage::text("Hello", 1))],
        tools: None,
    });

    // ANTHROPIC_AUTH_TOKEN via env -> Bearer Authorization, NO OAuth shaping, NO x-api-key
    let mut env_auth_only = HashMap::new();
    env_auth_only.insert("ANTHROPIC_AUTH_TOKEN".to_string(), "ctx-token".to_string());
    let opts_auth = AnthropicOptions {
        base: StreamOptions {
            env: Some(env_auth_only),
            ..Default::default()
        },
        ..Default::default()
    };
    let (hdrs_auth, is_oauth_auth) = build_anthropic_headers(&model, Some(&opts_auth), None).unwrap();
    assert!(!is_oauth_auth);
    assert_eq!(
        hdrs_auth.get("Authorization").and_then(|v| v.as_deref()),
        Some("Bearer ctx-token")
    );
    assert!(hdrs_auth.get("x-api-key").is_none());

    // Explicit header overrides ANTHROPIC_AUTH_TOKEN
    let mut explicit_hdrs = IndexMap::new();
    explicit_hdrs.insert("Authorization".to_string(), Some("Bearer explicit-token".to_string()));
    let opts_override = AnthropicOptions {
        base: StreamOptions {
            env: opts_auth.base.env.clone(),
            headers: Some(explicit_hdrs),
            ..Default::default()
        },
        ..Default::default()
    };
    let (hdrs_ov, _) = build_anthropic_headers(&model, Some(&opts_override), None).unwrap();
    assert_eq!(
        hdrs_ov.get("Authorization").and_then(|v| v.as_deref()),
        Some("Bearer explicit-token")
    );

    // Standard API key -> x-api-key + pi User-Agent
    let opts_key = AnthropicOptions {
        base: StreamOptions {
            api_key: Some("sk-ant-api-key".to_string()),
            ..Default::default()
        },
        ..Default::default()
    };
    let (hdrs_key, is_oauth_key) = build_anthropic_headers(&model, Some(&opts_key), None).unwrap();
    assert!(!is_oauth_key);
    assert_eq!(
        hdrs_key.get("x-api-key").and_then(|v| v.as_deref()),
        Some("sk-ant-api-key")
    );
    assert_eq!(
        hdrs_key.get("User-Agent").and_then(|v| v.as_deref()),
        Some(format_user_agent(None).as_str())
    );

    // OAuth key -> Authorization Bearer + claude-cli UA + x-app: cli + oauth betas
    let opts_oauth = AnthropicOptions {
        base: StreamOptions {
            api_key: Some("sk-ant-oat-secret".to_string()),
            ..Default::default()
        },
        ..Default::default()
    };
    let (hdrs_oauth, is_oauth_flag) = build_anthropic_headers(&model, Some(&opts_oauth), None).unwrap();
    assert!(is_oauth_flag);
    assert_eq!(
        hdrs_oauth.get("Authorization").and_then(|v| v.as_deref()),
        Some("Bearer sk-ant-oat-secret")
    );
    assert_eq!(
        hdrs_oauth.get("x-app").and_then(|v| v.as_deref()),
        Some("cli")
    );
    let betas_oauth = get_beta_features(&model, &ctx, Some(&opts_oauth), true, false, false);
    assert!(betas_oauth.contains(&"oauth-2025-04-20".to_string()));
    assert!(betas_oauth.contains(&"claude-code-20250219".to_string()));

    // Explicit anthropic-beta replacement & None suppression
    let mut beta_replace = IndexMap::new();
    beta_replace.insert("anthropic-beta".to_string(), Some("custom-beta, custom-beta".to_string()));
    let opts_beta_replace = AnthropicOptions {
        base: StreamOptions {
            api_key: Some("k".to_string()),
            headers: Some(beta_replace),
            ..Default::default()
        },
        ..Default::default()
    };
    assert_eq!(
        get_beta_features(&model, &ctx, Some(&opts_beta_replace), false, false, false),
        vec!["custom-beta".to_string()]
    );

    let mut beta_suppress = IndexMap::new();
    beta_suppress.insert("anthropic-beta".to_string(), None);
    let opts_beta_suppress = AnthropicOptions {
        base: StreamOptions {
            api_key: Some("k".to_string()),
            headers: Some(beta_suppress),
            ..Default::default()
        },
        ..Default::default()
    };
    assert!(get_beta_features(&model, &ctx, Some(&opts_beta_suppress), true, true, true).is_empty());
}

// ===========================================================================
// 3. Payload Building: Strict Tools, Eager Tool Input, Thinking Disable,
//    Temperature, Empty Thinking Signature, Error Tool Result Images, Mid-Convo Effort
// ===========================================================================

#[test]
fn strict_tool_schema_and_unsupported_keywords_downgrade() {
    let mut model = get_model("anthropic", "claude-opus-4-8").unwrap();
    model.anthropic_compat = Some(AnthropicMessagesCompat {
        force_adaptive_thinking: Some(true),
        supports_strict_tools: Some(true),
        ..Default::default()
    });

    // Non-strict keeps $defs, $schema, tuple items, additionalProperties
    let non_strict_tool = Tool::new(
        "lookup",
        "Look up",
        json!({
            "$schema": "http://json-schema.org/draft-07/schema#",
            "type": "object",
            "properties": {
                "settings": { "$ref": "#/$defs/Settings" },
                "pair": { "type": "array", "items": [{ "type": "string" }, { "type": "string" }] }
            },
            "required": ["settings"],
            "$defs": { "Settings": { "type": "object", "properties": { "verbose": { "type": "boolean" } } } },
            "additionalProperties": false
        }),
    );
    let ctx_ns = normalize_context(&Context {
        system_prompt: None,
        messages: vec![Message::User(UserMessage::text("x", 1))],
        tools: Some(vec![non_strict_tool]),
    });
    let built_ns = build_params(&model, &ctx_ns, false, None, false, false).unwrap();
    let t_ns = &built_ns.params["tools"][0];
    assert!(t_ns.get("strict").is_none());
    assert!(t_ns["input_schema"].get("$defs").is_some());
    assert!(t_ns["input_schema"].get("$schema").is_some());
    assert_eq!(t_ns["input_schema"]["additionalProperties"], json!(false));

    // Strict prefer tool with supported keywords -> strict: true
    let strict_ok = Tool {
        name: "valid_strict".to_string(),
        description: "Strict ok".to_string(),
        parameters: json!({
            "type": "object",
            "title": "StrictLookupInput",
            "properties": {
                "code": { "type": "string", "minLength": 1, "maxLength": 1000, "pattern": "^[a-z]+$" },
                "url": { "type": "string", "format": "uri" },
                "tags": { "type": "array", "items": { "type": "string" }, "minItems": 1 },
                "optional": { "type": "number" }
            },
            "required": ["code", "url", "tags"]
        }),
        constrained_sampling: Some(ToolConstrainedSampling::Config(
            ConstrainedSamplingConfig::JsonSchema {
                strict: StrictMode::Prefer,
            },
        )),
    };
    let ctx_ok = normalize_context(&Context {
        system_prompt: None,
        messages: vec![Message::User(UserMessage::text("x", 1))],
        tools: Some(vec![strict_ok]),
    });
    let built_ok = build_params(&model, &ctx_ok, false, None, false, false).unwrap();
    assert!(built_ok.has_preferred_strict_tools);
    let t_ok = &built_ok.params["tools"][0];
    assert_eq!(t_ok["strict"], json!(true));
    assert_eq!(t_ok["input_schema"]["additionalProperties"], json!(false));
    assert_eq!(t_ok["input_schema"]["title"], json!("StrictLookupInput"));
    assert_eq!(
        t_ok["input_schema"]["properties"]["optional"],
        json!({ "anyOf": [{ "type": "number" }, { "type": "null" }] })
    );

    // Unsupported Anthropic strict keywords downgrade `prefer` to non-strict
    for bad_schema in [
        json!({ "type": "object", "properties": { "n": { "type": "integer", "minimum": 1 } } }),
        json!({ "type": "object", "properties": { "tags": { "type": "array", "items": { "type": "string" }, "minItems": 2 } } }),
        json!({ "type": "object", "properties": { "expr": { "type": "string", "format": "regex" } } }),
    ] {
        let bad_tool = Tool {
            name: "bad".to_string(),
            description: "Bad".to_string(),
            parameters: bad_schema,
            constrained_sampling: Some(ToolConstrainedSampling::Config(
                ConstrainedSamplingConfig::JsonSchema {
                    strict: StrictMode::Prefer,
                },
            )),
        };
        let ctx_bad = normalize_context(&Context {
            system_prompt: None,
            messages: vec![Message::User(UserMessage::text("x", 1))],
            tools: Some(vec![bad_tool]),
        });
        let built_bad = build_params(&model, &ctx_bad, false, None, false, false).unwrap();
        assert!(built_bad.params["tools"][0].get("strict").is_none());
        assert!(!built_bad.has_preferred_strict_tools);
    }
}

#[test]
fn eager_tool_input_compat_and_thinking_disable_and_temperature_compat() {
    let mut sonnet = get_model("anthropic", "claude-sonnet-4-6").unwrap();
    let ctx_tools = normalize_context(&Context {
        system_prompt: None,
        messages: vec![Message::User(UserMessage::text("hi", 1))],
        tools: Some(vec![make_tool("lookup", None)]),
    });
    let ctx_no_tools = user_transcript("hi");

    // Default: eager_input_streaming: true, NO fine-grained-tool-streaming beta
    let built_eager = build_params(&sonnet, &ctx_tools, false, None, false, false).unwrap();
    assert_eq!(built_eager.params["tools"][0]["eager_input_streaming"], json!(true));
    let betas_eager = get_beta_features(&sonnet, &ctx_tools, None, false, false, false);
    assert!(!betas_eager.contains(&"fine-grained-tool-streaming-2025-05-14".to_string()));

    // Disabled eager tool input: legacy beta when tools present, omitted when no tools
    sonnet.anthropic_compat.as_mut().unwrap().supports_eager_tool_input_streaming = Some(false);
    let built_legacy = build_params(&sonnet, &ctx_tools, false, None, false, false).unwrap();
    assert!(built_legacy.params["tools"][0].get("eager_input_streaming").is_none());
    let betas_legacy = get_beta_features(&sonnet, &ctx_tools, None, false, false, false);
    assert!(betas_legacy.contains(&"fine-grained-tool-streaming-2025-05-14".to_string()));
    let betas_no_tools = get_beta_features(&sonnet, &ctx_no_tools, None, false, false, false);
    assert!(!betas_no_tools.contains(&"fine-grained-tool-streaming-2025-05-14".to_string()));

    // Thinking disable: thinkingEnabled=false -> thinking: { type: "disabled" }
    let opts_off = AnthropicOptions {
        base: StreamOptions {
            temperature: Some(0.5),
            ..Default::default()
        },
        thinking_enabled: Some(false),
        ..Default::default()
    };
    let built_off = build_params(&sonnet, &ctx_no_tools, false, Some(&opts_off), false, false).unwrap();
    assert_eq!(built_off.params["thinking"], json!({ "type": "disabled" }));
    assert_eq!(built_off.params["temperature"], json!(0.5)); // Sonnet 4.6 supports temperature when thinking off

    // Temperature omitted when thinking enabled
    let opts_on = AnthropicOptions {
        base: StreamOptions {
            temperature: Some(0.5),
            ..Default::default()
        },
        thinking_enabled: Some(true),
        thinking_budget_tokens: Some(2048),
        ..Default::default()
    };
    let built_on = build_params(&sonnet, &ctx_no_tools, false, Some(&opts_on), false, false).unwrap();
    assert!(built_on.params.get("temperature").is_none());
    assert_eq!(
        built_on.params["thinking"],
        json!({ "type": "enabled", "budget_tokens": 2048, "display": "summarized" })
    );

    // Opus 4.7 omits temperature even when thinking is off
    let opus47 = get_model("anthropic", "claude-opus-4-7").unwrap();
    assert!(!get_anthropic_compat(&opus47).supports_temperature);
    let built_47 = build_params(&opus47, &ctx_no_tools, false, Some(&opts_off), false, false).unwrap();
    assert!(built_47.params.get("temperature").is_none());
    assert_eq!(built_47.params["thinking"], json!({ "type": "disabled" }));

    // Model with thinking_level_map[Off] = None omits thinking: disabled
    let mut fable = opus47.clone();
    let mut tmap = IndexMap::new();
    tmap.insert(ModelThinkingLevel::Off, None);
    tmap.insert(ModelThinkingLevel::Xhigh, Some("xhigh".to_string()));
    fable.thinking_level_map = Some(tmap);
    let built_fable = build_params(&fable, &ctx_no_tools, false, Some(&opts_off), false, false).unwrap();
    assert!(built_fable.params.get("thinking").is_none());

    // Opus 4.8 mid-conversation effort markers & adaptive drop_block
    let opus48 = get_model("anthropic", "claude-opus-4-8").unwrap();
    let opts_48 = AnthropicOptions {
        thinking_enabled: Some(true),
        effort: Some(AnthropicEffort::Xhigh),
        ..Default::default()
    };
    let built_48 = build_params(&opus48, &ctx_no_tools, false, Some(&opts_48), false, false).unwrap();
    assert_eq!(built_48.provider_thinking_level, Some(AnthropicEffort::Xhigh));
    assert_eq!(
        built_48.params["thinking"],
        json!({
            "type": "adaptive",
            "display": "summarized",
            "block_binding": { "prefix_mismatch_behavior": "drop_block" }
        })
    );
    assert_eq!(built_48.params["output_config"], json!({ "effort": "low" }));
    let msgs_48 = built_48.params["messages"].as_array().unwrap();
    assert_eq!(
        msgs_48.last().unwrap(),
        &json!({ "role": "system", "content": [], "output_config": { "effort": "xhigh" } })
    );
}

#[test]
fn empty_thinking_signature_compat_and_error_tool_result_images() {
    let mut model = get_model("anthropic", "claude-sonnet-4-6").unwrap();

    // 1. Empty signature thinking converted to text by default, preserved when allow_empty_signature: true
    let ctx_thinking = normalize_context(&Context {
        system_prompt: None,
        messages: vec![
            Message::User(UserMessage::text("Hi", 1)),
            Message::Assistant(AssistantMessage {
                content: vec![
                    ContentBlock::Thinking(ThinkingContent {
                        thinking: "Unsigned thought".to_string(),
                        thinking_signature: None,
                        redacted: None,
                    }),
                    ContentBlock::Thinking(ThinkingContent {
                        thinking: "".to_string(),
                        thinking_signature: Some("valid-sig".to_string()),
                        redacted: None,
                    }),
                    ContentBlock::text("Answer"),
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
            Message::User(UserMessage::text("Next", 3)),
        ],
        tools: None,
    });

    let opts_no_cache = AnthropicOptions {
        base: StreamOptions {
            cache_retention: Some(CacheRetention::None),
            ..Default::default()
        },
        ..Default::default()
    };

    let built_default = build_params(&model, &ctx_thinking, false, Some(&opts_no_cache), false, false).unwrap();
    assert_eq!(
        built_default.params["messages"][1]["content"],
        json!([
            { "type": "text", "text": "Unsigned thought" },
            { "type": "thinking", "thinking": "", "signature": "valid-sig" },
            { "type": "text", "text": "Answer" }
        ])
    );

    model.anthropic_compat.as_mut().unwrap().allow_empty_signature = Some(true);
    let built_allow = build_params(&model, &ctx_thinking, false, Some(&opts_no_cache), false, false).unwrap();
    assert_eq!(
        built_allow.params["messages"][1]["content"][0],
        json!({ "type": "thinking", "thinking": "Unsigned thought", "signature": "" })
    );

    // 2. Error tool result images moved after all tool_result blocks in same user message
    let ctx_err_img = normalize_context(&Context {
        system_prompt: None,
        messages: vec![
            Message::User(UserMessage::text("Show screenshots", 1)),
            Message::Assistant(AssistantMessage {
                content: vec![
                    ContentBlock::tool_call("call-1", "codemode", serde_json::Map::new()),
                    ContentBlock::tool_call("call-2", "read", serde_json::Map::new()),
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
                tool_call_id: "call-1".to_string(),
                tool_name: "codemode".to_string(),
                content: vec![
                    UserContentBlock::text("Script failed"),
                    UserContentBlock::image("AAAA", "image/png"),
                    UserContentBlock::image("CCCC", "image/png"),
                    UserContentBlock::text("Script error"),
                ],
                details: None,
                usage: None,
                is_error: true,
                timestamp: 3,
                duration_ms: None,
            }),
            Message::ToolResult(ToolResultMessage {
                tool_call_id: "call-2".to_string(),
                tool_name: "read".to_string(),
                content: vec![UserContentBlock::image("BBBB", "image/png")],
                details: None,
                usage: None,
                is_error: false,
                timestamp: 4,
                duration_ms: None,
            }),
        ],
        tools: None,
    });

    let built_img = build_params(&model, &ctx_err_img, false, Some(&opts_no_cache), false, false).unwrap();
    assert_eq!(
        built_img.params["messages"][2],
        json!({
            "role": "user",
            "content": [
                {
                    "type": "tool_result",
                    "tool_use_id": "call-1",
                    "content": "Script failed\n(image attached after the tool results)\nScript error",
                    "is_error": true
                },
                {
                    "type": "tool_result",
                    "tool_use_id": "call-2",
                    "content": [
                        { "type": "text", "text": "(see attached image)" },
                        { "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": "BBBB" } }
                    ],
                    "is_error": false
                },
                { "type": "text", "text": "Images from the error result of tool call call-1 (codemode):" },
                { "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": "AAAA" } },
                { "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": "CCCC" } }
            ]
        })
    );
}

// ===========================================================================
// 4. SSE Parsing Unit & Streaming Tests (anthropic-sse-parsing & cache-write-1h)
// ===========================================================================

#[test]
fn sse_event_parser_handles_repairs_ignores_pings_and_detects_truncation_and_errors() {
    let raw = [
        "event: ping\ndata: {}\n\n",
        r#"event: message_start"#,
        "\n",
        r#"data: {"type":"message_start","message":{"id":"msg_1","usage":{"input_tokens":10,"output_tokens":0}}}"#,
        "\n\n",
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        "event: done\ndata: [DONE]\n\n",
    ]
    .concat();
    let events = parse_anthropic_sse_events(raw.as_bytes()).unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["type"], json!("message_start"));
    assert_eq!(events[1]["type"], json!("message_stop"));

    // Truncated stream without message_stop errors
    let truncated = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"usage\":{}}}\n\n";
    let err = parse_anthropic_sse_events(truncated.as_bytes()).unwrap_err();
    assert!(err.contains("Anthropic stream ended before message_stop"));

    // SSE error event errors with payload
    let sse_err = "event: error\ndata: {\"type\":\"error\",\"error\":{\"message\":\"boom\"}}\n\n";
    let err2 = parse_anthropic_sse_events(sse_err.as_bytes()).unwrap_err();
    assert!(err2.contains("boom"));

    // Stop reasons mapping
    assert_eq!(map_stop_reason("end_turn", None).unwrap(), (StopReason::Stop, None));
    assert_eq!(map_stop_reason("pause_turn", None).unwrap(), (StopReason::Stop, None));
    assert_eq!(map_stop_reason("max_tokens", None).unwrap(), (StopReason::Length, None));
    assert_eq!(map_stop_reason("tool_use", None).unwrap(), (StopReason::ToolUse, None));
    assert_eq!(
        map_stop_reason("refusal", Some(&json!({ "explanation": "Cyber policy" }))).unwrap(),
        (StopReason::Error, Some("Cyber policy".to_string()))
    );
    assert_eq!(
        map_stop_reason("sensitive", None).unwrap(),
        (StopReason::Error, Some("Provider stopped with: sensitive".to_string()))
    );
    assert!(map_stop_reason("weird_unknown", None).is_err());
}

#[tokio::test]
async fn sse_streaming_initial_content_repairs_json_and_forwards_events() {
    let malformed_tool_delta = r#"{"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"A\H\",\"text\":\"col1	col2\"}"}}"#;

    let sse = MockAnthropicResponse::raw_sse(&[
        (
            "message_start",
            r#"{"type":"message_start","message":{"id":"msg_init","model":"claude-sonnet-4-6","usage":{"input_tokens":12,"output_tokens":0}}}"#,
        ),
        (
            "content_block_start",
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":"Initial text"}}"#,
        ),
        (
            "content_block_delta",
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":" plus delta"}}"#,
        ),
        (
            "content_block_stop",
            r#"{"type":"content_block_stop","index":0}"#,
        ),
        (
            "content_block_start",
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"thinking","thinking":"Initial thinking","signature":"init sig"}}"#,
        ),
        (
            "content_block_delta",
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"thinking_delta","thinking":" more"}}"#,
        ),
        (
            "content_block_delta",
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"signature_delta","signature":" +sig"}}"#,
        ),
        (
            "content_block_stop",
            r#"{"type":"content_block_stop","index":1}"#,
        ),
        (
            "content_block_start",
            r#"{"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"toolu_1","name":"edit","input":{}}}"#,
        ),
        ("content_block_delta", malformed_tool_delta),
        (
            "content_block_stop",
            r#"{"type":"content_block_stop","index":2}"#,
        ),
        (
            "message_delta",
            r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":20}}"#,
        ),
        ("message_stop", r#"{"type":"message_stop"}"#),
        ("done", "[DONE]"),
    ]);

    let (base_url, _) = start_mock_anthropic_server(vec![sse]).await;
    let model = sonnet_model_at(base_url);

    let provider_events = Arc::new(Mutex::new(Vec::<String>::new()));
    let provider_events_cb = Arc::clone(&provider_events);

    let s = stream_anthropic(
        &model,
        &user_transcript("Edit file"),
        Some(&AnthropicOptions {
            base: StreamOptions {
                api_key: Some("test-key".to_string()),
                on_provider_stream_event: Some(Arc::new(move |ev, _| {
                    if let Some(t) = ev.get("type").and_then(|v| v.as_str()) {
                        provider_events_cb.lock().unwrap().push(t.to_string());
                    }
                })),
                on_payload: Some(Arc::new(|mut payload, _| {
                    payload["stream"] = json!(false); // Must still be forced back to true!
                    Some(payload)
                })),
                ..Default::default()
            },
            ..Default::default()
        }),
    );

    let mut ev_types = Vec::new();
    let mut s_iter = s.clone();
    while let Some(ev) = s_iter.next().await {
        ev_types.push(ev.event_type().to_string());
    }
    let msg = s.result().await;

    assert_eq!(msg.stop_reason, StopReason::ToolUse);
    assert_eq!(msg.usage.input, 12); // Preserved from message_start!
    assert_eq!(msg.usage.output, 20);
    assert_eq!(msg.content.len(), 3);
    assert_eq!(msg.content[0], ContentBlock::text("Initial text plus delta"));
    assert_eq!(
        msg.content[1],
        ContentBlock::Thinking(ThinkingContent {
            thinking: "Initial thinking more".to_string(),
            thinking_signature: Some("init sig +sig".to_string()),
            redacted: None,
        })
    );
    assert_eq!(
        msg.content[2],
        ContentBlock::ToolCall(ToolCall::new(
            "toolu_1",
            "edit",
            json!({ "path": "A\\H", "text": "col1\tcol2" })
                .as_object()
                .unwrap()
                .clone(),
        ))
    );
    assert!(provider_events.lock().unwrap().first().map(String::as_str) == Some("message_start"));
    assert!(provider_events.lock().unwrap().last().map(String::as_str) == Some("message_stop"));
    assert_eq!(ev_types.first().map(String::as_str), Some("start"));
    assert_eq!(ev_types.last().map(String::as_str), Some("done"));
}

#[tokio::test]
async fn sse_streaming_1h_cache_write_cost_fallback_model_and_openrouter_cost() {
    // 1. 1h cache write cost from message_start (600k 5m + 400k 1h)
    // Opus 4.8: input 15.0, cache_write (5m) 18.75 -> 1h write = 2 * 15.0 = 30.0
    // 600k * 18.75/M + 400k * 30.0/M = 11.25 + 12.0 = 23.25
    let sse_1h_start = MockAnthropicResponse::sse(&[
        (
            "message_start",
            json!({
                "type": "message_start",
                "message": {
                    "id": "msg_1h",
                    "model": "claude-opus-4-8",
                    "usage": {
                        "input_tokens": 100,
                        "output_tokens": 0,
                        "cache_read_input_tokens": 0,
                        "cache_creation_input_tokens": 1_000_000,
                        "cache_creation": {
                            "ephemeral_5m_input_tokens": 600_000,
                            "ephemeral_1h_input_tokens": 400_000
                        }
                    }
                }
            }),
        ),
        (
            "message_delta",
            json!({
                "type": "message_delta",
                "delta": { "stop_reason": "end_turn" },
                "usage": { "input_tokens": 100, "output_tokens": 5, "cache_creation_input_tokens": 1_000_000 }
            }),
        ),
        ("message_stop", json!({ "type": "message_stop" })),
    ]);

    // 2. 1h cache write reported only in message_delta (Vercel AI Gateway style)
    let sse_1h_delta = MockAnthropicResponse::sse(&[
        (
            "message_start",
            json!({
                "type": "message_start",
                "message": { "id": "msg_delta_1h", "usage": { "input_tokens": 0, "output_tokens": 0 } }
            }),
        ),
        (
            "message_delta",
            json!({
                "type": "message_delta",
                "delta": { "stop_reason": "end_turn" },
                "usage": {
                    "input_tokens": 3,
                    "output_tokens": 4,
                    "cache_creation_input_tokens": 6535,
                    "cache_creation": { "ephemeral_5m_input_tokens": 0, "ephemeral_1h_input_tokens": 6535 }
                }
            }),
        ),
        ("message_stop", json!({ "type": "message_stop" })),
    ]);

    // 3. Fallback model cost attribution + mid-output fallback error + signed thinking proxy relabel
    let sse_fallback_ok = MockAnthropicResponse::sse(&[
        (
            "message_start",
            json!({
                "type": "message_start",
                "message": { "id": "msg_fb", "model": "fallback-model", "usage": { "input_tokens": 100, "output_tokens": 0 } }
            }),
        ),
        (
            "content_block_start",
            json!({ "type": "content_block_start", "index": 0, "content_block": { "type": "thinking", "thinking": "thought", "signature": "sig" } }),
        ),
        (
            "content_block_stop",
            json!({ "type": "content_block_stop", "index": 0 }),
        ),
        (
            "message_delta",
            json!({ "type": "message_delta", "delta": { "stop_reason": "end_turn" }, "usage": { "input_tokens": 100, "output_tokens": 20 } }),
        ),
        ("message_stop", json!({ "type": "message_stop" })),
    ]);

    let sse_mid_fallback_err = MockAnthropicResponse::sse(&[
        (
            "message_start",
            json!({
                "type": "message_start",
                "message": { "id": "msg_fb_err", "model": "claude-opus-4-8", "usage": { "input_tokens": 1, "output_tokens": 0 } }
            }),
        ),
        (
            "content_block_start",
            json!({ "type": "content_block_start", "index": 0, "content_block": { "type": "text", "text": "partial" } }),
        ),
        (
            "content_block_start",
            json!({ "type": "content_block_start", "index": 1, "content_block": { "type": "fallback" } }),
        ),
    ]);

    let (base_url, _) = start_mock_anthropic_server(vec![
        sse_1h_start,
        sse_1h_delta,
        sse_fallback_ok,
        sse_mid_fallback_err,
    ])
    .await;

    let mut opus = get_model("anthropic", "claude-opus-4-8").unwrap();
    opus.base_url = base_url;
    opus.anthropic_compat.as_mut().unwrap().allowed_fallback_models =
        Some(vec![AnthropicAllowedFallbackModel {
            provider: "anthropic".to_string(),
            model: "fallback-model".to_string(),
            cost: ModelCost {
                input: 3.0,
                output: 5.0,
                ..Default::default()
            },
        }]);

    let opts = AnthropicOptions {
        base: StreamOptions {
            api_key: Some("test-key".to_string()),
            max_retries: Some(0),
            ..Default::default()
        },
        ..Default::default()
    };

    let r1 = stream_anthropic(&opus, &user_transcript("hi"), Some(&opts)).result().await;
    assert_eq!(r1.usage.cache_write, 1_000_000);
    assert_eq!(r1.usage.cache_write_1h, Some(400_000));
    assert!((r1.usage.cost.cache_write - 23.25).abs() < 1e-9);

    let r2 = stream_anthropic(&opus, &user_transcript("hi"), Some(&opts)).result().await;
    assert_eq!(r2.usage.cache_write, 6535);
    assert_eq!(r2.usage.cache_write_1h, Some(6535));
    let expected_1h_cost = (6535.0 * opus.cost.input * 2.0) / 1_000_000.0;
    assert!((r2.usage.cost.cache_write - expected_1h_cost).abs() < 1e-12);

    // Fallback model cost attribution + signed thinking remains replayable
    let r3 = stream_anthropic(&opus, &user_transcript("hi"), Some(&opts)).result().await;
    assert_eq!(r3.model, opus.id);
    assert_eq!(r3.response_model.as_deref(), Some("fallback-model"));
    assert!((r3.usage.cost.input - 0.0003).abs() < 1e-10);
    assert!((r3.usage.cost.output - 0.0001).abs() < 1e-10);
    let replayed = transform_messages(
        &[Message::User(UserMessage::text("hi", 1)), Message::Assistant(r3)],
        &opus,
        None,
    );
    if let Message::Assistant(a) = &replayed[1] {
        assert_eq!(a.content.len(), 1);
        assert!(matches!(a.content[0], ContentBlock::Thinking(_)));
    } else {
        panic!("expected assistant");
    }

    // Mid-output fallback fails safely
    let r4 = stream_anthropic(&opus, &user_transcript("hi"), Some(&opts)).result().await;
    assert_eq!(r4.stop_reason, StopReason::Error);
    assert!(r4
        .error_message
        .as_deref()
        .unwrap_or("")
        .contains("unsupported mid-output model fallback"));
}

// ===========================================================================
// 5. Strict Tool Runtime Fallback & Session Remembering (anthropic-strict-tool-fallback)
// ===========================================================================

#[tokio::test]
async fn strict_tool_fallback_retries_prefer_preserves_require_and_remembers_session() {
    cleanup_session_resources(None);

    let grammar_err = "The compiled grammar is too large, which would cause performance issues.";
    let (base_url, state) = start_mock_anthropic_server(vec![
        // Request 1: fails with grammar error -> triggers fallback retry (Request 2)
        MockAnthropicResponse::json_error(StatusCode::BAD_REQUEST, "invalid_request_error", grammar_err),
        minimal_sse_response(),
        // Request 3 (same session): immediately sends prefer non-strict!
        minimal_sse_response(),
        // Request 4 (different session): sends prefer strict again!
        minimal_sse_response(),
        // Request 5 (SSE error after headers): must NOT retry
        MockAnthropicResponse::raw_sse(&[(
            "error",
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"The compiled grammar is too large"}}"#,
        )]),
    ])
    .await;

    let mut model = sonnet_model_at(base_url);
    model.anthropic_compat.as_mut().unwrap().supports_strict_tools = Some(true);

    let ctx = normalize_context(&Context {
        system_prompt: None,
        messages: vec![Message::User(UserMessage::text("Hello", 1))],
        tools: Some(vec![
            make_tool("preferred", Some(StrictMode::Prefer)),
            make_tool("required", Some(StrictMode::Require)),
            make_tool("ordinary", None),
        ]),
    });

    // Session "s-fallback": first call rejects then retries
    let r1 = stream_anthropic(
        &model,
        &ctx,
        Some(&AnthropicOptions {
            base: StreamOptions {
                api_key: Some("test-key".to_string()),
                session_id: Some("s-fallback".to_string()),
                cache_retention: Some(CacheRetention::Long),
                ..Default::default()
            },
            ..Default::default()
        }),
    )
    .result()
    .await;
    assert_eq!(r1.stop_reason, StopReason::Stop);
    assert_eq!(
        r1.diagnostics.as_ref().and_then(|d| d.first()).map(|d| d.diagnostic_type.as_str()),
        Some("anthropic_strict_tools_fallback")
    );

    // Same session: second call starts downgraded right away
    let r2 = stream_anthropic(
        &model,
        &ctx,
        Some(&AnthropicOptions {
            base: StreamOptions {
                api_key: Some("test-key".to_string()),
                session_id: Some("s-fallback".to_string()),
                ..Default::default()
            },
            ..Default::default()
        }),
    )
    .result()
    .await;
    assert_eq!(r2.stop_reason, StopReason::Stop);
    assert!(r2.diagnostics.is_none());

    // Other session: starts strict
    let r3 = stream_anthropic(
        &model,
        &ctx,
        Some(&AnthropicOptions {
            base: StreamOptions {
                api_key: Some("test-key".to_string()),
                session_id: Some("s-other".to_string()),
                ..Default::default()
            },
            ..Default::default()
        }),
    )
    .result()
    .await;
    assert_eq!(r3.stop_reason, StopReason::Stop);

    // SSE error after headers: does NOT retry
    let r4 = stream_anthropic(
        &model,
        &ctx,
        Some(&AnthropicOptions {
            base: StreamOptions {
                api_key: Some("test-key".to_string()),
                ..Default::default()
            },
            ..Default::default()
        }),
    )
    .result()
    .await;
    assert_eq!(r4.stop_reason, StopReason::Error);

    let captured = state.captured.lock().unwrap();
    assert_eq!(captured.len(), 5);
    // Tools are deterministically sorted: ["ordinary", "preferred", "required"]
    // Req 1: [None, strict: true, strict: true]
    assert_eq!(captured[0].body["tools"][0]["name"], json!("ordinary"));
    assert!(captured[0].body["tools"][0].get("strict").is_none());
    assert_eq!(captured[0].body["tools"][1]["name"], json!("preferred"));
    assert_eq!(captured[0].body["tools"][1]["strict"], json!(true));
    assert_eq!(captured[0].body["tools"][2]["name"], json!("required"));
    assert_eq!(captured[0].body["tools"][2]["strict"], json!(true));
    // Req 2 (fallback): [None, None, strict: true] and cache_control 1h preserved on last tool
    assert!(captured[1].body["tools"][0].get("strict").is_none());
    assert!(captured[1].body["tools"][1].get("strict").is_none());
    assert_eq!(captured[1].body["tools"][2]["strict"], json!(true));
    assert_eq!(
        captured[1].body["tools"][2]["cache_control"],
        json!({ "type": "ephemeral", "ttl": "1h" })
    );
    // Req 3 (remembered session): [None, None, strict: true]
    assert!(captured[2].body["tools"][0].get("strict").is_none());
    assert!(captured[2].body["tools"][1].get("strict").is_none());
    assert_eq!(captured[2].body["tools"][2]["strict"], json!(true));
    // Req 4 (other session): [None, strict: true, strict: true]
    assert!(captured[3].body["tools"][0].get("strict").is_none());
    assert_eq!(captured[3].body["tools"][1]["strict"], json!(true));
    assert_eq!(captured[3].body["tools"][2]["strict"], json!(true));

    cleanup_session_resources(None);
}

// ===========================================================================
// 6. Message Threads, HTTP Retry, and AbortSignal
// ===========================================================================

#[tokio::test]
async fn message_threads_create_continue_retry_and_disable_on_unsupported() {
    cleanup_anthropic_thread_state(None);

    let sse_reply = |id: &str, text: &str| {
        MockAnthropicResponse::sse(&[
            (
                "message_start",
                json!({
                    "type": "message_start",
                    "message": { "id": id, "model": "claude-sonnet-4-6", "usage": { "input_tokens": 10, "output_tokens": 0 } }
                }),
            ),
            (
                "content_block_start",
                json!({ "type": "content_block_start", "index": 0, "content_block": { "type": "text", "text": text } }),
            ),
            (
                "content_block_stop",
                json!({ "type": "content_block_stop", "index": 0 }),
            ),
            (
                "message_delta",
                json!({ "type": "message_delta", "delta": { "stop_reason": "end_turn" }, "usage": { "output_tokens": 5 } }),
            ),
            ("message_stop", json!({ "type": "message_stop" })),
        ])
    };

    let (base_url, state) = start_mock_anthropic_server(vec![
        sse_reply("msg_turn1", "Reply 1"),
        sse_reply("msg_turn2", "Reply 2"),
        // Turn 3: thread_not_found -> retries with create!
        MockAnthropicResponse::thread_error(StatusCode::NOT_FOUND, "thread_not_found", "Expired"),
        sse_reply("msg_turn3", "Reply 3"),
    ])
    .await;

    let mut model = sonnet_model_at(base_url);
    model.anthropic_compat.as_mut().unwrap().supports_message_threads = Some(true);

    let opts = AnthropicOptions {
        base: StreamOptions {
            api_key: Some("test-key".to_string()),
            session_id: Some("thread-sess-1".to_string()),
            ..Default::default()
        },
        ..Default::default()
    };

    // Turn 1: thread create
    let ctx1 = normalize_context(&Context {
        system_prompt: Some("Sys".to_string()),
        messages: vec![Message::User(UserMessage::text("Hello 1", 1))],
        tools: None,
    });
    let r1 = stream_anthropic(&model, &ctx1, Some(&opts)).result().await;
    assert_eq!(r1.stop_reason, StopReason::Stop);

    // Turn 2: thread continue with only delta user message, omitting system
    let ctx2 = normalize_context(&Context {
        system_prompt: Some("Sys".to_string()),
        messages: vec![
            Message::User(UserMessage::text("Hello 1", 1)),
            Message::Assistant(r1),
            Message::User(UserMessage::text("Hello 2", 3)),
        ],
        tools: None,
    });
    let r2 = stream_anthropic(&model, &ctx2, Some(&opts)).result().await;
    assert_eq!(r2.stop_reason, StopReason::Stop);

    // Turn 3: thread_not_found -> resends full request with thread.type = "create"
    let mut ctx3 = ctx2.clone();
    ctx3.messages.push(Message::Assistant(r2));
    ctx3.messages.push(Message::User(UserMessage::text("Hello 3", 5)));
    let r3 = stream_anthropic(&model, &ctx3, Some(&opts)).result().await;
    assert_eq!(r3.stop_reason, StopReason::Stop);
    assert_eq!(
        r3.diagnostics.as_ref().and_then(|d| d.first()).map(|d| d.diagnostic_type.as_str()),
        Some("anthropic_thread_fallback")
    );

    let captured = state.captured.lock().unwrap();
    assert_eq!(captured.len(), 4);
    assert_eq!(captured[0].body["thread"], json!({ "type": "create" }));
    assert!(captured[0].body.get("system").is_some());

    assert_eq!(
        captured[1].body["thread"],
        json!({ "type": "continue", "previous_message_id": "msg_turn1" })
    );
    assert!(captured[1].body.get("system").is_none());
    assert_eq!(captured[1].body["messages"].as_array().unwrap().len(), 1);

    assert_eq!(
        captured[2].body["thread"],
        json!({ "type": "continue", "previous_message_id": "msg_turn2" })
    );
    assert_eq!(captured[3].body["thread"], json!({ "type": "create" }));
    assert_eq!(captured[3].body["messages"].as_array().unwrap().len(), 5);

    cleanup_anthropic_thread_state(None);
}

#[tokio::test]
async fn anthropic_http_retry_and_abort_signal_and_inline_tool_changes() {
    let (base_url, state) = start_mock_anthropic_server(vec![
        MockAnthropicResponse {
            status: StatusCode::TOO_MANY_REQUESTS,
            headers: vec![("retry-after-ms".to_string(), "15".to_string())],
            body: r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#
                .to_string(),
            delay_ms: None,
        },
        minimal_sse_response(),
        MockAnthropicResponse {
            status: StatusCode::OK,
            headers: vec![("content-type".to_string(), "text/event-stream".to_string())],
            body: minimal_sse_response().body,
            delay_ms: Some(400),
        },
    ])
    .await;

    let mut model = sonnet_model_at(base_url);
    model.anthropic_compat.as_mut().unwrap().supports_mid_convo_system_messages = Some(true);
    model.anthropic_compat.as_mut().unwrap().supports_mid_convo_tool_changes = Some(true);

    let mut ctx = normalize_context(&Context {
        system_prompt: Some("Initial".to_string()),
        messages: vec![Message::User(UserMessage::text("Hi", 1))],
        tools: Some(vec![make_tool("alpha", None)]),
    });
    ctx.messages.push(Message::System(SystemMessage {
        content: SystemContent::Text(String::new()),
        sections: None,
        tools_added: Some(vec![make_tool("beta", None)]),
        tools_removed: None,
        timestamp: 2,
    }));

    // 1. Retries 429 and sends inline-tools beta + deferred placeholder
    let r1 = stream_anthropic_simple(
        &model,
        &ctx,
        Some(&SimpleStreamOptions {
            base: StreamOptions {
                api_key: Some("test-key".to_string()),
                max_retries: Some(1),
                ..Default::default()
            },
            ..Default::default()
        }),
    )
    .result()
    .await;
    assert_eq!(r1.stop_reason, StopReason::Stop);

    {
        let captured = state.captured.lock().unwrap();
        assert_eq!(captured.len(), 2);
        assert!(captured[1]
            .headers
            .get("anthropic-beta")
            .is_some_and(|b| b.contains("inline-tools-2026-09-15")));
        assert!(captured[1].body.get("betas").is_none()); // Stripped from wire body into header!
        let tools = captured[1].body["tools"].as_array().unwrap();
        assert_eq!(
            tools.last().unwrap()["name"],
            json!("__pi_deferred_placeholder__")
        );
    }

    // 2. AbortSignal cancels in-flight Anthropic stream
    let ctrl = AbortController::new();
    let s = stream_anthropic_simple(
        &model,
        &user_transcript("wait"),
        Some(&SimpleStreamOptions {
            base: StreamOptions {
                api_key: Some("test-key".to_string()),
                signal: Some(ctrl.signal()),
                ..Default::default()
            },
            ..Default::default()
        }),
    );
    tokio::time::sleep(std::time::Duration::from_millis(40)).await;
    ctrl.abort();
    let aborted = s.result().await;
    assert_eq!(aborted.stop_reason, StopReason::Aborted);
}

// ===========================================================================
// 7. Tier B: Opt-in Live Cloud API Test (#[ignore])
// ===========================================================================

#[tokio::test]
#[ignore = "requires live ANTHROPIC_API_KEY"]
async fn live_anthropic_messages_streaming() {
    let api_key = std::env::var("ANTHROPIC_API_KEY").expect("ANTHROPIC_API_KEY must be set");
    let model = get_model("anthropic", "claude-sonnet-4-6").expect("claude-sonnet-4-6");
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

// ===========================================================================
// 8. Wave 1: DeepSeek Anthropic Preset, Prefix KV Cache Maximization & SSE Watchdog
// ===========================================================================

fn count_cache_control_markers(value: &Value) -> usize {
    match value {
        Value::Array(arr) => arr.iter().map(count_cache_control_markers).sum(),
        Value::Object(map) => {
            let own = usize::from(map.contains_key("cache_control"));
            own + map
                .values()
                .map(count_cache_control_markers)
                .sum::<usize>()
        }
        _ => 0,
    }
}

#[test]
fn deepseek_anthropic_preset_config_and_existing_models_intact() {
    // Existing OpenAI-compat DeepSeek presets remain intact
    let legacy_chat = get_model("deepseek", "deepseek-chat").expect("legacy deepseek-chat");
    assert_eq!(legacy_chat.api, known_api::OPENAI_COMPLETIONS);
    let legacy_reasoner =
        get_model("deepseek", "deepseek-reasoner").expect("legacy deepseek-reasoner");
    assert_eq!(legacy_reasoner.api, known_api::OPENAI_COMPLETIONS);

    // New DeepSeek Anthropic 400K / 128K preset
    let ds_chat = deepseek_anthropic_model("deepseek-chat");
    assert_eq!(ds_chat.id, "deepseek-chat");
    assert_eq!(ds_chat.api, known_api::ANTHROPIC_MESSAGES);
    assert_eq!(ds_chat.provider, "deepseek");
    assert_eq!(ds_chat.base_url, DEEPSEEK_ANTHROPIC_BASE_URL);
    assert_eq!(ds_chat.base_url, "https://api.deepseek.com/anthropic");
    assert_eq!(ds_chat.context_window, DEEPSEEK_ANTHROPIC_CONTEXT_WINDOW);
    assert_eq!(ds_chat.context_window, 400_000);
    assert_eq!(ds_chat.max_tokens, DEEPSEEK_ANTHROPIC_MAX_TOKENS);
    assert_eq!(ds_chat.max_tokens, 128_000);
    assert!(!ds_chat.reasoning);
    assert!((ds_chat.cost.input - 0.27).abs() < 1e-9);
    assert!((ds_chat.cost.output - 1.1).abs() < 1e-9);
    assert!((ds_chat.cost.cache_read - 0.07).abs() < 1e-9);

    let compat = get_anthropic_compat(&ds_chat);
    assert!(compat.supports_cache_control_on_tools);
    assert!(!compat.supports_long_cache_retention);
    assert!(compat.allow_empty_signature);
    assert!(!compat.supports_message_threads);

    let ds_reasoner = deepseek_anthropic_model("deepseek-reasoner");
    assert_eq!(ds_reasoner.id, "deepseek-reasoner");
    assert_eq!(ds_reasoner.api, known_api::ANTHROPIC_MESSAGES);
    assert_eq!(ds_reasoner.context_window, 400_000);
    assert_eq!(ds_reasoner.max_tokens, 128_000);
    assert!(ds_reasoner.reasoning);
    assert!((ds_reasoner.cost.input - 0.55).abs() < 1e-9);
    assert!((ds_reasoner.cost.output - 2.19).abs() < 1e-9);
    assert!((ds_reasoner.cost.cache_read - 0.14).abs() < 1e-9);

    let reasoner_compat = get_anthropic_compat(&ds_reasoner);
    assert!(reasoner_compat.supports_cache_control_on_tools);
    assert!(!reasoner_compat.supports_long_cache_retention);
    assert!(reasoner_compat.allow_empty_signature);
    assert!(!reasoner_compat.supports_message_threads);
    assert!(
        !reasoner_compat.supports_temperature,
        "deepseek-reasoner should omit temperature on Anthropic endpoint"
    );
}

#[test]
fn deepseek_reasoner_anthropic_never_disables_thinking_omits_temperature_and_replays_thinking() {
    let reasoner = deepseek_anthropic_model("deepseek-reasoner");

    // 1. Even when stream_simple passes thinking_enabled: Some(false) (because caller left
    //    SimpleStreamOptions.reasoning == None), build_params MUST NOT emit thinking: { type: "disabled" }
    //    and MUST omit temperature.
    let opts_default = AnthropicOptions {
        base: StreamOptions {
            temperature: Some(0.6),
            cache_retention: Some(CacheRetention::Short),
            ..Default::default()
        },
        thinking_enabled: Some(false),
        ..Default::default()
    };
    let built_default = build_params(
        &reasoner,
        &user_transcript("Solve 17 * 23"),
        false,
        Some(&opts_default),
        false,
        false,
    )
    .expect("build_params default");
    assert!(
        built_default.params.get("thinking").is_none(),
        "deepseek-reasoner must NOT send thinking={{type:disabled}}, got: {:?}",
        built_default.params.get("thinking")
    );
    assert!(
        built_default.params.get("temperature").is_none(),
        "deepseek-reasoner must omit temperature, got: {:?}",
        built_default.params.get("temperature")
    );

    // 2. Turn 2 replay preserves Thinking (even with empty signature via allow_empty_signature) + ToolCall + ToolResult
    let turn2_ctx = normalize_context(&Context {
        system_prompt: Some("Be precise.".to_string()),
        messages: vec![
            Message::User(UserMessage::text("Compute margin", 1)),
            Message::Assistant(AssistantMessage {
                content: vec![
                    ContentBlock::Thinking(ThinkingContent {
                        thinking: "Let me call calc_margin first.".to_string(),
                        thinking_signature: None,
                        redacted: None,
                    }),
                    ContentBlock::ToolCall(ToolCall::new(
                        "call_ds_1",
                        "calc_margin",
                        json!({ "gross_revenue": 100 }).as_object().unwrap().clone(),
                    )),
                ],
                api: known_api::ANTHROPIC_MESSAGES.to_string(),
                provider: "deepseek".to_string(),
                model: "deepseek-reasoner".to_string(),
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
                tool_call_id: "call_ds_1".to_string(),
                tool_name: "calc_margin".to_string(),
                content: vec![UserContentBlock::text(r#"{"net":92}"#)],
                details: None,
                usage: None,
                is_error: false,
                timestamp: 3,
                duration_ms: None,
            }),
        ],
        tools: Some(vec![make_tool("calc_margin", None)]),
    });
    let built_t2 = build_params(
        &reasoner,
        &turn2_ctx,
        false,
        Some(&opts_default),
        false,
        false,
    )
    .expect("build_params turn 2");
    let asst_blocks = built_t2.params["messages"][1]["content"]
        .as_array()
        .expect("assistant content array");
    assert_eq!(asst_blocks.len(), 2);
    assert_eq!(asst_blocks[0]["type"], json!("thinking"));
    assert_eq!(
        asst_blocks[0]["thinking"],
        json!("Let me call calc_margin first.")
    );
    assert_eq!(asst_blocks[0]["signature"], json!(""));
    assert_eq!(asst_blocks[1]["type"], json!("tool_use"));
    assert_eq!(asst_blocks[1]["name"], json!("calc_margin"));
}

#[test]
fn deepseek_flash_preset_and_dsh_thinking_effort_serialization() {
    assert_eq!(DEEPSEEK_ANTHROPIC_DEFAULT_MODEL, "deepseek-flash");

    let flash = deepseek_anthropic_model(DEEPSEEK_ANTHROPIC_DEFAULT_MODEL);
    assert_eq!(flash.id, "deepseek-flash");
    assert_eq!(flash.api, known_api::ANTHROPIC_MESSAGES);
    assert_eq!(flash.provider, "deepseek");
    assert_eq!(flash.base_url, DEEPSEEK_ANTHROPIC_BASE_URL);
    assert!(flash.reasoning);
    assert_eq!(flash.context_window, 400_000);
    assert_eq!(flash.max_tokens, 128_000);
    assert!((flash.cost.input - 0.3).abs() < 1e-9);
    assert!((flash.cost.output - 1.2).abs() < 1e-9);
    assert!((flash.cost.cache_read - 0.006).abs() < 1e-9);
    let flash_compat = get_anthropic_compat(&flash);
    assert!(flash_compat.allow_empty_signature);
    assert!(flash_compat.supports_cache_control_on_tools);
    assert!(!flash_compat.supports_long_cache_retention);

    // 1. Exact effort mapping
    assert_eq!(map_deepseek_thinking_effort(ThinkingLevel::Minimal), AnthropicEffort::Low);
    assert_eq!(map_deepseek_thinking_effort(ThinkingLevel::Low), AnthropicEffort::Low);
    assert_eq!(map_deepseek_thinking_effort(ThinkingLevel::Medium), AnthropicEffort::High);
    assert_eq!(map_deepseek_thinking_effort(ThinkingLevel::High), AnthropicEffort::High);
    assert_eq!(map_deepseek_thinking_effort(ThinkingLevel::Xhigh), AnthropicEffort::High);
    assert_eq!(map_deepseek_thinking_effort(ThinkingLevel::Max), AnthropicEffort::Max);

    let ctx = user_transcript("Solve 17 * 23");

    // 2. Default stream_simple (reasoning: None) on deepseek-flash -> thinking enabled + effort high, no temperature
    let mut default_simple = SimpleStreamOptions::default();
    default_simple.base.temperature = Some(0.7);
    let default_opts = build_simple_anthropic_options(&flash, &ctx, None, Some(&default_simple));
    let built_default =
        build_params(&flash, &ctx, false, Some(&default_opts), false, false).unwrap();
    assert_eq!(built_default.params["thinking"], json!({ "type": "enabled" }));
    assert_eq!(built_default.params["output_config"], json!({ "effort": "high" }));
    assert!(
        built_default.params.get("temperature").is_none(),
        "temperature must be omitted when deepseek-flash thinking is enabled"
    );

    // Direct build_params with options=None also defaults deepseek-flash to enabled + high
    let built_none = build_params(&flash, &ctx, false, None, false, false).unwrap();
    assert_eq!(built_none.params["thinking"], json!({ "type": "enabled" }));
    assert_eq!(built_none.params["output_config"], json!({ "effort": "high" }));

    // 3. All ThinkingLevel tiers emit exact DSH wire JSON (no budget_tokens / no display / no temperature)
    for (level, expected_effort) in [
        (ThinkingLevel::Minimal, "low"),
        (ThinkingLevel::Low, "low"),
        (ThinkingLevel::Medium, "high"),
        (ThinkingLevel::High, "high"),
        (ThinkingLevel::Xhigh, "high"),
        (ThinkingLevel::Max, "max"),
    ] {
        let mut s_opts = SimpleStreamOptions::default().with_reasoning(level);
        s_opts.base.temperature = Some(0.5);
        let a_opts = build_simple_anthropic_options(&flash, &ctx, None, Some(&s_opts));
        let built = build_params(&flash, &ctx, false, Some(&a_opts), false, false).unwrap();
        assert_eq!(
            built.params["thinking"],
            json!({ "type": "enabled" }),
            "level {level:?} must emit clean thinking={{type:enabled}}"
        );
        assert_eq!(
            built.params["output_config"],
            json!({ "effort": expected_effort }),
            "level {level:?} effort mismatch"
        );
        assert!(
            built.params.get("temperature").is_none(),
            "level {level:?} must omit temperature"
        );
    }

    // 4. Explicit Off (thinking_enabled: Some(false)) emits thinking: { type: "disabled" } and omits output_config
    let off_opts = AnthropicOptions {
        base: StreamOptions {
            temperature: Some(0.4),
            ..Default::default()
        },
        thinking_enabled: Some(false),
        ..Default::default()
    };
    let built_off = build_params(&flash, &ctx, false, Some(&off_opts), false, false).unwrap();
    assert_eq!(built_off.params["thinking"], json!({ "type": "disabled" }));
    assert!(
        built_off.params.get("output_config").is_none(),
        "output_config must be omitted when thinking is disabled"
    );

    // 5. Non-DeepSeek Anthropic (claude-sonnet-4-6) remains completely unchanged (budget_tokens + display, no output_config)
    let sonnet = get_model("anthropic", "claude-sonnet-4-6").unwrap();
    let sonnet_simple = SimpleStreamOptions::default().with_reasoning(ThinkingLevel::High);
    let sonnet_opts = build_simple_anthropic_options(&sonnet, &ctx, None, Some(&sonnet_simple));
    let built_sonnet = build_params(&sonnet, &ctx, false, Some(&sonnet_opts), false, false).unwrap();
    assert_eq!(built_sonnet.params["thinking"]["type"], json!("enabled"));
    assert!(built_sonnet.params["thinking"].get("budget_tokens").is_some());
    assert_eq!(built_sonnet.params["thinking"]["display"], json!("summarized"));
    assert!(built_sonnet.params.get("output_config").is_none());
}

#[test]
fn deterministic_lexicographic_tool_sorting_and_kv_cache_breakpoints() {
    let model = deepseek_anthropic_model("deepseek-chat");

    let tools_order_a = vec![
        make_tool("zeta_tool", None),
        make_tool("alpha_tool", None),
        make_tool("mu_tool", None),
    ];
    let tools_order_b = vec![
        make_tool("mu_tool", None),
        make_tool("zeta_tool", None),
        make_tool("alpha_tool", None),
    ];

    let make_ctx = |tools: Vec<Tool>| {
        normalize_context(&Context {
            system_prompt: Some("You are a deterministic coding agent.".to_string()),
            messages: vec![
                Message::User(UserMessage::text("Check the file.", 1)),
                Message::Assistant(AssistantMessage {
                    content: vec![ContentBlock::ToolCall(ToolCall::new(
                        "call_1",
                        "alpha_tool",
                        json!({ "value": "main.rs" }).as_object().unwrap().clone(),
                    ))],
                    api: known_api::ANTHROPIC_MESSAGES.to_string(),
                    provider: "deepseek".to_string(),
                    model: "deepseek-chat".to_string(),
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
                    tool_call_id: "call_1".to_string(),
                    tool_name: "alpha_tool".to_string(),
                    content: vec![UserContentBlock::text("fn main() {}")],
                    details: None,
                    usage: None,
                    is_error: false,
                    timestamp: 3,
                    duration_ms: None,
                }),
            ],
            tools: Some(tools),
        })
    };

    let opts = AnthropicOptions {
        base: StreamOptions {
            cache_retention: Some(CacheRetention::Short),
            ..Default::default()
        },
        ..Default::default()
    };

    let built_a = build_params(&model, &make_ctx(tools_order_a), false, Some(&opts), false, false)
        .expect("build_params a");
    let built_b = build_params(&model, &make_ctx(tools_order_b), false, Some(&opts), false, false)
        .expect("build_params b");

    // 1. Lexicographic tool order & byte-stable JSON prefix across arbitrary input tool orders
    let names_a: Vec<&str> = built_a.params["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names_a, vec!["alpha_tool", "mu_tool", "zeta_tool"]);
    assert_eq!(
        serde_json::to_string(&built_a.params).unwrap(),
        serde_json::to_string(&built_b.params).unwrap(),
        "Serialized request payload must be byte-identical regardless of input tool order"
    );

    // 2. Three clean cache_control breakpoints:
    //    (a) last system block, (b) last tool definition, (c) last content block of last user/tool-result message
    let expected_cc = json!({ "type": "ephemeral" });
    assert_eq!(
        built_a.params["system"].as_array().unwrap().last().unwrap()["cache_control"],
        expected_cc
    );
    assert!(built_a.params["tools"][0].get("cache_control").is_none());
    assert!(built_a.params["tools"][1].get("cache_control").is_none());
    assert_eq!(built_a.params["tools"][2]["cache_control"], expected_cc);
    let last_msg = built_a.params["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(last_msg["role"], json!("user"));
    assert_eq!(
        last_msg["content"].as_array().unwrap().last().unwrap()["cache_control"],
        expected_cc
    );
    assert_eq!(count_cache_control_markers(&built_a.params), 3);

    // 3. OAuth mode with 2 system blocks + tools + messages must place cache_control on LAST system block
    //    only and never exceed ANTHROPIC_MAX_CACHE_BREAKPOINTS (4)
    let sonnet = get_model("anthropic", "claude-sonnet-4-6").unwrap();
    let oauth_built = build_params(
        &sonnet,
        &make_ctx(vec![make_tool("z", None), make_tool("a", None)]),
        true,
        Some(&opts),
        false,
        false,
    )
    .expect("oauth build_params");
    let sys_arr = oauth_built.params["system"].as_array().unwrap();
    assert_eq!(sys_arr.len(), 2);
    assert!(
        sys_arr[0].get("cache_control").is_none(),
        "OAuth first system block should not consume an extra breakpoint when user system block exists"
    );
    assert_eq!(sys_arr[1]["cache_control"], expected_cc);
    assert!(
        count_cache_control_markers(&oauth_built.params) <= ANTHROPIC_MAX_CACHE_BREAKPOINTS,
        "Total cache_control breakpoints must never exceed 4"
    );
    assert_eq!(count_cache_control_markers(&oauth_built.params), 3);

    // 4. CacheRetention::None emits zero cache_control markers
    let none_opts = AnthropicOptions {
        base: StreamOptions {
            cache_retention: Some(CacheRetention::None),
            ..Default::default()
        },
        ..Default::default()
    };
    let no_cache = build_params(
        &model,
        &make_ctx(vec![make_tool("z", None), make_tool("a", None)]),
        false,
        Some(&none_opts),
        false,
        false,
    )
    .expect("no-cache build_params");
    assert_eq!(count_cache_control_markers(&no_cache.params), 0);
}

#[tokio::test]
async fn anthropic_usage_cache_read_and_write_parsed_from_start_and_delta() {
    let sse = MockAnthropicResponse::sse(&[
        (
            "message_start",
            json!({
                "type": "message_start",
                "message": {
                    "id": "msg_cache_usage",
                    "type": "message",
                    "role": "assistant",
                    "model": "deepseek-chat",
                    "usage": {
                        "input_tokens": 500,
                        "output_tokens": 1,
                        "cache_read_input_tokens": 4000,
                        "cache_creation_input_tokens": 200
                    }
                }
            }),
        ),
        (
            "content_block_start",
            json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": { "type": "text", "text": "" }
            }),
        ),
        (
            "content_block_delta",
            json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": { "type": "text_delta", "text": "cached ok" }
            }),
        ),
        (
            "content_block_stop",
            json!({ "type": "content_block_stop", "index": 0 }),
        ),
        (
            "message_delta",
            json!({
                "type": "message_delta",
                "delta": { "stop_reason": "end_turn" },
                "usage": {
                    "input_tokens": 500,
                    "output_tokens": 25,
                    "cache_read_input_tokens": 4200,
                    "cache_creation_input_tokens": 300
                }
            }),
        ),
        ("message_stop", json!({ "type": "message_stop" })),
    ]);

    let (base_url, _) = start_mock_anthropic_server(vec![sse]).await;
    let mut model = deepseek_anthropic_model("deepseek-chat");
    model.base_url = base_url;

    let msg = stream_anthropic(
        &model,
        &user_transcript("hello"),
        Some(&AnthropicOptions {
            base: StreamOptions {
                api_key: Some("ds-test-key".to_string()),
                ..Default::default()
            },
            ..Default::default()
        }),
    )
    .result()
    .await;

    assert_eq!(msg.stop_reason, StopReason::Stop);
    assert_eq!(msg.usage.input, 500);
    assert_eq!(msg.usage.output, 25);
    assert_eq!(msg.usage.cache_read, 4200);
    assert_eq!(msg.usage.cache_write, 300);
    assert_eq!(msg.usage.total_tokens, 500 + 25 + 4200 + 300);
    assert!(msg.usage.cost.cache_read > 0.0);
}

#[tokio::test]
async fn anthropic_sse_idle_watchdog_times_out_stalled_stream_as_retryable() {
    let app = Router::new().route(
        "/v1/messages",
        post(|| async {
            let chunk_stream = futures_util::stream::unfold(0u8, |step| async move {
                match step {
                    0 => {
                        let initial = format!(
                            "event: message_start\ndata: {}\n\n",
                            json!({
                                "type": "message_start",
                                "message": {
                                    "id": "msg_stalled",
                                    "type": "message",
                                    "role": "assistant",
                                    "model": "claude-sonnet-4-6",
                                    "usage": { "input_tokens": 10, "output_tokens": 0 }
                                }
                            })
                        );
                        Some((Ok::<_, std::io::Error>(axum::body::Bytes::from(initial)), 1))
                    }
                    1 => {
                        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                        None
                    }
                    _ => None,
                }
            });
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/event-stream")
                .body(axum::body::Body::from_stream(chunk_stream))
                .unwrap()
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let model = sonnet_model_at(format!("http://{addr}"));
    let started = std::time::Instant::now();
    let msg = stream_anthropic(
        &model,
        &user_transcript("stall"),
        Some(&AnthropicOptions {
            base: StreamOptions {
                api_key: Some("test-key".to_string()),
                max_retries: Some(0),
                ..Default::default()
            },
            sse_idle_timeout_ms: Some(120),
            ..Default::default()
        }),
    )
    .result()
    .await;
    let elapsed = started.elapsed();

    assert_eq!(msg.stop_reason, StopReason::Error);
    assert!(
        elapsed < std::time::Duration::from_millis(1200),
        "SSE idle watchdog should abort stalled stream promptly, took {elapsed:?}"
    );
    let err = msg.error_message.as_deref().unwrap_or("");
    assert!(
        err.to_lowercase().contains("idle timeout"),
        "expected idle timeout error, got: {err}"
    );
    assert!(
        is_retryable_assistant_error(&msg),
        "SSE idle timeout error must be classified as retryable, got: {err}"
    );
}

#[tokio::test]
#[ignore = "requires live DEEPSEEK_API_KEY"]
async fn live_deepseek_anthropic_messages_streaming() {
    let api_key = std::env::var("DEEPSEEK_API_KEY").expect("DEEPSEEK_API_KEY must be set");
    let model = deepseek_anthropic_model("deepseek-chat");

    // Large deterministic prefix (~1,200+ tokens) so DeepSeek prefix KV cache activates across turns
    let mut long_system = String::from(
        "You are XGbot, a concise Rust engineering assistant. Always call the requested tool when asked.\n",
    );
    for idx in 0..80 {
        long_system.push_str(&format!(
            "Guideline #{idx}: Maintain deterministic tool ordering, strict prefix caching, and accurate telemetry across long-horizon multi-turn tasks.\n"
        ));
    }

    let tools = vec![
        Tool::new(
            "zeta_noop",
            "Unused helper tool for sorting check",
            json!({
                "type": "object",
                "properties": { "note": { "type": "string" } },
                "required": ["note"]
            }),
        ),
        Tool::new(
            "get_weather",
            "Returns the current weather for a city",
            json!({
                "type": "object",
                "properties": { "city": { "type": "string" } },
                "required": ["city"]
            }),
        ),
    ];

    // Turn 1: trigger tool call
    let turn1_ctx = Context {
        system_prompt: Some(long_system.clone()),
        messages: vec![Message::User(UserMessage::text(
            "Call get_weather for Tokyo now.",
            1,
        ))],
        tools: Some(tools.clone()),
    };

    let msg1 = stream_simple(
        &model,
        &turn1_ctx,
        Some(
            &SimpleStreamOptions::default()
                .with_api_key(api_key.clone())
                .with_cache_retention(CacheRetention::Short),
        ),
    )
    .unwrap()
    .result()
    .await;

    eprintln!(
        "[live DeepSeek Anthropic Turn 1] stop={:?} input={} output={} cache_read={} cache_write={} total={}",
        msg1.stop_reason,
        msg1.usage.input,
        msg1.usage.output,
        msg1.usage.cache_read,
        msg1.usage.cache_write,
        msg1.usage.total_tokens,
    );
    assert_eq!(
        msg1.stop_reason,
        StopReason::ToolUse,
        "Turn 1 error: {:?}",
        msg1.error_message
    );
    let tc = msg1
        .content
        .iter()
        .find_map(|b| match b {
            ContentBlock::ToolCall(c) => Some(c.clone()),
            _ => None,
        })
        .expect("Turn 1 must contain a tool_use block");
    assert_eq!(tc.name, "get_weather");

    // Turn 2: replay assistant tool_use + tool_result with identical system/tools prefix
    let turn2_ctx = Context {
        system_prompt: Some(long_system),
        messages: vec![
            Message::User(UserMessage::text("Call get_weather for Tokyo now.", 1)),
            Message::Assistant(msg1),
            Message::ToolResult(ToolResultMessage {
                tool_call_id: tc.id,
                tool_name: tc.name,
                content: vec![UserContentBlock::text(r#"{"temp_c":22,"condition":"sunny"}"#)],
                details: None,
                usage: None,
                is_error: false,
                timestamp: 2,
                duration_ms: None,
            }),
        ],
        tools: Some(tools),
    };

    let msg2 = stream_simple(
        &model,
        &turn2_ctx,
        Some(
            &SimpleStreamOptions::default()
                .with_api_key(api_key)
                .with_cache_retention(CacheRetention::Short),
        ),
    )
    .unwrap()
    .result()
    .await;

    eprintln!(
        "[live DeepSeek Anthropic Turn 2] stop={:?} input={} output={} cache_read={} cache_write={} total={}",
        msg2.stop_reason,
        msg2.usage.input,
        msg2.usage.output,
        msg2.usage.cache_read,
        msg2.usage.cache_write,
        msg2.usage.total_tokens,
    );
    assert_eq!(
        msg2.stop_reason,
        StopReason::Stop,
        "Turn 2 error: {:?}",
        msg2.error_message
    );
    let reply_text: String = msg2
        .content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        reply_text.contains("22") || reply_text.to_lowercase().contains("sunny"),
        "unexpected Turn 2 reply: {reply_text}"
    );
}

#[tokio::test]
#[ignore = "requires live DEEPSEEK_API_KEY"]
async fn live_deepseek_reasoner_anthropic_tool_calling() {
    let api_key = std::env::var("DEEPSEEK_API_KEY").expect("DEEPSEEK_API_KEY must be set");
    let model = deepseek_anthropic_model("deepseek-reasoner");

    // Large deterministic prefix (~1,200+ tokens) so DeepSeek prefix KV cache activates across turns
    let mut long_system = String::from(
        "You are XGbot's document & quantitative specialist running deepseek-reasoner. Always call the provided calculator tool to verify multi-step arithmetic before giving the final answer.\n",
    );
    for idx in 0..80 {
        long_system.push_str(&format!(
            "Audit Rule #{idx}: Reconcile all financial figures via tool calls, preserve exact rounding, and report exact verified numbers.\n"
        ));
    }

    let tools = vec![Tool::new(
        "calc_margin",
        "Computes exact net revenue and margin percentage given gross revenue, discount rate, and cost",
        json!({
            "type": "object",
            "properties": {
                "gross_revenue": { "type": "number" },
                "discount_rate": { "type": "number" },
                "cost": { "type": "number" }
            },
            "required": ["gross_revenue", "discount_rate", "cost"]
        }),
    )];

    let user_prompt = "A fund has gross revenue of 1250000, a discount rate of 0.08, and cost of 715000. Call calc_margin ONCE with those exact arguments. After receiving the tool result, do NOT call any further tools — immediately report the exact net_revenue and margin_pct.";

    // Turn 1: default stream_simple invocation (same path as AgentSession / SubagentTool)
    let turn1_ctx = Context {
        system_prompt: Some(long_system.clone()),
        messages: vec![Message::User(UserMessage::text(user_prompt, 1))],
        tools: Some(tools.clone()),
    };

    let t1_payload = Arc::new(Mutex::new(None::<Value>));
    let t1_payload_c = Arc::clone(&t1_payload);
    let mut opts1 = SimpleStreamOptions::default()
        .with_api_key(api_key.clone())
        .with_cache_retention(CacheRetention::Short);
    opts1.base.on_payload = Some(Arc::new(move |payload, _| {
        *t1_payload_c.lock().unwrap() = Some(payload);
        None
    }));

    let msg1 = stream_simple(&model, &turn1_ctx, Some(&opts1))
        .unwrap()
        .result()
        .await;

    let thinking_blocks_t1: Vec<&ThinkingContent> = msg1
        .content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Thinking(t) => Some(t),
            _ => None,
        })
        .collect();
    let tool_calls_t1: Vec<&ToolCall> = msg1
        .content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::ToolCall(c) => Some(c),
            _ => None,
        })
        .collect();
    eprintln!(
        "[live deepseek-reasoner Anthropic Turn 1] stop={:?} blocks={} thinking_blocks={} thinking_chars={} sig_present={} tool_calls={} input={} output={} cache_read={} cache_write={} total={} err={:?}",
        msg1.stop_reason,
        msg1.content.len(),
        thinking_blocks_t1.len(),
        thinking_blocks_t1.iter().map(|t| t.thinking.len()).sum::<usize>(),
        thinking_blocks_t1.iter().any(|t| t.thinking_signature.as_deref().is_some_and(|s| !s.is_empty())),
        tool_calls_t1.len(),
        msg1.usage.input,
        msg1.usage.output,
        msg1.usage.cache_read,
        msg1.usage.cache_write,
        msg1.usage.total_tokens,
        msg1.error_message,
    );
    if let Some(p1) = t1_payload.lock().unwrap().as_ref() {
        eprintln!(
            "[live deepseek-reasoner Turn 1 payload keys] thinking={:?} temperature={:?} max_tokens={:?}",
            p1.get("thinking"),
            p1.get("temperature"),
            p1.get("max_tokens"),
        );
    }

    assert_eq!(
        msg1.stop_reason,
        StopReason::ToolUse,
        "Turn 1 failed: {:?}",
        msg1.error_message
    );
    assert!(
        !thinking_blocks_t1.is_empty(),
        "deepseek-reasoner Turn 1 should stream a Thinking block"
    );
    let tc = tool_calls_t1
        .first()
        .expect("Turn 1 must contain a calc_margin tool_use block")
        .to_owned()
        .clone();
    assert_eq!(tc.name, "calc_margin");

    // Turn 2: replay exact Turn 1 AssistantMessage (including Thinking + ToolCall) + ToolResult
    let turn2_ctx = Context {
        system_prompt: Some(long_system),
        messages: vec![
            Message::User(UserMessage::text(user_prompt, 1)),
            Message::Assistant(msg1),
            Message::ToolResult(ToolResultMessage {
                tool_call_id: tc.id,
                tool_name: tc.name,
                content: vec![UserContentBlock::text(
                    r#"{"net_revenue":1150000,"net_profit":435000,"margin_pct":37.8261}"#,
                )],
                details: None,
                usage: None,
                is_error: false,
                timestamp: 2,
                duration_ms: None,
            }),
        ],
        tools: Some(tools),
    };

    let t2_payload = Arc::new(Mutex::new(None::<Value>));
    let t2_payload_c = Arc::clone(&t2_payload);
    let mut opts2 = SimpleStreamOptions::default()
        .with_api_key(api_key)
        .with_cache_retention(CacheRetention::Short);
    opts2.base.on_payload = Some(Arc::new(move |payload, _| {
        *t2_payload_c.lock().unwrap() = Some(payload);
        None
    }));

    let msg2 = stream_simple(&model, &turn2_ctx, Some(&opts2))
        .unwrap()
        .result()
        .await;

    let thinking_blocks_t2: Vec<&ThinkingContent> = msg2
        .content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Thinking(t) => Some(t),
            _ => None,
        })
        .collect();
    let reply_text: String = msg2
        .content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect();
    let cache_denom = msg2.usage.input + msg2.usage.cache_read;
    let cache_hit_pct = if cache_denom > 0 {
        (msg2.usage.cache_read as f64 / cache_denom as f64) * 100.0
    } else {
        0.0
    };
    eprintln!(
        "[live deepseek-reasoner Anthropic Turn 2] stop={:?} thinking_blocks={} input={} output={} cache_read={} cache_write={} cache_hit={:.2}% total={} err={:?}",
        msg2.stop_reason,
        thinking_blocks_t2.len(),
        msg2.usage.input,
        msg2.usage.output,
        msg2.usage.cache_read,
        msg2.usage.cache_write,
        cache_hit_pct,
        msg2.usage.total_tokens,
        msg2.error_message,
    );
    if let Some(p2) = t2_payload.lock().unwrap().as_ref() {
        let replayed_asst = &p2["messages"][1]["content"];
        let replayed_types: Vec<&str> = replayed_asst
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|b| b.get("type").and_then(Value::as_str))
            .collect();
        eprintln!("[live deepseek-reasoner Turn 2 replayed assistant block types] {replayed_types:?}");
    }

    assert_eq!(
        msg2.stop_reason,
        StopReason::Stop,
        "Turn 2 failed: {:?}",
        msg2.error_message
    );
    assert!(
        reply_text.contains("1,150,000") || reply_text.contains("1150000"),
        "expected net_revenue 1,150,000 in reply, got: {reply_text}"
    );
    assert!(
        reply_text.contains("37.8"),
        "expected margin_pct ~37.8% in reply, got: {reply_text}"
    );
    assert!(
        msg2.usage.cache_read > 0,
        "expected Turn 2 cache_read > 0, got {}",
        msg2.usage.cache_read
    );

    // Also verify explicit ThinkingLevel::High + temperature omitted works cleanly on DeepSeek Anthropic
    let mut opts_high = SimpleStreamOptions::default()
        .with_api_key(std::env::var("DEEPSEEK_API_KEY").unwrap())
        .with_cache_retention(CacheRetention::Short)
        .with_reasoning(pi_ai::ThinkingLevel::High);
    opts_high.base.temperature = Some(0.7);
    let high_ctx = Context {
        system_prompt: Some("Reply concisely.".to_string()),
        messages: vec![Message::User(UserMessage::text("What is 19 * 21?", 1))],
        tools: None,
    };
    let msg_high = stream_simple(&model, &high_ctx, Some(&opts_high))
        .unwrap()
        .result()
        .await;
    let high_thinking = msg_high
        .content
        .iter()
        .filter(|b| matches!(b, ContentBlock::Thinking(_)))
        .count();
    eprintln!(
        "[live deepseek-reasoner Anthropic ThinkingLevel::High] stop={:?} thinking_blocks={} input={} output={} err={:?}",
        msg_high.stop_reason,
        high_thinking,
        msg_high.usage.input,
        msg_high.usage.output,
        msg_high.error_message,
    );
    assert_eq!(
        msg_high.stop_reason,
        StopReason::Stop,
        "ThinkingLevel::High failed: {:?}",
        msg_high.error_message
    );
    assert!(high_thinking >= 1, "expected thinking block with ThinkingLevel::High");
}

#[tokio::test]
#[ignore = "requires live DEEPSEEK_API_KEY"]
async fn live_deepseek_flash_anthropic_effort_levels() {
    let api_key = std::env::var("DEEPSEEK_API_KEY").expect("DEEPSEEK_API_KEY must be set");
    let model = deepseek_anthropic_model(DEEPSEEK_ANTHROPIC_DEFAULT_MODEL);

    let hard_prompt = "A portfolio starts at $1,000,000. Year 1: +12.5%, then $40,000 withdrawn. Year 2: -8.0%, then $25,000 added. Year 3: +15.2%. Compute the exact ending value rounded to 2 decimal places.";

    // 1. Low effort
    let low_opts = SimpleStreamOptions::default()
        .with_api_key(api_key.clone())
        .with_reasoning(ThinkingLevel::Low);
    let msg_low = stream_simple(
        &model,
        &Context {
            system_prompt: Some("Compute accurately and give the final dollar amount.".to_string()),
            messages: vec![Message::User(UserMessage::text(hard_prompt, 1))],
            tools: None,
        },
        Some(&low_opts),
    )
    .unwrap()
    .result()
    .await;
    let low_think_chars: usize = msg_low
        .content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Thinking(t) => Some(t.thinking.len()),
            _ => None,
        })
        .sum();
    eprintln!(
        "[live deepseek-flash low] stop={:?} think_chars={} in={} out={} err={:?}",
        msg_low.stop_reason, low_think_chars, msg_low.usage.input, msg_low.usage.output, msg_low.error_message
    );
    assert_eq!(msg_low.stop_reason, StopReason::Stop, "low err: {:?}", msg_low.error_message);
    assert!(low_think_chars > 0, "expected thinking block on low effort");

    // 2. High effort
    let high_opts = SimpleStreamOptions::default()
        .with_api_key(api_key.clone())
        .with_reasoning(ThinkingLevel::High);
    let msg_high = stream_simple(
        &model,
        &Context {
            system_prompt: Some("Compute accurately and give the final dollar amount.".to_string()),
            messages: vec![Message::User(UserMessage::text(hard_prompt, 1))],
            tools: None,
        },
        Some(&high_opts),
    )
    .unwrap()
    .result()
    .await;
    let high_think_chars: usize = msg_high
        .content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Thinking(t) => Some(t.thinking.len()),
            _ => None,
        })
        .sum();
    eprintln!(
        "[live deepseek-flash high] stop={:?} think_chars={} in={} out={} err={:?}",
        msg_high.stop_reason, high_think_chars, msg_high.usage.input, msg_high.usage.output, msg_high.error_message
    );
    assert_eq!(msg_high.stop_reason, StopReason::Stop, "high err: {:?}", msg_high.error_message);
    assert!(high_think_chars > 0, "expected thinking block on high effort");

    // 3. Disabled thinking (thinking_enabled: Some(false)) -> 0 thinking blocks
    let disabled_ctx = normalize_context(&Context {
        system_prompt: Some("Reply concisely.".to_string()),
        messages: vec![Message::User(UserMessage::text("What is 17 * 23? Answer with the number only.", 1))],
        tools: None,
    });
    let msg_off = stream_anthropic(
        &model,
        &disabled_ctx,
        Some(&AnthropicOptions {
            base: StreamOptions {
                api_key: Some(api_key.clone()),
                max_tokens: Some(64),
                ..Default::default()
            },
            thinking_enabled: Some(false),
            ..Default::default()
        }),
    )
    .result()
    .await;
    let off_think_blocks = msg_off
        .content
        .iter()
        .filter(|b| matches!(b, ContentBlock::Thinking(_)))
        .count();
    eprintln!(
        "[live deepseek-flash disabled] stop={:?} think_blocks={} in={} out={} err={:?}",
        msg_off.stop_reason, off_think_blocks, msg_off.usage.input, msg_off.usage.output, msg_off.error_message
    );
    assert_eq!(msg_off.stop_reason, StopReason::Stop, "disabled err: {:?}", msg_off.error_message);
    assert_eq!(off_think_blocks, 0, "disabled mode must emit 0 thinking blocks");

    // 4. 2-turn tool replay with default stream_simple (reasoning: None -> enabled + high) + KV cache hit
    let mut long_system = String::from(
        "You are XGbot running deepseek-flash. Call the calculator tool once, then report the exact result without calling any further tools.\n",
    );
    for idx in 0..80 {
        long_system.push_str(&format!(
            "Audit Policy #{idx}: Verify calculations via tool calls, preserve exact decimals, and keep prefix formatting deterministic.\n"
        ));
    }
    let tools = vec![Tool::new(
        "calc_nav",
        "Computes exact ending NAV given start_nav and pct_change",
        json!({
            "type": "object",
            "properties": {
                "start_nav": { "type": "number" },
                "pct_change": { "type": "number" }
            },
            "required": ["start_nav", "pct_change"]
        }),
    )];
    let prompt = "Start NAV is 2500000 and pct_change is 0.064. Call calc_nav ONCE, then report the exact ending_nav without calling any more tools.";
    let t1_payload = Arc::new(Mutex::new(None::<Value>));
    let t1_payload_c = Arc::clone(&t1_payload);
    let mut opts1 = SimpleStreamOptions::default()
        .with_api_key(api_key.clone())
        .with_cache_retention(CacheRetention::Short);
    opts1.base.on_payload = Some(Arc::new(move |p, _| {
        *t1_payload_c.lock().unwrap() = Some(p);
        None
    }));

    let msg1 = stream_simple(
        &model,
        &Context {
            system_prompt: Some(long_system.clone()),
            messages: vec![Message::User(UserMessage::text(prompt, 1))],
            tools: Some(tools.clone()),
        },
        Some(&opts1),
    )
    .unwrap()
    .result()
    .await;
    let t1_think = msg1
        .content
        .iter()
        .filter(|b| matches!(b, ContentBlock::Thinking(_)))
        .count();
    let tc = msg1
        .content
        .iter()
        .find_map(|b| match b {
            ContentBlock::ToolCall(c) => Some(c.clone()),
            _ => None,
        })
        .expect("Turn 1 must return calc_nav tool call");
    if let Some(p1) = t1_payload.lock().unwrap().as_ref() {
        eprintln!(
            "[live deepseek-flash Turn 1 wire] thinking={:?} output_config={:?} temp={:?}",
            p1.get("thinking"),
            p1.get("output_config"),
            p1.get("temperature")
        );
    }
    eprintln!(
        "[live deepseek-flash Turn 1] stop={:?} think_blocks={} in={} out={} cache_read={} err={:?}",
        msg1.stop_reason, t1_think, msg1.usage.input, msg1.usage.output, msg1.usage.cache_read, msg1.error_message
    );
    assert_eq!(msg1.stop_reason, StopReason::ToolUse);
    assert!(t1_think >= 1);
    assert_eq!(tc.name, "calc_nav");

    let msg2 = stream_simple(
        &model,
        &Context {
            system_prompt: Some(long_system),
            messages: vec![
                Message::User(UserMessage::text(prompt, 1)),
                Message::Assistant(msg1),
                Message::ToolResult(ToolResultMessage {
                    tool_call_id: tc.id,
                    tool_name: tc.name,
                    content: vec![UserContentBlock::text(r#"{"ending_nav":2660000}"#)],
                    details: None,
                    usage: None,
                    is_error: false,
                    timestamp: 2,
                    duration_ms: None,
                }),
            ],
            tools: Some(tools),
        },
        Some(
            &SimpleStreamOptions::default()
                .with_api_key(api_key)
                .with_cache_retention(CacheRetention::Short),
        ),
    )
    .unwrap()
    .result()
    .await;
    let denom = msg2.usage.input + msg2.usage.cache_read;
    let hit_pct = if denom > 0 {
        (msg2.usage.cache_read as f64 / denom as f64) * 100.0
    } else {
        0.0
    };
    eprintln!(
        "[live deepseek-flash Turn 2] stop={:?} in={} out={} cache_read={} cache_hit={:.2}% err={:?}",
        msg2.stop_reason, msg2.usage.input, msg2.usage.output, msg2.usage.cache_read, hit_pct, msg2.error_message
    );
    assert_eq!(msg2.stop_reason, StopReason::Stop, "Turn 2 err: {:?}", msg2.error_message);
    assert!(msg2.usage.cache_read > 0, "expected Turn 2 cache_read > 0");
    let reply: String = msg2
        .content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        reply.contains("2,660,000") || reply.contains("2660000"),
        "expected 2,660,000 in reply, got: {reply}"
    );
}

// ===========================================================================
// 9. Transport Drop & Mid-Stream Truncation Retry Resilience (Raw TCP)
// ===========================================================================

async fn drain_http_request(socket: &mut tokio::net::TcpStream) {
    use tokio::io::AsyncReadExt;
    let mut buf = [0u8; 4096];
    let _ = tokio::time::timeout(std::time::Duration::from_millis(100), socket.read(&mut buf)).await;
}

fn format_anthropic_ok_sse(text: &str) -> String {
    let events = [
        (
            "message_start",
            json!({
                "type": "message_start",
                "message": {
                    "id": "msg_tcp_ok",
                    "type": "message",
                    "role": "assistant",
                    "model": "claude-sonnet-4-6",
                    "usage": { "input_tokens": 12, "output_tokens": 1 }
                }
            }),
        ),
        (
            "content_block_start",
            json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": { "type": "text", "text": "" }
            }),
        ),
        (
            "content_block_delta",
            json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": { "type": "text_delta", "text": text }
            }),
        ),
        (
            "content_block_stop",
            json!({ "type": "content_block_stop", "index": 0 }),
        ),
        (
            "message_delta",
            json!({
                "type": "message_delta",
                "delta": { "stop_reason": "end_turn" },
                "usage": { "output_tokens": 5 }
            }),
        ),
        ("message_stop", json!({ "type": "message_stop" })),
    ];
    let mut body = String::new();
    for (ev, data) in events {
        body.push_str(&format!("event: {ev}\ndata: {data}\n\n"));
    }
    body
}

#[tokio::test]
async fn anthropic_retries_abrupt_tcp_drop_before_headers_and_succeeds() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::AsyncWriteExt;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_srv = Arc::clone(&attempts);

    tokio::spawn(async move {
        for _ in 0..4 {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let n = attempts_srv.fetch_add(1, Ordering::SeqCst);
            drain_http_request(&mut socket).await;
            if n < 2 {
                // Abruptly close socket before sending HTTP headers -> reqwest `error sending request`
                drop(socket);
                continue;
            }
            let body = format_anthropic_ok_sse("recovered after tcp drop");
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

    let model = sonnet_model_at(format!("http://{addr}"));
    // Notice: max_retries is NOT specified (defaults to 5!)
    let msg = stream_anthropic(
        &model,
        &user_transcript("hello"),
        Some(&AnthropicOptions {
            base: StreamOptions {
                api_key: Some("test-key".to_string()),
                max_retry_delay_ms: Some(15),
                ..Default::default()
            },
            ..Default::default()
        }),
    )
    .result()
    .await;

    assert_eq!(
        msg.stop_reason,
        StopReason::Stop,
        "expected recovery after 2 pre-header drops, got err: {:?}",
        msg.error_message
    );
    assert_eq!(
        msg.content,
        vec![ContentBlock::text("recovered after tcp drop")]
    );
    assert_eq!(attempts.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn anthropic_retries_mid_stream_tcp_truncation_without_leaking_partial_state() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::AsyncWriteExt;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_srv = Arc::clone(&attempts);

    tokio::spawn(async move {
        for _ in 0..4 {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let n = attempts_srv.fetch_add(1, Ordering::SeqCst);
            drain_http_request(&mut socket).await;
            if n == 0 {
                // Send HTTP 200 chunked + partial SSE text delta, then truncate abruptly without 0\r\n\r\n!
                let partial = format!(
                    "event: message_start\ndata: {}\n\nevent: content_block_start\ndata: {}\n\nevent: content_block_delta\ndata: {}\n\n",
                    json!({
                        "type": "message_start",
                        "message": { "id": "msg_partial", "type": "message", "role": "assistant", "model": "claude-sonnet-4-6", "usage": { "input_tokens": 10, "output_tokens": 1 } }
                    }),
                    json!({
                        "type": "content_block_start",
                        "index": 0,
                        "content_block": { "type": "text", "text": "" }
                    }),
                    json!({
                        "type": "content_block_delta",
                        "index": 0,
                        "delta": { "type": "text_delta", "text": "PARTIAL-CORRUPT" }
                    }),
                );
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
            let body = format_anthropic_ok_sse("clean retry reply");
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

    let model = sonnet_model_at(format!("http://{addr}"));
    let s = stream_anthropic(
        &model,
        &user_transcript("hello"),
        Some(&AnthropicOptions {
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
        "expected clean mid-stream recovery, got err: {:?}",
        msg.error_message
    );
    assert_eq!(msg.content, vec![ContentBlock::text("clean retry reply")]);
    assert_eq!(start_count, 1, "must not emit duplicate Start events across retries");
    assert_eq!(error_events, 0, "must not emit terminal Error before retries exhaust");
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn anthropic_retry_exhaustion_and_immediate_abort_signal() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    // 1. Exhausts retries cleanly when all attempts drop
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_srv = Arc::clone(&attempts);
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            attempts_srv.fetch_add(1, Ordering::SeqCst);
            drain_http_request(&mut socket).await;
            drop(socket);
        }
    });

    let model = sonnet_model_at(format!("http://{addr}"));
    let msg = stream_anthropic(
        &model,
        &user_transcript("drop forever"),
        Some(&AnthropicOptions {
            base: StreamOptions {
                api_key: Some("test-key".to_string()),
                max_retries: Some(2),
                max_retry_delay_ms: Some(10),
                ..Default::default()
            },
            ..Default::default()
        }),
    )
    .result()
    .await;

    assert_eq!(msg.stop_reason, StopReason::Error);
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        3,
        "1 initial + 2 retries = 3 total attempts"
    );

    // 2. AbortSignal cancels retry backoff immediately without waiting
    let ctrl = AbortController::new();
    let started = std::time::Instant::now();
    let s = stream_anthropic(
        &model,
        &user_transcript("abort during retry"),
        Some(&AnthropicOptions {
            base: StreamOptions {
                api_key: Some("test-key".to_string()),
                max_retries: Some(5),
                signal: Some(ctrl.signal()),
                ..Default::default()
            },
            ..Default::default()
        }),
    );
    tokio::time::sleep(std::time::Duration::from_millis(40)).await;
    ctrl.abort();
    let aborted = s.result().await;
    let elapsed = started.elapsed();

    assert_eq!(aborted.stop_reason, StopReason::Aborted);
    assert!(
        elapsed < std::time::Duration::from_millis(400),
        "AbortSignal must cancel retry backoff immediately, took {elapsed:?}"
    );
}
