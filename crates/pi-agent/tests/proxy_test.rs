//! Port of `pi-mono/packages/agent/test/proxy.test.ts` (100% offline via local `axum` server).

mod common;

use std::sync::Arc;
use std::time::Instant;

use axum::body::Body;
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::post;
use axum::Router;
use pi_agent::{stream_proxy, ProxyAssistantMessageEvent, ProxyStreamOptions};
use pi_ai::{
    normalize_context, AbortController, AssistantMessageEvent, ContentBlock, Context, JsonObject,
    JsonValue, Model, ModelCost, ModelInputModality, StopReason, ToolCall,
};
use serde_json::json;
use tokio::net::TcpListener;

fn proxy_model() -> Model {
    Model {
        id: "gpt-5.4".to_string(),
        name: "GPT-5.4".to_string(),
        api: "openai-responses".to_string(),
        provider: "openai".to_string(),
        base_url: "https://api.openai.com/v1".to_string(),
        reasoning: true,
        input: vec![ModelInputModality::Text],
        cost: ModelCost::default(),
        context_window: 400_000,
        max_tokens: 128_000,
        ..Model::default()
    }
}

async fn start_mock_proxy(status: StatusCode, body: String) -> String {
    let body = Arc::new(body);
    let app = Router::new().route(
        "/api/stream",
        post(move || {
            let body = Arc::clone(&body);
            async move {
                Response::builder()
                    .status(status)
                    .header("content-type", "text/event-stream")
                    .body(Body::from((*body).clone()))
                    .expect("build response")
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind local test port");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

#[tokio::test]
async fn preserves_tool_call_metadata_received_only_on_toolcall_end() {
    let mut args = JsonObject::new();
    args.insert("value".to_string(), json!("hello"));

    let mut tc = ToolCall::new("call_test|fc_test", "lookup", args);
    tc.namespace = Some("dynamic_tools".to_string());

    let proxy_events = [
        ProxyAssistantMessageEvent::Start,
        ProxyAssistantMessageEvent::ToolcallStart {
            content_index: 0,
            id: "call_test|fc_test".to_string(),
            tool_name: "lookup".to_string(),
        },
        ProxyAssistantMessageEvent::ToolcallDelta {
            content_index: 0,
            delta: r#"{"value":"hello"}"#.to_string(),
        },
        ProxyAssistantMessageEvent::ToolcallEnd {
            content_index: 0,
            tool_call: tc,
        },
        ProxyAssistantMessageEvent::Done {
            reason: StopReason::ToolUse,
            usage: common::create_usage(),
            provider_thinking_level: None,
        },
    ];
    let body = proxy_events
        .iter()
        .map(|ev| format!("data: {}\n\n", serde_json::to_string(ev).unwrap()))
        .collect::<String>();
    let proxy_url = start_mock_proxy(StatusCode::OK, body).await;

    let stream = stream_proxy(
        proxy_model(),
        normalize_context(&Context {
            system_prompt: Some(String::new()),
            messages: vec![],
            tools: None,
        }),
        ProxyStreamOptions {
            auth_token: "test-token".to_string(),
            proxy_url,
            ..Default::default()
        },
    );
    let events = stream.collect_all().await;
    let result = stream.result().await;

    let end_event = events
        .iter()
        .find(|ev| matches!(ev, AssistantMessageEvent::ToolcallEnd { .. }));
    match end_event {
        Some(AssistantMessageEvent::ToolcallEnd { tool_call, .. }) => {
            assert_eq!(tool_call.namespace.as_deref(), Some("dynamic_tools"));
        }
        other => panic!("expected toolcall_end event, got {other:?}"),
    }

    match result.content.first() {
        Some(ContentBlock::ToolCall(tc)) => {
            assert_eq!(tc.arguments.get("value"), Some(&json!("hello")));
            assert_eq!(tc.namespace.as_deref(), Some("dynamic_tools"));
        }
        other => panic!("expected ToolCall block, got {other:?}"),
    }
}

// Regression test for https://github.com/earendil-works/pi/issues/8996
#[tokio::test]
async fn processes_terminal_metadata_when_the_event_is_not_newline_terminated() {
    let start = format!(
        "data: {}\n\n",
        serde_json::to_string(&ProxyAssistantMessageEvent::Start).unwrap()
    );
    let done = format!(
        "data: {}",
        serde_json::to_string(&ProxyAssistantMessageEvent::Done {
            reason: StopReason::Stop,
            usage: common::create_usage(),
            provider_thinking_level: Some("high".to_string()),
        })
        .unwrap()
    );
    let proxy_url = start_mock_proxy(StatusCode::OK, format!("{start}{done}")).await;

    let stream = stream_proxy(
        proxy_model(),
        normalize_context(&Context::default()),
        ProxyStreamOptions {
            auth_token: "test-token".to_string(),
            proxy_url,
            ..Default::default()
        },
    );
    let events = stream.collect_all().await;
    let result = stream.result().await;

    let event_types: Vec<&str> = events.iter().map(AssistantMessageEvent::event_type).collect();
    assert_eq!(event_types, vec!["start", "done"]);
    assert_eq!(result.stop_reason, StopReason::Stop);
    assert_eq!(result.provider_thinking_level.as_deref(), Some("high"));
}

#[tokio::test]
async fn emits_an_error_instead_of_hanging_when_the_stream_ends_without_a_terminal_event() {
    let body = format!(
        "data: {}\n\n",
        serde_json::to_string(&ProxyAssistantMessageEvent::Start).unwrap()
    );
    let proxy_url = start_mock_proxy(StatusCode::OK, body).await;

    let stream = stream_proxy(
        proxy_model(),
        normalize_context(&Context::default()),
        ProxyStreamOptions {
            auth_token: "test-token".to_string(),
            proxy_url,
            ..Default::default()
        },
    );
    let events = stream.collect_all().await;
    let result = stream.result().await;

    let event_types: Vec<&str> = events.iter().map(AssistantMessageEvent::event_type).collect();
    assert_eq!(event_types, vec!["start", "error"]);
    assert_eq!(result.stop_reason, StopReason::Error);
    assert!(
        result
            .error_message
            .as_deref()
            .unwrap_or("")
            .contains("Connection closed by proxy server"),
        "unexpected error_message: {:?}",
        result.error_message
    );
}

// #9265
#[tokio::test]
async fn shows_growing_partial_arguments_without_keeping_the_raw_text_on_the_block_in_linear_time() {
    let content = "line \"quoted\" \\ end\n".repeat(20_000);
    let text = serde_json::to_string(&json!({ "path": "a.ts", "content": content })).unwrap();

    let mut proxy_events = Vec::with_capacity(text.len() / 32 + 4);
    proxy_events.push(ProxyAssistantMessageEvent::Start);
    proxy_events.push(ProxyAssistantMessageEvent::ToolcallStart {
        content_index: 0,
        id: "call_1".to_string(),
        tool_name: "write".to_string(),
    });
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        let end = (index + 32).min(bytes.len());
        let delta = std::str::from_utf8(&bytes[index..end]).unwrap().to_string();
        proxy_events.push(ProxyAssistantMessageEvent::ToolcallDelta {
            content_index: 0,
            delta,
        });
        index = end;
    }

    let mut final_args = JsonObject::new();
    final_args.insert("path".to_string(), json!("a.ts"));
    final_args.insert("content".to_string(), json!(content));
    proxy_events.push(ProxyAssistantMessageEvent::ToolcallEnd {
        content_index: 0,
        tool_call: ToolCall::new("call_1", "write", final_args.clone()),
    });
    proxy_events.push(ProxyAssistantMessageEvent::Done {
        reason: StopReason::ToolUse,
        usage: common::create_usage(),
        provider_thinking_level: None,
    });

    let body = proxy_events
        .iter()
        .map(|ev| format!("data: {}\n\n", serde_json::to_string(ev).unwrap()))
        .collect::<String>();
    let proxy_url = start_mock_proxy(StatusCode::OK, body).await;

    let started = Instant::now();
    let stream = stream_proxy(
        proxy_model(),
        normalize_context(&Context::default()),
        ProxyStreamOptions {
            auth_token: "test-token".to_string(),
            proxy_url,
            ..Default::default()
        },
    );

    let mut shown = 0usize;
    let mut deltas = 0usize;
    while let Some(event) = stream.next_event().await {
        let AssistantMessageEvent::ToolcallDelta { partial, .. } = event else {
            continue;
        };
        let block = partial.content.first().expect("toolcall block");
        let ContentBlock::ToolCall(tc) = block else {
            panic!("expected ToolCall block");
        };
        assert!(tc.thought_signature.is_none());
        assert!(tc.namespace.is_none());
        assert!(tc.arguments_error.is_none());
        if deltas.is_multiple_of(500) {
            let serialized = serde_json::to_value(block).unwrap();
            let mut keys: Vec<String> = serialized
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect();
            keys.sort();
            assert_eq!(keys, vec!["arguments", "id", "name", "type"]);
        }

        let partial_content = tc.arguments.get("content").and_then(JsonValue::as_str);
        let Some(partial_str) = partial_content else {
            continue;
        };
        if deltas.is_multiple_of(500) {
            assert!(content.starts_with(partial_str));
        }
        deltas += 1;
        assert!(partial_str.len() >= shown);
        shown = partial_str.len();
    }
    let result = stream.result().await;

    assert!(shown > content.len() - 64);
    assert_eq!(
        result.content,
        vec![ContentBlock::ToolCall(ToolCall::new(
            "call_1",
            "write",
            final_args,
        ))]
    );
    assert!(
        started.elapsed().as_millis() < 10_000,
        "proxy streaming took too long: {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn surfaces_proxy_http_error_json_message() {
    let proxy_url = start_mock_proxy(
        StatusCode::UNAUTHORIZED,
        serde_json::to_string(&json!({ "error": "invalid token" })).unwrap(),
    )
    .await;

    let stream = stream_proxy(
        proxy_model(),
        normalize_context(&Context::default()),
        ProxyStreamOptions {
            auth_token: "bad-token".to_string(),
            proxy_url,
            ..Default::default()
        },
    );
    let _events = stream.collect_all().await;
    let result = stream.result().await;

    assert_eq!(result.stop_reason, StopReason::Error);
    assert_eq!(
        result.error_message.as_deref(),
        Some("Proxy error: invalid token")
    );
}

#[tokio::test]
async fn handles_pre_aborted_signal_for_proxy_stream() {
    let proxy_url = start_mock_proxy(
        StatusCode::OK,
        format!(
            "data: {}\n\n",
            serde_json::to_string(&ProxyAssistantMessageEvent::Start).unwrap()
        ),
    )
    .await;

    let controller = AbortController::new();
    controller.abort();

    let stream = stream_proxy(
        proxy_model(),
        normalize_context(&Context::default()),
        ProxyStreamOptions {
            auth_token: "test-token".to_string(),
            proxy_url,
            signal: Some(controller.signal()),
            ..Default::default()
        },
    );
    let _events = stream.collect_all().await;
    let result = stream.result().await;

    assert_eq!(result.stop_reason, StopReason::Aborted);
}
