//! Comprehensive TDD test suite for the OpenAI Responses API provider (including DeepSeek
//! `/responses`), ported from `pi-mono/packages/ai/test/openai-responses-*.test.ts`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::Router;
use futures_util::StreamExt;
use serde_json::{json, Value};

use pi_ai::providers::openai_responses::{
    build_params, convert_responses_messages, convert_responses_tools, get_compat, map_stop_reason,
    process_responses_events, responses_endpoint_url, stream_openai_responses,
    stream_openai_responses_simple, ConvertResponsesMessagesOptions, ConvertResponsesToolsOptions,
    OpenAIResponsesOptions,
};
use pi_ai::{
    create_assistant_message_event_stream, get_api_provider, is_retryable_assistant_error,
    known_api, normalize_context, short_hash, stream, stream_simple, AbortController,
    AssistantMessage, AssistantMessageEvent, CacheRetention, ConstrainedSamplingConfig,
    ContentBlock, Context, Message, Model, ModelCost, ModelInputModality, OpenAICompletionsCompat,
    SimpleStreamOptions, StopReason, StreamOptions, StrictMode, TextContent, ThinkingContent,
    ThinkingLevel, Tool, ToolCall, ToolChoice, ToolConstrainedSampling, ToolResultMessage,
    TranscriptContext, Usage, UserContentBlock, UserMessage,
};

// ---------------------------------------------------------------------------
// Local Axum Mock HTTP Server Harness
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct MockResponsesReply {
    status: StatusCode,
    headers: Vec<(String, String)>,
    body: String,
    delay_ms: Option<u64>,
}

impl MockResponsesReply {
    fn sse(events: &[Value]) -> Self {
        let mut body = String::new();
        for ev in events {
            if let Some(ev_type) = ev.get("type").and_then(Value::as_str) {
                body.push_str(&format!("event: {ev_type}\n"));
            }
            body.push_str(&format!("data: {ev}\n\n"));
        }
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
    path: String,
    headers: HashMap<String, String>,
    body: Value,
}

#[derive(Clone, Default)]
struct MockServerState {
    responses: Arc<Mutex<VecDeque<MockResponsesReply>>>,
    captured: Arc<Mutex<Vec<CapturedRequest>>>,
}

async fn mock_responses_handler(
    State(state): State<MockServerState>,
    uri: axum::http::Uri,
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
        path: uri.path().to_string(),
        headers: header_map,
        body: parsed_body,
    });

    let next = state
        .responses
        .lock()
        .unwrap()
        .pop_front()
        .unwrap_or_else(|| {
            MockResponsesReply::sse(&[json!({
                "type": "response.completed",
                "response": { "id": "resp_default", "status": "completed" }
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

async fn start_mock_server(responses: Vec<MockResponsesReply>) -> (String, MockServerState) {
    let state = MockServerState {
        responses: Arc::new(Mutex::new(responses.into_iter().collect())),
        captured: Arc::new(Mutex::new(Vec::new())),
    };
    let app = Router::new()
        .route("/responses", post(mock_responses_handler))
        .route("/v1/responses", post(mock_responses_handler))
        .with_state(state.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock responses server");
    let addr: SocketAddr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), state)
}

fn openai_responses_model(base_url: &str) -> Model {
    Model {
        id: "gpt-5-mini".to_string(),
        name: "GPT-5 Mini".to_string(),
        api: known_api::OPENAI_RESPONSES.to_string(),
        provider: "openai".to_string(),
        base_url: base_url.to_string(),
        reasoning: true,
        input: vec![ModelInputModality::Text, ModelInputModality::Image],
        cost: ModelCost {
            input: 1.0,
            output: 4.0,
            cache_read: 0.25,
            cache_write: 0.0,
            ..Default::default()
        },
        context_window: 400_000,
        max_tokens: 128_000,
        ..Default::default()
    }
}

fn deepseek_responses_model(base_url: &str) -> Model {
    Model {
        id: "deepseek-chat".to_string(),
        name: "DeepSeek Chat (Responses)".to_string(),
        api: known_api::OPENAI_RESPONSES.to_string(),
        provider: "deepseek".to_string(),
        base_url: base_url.to_string(),
        reasoning: false,
        input: vec![ModelInputModality::Text],
        cost: ModelCost {
            input: 0.27,
            output: 1.1,
            cache_read: 0.07,
            cache_write: 0.0,
            ..Default::default()
        },
        context_window: 128_000,
        max_tokens: 8_192,
        ..Default::default()
    }
}

fn allowed_providers() -> HashSet<String> {
    ["openai", "openai-codex", "opencode"]
        .into_iter()
        .map(ToString::to_string)
        .collect()
}

fn simple_user_transcript(text: &str) -> TranscriptContext {
    normalize_context(&Context {
        system_prompt: None,
        messages: vec![Message::User(UserMessage::text(text, 1))],
        tools: None,
    })
}

fn lookup_tool() -> Tool {
    Tool::new(
        "lookup_price",
        "Look up item price",
        json!({
            "type": "object",
            "properties": { "item": { "type": "string" } },
            "required": ["item"]
        }),
    )
}

fn empty_output(model: &Model) -> AssistantMessage {
    AssistantMessage {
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
        timestamp: 1,
        duration_ms: None,
    }
}

// ===========================================================================
// 1. Registry, Endpoint URL, and Compat Detection
// ===========================================================================

#[test]
fn builtin_provider_registered_and_endpoint_urls_resolved() {
    let provider = get_api_provider(known_api::OPENAI_RESPONSES);
    assert!(provider.is_some());
    assert_eq!(provider.unwrap().api(), known_api::OPENAI_RESPONSES);

    assert_eq!(
        responses_endpoint_url("https://api.deepseek.com"),
        "https://api.deepseek.com/responses"
    );
    assert_eq!(
        responses_endpoint_url("https://api.deepseek.com/"),
        "https://api.deepseek.com/responses"
    );
    assert_eq!(
        responses_endpoint_url("https://api.openai.com/v1"),
        "https://api.openai.com/v1/responses"
    );
    assert_eq!(
        responses_endpoint_url("https://api.openai.com/v1/"),
        "https://api.openai.com/v1/responses"
    );

    let ds = deepseek_responses_model("https://api.deepseek.com");
    let ds_compat = get_compat(&ds);
    assert!(!ds_compat.supports_developer_role);

    let oa = openai_responses_model("https://api.openai.com/v1");
    let oa_compat = get_compat(&oa);
    assert!(oa_compat.supports_developer_role);
}

// ===========================================================================
// 2. Request Payload & Message Conversion (Pi Offline Parity Tests)
// ===========================================================================

#[test]
fn empty_tool_result_uses_placeholder_without_image_hint() {
    let model = openai_responses_model("https://api.openai.com/v1");
    for empty_text in ["", "\r\n", " \n\t"] {
        let assistant = AssistantMessage {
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
        };
        let ctx = normalize_context(&Context {
            system_prompt: None,
            messages: vec![
                Message::User(UserMessage::text("Run", 1)),
                Message::Assistant(assistant),
                Message::ToolResult(ToolResultMessage {
                    tool_call_id: "tool-1".to_string(),
                    tool_name: "bash".to_string(),
                    content: vec![UserContentBlock::text(empty_text)],
                    details: None,
                    usage: None,
                    is_error: false,
                    timestamp: 3,
                    duration_ms: None,
                }),
            ],
            tools: None,
        });

        let input =
            convert_responses_messages(&model, &ctx, &allowed_providers(), None).unwrap();
        let fco = input
            .iter()
            .find(|item| item.get("type").and_then(Value::as_str) == Some("function_call_output"))
            .expect("function_call_output");
        assert_eq!(fco["output"], json!("(no tool output)"));
    }
}

#[test]
fn foreign_copilot_tool_call_id_hashed_to_bounded_fc_prefix() {
    let raw_id = "call_4VnzVawQXPB9MgYib7CiQFEY|I9b95oN1wD/cHXKTw3PpRkL6KkCtzTJhUxMouMWYwHeTo2j3htzfSk7YPx2vifiIM4g3A8XXyOj8q4Bt6SLUG7gqY1E3ELkrkVQNHglRfUmWj84lqxJY+Puieb3VKyX0FB+83TUzn91cDMF/4gzt990IzqVrc+nIb9RRscRD070Du16q1glydVjWR0SBJsE6TbY/esOjFpqplogQqrajm1eI++f3eLi73R6q7hVusY0QbeFySVxABCjhN0lXB04caBe1rzHjYzul6MAXj7uq+0r17VLq+yrtyYhN12wkmFqHeqTyEei6EFPbMy24Nc+IbJlkP0OCg02W+gOnyBFcbi2ctvJFSOhSjt1CqBdqCnnhwUqXjbWiT0wh3DmLScRgTHmGkaI+oAcQQjfic65nxj+TnEkReA==";
    let mut model = openai_responses_model("https://api.openai.com/v1");
    model.provider = "openai-codex".to_string();

    let assistant = AssistantMessage {
        content: vec![ContentBlock::tool_call(
            raw_id,
            "edit",
            json!({ "path": "src/app.rs" }).as_object().unwrap().clone(),
        )],
        api: known_api::OPENAI_RESPONSES.to_string(),
        provider: "github-copilot".to_string(),
        model: "gpt-5.5".to_string(),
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
    };
    let ctx = normalize_context(&Context {
        system_prompt: Some("Be concise.".to_string()),
        messages: vec![
            Message::User(UserMessage::text("Edit", 1)),
            Message::Assistant(assistant),
            Message::ToolResult(ToolResultMessage {
                tool_call_id: raw_id.to_string(),
                tool_name: "edit".to_string(),
                content: vec![UserContentBlock::text("ok")],
                details: None,
                usage: None,
                is_error: false,
                timestamp: 3,
                duration_ms: None,
            }),
        ],
        tools: None,
    });

    let input = convert_responses_messages(&model, &ctx, &allowed_providers(), None).unwrap();
    let fc = input
        .iter()
        .find(|item| item.get("type").and_then(Value::as_str) == Some("function_call"))
        .expect("function_call");
    let expected_item_id = format!("fc_{}", short_hash(raw_id.split('|').nth(1).unwrap()));
    assert_eq!(fc["id"], json!(expected_item_id));
    assert!(fc["id"].as_str().unwrap().len() <= 64);
    assert_eq!(fc["call_id"], json!("call_4VnzVawQXPB9MgYib7CiQFEY"));

    let fco = input
        .iter()
        .find(|item| item.get("type").and_then(Value::as_str) == Some("function_call_output"))
        .expect("function_call_output");
    assert_eq!(fco["call_id"], json!("call_4VnzVawQXPB9MgYib7CiQFEY"));
}

#[test]
fn unique_fallback_message_ids_and_reasoning_and_tool_call_replay() {
    let model = openai_responses_model("https://api.openai.com/v1");
    let reasoning_item = json!({
        "type": "reasoning",
        "id": "rs_123",
        "summary": [{ "type": "summary_text", "text": "Plan" }],
        "encrypted_content": "enc_abc"
    });
    let assistant = AssistantMessage {
        content: vec![
            ContentBlock::Thinking(ThinkingContent {
                thinking: "Plan".to_string(),
                thinking_signature: Some(reasoning_item.to_string()),
                redacted: None,
            }),
            ContentBlock::Text(TextContent::new("first answer")),
            ContentBlock::Text(TextContent::new("second answer")),
            ContentBlock::tool_call(
                "call_1|fc_1",
                "lookup_price",
                json!({ "item": "apple" }).as_object().unwrap().clone(),
            ),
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
    };

    let ctx = normalize_context(&Context {
        system_prompt: Some("You are concise.".to_string()),
        messages: vec![
            Message::User(UserMessage::text("hello", 1)),
            Message::Assistant(assistant),
            Message::ToolResult(ToolResultMessage {
                tool_call_id: "call_1|fc_1".to_string(),
                tool_name: "lookup_price".to_string(),
                content: vec![UserContentBlock::text("3.5")],
                details: None,
                usage: None,
                is_error: false,
                timestamp: 3,
                duration_ms: None,
            }),
        ],
        tools: None,
    });

    let input = convert_responses_messages(
        &model,
        &ctx,
        &allowed_providers(),
        Some(&ConvertResponsesMessagesOptions::default()),
    )
    .unwrap();

    // Leading system becomes developer role for OpenAI reasoning model
    assert_eq!(input[0]["role"], json!("developer"));
    // Reasoning item replayed verbatim
    assert_eq!(input[2], reasoning_item);
    // Two text blocks get unique fallback message IDs
    assert_eq!(input[3]["type"], json!("message"));
    assert_eq!(input[3]["id"], json!("msg_pi_1"));
    assert_eq!(input[4]["type"], json!("message"));
    assert_eq!(input[4]["id"], json!("msg_pi_1_1"));
    // Function call replayed with status: completed
    assert_eq!(
        input[5],
        json!({
            "type": "function_call",
            "id": "fc_1",
            "call_id": "call_1",
            "name": "lookup_price",
            "arguments": r#"{"item":"apple"}"#,
            "status": "completed"
        })
    );
    // Tool result becomes function_call_output with bare call_id
    assert_eq!(
        input[6],
        json!({
            "type": "function_call_output",
            "call_id": "call_1",
            "output": "3.5"
        })
    );
}

#[test]
fn build_params_handles_instructions_tools_tool_choice_max_output_tokens_and_reasoning() {
    let mut model = openai_responses_model("https://api.openai.com/v1");
    model.compat = Some(OpenAICompletionsCompat {
        supports_strict_mode: Some(true),
        ..Default::default()
    });
    let strict_tool = Tool {
        name: "lookup_price".to_string(),
        description: "Look up price".to_string(),
        parameters: json!({
            "type": "object",
            "properties": { "item": { "type": "string" }, "currency": { "type": "string" } },
            "required": ["item"]
        }),
        constrained_sampling: Some(ToolConstrainedSampling::Config(
            ConstrainedSamplingConfig::JsonSchema {
                strict: StrictMode::Prefer,
            },
        )),
    };
    let ctx = normalize_context(&Context {
        system_prompt: Some("Be helpful.".to_string()),
        messages: vec![Message::User(UserMessage::text("Hi", 1))],
        tools: Some(vec![strict_tool]),
    });

    let opts = OpenAIResponsesOptions {
        base: StreamOptions {
            max_tokens: Some(8), // Clamped up to OPENAI_RESPONSES_MIN_OUTPUT_TOKENS (16)
            session_id: Some("sess-1".to_string()),
            cache_retention: Some(CacheRetention::Long),
            ..Default::default()
        },
        instructions: Some("Extra instructions".to_string()),
        reasoning_effort: Some(ThinkingLevel::High),
        reasoning_summary: Some("detailed".to_string()),
        tool_choice: Some(json!("auto")),
        ..Default::default()
    };

    let params = build_params(&model, &ctx, Some(&opts), &get_compat(&model)).unwrap();
    assert_eq!(params["model"], json!("gpt-5-mini"));
    assert_eq!(params["stream"], json!(true));
    assert_eq!(params["store"], json!(false));
    assert_eq!(params["instructions"], json!("Extra instructions"));
    assert_eq!(params["max_output_tokens"], json!(16));
    assert_eq!(params["tool_choice"], json!("auto"));
    assert_eq!(params["prompt_cache_key"], json!("sess-1"));
    assert_eq!(params["prompt_cache_retention"], json!("24h"));
    assert_eq!(
        params["reasoning"],
        json!({ "effort": "high", "summary": "detailed" })
    );
    assert_eq!(params["include"], json!(["reasoning.encrypted_content"]));
    assert_eq!(params["tools"][0]["type"], json!("function"));
    assert_eq!(params["tools"][0]["name"], json!("lookup_price"));
    assert_eq!(params["tools"][0]["strict"], json!(true));

    // Non-strict convert_responses_tools omits strict when supports_strict_mode is false
    let non_strict_tools = convert_responses_tools(
        &[lookup_tool()],
        Some(&ConvertResponsesToolsOptions {
            strict: None,
            supports_strict_mode: false,
            supports_open_ai_grammar_tools: false,
        }),
    )
    .unwrap();
    assert!(non_strict_tools[0].get("strict").is_none());
}

// ===========================================================================
// 3. Stream Event State Machine & Terminal Events (openai-responses-terminal-event)
// ===========================================================================

#[test]
fn process_responses_events_handles_terminal_events_incomplete_failed_and_unfinished_tool_calls() {
    let model = openai_responses_model("https://api.openai.com/v1");
    let empty_grammar = HashMap::new();

    // 1. Early EOF without terminal event -> error
    let mut out1 = empty_output(&model);
    let err1 = process_responses_events(
        &[
            json!({ "type": "response.created", "response": { "id": "resp_1" } }),
            json!({ "type": "response.output_item.added", "output_index": 0, "item": { "type": "reasoning", "id": "rs_1", "summary": [] } }),
            json!({ "type": "response.reasoning_text.delta", "output_index": 0, "delta": "partial" }),
        ],
        &mut out1,
        &create_assistant_message_event_stream(),
        &model,
        &empty_grammar,
        None,
    )
    .unwrap_err();
    assert!(err1.contains("OpenAI Responses stream ended before a terminal response event"));

    // 2. Unfinished tool call (no output_item.done) -> error
    let mut out2 = empty_output(&model);
    let err2 = process_responses_events(
        &[
            json!({ "type": "response.output_item.added", "output_index": 0, "item": { "type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "bash", "arguments": "" } }),
            json!({ "type": "response.function_call_arguments.delta", "output_index": 0, "delta": "{\"command\":\"ls" }),
            json!({ "type": "response.completed", "response": { "id": "resp_2", "status": "completed" } }),
        ],
        &mut out2,
        &create_assistant_message_event_stream(),
        &model,
        &empty_grammar,
        None,
    )
    .unwrap_err();
    assert!(err2.contains("unfinished tool call: bash (call_1|fc_1)"));

    // 3. Completed with usage & cached/cache_write subtraction
    let mut out3 = empty_output(&model);
    process_responses_events(
        &[json!({
            "type": "response.completed",
            "response": {
                "id": "resp_completed",
                "status": "completed",
                "usage": {
                    "input_tokens": 20,
                    "output_tokens": 7,
                    "total_tokens": 27,
                    "input_tokens_details": { "cached_tokens": 2, "cache_write_tokens": 3 },
                    "output_tokens_details": { "reasoning_tokens": 4 }
                }
            }
        })],
        &mut out3,
        &create_assistant_message_event_stream(),
        &model,
        &empty_grammar,
        None,
    )
    .unwrap();
    assert_eq!(out3.response_id.as_deref(), Some("resp_completed"));
    assert_eq!(out3.stop_reason, StopReason::Stop);
    assert_eq!(out3.raw_stop_reason.as_deref(), Some("completed"));
    assert_eq!(out3.usage.input, 15);
    assert_eq!(out3.usage.output, 7);
    assert_eq!(out3.usage.cache_read, 2);
    assert_eq!(out3.usage.cache_write, 3);
    assert_eq!(out3.usage.reasoning, Some(4));
    assert_eq!(out3.usage.total_tokens, 27);

    // 4. Incomplete max_output_tokens -> Length; content_filter -> Error
    let mut out4 = empty_output(&model);
    process_responses_events(
        &[json!({
            "type": "response.incomplete",
            "response": {
                "id": "resp_inc",
                "status": "incomplete",
                "incomplete_details": { "reason": "max_output_tokens" }
            }
        })],
        &mut out4,
        &create_assistant_message_event_stream(),
        &model,
        &empty_grammar,
        None,
    )
    .unwrap();
    assert_eq!(out4.stop_reason, StopReason::Length);
    assert_eq!(
        out4.raw_stop_reason.as_deref(),
        Some("incomplete.max_output_tokens")
    );

    let mut out5 = empty_output(&model);
    process_responses_events(
        &[json!({
            "type": "response.incomplete",
            "response": {
                "id": "resp_cf",
                "status": "incomplete",
                "incomplete_details": { "reason": "content_filter" }
            }
        })],
        &mut out5,
        &create_assistant_message_event_stream(),
        &model,
        &empty_grammar,
        None,
    )
    .unwrap();
    assert_eq!(out5.stop_reason, StopReason::Error);
    assert_eq!(
        out5.error_message.as_deref(),
        Some("Response incomplete: content_filter")
    );

    // 5. response.failed -> Error with provider error message
    let mut out6 = empty_output(&model);
    let err6 = process_responses_events(
        &[json!({
            "type": "response.failed",
            "response": {
                "id": "resp_fail",
                "status": "failed",
                "error": { "code": "server_error", "message": "boom" }
            }
        })],
        &mut out6,
        &create_assistant_message_event_stream(),
        &model,
        &empty_grammar,
        None,
    )
    .unwrap_err();
    assert_eq!(err6, "server_error: boom");
    assert_eq!(out6.raw_stop_reason.as_deref(), Some("failed"));

    // map_stop_reason spot checks
    assert_eq!(
        map_stop_reason(Some("completed"), None).unwrap(),
        (StopReason::Stop, None)
    );
    assert_eq!(
        map_stop_reason(Some("incomplete"), Some("max_output_tokens")).unwrap(),
        (StopReason::Length, None)
    );
}

// ===========================================================================
// 4. Full HTTP SSE Streaming over Local Axum Mock Server
// ===========================================================================

#[tokio::test]
async fn sse_streaming_reasoning_text_and_tool_calls_over_axum_mock_server() {
    let events = vec![
        json!({ "type": "response.created", "response": { "id": "resp_ds_1" } }),
        json!({
            "type": "response.output_item.added",
            "output_index": 0,
            "item": { "type": "reasoning", "id": "rs_1", "summary": [] }
        }),
        json!({
            "type": "response.reasoning_summary_text.delta",
            "output_index": 0,
            "delta": "Thinking step 1."
        }),
        json!({
            "type": "response.reasoning_summary_part.done",
            "output_index": 0
        }),
        json!({
            "type": "response.reasoning_text.delta",
            "output_index": 0,
            "delta": "More detail."
        }),
        json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "type": "reasoning",
                "id": "rs_1",
                "summary": [{ "type": "summary_text", "text": "Thinking step 1." }],
                "encrypted_content": "enc_xyz"
            }
        }),
        json!({
            "type": "response.output_item.added",
            "output_index": 1,
            "item": { "type": "message", "id": "msg_1", "role": "assistant", "status": "in_progress", "content": [] }
        }),
        json!({
            "type": "response.content_part.added",
            "output_index": 1,
            "content_index": 0,
            "part": { "type": "output_text", "text": "" }
        }),
        json!({
            "type": "response.output_text.delta",
            "output_index": 1,
            "content_index": 0,
            "delta": "Checking price..."
        }),
        json!({
            "type": "response.output_item.done",
            "output_index": 1,
            "item": {
                "type": "message",
                "id": "msg_1",
                "role": "assistant",
                "status": "completed",
                "content": [{ "type": "output_text", "text": "Checking price...", "annotations": [] }]
            }
        }),
        json!({
            "type": "response.output_item.added",
            "output_index": 2,
            "item": {
                "type": "function_call",
                "id": "fc_99",
                "call_id": "call_99",
                "name": "lookup_price",
                "arguments": ""
            }
        }),
        json!({
            "type": "response.function_call_arguments.delta",
            "output_index": 2,
            "delta": "{\"item\":"
        }),
        json!({
            "type": "response.function_call_arguments.delta",
            "output_index": 2,
            "delta": "\"coffee\"}"
        }),
        json!({
            "type": "response.function_call_arguments.done",
            "output_index": 2,
            "arguments": "{\"item\":\"coffee\"}"
        }),
        json!({
            "type": "response.output_item.done",
            "output_index": 2,
            "item": {
                "type": "function_call",
                "id": "fc_99",
                "call_id": "call_99",
                "name": "lookup_price",
                "arguments": "{\"item\":\"coffee\"}"
            }
        }),
        json!({
            "type": "response.completed",
            "response": {
                "id": "resp_ds_1",
                "status": "completed",
                "usage": {
                    "input_tokens": 100,
                    "output_tokens": 50,
                    "total_tokens": 150,
                    "input_tokens_details": { "cached_tokens": 20 }
                }
            }
        }),
    ];

    let (base_url, state) = start_mock_server(vec![MockResponsesReply::sse(&events)]).await;
    let model = deepseek_responses_model(&base_url);
    let ctx = Context {
        system_prompt: Some("You are a shopping assistant.".to_string()),
        messages: vec![Message::User(UserMessage::text("Price of coffee?", 1))],
        tools: Some(vec![lookup_tool()]),
    };

    let s = stream_simple(
        &model,
        &ctx,
        Some(&SimpleStreamOptions {
            base: StreamOptions {
                api_key: Some("ds-test-key".to_string()),
                ..Default::default()
            },
            tool_choice: Some(ToolChoice::Auto),
            ..Default::default()
        }),
    )
    .expect("stream_simple");

    let mut seen_events = Vec::new();
    let mut s_iter = s.clone();
    while let Some(ev) = s_iter.next().await {
        seen_events.push(ev.event_type().to_string());
    }
    let msg = s.result().await;

    assert_eq!(msg.stop_reason, StopReason::ToolUse);
    assert_eq!(msg.response_id.as_deref(), Some("resp_ds_1"));
    assert_eq!(msg.usage.input, 80);
    assert_eq!(msg.usage.cache_read, 20);
    assert_eq!(msg.usage.output, 50);
    assert_eq!(msg.usage.total_tokens, 150);
    assert!(msg.usage.cost.total > 0.0);

    assert_eq!(msg.content.len(), 3);
    assert!(matches!(msg.content[0], ContentBlock::Thinking(_)));
    assert!(matches!(msg.content[1], ContentBlock::Text(_)));
    assert_eq!(
        msg.content[2],
        ContentBlock::ToolCall(ToolCall::new(
            "call_99|fc_99",
            "lookup_price",
            json!({ "item": "coffee" }).as_object().unwrap().clone(),
        ))
    );
    assert_eq!(seen_events.first().map(String::as_str), Some("start"));
    assert_eq!(seen_events.last().map(String::as_str), Some("done"));

    let captured = state.captured.lock().unwrap();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].path, "/responses");
    assert_eq!(
        captured[0].headers.get("authorization").map(String::as_str),
        Some("Bearer ds-test-key")
    );
    assert_eq!(captured[0].body["input"][0]["role"], json!("system"));
}

#[tokio::test]
async fn sse_streaming_retries_429_and_honors_abort_signal() {
    let ok_sse = vec![
        json!({ "type": "response.created", "response": { "id": "resp_ok" } }),
        json!({
            "type": "response.output_item.added",
            "output_index": 0,
            "item": { "type": "message", "id": "msg_ok", "role": "assistant", "status": "in_progress", "content": [] }
        }),
        json!({
            "type": "response.output_text.delta",
            "output_index": 0,
            "delta": "Recovered!"
        }),
        json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "type": "message",
                "id": "msg_ok",
                "role": "assistant",
                "status": "completed",
                "content": [{ "type": "output_text", "text": "Recovered!", "annotations": [] }]
            }
        }),
        json!({
            "type": "response.completed",
            "response": { "id": "resp_ok", "status": "completed" }
        }),
    ];

    let mut slow_ok = MockResponsesReply::sse(&ok_sse);
    slow_ok.delay_ms = Some(400);

    let (base_url, state) = start_mock_server(vec![
        MockResponsesReply::error(
            StatusCode::TOO_MANY_REQUESTS,
            vec![("retry-after-ms", "15")],
            r#"{"error":{"message":"rate limited"}}"#,
        ),
        MockResponsesReply::sse(&ok_sse),
        slow_ok,
    ])
    .await;

    let model = deepseek_responses_model(&base_url);

    // 1. Retry 429 succeeds on 2nd attempt
    let msg = stream_openai_responses_simple(
        &model,
        &simple_user_transcript("hi"),
        Some(&SimpleStreamOptions {
            base: StreamOptions {
                api_key: Some("ds-key".to_string()),
                max_retries: Some(1),
                ..Default::default()
            },
            ..Default::default()
        }),
    )
    .result()
    .await;
    assert_eq!(msg.stop_reason, StopReason::Stop);
    assert_eq!(state.captured.lock().unwrap().len(), 2);

    // 2. AbortSignal cancels in-flight request
    let ctrl = AbortController::new();
    let s = stream_openai_responses(
        &model,
        &simple_user_transcript("wait"),
        Some(&OpenAIResponsesOptions {
            base: StreamOptions {
                api_key: Some("ds-key".to_string()),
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

#[tokio::test]
async fn top_level_stream_dispatches_to_openai_responses_provider() {
    let ok_sse = vec![
        json!({ "type": "response.created", "response": { "id": "resp_dispatch" } }),
        json!({
            "type": "response.output_item.added",
            "output_index": 0,
            "item": { "type": "message", "id": "msg_d", "role": "assistant", "status": "in_progress", "content": [] }
        }),
        json!({
            "type": "response.output_text.delta",
            "output_index": 0,
            "delta": "pong"
        }),
        json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "type": "message",
                "id": "msg_d",
                "role": "assistant",
                "status": "completed",
                "content": [{ "type": "output_text", "text": "pong", "annotations": [] }]
            }
        }),
        json!({
            "type": "response.completed",
            "response": { "id": "resp_dispatch", "status": "completed" }
        }),
    ];

    let (base_url, _) = start_mock_server(vec![MockResponsesReply::sse(&ok_sse)]).await;
    let model = deepseek_responses_model(&base_url);
    let ctx = Context {
        system_prompt: Some("Say pong.".to_string()),
        messages: vec![Message::User(UserMessage::text("ping", 1))],
        tools: None,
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
    let mut delta_text = String::new();
    let mut s_iter = s.clone();
    while let Some(ev) = s_iter.next().await {
        if let AssistantMessageEvent::TextDelta { delta, .. } = ev {
            delta_text.push_str(&delta);
        }
    }
    let msg = s.result().await;
    assert_eq!(msg.stop_reason, StopReason::Stop);
    assert_eq!(delta_text, "pong");
}

#[tokio::test]
async fn openai_responses_sse_idle_watchdog_times_out_stalled_stream_as_retryable() {
    let app = Router::new().route(
        "/responses",
        post(|| async {
            let chunk_stream = futures_util::stream::unfold(0u8, |step| async move {
                match step {
                    0 => {
                        let ev = json!({
                            "type": "response.created",
                            "response": { "id": "resp_stalled" }
                        });
                        let initial = format!("event: response.created\ndata: {ev}\n\n");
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

    let model = deepseek_responses_model(&format!("http://{addr}"));
    let started = std::time::Instant::now();
    let msg = stream_openai_responses(
        &model,
        &simple_user_transcript("stall"),
        Some(&OpenAIResponsesOptions {
            base: StreamOptions {
                api_key: Some("ds-key".to_string()),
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
        "Responses SSE idle watchdog should abort stalled stream promptly, took {elapsed:?}"
    );
    let err = msg.error_message.as_deref().unwrap_or("");
    assert!(
        err.to_lowercase().contains("idle timeout"),
        "expected idle timeout error, got: {err}"
    );
    assert!(
        is_retryable_assistant_error(&msg),
        "Responses SSE idle timeout must be classified as retryable, got: {err}"
    );
}

#[tokio::test]
async fn openai_responses_retries_pre_header_drop_and_mid_stream_truncation() {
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
                let ev1 = json!({ "type": "response.created", "response": { "id": "resp_part" } });
                let ev2 = json!({
                    "type": "response.output_item.added",
                    "output_index": 0,
                    "item": { "type": "message", "id": "msg_p", "role": "assistant", "status": "in_progress", "content": [] }
                });
                let ev3 = json!({
                    "type": "response.output_text.delta",
                    "output_index": 0,
                    "delta": "LEAKED-PARTIAL"
                });
                let partial = format!(
                    "event: response.created\ndata: {ev1}\n\nevent: response.output_item.added\ndata: {ev2}\n\nevent: response.output_text.delta\ndata: {ev3}\n\n"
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

            // Attempt 3: clean complete Responses SSE stream
            let ok_events = [
                json!({ "type": "response.created", "response": { "id": "resp_clean" } }),
                json!({
                    "type": "response.output_item.added",
                    "output_index": 0,
                    "item": { "type": "message", "id": "msg_c", "role": "assistant", "status": "in_progress", "content": [] }
                }),
                json!({
                    "type": "response.output_text.delta",
                    "output_index": 0,
                    "delta": "responses recovered"
                }),
                json!({
                    "type": "response.output_item.done",
                    "output_index": 0,
                    "item": {
                        "type": "message",
                        "id": "msg_c",
                        "role": "assistant",
                        "status": "completed",
                        "content": [{ "type": "output_text", "text": "responses recovered", "annotations": [] }]
                    }
                }),
                json!({
                    "type": "response.completed",
                    "response": { "id": "resp_clean", "status": "completed" }
                }),
            ];
            let mut body = String::new();
            for ev in ok_events {
                let t = ev["type"].as_str().unwrap();
                body.push_str(&format!("event: {t}\ndata: {ev}\n\n"));
            }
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

    let model = deepseek_responses_model(&format!("http://{addr}"));
    let s = stream_openai_responses(
        &model,
        &simple_user_transcript("hi"),
        Some(&OpenAIResponsesOptions {
            base: StreamOptions {
                api_key: Some("ds-key".to_string()),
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
        "expected Responses recovery, got err: {:?}",
        msg.error_message
    );
    assert_eq!(
        msg.content,
        vec![ContentBlock::Text(TextContent {
            text: "responses recovered".to_string(),
            text_signature: Some(r#"{"v":1,"id":"msg_c"}"#.to_string()),
        })]
    );
    assert_eq!(start_count, 1);
    assert_eq!(error_events, 0);
    assert_eq!(attempts.load(Ordering::SeqCst), 3);
}

// ===========================================================================
// 5. Tier B: Opt-in Live Cloud Test (#[ignore])
// ===========================================================================

#[tokio::test]
#[ignore = "requires live DEEPSEEK_API_KEY"]
async fn live_deepseek_responses_streaming() {
    let api_key = std::env::var("DEEPSEEK_API_KEY").expect("DEEPSEEK_API_KEY must be set");
    let model = deepseek_responses_model("https://api.deepseek.com");

    // 1. Basic streaming text reply
    let ctx_text = Context {
        system_prompt: Some("Reply concisely.".to_string()),
        messages: vec![Message::User(UserMessage::text(
            "Reply with the single word pong.",
            1,
        ))],
        tools: None,
    };
    let msg_text = stream_simple(
        &model,
        &ctx_text,
        Some(&SimpleStreamOptions::default().with_api_key(api_key.clone())),
    )
    .unwrap()
    .result()
    .await;
    assert_eq!(
        msg_text.stop_reason,
        StopReason::Stop,
        "text error: {:?}",
        msg_text.error_message
    );
    assert!(msg_text.usage.total_tokens > 0);

    // 2. Function tool call + multi-turn tool result replay over DeepSeek /responses
    let ctx_tool = Context {
        system_prompt: Some(
            "You MUST call the lookup_price tool to answer item price questions.".to_string(),
        ),
        messages: vec![Message::User(UserMessage::text(
            "Look up the price of apple using lookup_price.",
            1,
        ))],
        tools: Some(vec![lookup_tool()]),
    };
    let msg_tool = stream_simple(
        &model,
        &ctx_tool,
        Some(&SimpleStreamOptions::default().with_api_key(api_key.clone())),
    )
    .unwrap()
    .result()
    .await;
    assert_eq!(
        msg_tool.stop_reason,
        StopReason::ToolUse,
        "tool error: {:?}",
        msg_tool.error_message
    );
    let tc = msg_tool
        .content
        .iter()
        .find_map(|b| match b {
            ContentBlock::ToolCall(tc) if tc.name == "lookup_price" => Some(tc.clone()),
            _ => None,
        })
        .expect("expected lookup_price tool call");

    // Turn 2: feed back tool_result and verify DeepSeek /responses accepts replayed function_call + function_call_output
    let ctx_turn2 = Context {
        system_prompt: ctx_tool.system_prompt.clone(),
        messages: vec![
            ctx_tool.messages[0].clone(),
            Message::Assistant(msg_tool),
            Message::ToolResult(ToolResultMessage {
                tool_call_id: tc.id.clone(),
                tool_name: tc.name.clone(),
                content: vec![UserContentBlock::text("5.5")],
                details: None,
                usage: None,
                is_error: false,
                timestamp: 3,
                duration_ms: None,
            }),
        ],
        tools: ctx_tool.tools.clone(),
    };
    let msg_turn2 = stream_simple(
        &model,
        &ctx_turn2,
        Some(&SimpleStreamOptions::default().with_api_key(api_key)),
    )
    .unwrap()
    .result()
    .await;
    assert_eq!(
        msg_turn2.stop_reason,
        StopReason::Stop,
        "turn 2 replay error: {:?}",
        msg_turn2.error_message
    );
    let final_text: String = msg_turn2
        .content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        final_text.contains("5.5"),
        "expected turn 2 text to mention 5.5, got: {final_text:?}"
    );
}
