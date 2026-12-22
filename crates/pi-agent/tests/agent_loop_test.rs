//! Port of `pi-mono/packages/agent/test/agent-loop.test.ts` plus XGbot recovery cases.

mod common;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use pi_agent::{
    agent_loop, agent_loop_continue, run_agent_loop, run_tool_call, set_default_stream_fn,
    stream_fn_sync, AfterToolCallResult, AgentContext, AgentEvent, AgentLoopConfig,
    AgentLoopTurnUpdate, AgentMessage, AgentRequestUpdate, AgentTool, AgentToolResult,
    AgentToolUpdateCallback, AgentTurnDecision, BeforeToolCallResult, RunToolCallOptions,
    ThinkingLevel, ToolExecutionMode,
};
use pi_ai::{
    create_assistant_message_event_stream, now_millis, AbortController, AbortSignal,
    AssistantMessageEvent, ContentBlock, JsonValue, Message, StopReason,
    SystemContent, SystemMessage, ThinkingLevel as PiThinkingLevel, ToolCall, Usage, UsageCost,
    UserContent, UserContentBlock, UserMessage,
};
use serde_json::json;
use tokio::sync::Notify;

fn obj_value_schema() -> JsonValue {
    json!({
        "type": "object",
        "properties": {
            "value": { "type": "string" }
        },
        "required": ["value"]
    })
}

fn empty_obj_schema() -> JsonValue {
    json!({
        "type": "object",
        "properties": {}
    })
}

fn make_tool_call(id: &str, name: &str, args: JsonValue) -> ToolCall {
    let map = args.as_object().cloned().unwrap_or_default();
    ToolCall::new(id, name, map)
}

fn tool_result_texts(messages: &[AgentMessage]) -> Vec<(String, String)> {
    messages
        .iter()
        .filter_map(|m| {
            let tr = m.as_tool_result()?;
            let text = tr
                .content
                .iter()
                .map(|b| match b {
                    UserContentBlock::Text(t) => t.text.as_str(),
                    _ => "",
                })
                .collect::<String>();
            Some((tr.tool_call_id.clone(), text))
        })
        .collect()
}

fn tool_event_ids(events: &[AgentEvent], kind: &str) -> Vec<String> {
    events
        .iter()
        .filter_map(|ev| match (kind, ev) {
            ("tool_execution_start", AgentEvent::ToolExecutionStart { tool_call_id, .. }) => {
                Some(tool_call_id.clone())
            }
            ("tool_execution_end", AgentEvent::ToolExecutionEnd { tool_call_id, .. }) => {
                Some(tool_call_id.clone())
            }
            _ => None,
        })
        .collect()
}

type PrepareArgsFn = Arc<dyn Fn(JsonValue) -> Result<JsonValue, String> + Send + Sync>;
type ToolExecFn = Arc<
    dyn Fn(
            String,
            JsonValue,
            Option<AbortSignal>,
            Option<AgentToolUpdateCallback>,
        ) -> pi_agent::BoxFuture<'static, Result<AgentToolResult, String>>
        + Send
        + Sync,
>;

/// Generic closure-backed tool helper for tests.
struct FnTool {
    name: String,
    label: String,
    description: String,
    parameters: JsonValue,
    output_schema: Option<JsonValue>,
    execution_mode: Option<ToolExecutionMode>,
    prepare: Option<PrepareArgsFn>,
    exec: ToolExecFn,
}

impl FnTool {
    fn new<F, Fut>(
        name: &str,
        label: &str,
        description: &str,
        parameters: JsonValue,
        exec: F,
    ) -> Self
    where
        F: Fn(String, JsonValue, Option<AbortSignal>, Option<AgentToolUpdateCallback>) -> Fut
            + Send
            + Sync
            + 'static,
        Fut: std::future::Future<Output = Result<AgentToolResult, String>> + Send + 'static,
    {
        Self {
            name: name.to_string(),
            label: label.to_string(),
            description: description.to_string(),
            parameters,
            output_schema: None,
            execution_mode: None,
            prepare: None,
            exec: Arc::new(move |id, p, s, u| Box::pin(exec(id, p, s, u))),
        }
    }
}

#[async_trait]
impl AgentTool for FnTool {
    fn name(&self) -> &str {
        &self.name
    }
    fn label(&self) -> &str {
        &self.label
    }
    fn description(&self) -> &str {
        &self.description
    }
    fn parameters(&self) -> JsonValue {
        self.parameters.clone()
    }
    fn output_schema(&self) -> Option<JsonValue> {
        self.output_schema.clone()
    }
    fn execution_mode(&self) -> Option<ToolExecutionMode> {
        self.execution_mode
    }
    fn prepare_arguments(&self, args: JsonValue) -> Result<JsonValue, String> {
        if let Some(p) = &self.prepare {
            p(args)
        } else {
            Ok(args)
        }
    }
    async fn execute(
        &self,
        tool_call_id: String,
        params: JsonValue,
        signal: Option<AbortSignal>,
        on_update: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String> {
        (self.exec)(tool_call_id, params, signal, on_update).await
    }
}

async fn run_tool_batch(
    tool: Arc<dyn AgentTool>,
    mut config: AgentLoopConfig,
    signal: AbortSignal,
) -> (Vec<AgentEvent>, Vec<AgentMessage>) {
    let tool_name = tool.name().to_string();
    let context = AgentContext {
        messages: vec![],
        tools: vec![tool],
    };
    let call_index = Arc::new(AtomicUsize::new(0));
    let call_idx_clone = Arc::clone(&call_index);
    config.model = common::create_model();
    let stream = agent_loop(
        vec![common::create_user_message("run three")],
        context,
        config,
        Some(signal),
        Some(stream_fn_sync(move |_model, _ctx, _opts| {
            let mock = create_assistant_message_event_stream();
            let mock_c = mock.clone();
            let idx = call_idx_clone.fetch_add(1, Ordering::SeqCst);
            let tname = tool_name.clone();
            tokio::spawn(async move {
                if idx == 0 {
                    let calls = ["first", "second", "third"]
                        .iter()
                        .enumerate()
                        .map(|(i, val)| {
                            ContentBlock::ToolCall(make_tool_call(
                                &format!("tool-{}", i + 1),
                                &tname,
                                json!({ "value": val }),
                            ))
                        })
                        .collect();
                    let msg = common::create_assistant_message(calls, StopReason::ToolUse);
                    mock_c.push(AssistantMessageEvent::Done {
                        reason: StopReason::ToolUse,
                        message: msg,
                    });
                } else {
                    let msg = common::create_assistant_message(vec![], StopReason::Aborted);
                    mock_c.push(AssistantMessageEvent::Error {
                        reason: StopReason::Aborted,
                        error: msg,
                    });
                }
            });
            Ok(mock)
        })),
    );
    let events = stream.collect_all().await;
    let messages = stream.result().await;
    (events, messages)
}

// ---------------------------------------------------------------------------
// 1. default stream function compatibility
// ---------------------------------------------------------------------------

#[tokio::test]
async fn uses_the_configured_default_when_a_legacy_caller_omits_stream_fn() {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_c = Arc::clone(&calls);
    set_default_stream_fn(Some(stream_fn_sync(move |_m, _ctx, _opts| {
        calls_c.fetch_add(1, Ordering::SeqCst);
        let stream = create_assistant_message_event_stream();
        let sc = stream.clone();
        tokio::spawn(async move {
            sc.push(AssistantMessageEvent::Done {
                reason: StopReason::Stop,
                message: common::create_assistant_message(
                    vec![ContentBlock::text("fallback")],
                    StopReason::Stop,
                ),
            });
        });
        Ok(stream)
    })));

    let context = AgentContext {
        messages: vec![],
        tools: vec![],
    };
    let config = AgentLoopConfig::new(common::create_model(), common::identity_converter());
    let stream = agent_loop(
        vec![common::create_user_message("Hello")],
        context,
        config,
        None,
        None,
    );
    let _ = stream.result().await;
    set_default_stream_fn(None);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

// ---------------------------------------------------------------------------
// 2-35. agentLoop with AgentMessage
// ---------------------------------------------------------------------------

#[tokio::test]
async fn should_emit_events_with_agent_message_types() {
    let context = AgentContext::default();
    let config = AgentLoopConfig::new(common::create_model(), common::identity_converter());
    let stream_fn = stream_fn_sync(|_m, _ctx, _opts| {
        let s = create_assistant_message_event_stream();
        let sc = s.clone();
        tokio::spawn(async move {
            let msg = common::create_assistant_message(
                vec![ContentBlock::text("Hi there!")],
                StopReason::Stop,
            );
            sc.push(AssistantMessageEvent::Done {
                reason: StopReason::Stop,
                message: msg,
            });
        });
        Ok(s)
    });

    let stream = agent_loop(
        vec![common::create_user_message("Hello")],
        context,
        config,
        None,
        Some(stream_fn),
    );
    let events = stream.collect_all().await;
    let messages = stream.result().await;

    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].role(), "user");
    assert_eq!(messages[1].role(), "assistant");

    let event_types: Vec<&str> = events.iter().map(AgentEvent::event_type).collect();
    for expected in [
        "agent_start",
        "turn_start",
        "message_start",
        "message_end",
        "turn_end",
        "agent_end",
    ] {
        assert!(event_types.contains(&expected));
    }
}

#[tokio::test]
async fn should_build_provider_context_exclusively_from_transcript_messages() {
    let initial_system = SystemMessage {
        content: SystemContent::Text("Transcript prompt".to_string()),
        sections: None,
        tools_added: Some(vec![]),
        tools_removed: None,
        timestamp: 1,
    };
    let expected_first = Message::System(initial_system.clone());
    let expected_c = expected_first.clone();

    let stream = agent_loop(
        vec![
            AgentMessage::from(initial_system),
            common::create_user_message("Hello"),
        ],
        AgentContext::default(),
        AgentLoopConfig::new(common::create_model(), common::identity_converter()),
        None,
        Some(stream_fn_sync(move |_m, provider_ctx, _opts| {
            let serialized = serde_json::to_value(&provider_ctx).unwrap();
            let keys: Vec<&str> = serialized
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            assert_eq!(keys, vec!["messages"]);
            assert_eq!(provider_ctx.messages[0], expected_c);

            let resp = create_assistant_message_event_stream();
            let rc = resp.clone();
            tokio::spawn(async move {
                rc.push(AssistantMessageEvent::Done {
                    reason: StopReason::Stop,
                    message: common::create_assistant_message(
                        vec![ContentBlock::text("done")],
                        StopReason::Stop,
                    ),
                });
            });
            Ok(resp)
        })),
    );
    let _ = stream.result().await;
}

#[tokio::test]
async fn should_handle_custom_message_types_via_convert_to_llm() {
    let notification = AgentMessage::Custom(json!({
        "role": "notification",
        "text": "This is a notification",
        "timestamp": now_millis()
    }));
    let context = AgentContext {
        messages: vec![notification],
        tools: vec![],
    };

    let converted_holder: Arc<Mutex<Vec<Message>>> = Arc::new(Mutex::new(vec![]));
    let holder_c = Arc::clone(&converted_holder);

    let config = AgentLoopConfig::new(
        common::create_model(),
        Arc::new(move |messages| {
            let holder_c = Arc::clone(&holder_c);
            Box::pin(async move {
                let out: Vec<Message> = messages
                    .into_iter()
                    .filter(|m| m.role() != "notification")
                    .filter_map(AgentMessage::into_llm)
                    .filter(|m| matches!(m, Message::User(_) | Message::Assistant(_) | Message::ToolResult(_)))
                    .collect();
                *holder_c.lock().unwrap() = out.clone();
                out
            })
        }),
    );

    let stream = agent_loop(
        vec![common::create_user_message("Hello")],
        context,
        config,
        None,
        Some(stream_fn_sync(|_m, _ctx, _opts| {
            let s = create_assistant_message_event_stream();
            let sc = s.clone();
            tokio::spawn(async move {
                sc.push(AssistantMessageEvent::Done {
                    reason: StopReason::Stop,
                    message: common::create_assistant_message(
                        vec![ContentBlock::text("Response")],
                        StopReason::Stop,
                    ),
                });
            });
            Ok(s)
        })),
    );
    let _ = stream.collect_all().await;

    let converted = converted_holder.lock().unwrap();
    assert_eq!(converted.len(), 1);
    assert_eq!(converted[0].role(), "user");
}

#[tokio::test]
async fn should_apply_transform_context_before_convert_to_llm() {
    let context = AgentContext {
        messages: vec![
            common::create_user_message("old message 1"),
            AgentMessage::from(common::create_assistant_message(
                vec![ContentBlock::text("old response 1")],
                StopReason::Stop,
            )),
            common::create_user_message("old message 2"),
            AgentMessage::from(common::create_assistant_message(
                vec![ContentBlock::text("old response 2")],
                StopReason::Stop,
            )),
        ],
        tools: vec![],
    };

    let transformed_len = Arc::new(AtomicUsize::new(0));
    let converted_len = Arc::new(AtomicUsize::new(0));
    let t_len = Arc::clone(&transformed_len);
    let c_len = Arc::clone(&converted_len);

    let mut config = AgentLoopConfig::new(
        common::create_model(),
        Arc::new(move |messages| {
            let c_len = Arc::clone(&c_len);
            Box::pin(async move {
                let out: Vec<Message> = messages
                    .into_iter()
                    .filter_map(AgentMessage::into_llm)
                    .collect();
                c_len.store(out.len(), Ordering::SeqCst);
                out
            })
        }),
    );
    config.transform_context = Some(Arc::new(move |messages, _sig| {
        let t_len = Arc::clone(&t_len);
        Box::pin(async move {
            let start = messages.len().saturating_sub(2);
            let sliced = messages[start..].to_vec();
            t_len.store(sliced.len(), Ordering::SeqCst);
            sliced
        })
    }));

    let stream = agent_loop(
        vec![common::create_user_message("new message")],
        context,
        config,
        None,
        Some(stream_fn_sync(|_m, _ctx, _opts| {
            let s = create_assistant_message_event_stream();
            let sc = s.clone();
            tokio::spawn(async move {
                sc.push(AssistantMessageEvent::Done {
                    reason: StopReason::Stop,
                    message: common::create_assistant_message(
                        vec![ContentBlock::text("Response")],
                        StopReason::Stop,
                    ),
                });
            });
            Ok(s)
        })),
    );
    let _ = stream.collect_all().await;

    assert_eq!(transformed_len.load(Ordering::SeqCst), 2);
    assert_eq!(converted_len.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn should_handle_tool_calls_and_results() {
    let executed = Arc::new(Mutex::new(Vec::<String>::new()));
    let exec_c = Arc::clone(&executed);
    let tool_usage = Usage {
        input: 1,
        output: 2,
        cache_read: 3,
        cache_write: 4,
        cache_write_1h: None,
        reasoning: None,
        image_output: None,
        total_tokens: 10,
        cost: UsageCost {
            input: 0.1,
            output: 0.2,
            cache_read: 0.3,
            cache_write: 0.4,
            total: 1.0,
            total_from_provider: None,
        },
    };
    let patched_usage = Usage {
        input: 5,
        output: 6,
        cache_read: 7,
        cache_write: 8,
        cache_write_1h: None,
        reasoning: None,
        image_output: None,
        total_tokens: 26,
        cost: UsageCost {
            input: 0.5,
            output: 0.6,
            cache_read: 0.7,
            cache_write: 0.8,
            total: 2.6,
            total_from_provider: None,
        },
    };
    let tu_c = tool_usage.clone();
    let tool: Arc<dyn AgentTool> = Arc::new(FnTool::new(
        "echo",
        "Echo",
        "Echo tool",
        obj_value_schema(),
        move |_id, params, _sig, _upd| {
            let exec_c = Arc::clone(&exec_c);
            let tu_c = tu_c.clone();
            async move {
                let val = params["value"].as_str().unwrap().to_string();
                exec_c.lock().unwrap().push(val.clone());
                Ok(AgentToolResult::text(format!("echoed: {val}"))
                    .with_details(json!({ "value": val }))
                    .with_usage(tu_c))
            }
        },
    ));

    let observed_usage = Arc::new(Mutex::new(None::<Usage>));
    let obs_c = Arc::clone(&observed_usage);
    let pu_c = patched_usage.clone();

    let mut config = AgentLoopConfig::new(common::create_model(), common::identity_converter());
    config.after_tool_call = Some(Arc::new(move |ctx, _sig| {
        let obs_c = Arc::clone(&obs_c);
        let pu_c = pu_c.clone();
        Box::pin(async move {
            *obs_c.lock().unwrap() = ctx.result.usage.clone();
            Ok(Some(AfterToolCallResult {
                usage: Some(pu_c),
                ..Default::default()
            }))
        })
    }));

    let call_idx = Arc::new(AtomicUsize::new(0));
    let ci = Arc::clone(&call_idx);
    let stream = agent_loop(
        vec![common::create_user_message("echo something")],
        AgentContext {
            messages: vec![],
            tools: vec![tool],
        },
        config,
        None,
        Some(stream_fn_sync(move |_m, _ctx, _opts| {
            let s = create_assistant_message_event_stream();
            let sc = s.clone();
            let idx = ci.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                if idx == 0 {
                    let msg = common::create_assistant_message(
                        vec![ContentBlock::ToolCall(make_tool_call(
                            "tool-1",
                            "echo",
                            json!({ "value": "hello" }),
                        ))],
                        StopReason::ToolUse,
                    );
                    sc.push(AssistantMessageEvent::Done {
                        reason: StopReason::ToolUse,
                        message: msg,
                    });
                } else {
                    let msg = common::create_assistant_message(
                        vec![ContentBlock::text("done")],
                        StopReason::Stop,
                    );
                    sc.push(AssistantMessageEvent::Done {
                        reason: StopReason::Stop,
                        message: msg,
                    });
                }
            });
            Ok(s)
        })),
    );

    let events = stream.collect_all().await;
    let messages = stream.result().await;

    assert_eq!(*executed.lock().unwrap(), vec!["hello"]);
    assert!(events
        .iter()
        .any(|e| matches!(e, AgentEvent::ToolExecutionStart { .. })));
    let tool_end = events
        .iter()
        .find(|e| matches!(e, AgentEvent::ToolExecutionEnd { .. }))
        .expect("tool_execution_end");
    if let AgentEvent::ToolExecutionEnd { is_error, .. } = tool_end {
        assert!(!*is_error);
    }
    assert_eq!(*observed_usage.lock().unwrap(), Some(tool_usage));
    let tr = messages
        .iter()
        .find_map(AgentMessage::as_tool_result)
        .expect("tool result");
    assert_eq!(tr.usage, Some(patched_usage));
}

// #10549
#[tokio::test]
async fn records_how_long_execute_took_on_the_tool_result_excluding_hooks() {
    let tool: Arc<dyn AgentTool> = Arc::new(FnTool::new(
        "echo",
        "Echo",
        "Echo tool",
        obj_value_schema(),
        |_id, params, _sig, _upd| async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            let val = params["value"].as_str().unwrap().to_string();
            Ok(AgentToolResult::text(val.clone()).with_details(json!({ "value": val })))
        },
    ));

    let mut config = AgentLoopConfig::new(common::create_model(), common::identity_converter());
    config.before_tool_call = Some(Arc::new(|ctx, _sig| {
        Box::pin(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if ctx.tool_call.id == "blocked" {
                Ok(Some(BeforeToolCallResult {
                    block: true,
                    reason: Some("no".to_string()),
                    ..Default::default()
                }))
            } else {
                Ok(None)
            }
        })
    }));

    let call_idx = Arc::new(AtomicUsize::new(0));
    let ci = Arc::clone(&call_idx);
    let stream = agent_loop(
        vec![common::create_user_message("go")],
        AgentContext {
            messages: vec![],
            tools: vec![tool],
        },
        config,
        None,
        Some(stream_fn_sync(move |_m, _ctx, _opts| {
            let s = create_assistant_message_event_stream();
            let sc = s.clone();
            let idx = ci.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let (reason, msg) = if idx == 0 {
                    (
                        StopReason::ToolUse,
                        common::create_assistant_message(
                            vec![
                                ContentBlock::ToolCall(make_tool_call(
                                    "ran",
                                    "echo",
                                    json!({ "value": "a" }),
                                )),
                                ContentBlock::ToolCall(make_tool_call(
                                    "blocked",
                                    "echo",
                                    json!({ "value": "b" }),
                                )),
                            ],
                            StopReason::ToolUse,
                        ),
                    )
                } else {
                    (
                        StopReason::Stop,
                        common::create_assistant_message(
                            vec![ContentBlock::text("done")],
                            StopReason::Stop,
                        ),
                    )
                };
                sc.push(AssistantMessageEvent::Done {
                    reason,
                    message: msg,
                });
            });
            Ok(s)
        })),
    );
    let _ = stream.collect_all().await;
    let results: Vec<_> = stream
        .result()
        .await
        .into_iter()
        .filter_map(|m| m.as_tool_result().cloned())
        .collect();
    assert_eq!(results.len(), 2);
    let ran = &results[0];
    let blocked = &results[1];
    assert!(ran.duration_ms.is_some_and(|ms| (25..100).contains(&ms)), "ran.duration_ms = {:?}", ran.duration_ms);
    assert!(blocked.is_error);
    assert!(blocked.duration_ms.is_none());
}

#[tokio::test]
async fn should_not_execute_tool_calls_from_a_length_truncated_assistant_message() {
    let executed = Arc::new(Mutex::new(Vec::<String>::new()));
    let exec_c = Arc::clone(&executed);
    let tool: Arc<dyn AgentTool> = Arc::new(FnTool::new(
        "echo",
        "Echo",
        "Echo tool",
        obj_value_schema(),
        move |_id, params, _sig, _upd| {
            let exec_c = Arc::clone(&exec_c);
            async move {
                let val = params["value"].as_str().unwrap().to_string();
                exec_c.lock().unwrap().push(val.clone());
                Ok(AgentToolResult::text(format!("echoed: {val}")))
            }
        },
    ));

    let call_idx = Arc::new(AtomicUsize::new(0));
    let ci = Arc::clone(&call_idx);
    let stream = agent_loop(
        vec![common::create_user_message("echo something")],
        AgentContext {
            messages: vec![],
            tools: vec![tool],
        },
        AgentLoopConfig::new(common::create_model(), common::identity_converter()),
        None,
        Some(stream_fn_sync(move |_m, _ctx, _opts| {
            let s = create_assistant_message_event_stream();
            let sc = s.clone();
            let idx = ci.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                if idx == 0 {
                    let msg = common::create_assistant_message(
                        vec![ContentBlock::ToolCall(make_tool_call(
                            "tool-1",
                            "echo",
                            json!({ "value": "hel" }),
                        ))],
                        StopReason::Length,
                    );
                    sc.push(AssistantMessageEvent::Done {
                        reason: StopReason::Length,
                        message: msg,
                    });
                } else {
                    let msg = common::create_assistant_message(
                        vec![ContentBlock::text("done")],
                        StopReason::Stop,
                    );
                    sc.push(AssistantMessageEvent::Done {
                        reason: StopReason::Stop,
                        message: msg,
                    });
                }
            });
            Ok(s)
        })),
    );
    let events = stream.collect_all().await;
    let messages = stream.result().await;

    assert!(executed.lock().unwrap().is_empty());
    let tool_end = events
        .iter()
        .find(|e| matches!(e, AgentEvent::ToolExecutionEnd { .. }))
        .expect("tool_execution_end");
    if let AgentEvent::ToolExecutionEnd {
        is_error, result, ..
    } = tool_end
    {
        assert!(*is_error);
        let text = result
            .content
            .iter()
            .find_map(|b| match b {
                UserContentBlock::Text(t) => Some(t.text.as_str()),
                _ => None,
            })
            .unwrap_or("");
        assert!(text.contains("output token limit"));
    }
    assert_eq!(call_idx.load(Ordering::SeqCst), 2);
    assert_eq!(messages.last().unwrap().role(), "assistant");
}

#[tokio::test]
async fn should_execute_mutated_before_tool_call_args_without_revalidation() {
    let executed = Arc::new(Mutex::new(Vec::<JsonValue>::new()));
    let exec_c = Arc::clone(&executed);
    let tool: Arc<dyn AgentTool> = Arc::new(FnTool::new(
        "echo",
        "Echo",
        "Echo tool",
        obj_value_schema(),
        move |_id, params, _sig, _upd| {
            let exec_c = Arc::clone(&exec_c);
            async move {
                let val = params["value"].clone();
                exec_c.lock().unwrap().push(val.clone());
                Ok(AgentToolResult::text(format!("echoed: {val}")).with_details(json!({ "value": val })))
            }
        },
    ));

    let mut config = AgentLoopConfig::new(common::create_model(), common::identity_converter());
    config.before_tool_call = Some(Arc::new(|mut ctx, _sig| {
        Box::pin(async move {
            if let Some(obj) = ctx.args.as_object_mut() {
                obj.insert("value".to_string(), json!(123));
            }
            Ok(Some(BeforeToolCallResult {
                args: Some(ctx.args),
                ..Default::default()
            }))
        })
    }));

    let call_idx = Arc::new(AtomicUsize::new(0));
    let ci = Arc::clone(&call_idx);
    let stream = agent_loop(
        vec![common::create_user_message("echo something")],
        AgentContext {
            messages: vec![],
            tools: vec![tool],
        },
        config,
        None,
        Some(stream_fn_sync(move |_m, _ctx, _opts| {
            let s = create_assistant_message_event_stream();
            let sc = s.clone();
            let idx = ci.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let (reason, msg) = if idx == 0 {
                    (
                        StopReason::ToolUse,
                        common::create_assistant_message(
                            vec![ContentBlock::ToolCall(make_tool_call(
                                "tool-1",
                                "echo",
                                json!({ "value": "hello" }),
                            ))],
                            StopReason::ToolUse,
                        ),
                    )
                } else {
                    (
                        StopReason::Stop,
                        common::create_assistant_message(
                            vec![ContentBlock::text("done")],
                            StopReason::Stop,
                        ),
                    )
                };
                sc.push(AssistantMessageEvent::Done {
                    reason,
                    message: msg,
                });
            });
            Ok(s)
        })),
    );
    let _ = stream.collect_all().await;

    assert_eq!(*executed.lock().unwrap(), vec![json!(123)]);
}

#[tokio::test]
async fn should_prepare_tool_arguments_for_validation() {
    let executed = Arc::new(Mutex::new(Vec::<JsonValue>::new()));
    let exec_c = Arc::clone(&executed);
    let schema = json!({
        "type": "object",
        "properties": {
            "edits": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "oldText": { "type": "string" },
                        "newText": { "type": "string" }
                    },
                    "required": ["oldText", "newText"]
                }
            }
        },
        "required": ["edits"]
    });
    let mut tool = FnTool::new("edit", "Edit", "Edit tool", schema, move |_id, params, _s, _u| {
        let exec_c = Arc::clone(&exec_c);
        async move {
            exec_c.lock().unwrap().push(params["edits"].clone());
            let count = params["edits"].as_array().map(|a| a.len()).unwrap_or(0);
            Ok(AgentToolResult::text(format!("edited {count}")).with_details(json!({ "count": count })))
        }
    });
    tool.prepare = Some(Arc::new(|args| {
        let Some(obj) = args.as_object() else {
            return Ok(args);
        };
        let (Some(old_text), Some(new_text)) = (
            obj.get("oldText").and_then(JsonValue::as_str),
            obj.get("newText").and_then(JsonValue::as_str),
        ) else {
            return Ok(args);
        };
        let mut edits = obj
            .get("edits")
            .and_then(JsonValue::as_array)
            .cloned()
            .unwrap_or_default();
        edits.push(json!({ "oldText": old_text, "newText": new_text }));
        Ok(json!({ "edits": edits }))
    }));

    let call_idx = Arc::new(AtomicUsize::new(0));
    let ci = Arc::clone(&call_idx);
    let stream = agent_loop(
        vec![common::create_user_message("edit something")],
        AgentContext {
            messages: vec![],
            tools: vec![Arc::new(tool)],
        },
        AgentLoopConfig::new(common::create_model(), common::identity_converter()),
        None,
        Some(stream_fn_sync(move |_m, _ctx, _opts| {
            let s = create_assistant_message_event_stream();
            let sc = s.clone();
            let idx = ci.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let (reason, msg) = if idx == 0 {
                    (
                        StopReason::ToolUse,
                        common::create_assistant_message(
                            vec![ContentBlock::ToolCall(make_tool_call(
                                "tool-1",
                                "edit",
                                json!({ "oldText": "before", "newText": "after" }),
                            ))],
                            StopReason::ToolUse,
                        ),
                    )
                } else {
                    (
                        StopReason::Stop,
                        common::create_assistant_message(
                            vec![ContentBlock::text("done")],
                            StopReason::Stop,
                        ),
                    )
                };
                sc.push(AssistantMessageEvent::Done {
                    reason,
                    message: msg,
                });
            });
            Ok(s)
        })),
    );
    let _ = stream.collect_all().await;

    assert_eq!(
        *executed.lock().unwrap(),
        vec![json!([{ "oldText": "before", "newText": "after" }])]
    );
}

#[tokio::test]
async fn bounded_read_groups_keep_exclusive_boundaries_even_on_recovery() {
    let active = Arc::new(AtomicUsize::new(0));
    let overlap = Arc::new(Mutex::new(Vec::new()));
    let tools: Vec<Arc<dyn AgentTool>> = [
        ("read", Some(ToolExecutionMode::Parallel)),
        ("write", Some(ToolExecutionMode::Sequential)),
        ("custom", None),
    ]
    .into_iter()
    .map(|(name, mode)| {
        let active = active.clone();
        let overlap = overlap.clone();
        let mut tool = FnTool::new(name, name, name, empty_obj_schema(), move |id, _, _, _| {
            let active = active.clone();
            let overlap = overlap.clone();
            async move {
                let count = active.fetch_add(1, Ordering::SeqCst) + 1;
                overlap.lock().unwrap().push((id.clone(), count));
                tokio::task::yield_now().await;
                active.fetch_sub(1, Ordering::SeqCst);
                Ok(AgentToolResult::text(id).with_terminate(true))
            }
        });
        tool.execution_mode = mode;
        Arc::new(tool) as Arc<dyn AgentTool>
    })
    .collect();
    let names = [
        "read", "read", "read", "read", "read", "write", "read", "read", "custom", "read",
    ];
    let answer = common::create_assistant_message(
        names
            .iter()
            .enumerate()
            .map(|(i, name)| {
                ContentBlock::ToolCall(make_tool_call(&i.to_string(), name, json!({})))
            })
            .collect(),
        StopReason::ToolUse,
    );
    let mut recovery = pi_agent::StepRecovery {
        answer: Some(answer.clone()),
        ..Default::default()
    };
    for replay in [false, true] {
        let mut config = AgentLoopConfig::new(common::create_model(), common::identity_converter());
        if replay {
            config.recovery = Some(recovery.clone());
        }
        let msg = answer.clone();
        let stream = agent_loop(
            vec![common::create_user_message("run")],
            AgentContext {
                messages: vec![],
                tools: tools.clone(),
            },
            config,
            None,
            Some(stream_fn_sync(move |_, _, _| {
                assert!(!replay, "must reuse saved answer");
                let s = create_assistant_message_event_stream();
                s.push(AssistantMessageEvent::Done {
                    reason: StopReason::ToolUse,
                    message: msg.clone(),
                });
                Ok(s)
            })),
        );
        let events = stream.collect_all().await;
        let messages = stream.result().await;
        assert_eq!(
            tool_result_texts(&messages),
            (0..names.len())
                .map(|i| (i.to_string(), i.to_string()))
                .collect::<Vec<_>>()
        );
        let starts = tool_event_ids(&events, "tool_execution_start");
        let counts: Vec<_> = overlap
            .lock()
            .unwrap()
            .drain(..)
            .map(|(_, count)| count)
            .collect();
        if replay {
            assert_eq!(starts, ["0", "2", "3", "4", "6", "7", "8", "9"]);
            assert_eq!(counts, [1, 2, 3, 1, 1, 2, 1, 1]);
        } else {
            assert_eq!(counts, [1, 2, 3, 4, 1, 1, 1, 2, 1, 1]);
            for receipt in messages.iter().filter_map(AgentMessage::as_tool_result) {
                if matches!(receipt.tool_call_id.as_str(), "1" | "5") {
                    recovery
                        .results
                        .insert(receipt.tool_call_id.clone(), (receipt.clone(), true));
                }
            }
        }
    }
}

#[tokio::test]
async fn should_emit_tool_execution_end_in_completion_order_but_persist_tool_results_in_source_order(
) {
    let first_resolved = Arc::new(AtomicBool::new(false));
    let parallel_observed = Arc::new(AtomicBool::new(false));
    let release_first = Arc::new(Notify::new());

    let fr = Arc::clone(&first_resolved);
    let po = Arc::clone(&parallel_observed);
    let rf = Arc::clone(&release_first);

    let mut tool = FnTool::new(
        "echo",
        "Echo",
        "Echo tool",
        obj_value_schema(),
        move |_id, params, _sig, _upd| {
            let fr = Arc::clone(&fr);
            let po = Arc::clone(&po);
            let rf = Arc::clone(&rf);
            async move {
                let val = params["value"].as_str().unwrap().to_string();
                if val == "first" {
                    rf.notified().await;
                    fr.store(true, Ordering::SeqCst);
                }
                if val == "second" && !fr.load(Ordering::SeqCst) {
                    po.store(true, Ordering::SeqCst);
                }
                Ok(AgentToolResult::text(format!("echoed: {val}"))
                    .with_details(json!({ "value": val })))
            }
        },
    );
    tool.execution_mode = Some(ToolExecutionMode::Parallel);
    let tool: Arc<dyn AgentTool> = Arc::new(tool);

    let mut config = AgentLoopConfig::new(common::create_model(), common::identity_converter());
    config.tool_execution = Some(ToolExecutionMode::Parallel);

    let call_idx = Arc::new(AtomicUsize::new(0));
    let ci = Arc::clone(&call_idx);
    let rf2 = Arc::clone(&release_first);
    let stream = agent_loop(
        vec![common::create_user_message("echo both")],
        AgentContext {
            messages: vec![],
            tools: vec![tool],
        },
        config,
        None,
        Some(stream_fn_sync(move |_m, _ctx, _opts| {
            let s = create_assistant_message_event_stream();
            let sc = s.clone();
            let idx = ci.fetch_add(1, Ordering::SeqCst);
            let rf2 = Arc::clone(&rf2);
            tokio::spawn(async move {
                if idx == 0 {
                    let msg = common::create_assistant_message(
                        vec![
                            ContentBlock::ToolCall(make_tool_call(
                                "tool-1",
                                "echo",
                                json!({ "value": "first" }),
                            )),
                            ContentBlock::ToolCall(make_tool_call(
                                "tool-2",
                                "echo",
                                json!({ "value": "second" }),
                            )),
                        ],
                        StopReason::ToolUse,
                    );
                    sc.push(AssistantMessageEvent::Done {
                        reason: StopReason::ToolUse,
                        message: msg,
                    });
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        rf2.notify_one();
                    });
                } else {
                    let msg = common::create_assistant_message(
                        vec![ContentBlock::text("done")],
                        StopReason::Stop,
                    );
                    sc.push(AssistantMessageEvent::Done {
                        reason: StopReason::Stop,
                        message: msg,
                    });
                }
            });
            Ok(s)
        })),
    );
    let events = stream.collect_all().await;

    let tool_end_ids = tool_event_ids(&events, "tool_execution_end");
    let tool_result_ids: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::MessageEnd { message } => {
                message.as_tool_result().map(|tr| tr.tool_call_id.clone())
            }
            _ => None,
        })
        .collect();
    let turn_tool_result_ids: Vec<String> = events
        .iter()
        .flat_map(|e| match e {
            AgentEvent::TurnEnd { tool_results, .. } => tool_results
                .iter()
                .map(|tr| tr.tool_call_id.clone())
                .collect::<Vec<_>>(),
            _ => vec![],
        })
        .collect();

    assert!(parallel_observed.load(Ordering::SeqCst));
    assert_eq!(tool_end_ids, vec!["tool-2", "tool-1"]);
    assert_eq!(tool_result_ids, vec!["tool-1", "tool-2"]);
    assert_eq!(turn_tool_result_ids, vec!["tool-1", "tool-2"]);
}

#[tokio::test]
async fn should_inject_queued_messages_after_all_tool_calls_complete() {
    let executed = Arc::new(Mutex::new(Vec::<String>::new()));
    let exec_c = Arc::clone(&executed);
    let tool: Arc<dyn AgentTool> = Arc::new(FnTool::new(
        "echo",
        "Echo",
        "Echo tool",
        obj_value_schema(),
        move |_id, params, _sig, _upd| {
            let exec_c = Arc::clone(&exec_c);
            async move {
                let val = params["value"].as_str().unwrap().to_string();
                exec_c.lock().unwrap().push(val.clone());
                Ok(AgentToolResult::text(format!("ok:{val}"))
                    .with_details(json!({ "value": val })))
            }
        },
    ));

    let queued_msg = common::create_user_message("interrupt");
    let queued_delivered = Arc::new(AtomicBool::new(false));
    let call_idx = Arc::new(AtomicUsize::new(0));
    let saw_interrupt = Arc::new(AtomicBool::new(false));

    let exec_steer = Arc::clone(&executed);
    let qd = Arc::clone(&queued_delivered);
    let qm = queued_msg.clone();

    let mut config = AgentLoopConfig::new(common::create_model(), common::identity_converter());
    config.tool_execution = Some(ToolExecutionMode::Sequential);
    config.get_steering_messages = Some(Arc::new(move || {
        let exec_steer = Arc::clone(&exec_steer);
        let qd = Arc::clone(&qd);
        let qm = qm.clone();
        Box::pin(async move {
            if !exec_steer.lock().unwrap().is_empty() && !qd.swap(true, Ordering::SeqCst) {
                vec![qm]
            } else {
                vec![]
            }
        })
    }));

    let ci = Arc::clone(&call_idx);
    let si = Arc::clone(&saw_interrupt);
    let stream = agent_loop(
        vec![common::create_user_message("start")],
        AgentContext {
            messages: vec![],
            tools: vec![tool],
        },
        config,
        None,
        Some(stream_fn_sync(move |_m, ctx, _opts| {
            let idx = ci.fetch_add(1, Ordering::SeqCst);
            if idx == 1 {
                let found = ctx.messages.iter().any(|m| {
                    matches!(
                        m,
                        Message::User(UserMessage {
                            content: UserContent::Text(t),
                            ..
                        }) if t == "interrupt"
                    )
                });
                si.store(found, Ordering::SeqCst);
            }
            let s = create_assistant_message_event_stream();
            let sc = s.clone();
            tokio::spawn(async move {
                if idx == 0 {
                    let msg = common::create_assistant_message(
                        vec![
                            ContentBlock::ToolCall(make_tool_call(
                                "tool-1",
                                "echo",
                                json!({ "value": "first" }),
                            )),
                            ContentBlock::ToolCall(make_tool_call(
                                "tool-2",
                                "echo",
                                json!({ "value": "second" }),
                            )),
                        ],
                        StopReason::ToolUse,
                    );
                    sc.push(AssistantMessageEvent::Done {
                        reason: StopReason::ToolUse,
                        message: msg,
                    });
                } else {
                    let msg = common::create_assistant_message(
                        vec![ContentBlock::text("done")],
                        StopReason::Stop,
                    );
                    sc.push(AssistantMessageEvent::Done {
                        reason: StopReason::Stop,
                        message: msg,
                    });
                }
            });
            Ok(s)
        })),
    );
    let events = stream.collect_all().await;

    assert_eq!(*executed.lock().unwrap(), vec!["first", "second"]);
    let tool_ends: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::ToolExecutionEnd { is_error, .. } => Some(*is_error),
            _ => None,
        })
        .collect();
    assert_eq!(tool_ends, vec![false, false]);

    let seq: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::MessageStart { message } => {
                if let Some(tr) = message.as_tool_result() {
                    Some(format!("tool:{}", tr.tool_call_id))
                } else if let Some(UserMessage {
                    content: UserContent::Text(t),
                    ..
                }) = message.as_user()
                {
                    Some(t.clone())
                } else {
                    None
                }
            }
            _ => None,
        })
        .collect();
    let idx_of = |s: &str| seq.iter().position(|x| x == s).unwrap();
    assert!(seq.contains(&"interrupt".to_string()));
    assert!(idx_of("tool:tool-1") < idx_of("interrupt"));
    assert!(idx_of("tool:tool-2") < idx_of("interrupt"));
    assert!(saw_interrupt.load(Ordering::SeqCst));
}

#[tokio::test]
async fn should_force_sequential_execution_when_a_tool_has_execution_mode_sequential_even_with_default_parallel_config() {
    let first_resolved = Arc::new(AtomicBool::new(false));
    let parallel_observed = Arc::new(AtomicBool::new(false));
    let release_first = Arc::new(Notify::new());

    let fr = Arc::clone(&first_resolved);
    let po = Arc::clone(&parallel_observed);
    let rf = Arc::clone(&release_first);
    let mut slow_tool = FnTool::new("slow", "Slow", "Slow tool", obj_value_schema(), move |_id, params, _s, _u| {
        let fr = Arc::clone(&fr);
        let po = Arc::clone(&po);
        let rf = Arc::clone(&rf);
        async move {
            let val = params["value"].as_str().unwrap().to_string();
            if val == "first" {
                rf.notified().await;
                fr.store(true, Ordering::SeqCst);
            }
            if val == "second" && !fr.load(Ordering::SeqCst) {
                po.store(true, Ordering::SeqCst);
            }
            Ok(AgentToolResult::text(format!("slow: {val}")).with_details(json!({ "value": val })))
        }
    });
    slow_tool.execution_mode = Some(ToolExecutionMode::Sequential);

    let call_idx = Arc::new(AtomicUsize::new(0));
    let ci = Arc::clone(&call_idx);
    let rf2 = Arc::clone(&release_first);
    let stream = agent_loop(
        vec![common::create_user_message("run both")],
        AgentContext {
            messages: vec![],
            tools: vec![Arc::new(slow_tool)],
        },
        AgentLoopConfig::new(common::create_model(), common::identity_converter()),
        None,
        Some(stream_fn_sync(move |_m, _ctx, _opts| {
            let s = create_assistant_message_event_stream();
            let sc = s.clone();
            let idx = ci.fetch_add(1, Ordering::SeqCst);
            let rf2 = Arc::clone(&rf2);
            tokio::spawn(async move {
                if idx == 0 {
                    let msg = common::create_assistant_message(
                        vec![
                            ContentBlock::ToolCall(make_tool_call(
                                "tool-1",
                                "slow",
                                json!({ "value": "first" }),
                            )),
                            ContentBlock::ToolCall(make_tool_call(
                                "tool-2",
                                "slow",
                                json!({ "value": "second" }),
                            )),
                        ],
                        StopReason::ToolUse,
                    );
                    sc.push(AssistantMessageEvent::Done {
                        reason: StopReason::ToolUse,
                        message: msg,
                    });
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        rf2.notify_one();
                    });
                } else {
                    let msg = common::create_assistant_message(
                        vec![ContentBlock::text("done")],
                        StopReason::Stop,
                    );
                    sc.push(AssistantMessageEvent::Done {
                        reason: StopReason::Stop,
                        message: msg,
                    });
                }
            });
            Ok(s)
        })),
    );
    let events = stream.collect_all().await;

    assert!(!parallel_observed.load(Ordering::SeqCst));
    let tool_result_ids: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::MessageEnd { message } => {
                message.as_tool_result().map(|tr| tr.tool_call_id.clone())
            }
            _ => None,
        })
        .collect();
    assert_eq!(tool_result_ids, vec!["tool-1", "tool-2"]);
}

// #9986
#[tokio::test]
async fn answers_every_tool_call_of_a_sequential_batch_aborted_mid_batch() {
    let controller = AbortController::new();
    let ctrl_c = controller.clone();
    let executed = Arc::new(Mutex::new(Vec::<String>::new()));
    let exec_c = Arc::clone(&executed);
    let mut tool = FnTool::new("slow", "Slow", "Slow tool", obj_value_schema(), move |_id, params, _s, _u| {
        let exec_c = Arc::clone(&exec_c);
        let ctrl_c = ctrl_c.clone();
        async move {
            exec_c
                .lock()
                .unwrap()
                .push(params["value"].as_str().unwrap().to_string());
            ctrl_c.abort();
            Err("interrupted".to_string())
        }
    });
    tool.execution_mode = Some(ToolExecutionMode::Sequential);

    let config = AgentLoopConfig::new(common::create_model(), common::identity_converter());
    let (events, messages) = run_tool_batch(Arc::new(tool), config, controller.signal()).await;

    assert_eq!(*executed.lock().unwrap(), vec!["first"]);
    assert_eq!(
        tool_result_texts(&messages),
        vec![
            ("tool-1".to_string(), "interrupted".to_string()),
            ("tool-2".to_string(), "Operation aborted".to_string()),
            ("tool-3".to_string(), "Operation aborted".to_string()),
        ]
    );
    assert_eq!(
        tool_event_ids(&events, "tool_execution_start"),
        vec!["tool-1", "tool-2", "tool-3"]
    );
    assert_eq!(
        tool_event_ids(&events, "tool_execution_end"),
        vec!["tool-1", "tool-2", "tool-3"]
    );
}

// #9986
#[tokio::test]
async fn answers_every_tool_call_of_a_parallel_batch_aborted_while_calls_are_prepared() {
    let controller = AbortController::new();
    let ctrl_c = controller.clone();
    let executed = Arc::new(Mutex::new(Vec::<String>::new()));
    let exec_c = Arc::clone(&executed);
    let mut tool = FnTool::new(
        "slow",
        "Slow",
        "Slow tool",
        obj_value_schema(),
        move |_id, params, _s, _u| {
            let exec_c = Arc::clone(&exec_c);
            async move {
                let val = params["value"].as_str().unwrap().to_string();
                exec_c.lock().unwrap().push(val.clone());
                Ok(AgentToolResult::text(val))
            }
        },
    );
    tool.execution_mode = Some(ToolExecutionMode::Parallel);
    let tool: Arc<dyn AgentTool> = Arc::new(tool);

    let hook_calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let hc = Arc::clone(&hook_calls);
    let mut config = AgentLoopConfig::new(common::create_model(), common::identity_converter());
    config.before_tool_call = Some(Arc::new(move |ctx, _sig| {
        let hc = Arc::clone(&hc);
        let ctrl_c = ctrl_c.clone();
        Box::pin(async move {
            hc.lock().unwrap().push(ctx.tool_call.id.clone());
            if ctx.tool_call.id == "tool-2" {
                ctrl_c.abort();
            }
            Ok(None)
        })
    }));

    let (events, messages) = run_tool_batch(tool, config, controller.signal()).await;

    assert!(executed.lock().unwrap().is_empty());
    assert_eq!(*hook_calls.lock().unwrap(), vec!["tool-1", "tool-2"]);
    assert_eq!(
        tool_result_texts(&messages),
        vec![
            ("tool-1".to_string(), "Operation aborted".to_string()),
            ("tool-2".to_string(), "Operation aborted".to_string()),
            ("tool-3".to_string(), "Operation aborted".to_string()),
        ]
    );
    assert_eq!(
        tool_event_ids(&events, "tool_execution_start"),
        vec!["tool-1", "tool-2", "tool-3"]
    );
    let mut end_ids = tool_event_ids(&events, "tool_execution_end");
    end_ids.sort();
    assert_eq!(end_ids, vec!["tool-1", "tool-2", "tool-3"]);
}

#[tokio::test]
async fn should_force_sequential_execution_when_one_of_multiple_tools_has_execution_mode_sequential() {
    let execution_order = Arc::new(Mutex::new(Vec::<String>::new()));
    let release_slow = Arc::new(Notify::new());

    let eo1 = Arc::clone(&execution_order);
    let rs1 = Arc::clone(&release_slow);
    let mut slow_tool = FnTool::new("slow", "Slow", "Slow tool", obj_value_schema(), move |_id, params, _s, _u| {
        let eo1 = Arc::clone(&eo1);
        let rs1 = Arc::clone(&rs1);
        async move {
            let val = params["value"].as_str().unwrap().to_string();
            eo1.lock().unwrap().push(format!("slow:{val}"));
            if val == "a" {
                rs1.notified().await;
            }
            Ok(AgentToolResult::text(format!("slow: {val}")))
        }
    });
    slow_tool.execution_mode = Some(ToolExecutionMode::Sequential);

    let eo2 = Arc::clone(&execution_order);
    let fast_tool = FnTool::new("fast", "Fast", "Fast tool", obj_value_schema(), move |_id, params, _s, _u| {
        let eo2 = Arc::clone(&eo2);
        async move {
            let val = params["value"].as_str().unwrap().to_string();
            eo2.lock().unwrap().push(format!("fast:{val}"));
            Ok(AgentToolResult::text(format!("fast: {val}")))
        }
    });

    let call_idx = Arc::new(AtomicUsize::new(0));
    let ci = Arc::clone(&call_idx);
    let rs2 = Arc::clone(&release_slow);
    let stream = agent_loop(
        vec![common::create_user_message("run both")],
        AgentContext {
            messages: vec![],
            tools: vec![Arc::new(slow_tool), Arc::new(fast_tool)],
        },
        AgentLoopConfig::new(common::create_model(), common::identity_converter()),
        None,
        Some(stream_fn_sync(move |_m, _ctx, _opts| {
            let s = create_assistant_message_event_stream();
            let sc = s.clone();
            let idx = ci.fetch_add(1, Ordering::SeqCst);
            let rs2 = Arc::clone(&rs2);
            tokio::spawn(async move {
                if idx == 0 {
                    let msg = common::create_assistant_message(
                        vec![
                            ContentBlock::ToolCall(make_tool_call(
                                "tool-1",
                                "slow",
                                json!({ "value": "a" }),
                            )),
                            ContentBlock::ToolCall(make_tool_call(
                                "tool-2",
                                "fast",
                                json!({ "value": "b" }),
                            )),
                        ],
                        StopReason::ToolUse,
                    );
                    sc.push(AssistantMessageEvent::Done {
                        reason: StopReason::ToolUse,
                        message: msg,
                    });
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        rs2.notify_one();
                    });
                } else {
                    let msg = common::create_assistant_message(
                        vec![ContentBlock::text("done")],
                        StopReason::Stop,
                    );
                    sc.push(AssistantMessageEvent::Done {
                        reason: StopReason::Stop,
                        message: msg,
                    });
                }
            });
            Ok(s)
        })),
    );
    let _ = stream.collect_all().await;

    let order = execution_order.lock().unwrap();
    assert_eq!(order[0], "slow:a");
    assert!(order.contains(&"fast:b".to_string()));
}

#[tokio::test]
async fn should_allow_parallel_execution_when_all_tools_have_execution_mode_parallel() {
    let first_resolved = Arc::new(AtomicBool::new(false));
    let parallel_observed = Arc::new(AtomicBool::new(false));
    let release_first = Arc::new(Notify::new());

    let fr = Arc::clone(&first_resolved);
    let po = Arc::clone(&parallel_observed);
    let rf = Arc::clone(&release_first);
    let mut tool = FnTool::new("echo", "Echo", "Echo tool", obj_value_schema(), move |_id, params, _s, _u| {
        let fr = Arc::clone(&fr);
        let po = Arc::clone(&po);
        let rf = Arc::clone(&rf);
        async move {
            let val = params["value"].as_str().unwrap().to_string();
            if val == "first" {
                rf.notified().await;
                fr.store(true, Ordering::SeqCst);
            }
            if val == "second" && !fr.load(Ordering::SeqCst) {
                po.store(true, Ordering::SeqCst);
            }
            Ok(AgentToolResult::text(format!("echoed: {val}")))
        }
    });
    tool.execution_mode = Some(ToolExecutionMode::Parallel);

    let call_idx = Arc::new(AtomicUsize::new(0));
    let ci = Arc::clone(&call_idx);
    let rf2 = Arc::clone(&release_first);
    let stream = agent_loop(
        vec![common::create_user_message("echo both")],
        AgentContext {
            messages: vec![],
            tools: vec![Arc::new(tool)],
        },
        AgentLoopConfig::new(common::create_model(), common::identity_converter()),
        None,
        Some(stream_fn_sync(move |_m, _ctx, _opts| {
            let s = create_assistant_message_event_stream();
            let sc = s.clone();
            let idx = ci.fetch_add(1, Ordering::SeqCst);
            let rf2 = Arc::clone(&rf2);
            tokio::spawn(async move {
                if idx == 0 {
                    let msg = common::create_assistant_message(
                        vec![
                            ContentBlock::ToolCall(make_tool_call(
                                "tool-1",
                                "echo",
                                json!({ "value": "first" }),
                            )),
                            ContentBlock::ToolCall(make_tool_call(
                                "tool-2",
                                "echo",
                                json!({ "value": "second" }),
                            )),
                        ],
                        StopReason::ToolUse,
                    );
                    sc.push(AssistantMessageEvent::Done {
                        reason: StopReason::ToolUse,
                        message: msg,
                    });
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        rf2.notify_one();
                    });
                } else {
                    let msg = common::create_assistant_message(
                        vec![ContentBlock::text("done")],
                        StopReason::Stop,
                    );
                    sc.push(AssistantMessageEvent::Done {
                        reason: StopReason::Stop,
                        message: msg,
                    });
                }
            });
            Ok(s)
        })),
    );
    let _ = stream.collect_all().await;

    assert!(parallel_observed.load(Ordering::SeqCst));
}

#[tokio::test]
async fn runs_finish_turn_after_tool_result_messages_and_before_turn_end() {
    let tool: Arc<dyn AgentTool> = Arc::new(FnTool::new(
        "echo",
        "Echo",
        "Echo tool",
        obj_value_schema(),
        |_id, params, _s, _u| async move {
            let val = params["value"].as_str().unwrap().to_string();
            Ok(AgentToolResult::text(val).with_terminate(true))
        },
    ));
    let ordering = Arc::new(Mutex::new(Vec::<String>::new()));
    let ord_ft = Arc::clone(&ordering);
    let mut config = AgentLoopConfig::new(common::create_model(), common::identity_converter());
    config.finish_turn = Some(Arc::new(move |turn, _sig| {
        let ord_ft = Arc::clone(&ord_ft);
        Box::pin(async move {
            ord_ft.lock().unwrap().push("finishTurn".to_string());
            assert_eq!(turn.tool_results.len(), 1);
            assert_eq!(turn.context.messages.last().unwrap().role(), "toolResult");
            None
        })
    }));

    let ord_ev = Arc::clone(&ordering);
    run_agent_loop(
        vec![common::create_user_message("echo")],
        AgentContext {
            messages: vec![],
            tools: vec![tool],
        },
        config,
        Arc::new(move |event| {
            let ord_ev = Arc::clone(&ord_ev);
            Box::pin(async move {
                match event {
                    AgentEvent::MessageEnd { message } => {
                        ord_ev
                            .lock()
                            .unwrap()
                            .push(format!("message_end:{}", message.role()));
                    }
                    AgentEvent::TurnEnd { .. } => {
                        ord_ev.lock().unwrap().push("turn_end".to_string());
                    }
                    _ => {}
                }
            })
        }),
        None,
        Some(stream_fn_sync(|_m, _ctx, _opts| {
            let s = create_assistant_message_event_stream();
            let sc = s.clone();
            tokio::spawn(async move {
                sc.push(AssistantMessageEvent::Done {
                    reason: StopReason::ToolUse,
                    message: common::create_assistant_message(
                        vec![ContentBlock::ToolCall(make_tool_call(
                            "tool-1",
                            "echo",
                            json!({ "value": "hello" }),
                        ))],
                        StopReason::ToolUse,
                    ),
                });
            });
            Ok(s)
        })),
    )
    .await
    .unwrap();

    let ord = ordering.lock().unwrap();
    let tail: Vec<&str> = ord.iter().rev().take(3).rev().map(String::as_str).collect();
    assert_eq!(tail, vec!["message_end:toolResult", "finishTurn", "turn_end"]);
}

async fn assert_finish_turn_hard_exit(reason: StopReason) {
    let ordering = Arc::new(Mutex::new(Vec::<String>::new()));
    let provider_calls = Arc::new(AtomicUsize::new(0));
    let steering_polls = Arc::new(AtomicUsize::new(0));
    let follow_up_polls = Arc::new(AtomicUsize::new(0));

    let ord_ft = Arc::clone(&ordering);
    let sp = Arc::clone(&steering_polls);
    let fp = Arc::clone(&follow_up_polls);
    let mut config = AgentLoopConfig::new(common::create_model(), common::identity_converter());
    config.finish_turn = Some(Arc::new(move |turn, _sig| {
        let ord_ft = Arc::clone(&ord_ft);
        Box::pin(async move {
            assert_eq!(turn.message.stop_reason, reason);
            ord_ft.lock().unwrap().push("finishTurn".to_string());
            Some(AgentTurnDecision::Continue)
        })
    }));
    config.get_steering_messages = Some(Arc::new(move || {
        let sp = Arc::clone(&sp);
        Box::pin(async move {
            sp.fetch_add(1, Ordering::SeqCst);
            vec![]
        })
    }));
    config.get_follow_up_messages = Some(Arc::new(move || {
        let fp = Arc::clone(&fp);
        Box::pin(async move {
            fp.fetch_add(1, Ordering::SeqCst);
            vec![common::create_user_message("queued")]
        })
    }));

    let ord_ev = Arc::clone(&ordering);
    let pc = Arc::clone(&provider_calls);
    run_agent_loop(
        vec![common::create_user_message("run")],
        AgentContext::default(),
        config,
        Arc::new(move |event| {
            let ord_ev = Arc::clone(&ord_ev);
            Box::pin(async move {
                if matches!(event, AgentEvent::TurnEnd { .. }) {
                    ord_ev.lock().unwrap().push("turn_end".to_string());
                }
            })
        }),
        None,
        Some(stream_fn_sync(move |_m, _ctx, _opts| {
            pc.fetch_add(1, Ordering::SeqCst);
            let s = create_assistant_message_event_stream();
            let sc = s.clone();
            tokio::spawn(async move {
                let mut err = common::create_assistant_message(vec![], reason);
                err.error_message = Some(format!("{reason:?}"));
                sc.push(AssistantMessageEvent::Error { reason, error: err });
            });
            Ok(s)
        })),
    )
    .await
    .unwrap();

    assert_eq!(*ordering.lock().unwrap(), vec!["finishTurn", "turn_end"]);
    assert_eq!(provider_calls.load(Ordering::SeqCst), 1);
    assert_eq!(steering_polls.load(Ordering::SeqCst), 1);
    assert_eq!(follow_up_polls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn runs_finish_turn_for_error_assistant_before_turn_end_without_changing_hard_exit() {
    assert_finish_turn_hard_exit(StopReason::Error).await;
}

#[tokio::test]
async fn runs_finish_turn_for_aborted_assistant_before_turn_end_without_changing_hard_exit() {
    assert_finish_turn_hard_exit(StopReason::Aborted).await;
}

#[tokio::test]
async fn action_end_skips_queue_polling_and_next_turn_preparation() {
    let tool: Arc<dyn AgentTool> = Arc::new(FnTool::new(
        "noop",
        "Noop",
        "Noop tool",
        empty_obj_schema(),
        |_id, _p, _s, _u| async move { Ok(AgentToolResult::text("done")) },
    ));
    let provider_calls = Arc::new(AtomicUsize::new(0));
    let steering_polls = Arc::new(AtomicUsize::new(0));
    let follow_up_polls = Arc::new(AtomicUsize::new(0));
    let prepare_next_calls = Arc::new(AtomicUsize::new(0));

    let sp = Arc::clone(&steering_polls);
    let fp = Arc::clone(&follow_up_polls);
    let pnc = Arc::clone(&prepare_next_calls);
    let mut config = AgentLoopConfig::new(common::create_model(), common::identity_converter());
    config.finish_turn = Some(Arc::new(|_t, _s| {
        Box::pin(async { Some(AgentTurnDecision::End) })
    }));
    config.prepare_next_turn = Some(Arc::new(move |_ctx| {
        let pnc = Arc::clone(&pnc);
        Box::pin(async move {
            pnc.fetch_add(1, Ordering::SeqCst);
            None
        })
    }));
    config.get_steering_messages = Some(Arc::new(move || {
        let sp = Arc::clone(&sp);
        Box::pin(async move {
            sp.fetch_add(1, Ordering::SeqCst);
            vec![]
        })
    }));
    config.get_follow_up_messages = Some(Arc::new(move || {
        let fp = Arc::clone(&fp);
        Box::pin(async move {
            fp.fetch_add(1, Ordering::SeqCst);
            vec![common::create_user_message("queued")]
        })
    }));

    let pc = Arc::clone(&provider_calls);
    let stream = agent_loop(
        vec![common::create_user_message("run")],
        AgentContext {
            messages: vec![],
            tools: vec![tool],
        },
        config,
        None,
        Some(stream_fn_sync(move |_m, _ctx, _opts| {
            pc.fetch_add(1, Ordering::SeqCst);
            let s = create_assistant_message_event_stream();
            let sc = s.clone();
            tokio::spawn(async move {
                sc.push(AssistantMessageEvent::Done {
                    reason: StopReason::ToolUse,
                    message: common::create_assistant_message(
                        vec![ContentBlock::ToolCall(make_tool_call(
                            "tool-1",
                            "noop",
                            json!({}),
                        ))],
                        StopReason::ToolUse,
                    ),
                });
            });
            Ok(s)
        })),
    );
    let _ = stream.result().await;

    assert_eq!(provider_calls.load(Ordering::SeqCst), 1);
    assert_eq!(steering_polls.load(Ordering::SeqCst), 1);
    assert_eq!(follow_up_polls.load(Ordering::SeqCst), 0);
    assert_eq!(prepare_next_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn makes_exactly_one_context_only_request_when_no_natural_request_satisfies_continuation() {
    let provider_calls = Arc::new(AtomicUsize::new(0));
    let finish_calls = Arc::new(AtomicUsize::new(0));
    let fc = Arc::clone(&finish_calls);
    let mut config = AgentLoopConfig::new(common::create_model(), common::identity_converter());
    config.finish_turn = Some(Arc::new(move |_t, _s| {
        let fc = Arc::clone(&fc);
        Box::pin(async move {
            let n = fc.fetch_add(1, Ordering::SeqCst) + 1;
            if n == 1 {
                Some(AgentTurnDecision::Continue)
            } else {
                None
            }
        })
    }));

    let pc = Arc::clone(&provider_calls);
    let stream = agent_loop(
        vec![common::create_user_message("run")],
        AgentContext::default(),
        config,
        None,
        Some(stream_fn_sync(move |_m, _ctx, _opts| {
            let n = pc.fetch_add(1, Ordering::SeqCst) + 1;
            let s = create_assistant_message_event_stream();
            let sc = s.clone();
            tokio::spawn(async move {
                sc.push(AssistantMessageEvent::Done {
                    reason: StopReason::Stop,
                    message: common::create_assistant_message(
                        vec![ContentBlock::text(format!("response {n}"))],
                        StopReason::Stop,
                    ),
                });
            });
            Ok(s)
        })),
    );
    let _ = stream.result().await;

    assert_eq!(provider_calls.load(Ordering::SeqCst), 2);
    assert_eq!(finish_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn lets_a_natural_tool_result_request_satisfy_continuation() {
    let tool: Arc<dyn AgentTool> = Arc::new(FnTool::new(
        "noop",
        "Noop",
        "Noop tool",
        empty_obj_schema(),
        |_id, _p, _s, _u| async move { Ok(AgentToolResult::text("done")) },
    ));
    let provider_calls = Arc::new(AtomicUsize::new(0));
    let finish_calls = Arc::new(AtomicUsize::new(0));
    let fc = Arc::clone(&finish_calls);
    let mut config = AgentLoopConfig::new(common::create_model(), common::identity_converter());
    config.finish_turn = Some(Arc::new(move |_t, _s| {
        let fc = Arc::clone(&fc);
        Box::pin(async move {
            let n = fc.fetch_add(1, Ordering::SeqCst) + 1;
            if n == 1 {
                Some(AgentTurnDecision::Continue)
            } else {
                None
            }
        })
    }));

    let pc = Arc::clone(&provider_calls);
    let stream = agent_loop(
        vec![common::create_user_message("run")],
        AgentContext {
            messages: vec![],
            tools: vec![tool],
        },
        config,
        None,
        Some(stream_fn_sync(move |_m, _ctx, _opts| {
            let n = pc.fetch_add(1, Ordering::SeqCst) + 1;
            let s = create_assistant_message_event_stream();
            let sc = s.clone();
            tokio::spawn(async move {
                let (reason, msg) = if n == 1 {
                    (
                        StopReason::ToolUse,
                        common::create_assistant_message(
                            vec![ContentBlock::ToolCall(make_tool_call(
                                "tool-1",
                                "noop",
                                json!({}),
                            ))],
                            StopReason::ToolUse,
                        ),
                    )
                } else {
                    (
                        StopReason::Stop,
                        common::create_assistant_message(
                            vec![ContentBlock::text("done")],
                            StopReason::Stop,
                        ),
                    )
                };
                sc.push(AssistantMessageEvent::Done {
                    reason,
                    message: msg,
                });
            });
            Ok(s)
        })),
    );
    let _ = stream.result().await;

    assert_eq!(provider_calls.load(Ordering::SeqCst), 2);
    assert_eq!(finish_calls.load(Ordering::SeqCst), 2);
}

async fn assert_queue_satisfies_continuation(queue_kind: &'static str) {
    let queued_message = common::create_user_message(queue_kind);
    let provider_calls = Arc::new(AtomicUsize::new(0));
    let finish_calls = Arc::new(AtomicUsize::new(0));
    let steering_polls = Arc::new(AtomicUsize::new(0));
    let follow_up_delivered = Arc::new(AtomicBool::new(false));
    let second_request_users = Arc::new(Mutex::new(Vec::<String>::new()));

    let fc = Arc::clone(&finish_calls);
    let sp = Arc::clone(&steering_polls);
    let fud = Arc::clone(&follow_up_delivered);
    let qm1 = queued_message.clone();
    let qm2 = queued_message.clone();

    let mut config = AgentLoopConfig::new(common::create_model(), common::identity_converter());
    config.finish_turn = Some(Arc::new(move |_t, _s| {
        let fc = Arc::clone(&fc);
        Box::pin(async move {
            let n = fc.fetch_add(1, Ordering::SeqCst) + 1;
            if n == 1 {
                Some(AgentTurnDecision::Continue)
            } else {
                None
            }
        })
    }));
    config.get_steering_messages = Some(Arc::new(move || {
        let sp = Arc::clone(&sp);
        let qm1 = qm1.clone();
        Box::pin(async move {
            let n = sp.fetch_add(1, Ordering::SeqCst) + 1;
            if queue_kind == "steering" && n == 2 {
                vec![qm1]
            } else {
                vec![]
            }
        })
    }));
    config.get_follow_up_messages = Some(Arc::new(move || {
        let fud = Arc::clone(&fud);
        let qm2 = qm2.clone();
        Box::pin(async move {
            if queue_kind != "follow-up" || fud.swap(true, Ordering::SeqCst) {
                vec![]
            } else {
                vec![qm2]
            }
        })
    }));

    let pc = Arc::clone(&provider_calls);
    let sru = Arc::clone(&second_request_users);
    let stream = agent_loop(
        vec![common::create_user_message("run")],
        AgentContext::default(),
        config,
        None,
        Some(stream_fn_sync(move |_m, ctx, _opts| {
            let n = pc.fetch_add(1, Ordering::SeqCst) + 1;
            if n == 2 {
                let mut guard = sru.lock().unwrap();
                for msg in &ctx.messages {
                    if let Message::User(UserMessage {
                        content: UserContent::Text(t),
                        ..
                    }) = msg
                    {
                        guard.push(t.clone());
                    }
                }
            }
            let s = create_assistant_message_event_stream();
            let sc = s.clone();
            tokio::spawn(async move {
                sc.push(AssistantMessageEvent::Done {
                    reason: StopReason::Stop,
                    message: common::create_assistant_message(
                        vec![ContentBlock::text("done")],
                        StopReason::Stop,
                    ),
                });
            });
            Ok(s)
        })),
    );
    let _ = stream.result().await;

    assert_eq!(provider_calls.load(Ordering::SeqCst), 2);
    assert_eq!(finish_calls.load(Ordering::SeqCst), 2);
    assert!(second_request_users
        .lock()
        .unwrap()
        .contains(&queue_kind.to_string()));
}

#[tokio::test]
async fn lets_a_natural_steering_request_satisfy_continuation() {
    assert_queue_satisfies_continuation("steering").await;
}

#[tokio::test]
async fn lets_a_natural_follow_up_request_satisfy_continuation() {
    assert_queue_satisfies_continuation("follow-up").await;
}

#[tokio::test]
async fn prepares_the_initial_request_after_pending_messages_and_can_replace_request_state() {
    let mut replacement_model = common::create_model();
    replacement_model.id = "replacement".to_string();
    replacement_model.name = "replacement".to_string();
    let canonical_message = common::create_user_message("canonical projection");
    let steering_message = common::create_user_message("steering");

    let completed_messages = Arc::new(Mutex::new(Vec::<AgentMessage>::new()));
    let steering_delivered = Arc::new(AtomicBool::new(false));
    let prepare_calls = Arc::new(AtomicUsize::new(0));

    let sd = Arc::clone(&steering_delivered);
    let sm1 = steering_message.clone();
    let sm2 = steering_message.clone();
    let cm_prep = Arc::clone(&completed_messages);
    let pc_prep = Arc::clone(&prepare_calls);
    let rm_prep = replacement_model.clone();
    let canon_prep = canonical_message.clone();

    let mut config = AgentLoopConfig::new(common::create_model(), common::identity_converter());
    config.get_steering_messages = Some(Arc::new(move || {
        let sd = Arc::clone(&sd);
        let sm1 = sm1.clone();
        Box::pin(async move {
            if sd.swap(true, Ordering::SeqCst) {
                vec![]
            } else {
                vec![sm1]
            }
        })
    }));
    config.prepare_request = Some(Arc::new(move |req, _sig| {
        let cm_prep = Arc::clone(&cm_prep);
        let pc_prep = Arc::clone(&pc_prep);
        let rm_prep = rm_prep.clone();
        let canon_prep = canon_prep.clone();
        let sm2 = sm2.clone();
        Box::pin(async move {
            pc_prep.fetch_add(1, Ordering::SeqCst);
            assert!(cm_prep.lock().unwrap().contains(&sm2));
            assert!(req.context.messages.contains(&sm2));
            let mut next_ctx = req.context;
            next_ctx.messages = vec![canon_prep];
            Some(AgentRequestUpdate {
                context: Some(next_ctx),
                model: Some(rm_prep),
                thinking_level: Some(ThinkingLevel::High),
            })
        })
    }));

    let cm_ev = Arc::clone(&completed_messages);
    let rm_check = replacement_model.clone();
    let canon_llm = canonical_message.as_llm().cloned().unwrap();

    run_agent_loop(
        vec![common::create_user_message("prompt")],
        AgentContext::default(),
        config,
        Arc::new(move |event| {
            let cm_ev = Arc::clone(&cm_ev);
            Box::pin(async move {
                if let AgentEvent::MessageEnd { message } = event {
                    cm_ev.lock().unwrap().push(message);
                }
            })
        }),
        None,
        Some(stream_fn_sync(move |model, ctx, opts| {
            assert_eq!(model, rm_check);
            assert_eq!(ctx.messages, vec![canon_llm.clone()]);
            assert_eq!(opts.and_then(|o| o.reasoning), Some(PiThinkingLevel::High));
            let resp = create_assistant_message_event_stream();
            let rc = resp.clone();
            tokio::spawn(async move {
                rc.push(AssistantMessageEvent::Done {
                    reason: StopReason::Stop,
                    message: common::create_assistant_message(
                        vec![ContentBlock::text("done")],
                        StopReason::Stop,
                    ),
                });
            });
            Ok(resp)
        })),
    )
    .await
    .unwrap();

    assert_eq!(prepare_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn does_not_poll_steering_after_prepare_request() {
    let queued = Arc::new(Mutex::new(Vec::<AgentMessage>::new()));
    let late_steering = common::create_user_message("late steering");
    let request_included_steering = Arc::new(Mutex::new(Vec::<bool>::new()));
    let request_preparations = Arc::new(AtomicUsize::new(0));
    let steering_polls = Arc::new(AtomicUsize::new(0));

    let q1 = Arc::clone(&queued);
    let sp = Arc::clone(&steering_polls);
    let q2 = Arc::clone(&queued);
    let rp = Arc::clone(&request_preparations);
    let ls1 = late_steering.clone();
    let ls_llm = late_steering.as_llm().cloned().unwrap();

    let mut config = AgentLoopConfig::new(common::create_model(), common::identity_converter());
    config.get_steering_messages = Some(Arc::new(move || {
        let q1 = Arc::clone(&q1);
        let sp = Arc::clone(&sp);
        Box::pin(async move {
            sp.fetch_add(1, Ordering::SeqCst);
            std::mem::take(&mut *q1.lock().unwrap())
        })
    }));
    config.prepare_request = Some(Arc::new(move |_req, _sig| {
        let q2 = Arc::clone(&q2);
        let rp = Arc::clone(&rp);
        let ls1 = ls1.clone();
        Box::pin(async move {
            let n = rp.fetch_add(1, Ordering::SeqCst) + 1;
            if n == 1 {
                q2.lock().unwrap().push(ls1);
            }
            None
        })
    }));

    let ris = Arc::clone(&request_included_steering);
    let stream = agent_loop(
        vec![common::create_user_message("run")],
        AgentContext::default(),
        config,
        None,
        Some(stream_fn_sync(move |_m, ctx, _opts| {
            ris.lock().unwrap().push(ctx.messages.contains(&ls_llm));
            let resp = create_assistant_message_event_stream();
            let rc = resp.clone();
            tokio::spawn(async move {
                rc.push(AssistantMessageEvent::Done {
                    reason: StopReason::Stop,
                    message: common::create_assistant_message(
                        vec![ContentBlock::text("done")],
                        StopReason::Stop,
                    ),
                });
            });
            Ok(resp)
        })),
    );
    let _ = stream.result().await;

    assert_eq!(*request_included_steering.lock().unwrap(), vec![false, true]);
    assert_eq!(request_preparations.load(Ordering::SeqCst), 2);
    assert_eq!(steering_polls.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn should_use_prepare_next_turn_snapshot_before_continuing() {
    let tool: Arc<dyn AgentTool> = Arc::new(FnTool::new(
        "echo",
        "Echo",
        "Echo tool",
        obj_value_schema(),
        |_id, params, _s, _u| async move {
            let val = params["value"].as_str().unwrap().to_string();
            Ok(AgentToolResult::text(format!("echoed: {val}"))
                .with_details(json!({ "value": val })))
        },
    ));
    let converted_second_has_update = Arc::new(AtomicBool::new(false));
    let prepare_calls = Arc::new(AtomicUsize::new(0));
    let prepared = Arc::new(AtomicBool::new(false));

    let pc = Arc::clone(&prepare_calls);
    let pr = Arc::clone(&prepared);
    let mut config = AgentLoopConfig::new(common::create_model(), common::identity_converter());
    config.prepare_next_turn = Some(Arc::new(move |turn| {
        let pc = Arc::clone(&pc);
        let pr = Arc::clone(&pr);
        Box::pin(async move {
            pc.fetch_add(1, Ordering::SeqCst);
            if pr.swap(true, Ordering::SeqCst) {
                return None;
            }
            Some(AgentLoopTurnUpdate {
                context: Some(turn.context),
                messages: Some(vec![AgentMessage::from(SystemMessage {
                    content: SystemContent::Text("updated guidance".to_string()),
                    sections: None,
                    tools_added: None,
                    tools_removed: None,
                    timestamp: 1,
                })]),
                model: None,
                thinking_level: None,
            })
        })
    }));

    let llm_calls = Arc::new(AtomicUsize::new(0));
    let lc = Arc::clone(&llm_calls);
    let csh = Arc::clone(&converted_second_has_update);
    let stream = agent_loop(
        vec![common::create_user_message("echo something")],
        AgentContext {
            messages: vec![],
            tools: vec![tool],
        },
        config,
        None,
        Some(stream_fn_sync(move |_m, ctx, _opts| {
            let n = lc.fetch_add(1, Ordering::SeqCst) + 1;
            if n == 2 {
                let has = ctx.messages.iter().any(|m| {
                    matches!(
                        m,
                        Message::System(SystemMessage {
                            content: SystemContent::Text(t),
                            ..
                        }) if t == "updated guidance"
                    )
                });
                csh.store(has, Ordering::SeqCst);
            }
            let s = create_assistant_message_event_stream();
            let sc = s.clone();
            tokio::spawn(async move {
                if n == 1 {
                    sc.push(AssistantMessageEvent::Done {
                        reason: StopReason::ToolUse,
                        message: common::create_assistant_message(
                            vec![ContentBlock::ToolCall(make_tool_call(
                                "tool-1",
                                "echo",
                                json!({ "value": "hello" }),
                            ))],
                            StopReason::ToolUse,
                        ),
                    });
                } else {
                    sc.push(AssistantMessageEvent::Done {
                        reason: StopReason::Stop,
                        message: common::create_assistant_message(
                            vec![ContentBlock::text("done")],
                            StopReason::Stop,
                        ),
                    });
                }
            });
            Ok(s)
        })),
    );
    let _ = stream.collect_all().await;

    assert_eq!(llm_calls.load(Ordering::SeqCst), 2);
    assert_eq!(prepare_calls.load(Ordering::SeqCst), 1);
    assert!(converted_second_has_update.load(Ordering::SeqCst));
}

#[tokio::test]
async fn picks_up_steering_queued_during_prepare_next_turn_before_the_next_request() {
    let tool: Arc<dyn AgentTool> = Arc::new(FnTool::new(
        "noop",
        "Noop",
        "Noop tool",
        empty_obj_schema(),
        |_id, _p, _s, _u| async move { Ok(AgentToolResult::text("done")) },
    ));
    let queued = Arc::new(Mutex::new(Vec::<AgentMessage>::new()));
    let late_steering = common::create_user_message("late steering");
    let provider_calls = Arc::new(AtomicUsize::new(0));
    let second_included = Arc::new(AtomicBool::new(false));

    let q1 = Arc::clone(&queued);
    let q2 = Arc::clone(&queued);
    let ls1 = late_steering.clone();
    let ls_llm = late_steering.as_llm().cloned().unwrap();

    let mut config = AgentLoopConfig::new(common::create_model(), common::identity_converter());
    config.prepare_next_turn = Some(Arc::new(move |_turn| {
        let q1 = Arc::clone(&q1);
        let ls1 = ls1.clone();
        Box::pin(async move {
            q1.lock().unwrap().push(ls1);
            None
        })
    }));
    config.get_steering_messages = Some(Arc::new(move || {
        let q2 = Arc::clone(&q2);
        Box::pin(async move { std::mem::take(&mut *q2.lock().unwrap()) })
    }));

    let pc = Arc::clone(&provider_calls);
    let si = Arc::clone(&second_included);
    let stream = agent_loop(
        vec![common::create_user_message("run")],
        AgentContext {
            messages: vec![],
            tools: vec![tool],
        },
        config,
        None,
        Some(stream_fn_sync(move |_m, ctx, _opts| {
            let n = pc.fetch_add(1, Ordering::SeqCst) + 1;
            if n == 2 {
                si.store(ctx.messages.contains(&ls_llm), Ordering::SeqCst);
            }
            let s = create_assistant_message_event_stream();
            let sc = s.clone();
            tokio::spawn(async move {
                let (reason, msg) = if n == 1 {
                    (
                        StopReason::ToolUse,
                        common::create_assistant_message(
                            vec![ContentBlock::ToolCall(make_tool_call(
                                "tool-1",
                                "noop",
                                json!({}),
                            ))],
                            StopReason::ToolUse,
                        ),
                    )
                } else {
                    (
                        StopReason::Stop,
                        common::create_assistant_message(
                            vec![ContentBlock::text("done")],
                            StopReason::Stop,
                        ),
                    )
                };
                sc.push(AssistantMessageEvent::Done {
                    reason,
                    message: msg,
                });
            });
            Ok(s)
        })),
    );
    let _ = stream.result().await;

    assert_eq!(provider_calls.load(Ordering::SeqCst), 2);
    assert!(second_included.load(Ordering::SeqCst));
}

#[tokio::test]
async fn action_end_receives_finalized_turn_context_and_stops_before_queue_polling() {
    let executed = Arc::new(Mutex::new(Vec::<String>::new()));
    let exec_c = Arc::clone(&executed);
    let tool: Arc<dyn AgentTool> = Arc::new(FnTool::new(
        "echo",
        "Echo",
        "Echo tool",
        obj_value_schema(),
        move |_id, params, _s, _u| {
            let exec_c = Arc::clone(&exec_c);
            async move {
                let val = params["value"].as_str().unwrap().to_string();
                exec_c.lock().unwrap().push(val.clone());
                Ok(AgentToolResult::text(format!("echoed: {val}")))
            }
        },
    ));

    let steering_polls = Arc::new(AtomicUsize::new(0));
    let follow_up_polls = Arc::new(AtomicUsize::new(0));
    let callback_tr_ids = Arc::new(Mutex::new(Vec::<String>::new()));
    let callback_roles = Arc::new(Mutex::new(Vec::<String>::new()));

    let sp = Arc::clone(&steering_polls);
    let fp = Arc::clone(&follow_up_polls);
    let ctr = Arc::clone(&callback_tr_ids);
    let cr = Arc::clone(&callback_roles);

    let mut config = AgentLoopConfig::new(common::create_model(), common::identity_converter());
    config.finish_turn = Some(Arc::new(move |turn, _sig| {
        let ctr = Arc::clone(&ctr);
        let cr = Arc::clone(&cr);
        Box::pin(async move {
            *ctr.lock().unwrap() = turn
                .tool_results
                .iter()
                .map(|r| r.tool_call_id.clone())
                .collect();
            *cr.lock().unwrap() = turn
                .context
                .messages
                .iter()
                .map(|m| m.role().to_string())
                .collect();
            Some(AgentTurnDecision::End)
        })
    }));
    config.get_steering_messages = Some(Arc::new(move || {
        let sp = Arc::clone(&sp);
        Box::pin(async move {
            sp.fetch_add(1, Ordering::SeqCst);
            vec![]
        })
    }));
    config.get_follow_up_messages = Some(Arc::new(move || {
        let fp = Arc::clone(&fp);
        Box::pin(async move {
            fp.fetch_add(1, Ordering::SeqCst);
            vec![common::create_user_message("follow up should stay queued")]
        })
    }));

    let llm_calls = Arc::new(AtomicUsize::new(0));
    let lc = Arc::clone(&llm_calls);
    let stream = agent_loop(
        vec![common::create_user_message("echo something")],
        AgentContext {
            messages: vec![],
            tools: vec![tool],
        },
        config,
        None,
        Some(stream_fn_sync(move |_m, _ctx, _opts| {
            let n = lc.fetch_add(1, Ordering::SeqCst) + 1;
            let s = create_assistant_message_event_stream();
            let sc = s.clone();
            tokio::spawn(async move {
                if n == 1 {
                    sc.push(AssistantMessageEvent::Done {
                        reason: StopReason::ToolUse,
                        message: common::create_assistant_message(
                            vec![ContentBlock::ToolCall(make_tool_call(
                                "tool-1",
                                "echo",
                                json!({ "value": "hello" }),
                            ))],
                            StopReason::ToolUse,
                        ),
                    });
                } else {
                    sc.push(AssistantMessageEvent::Done {
                        reason: StopReason::Stop,
                        message: common::create_assistant_message(
                            vec![ContentBlock::text("should not run")],
                            StopReason::Stop,
                        ),
                    });
                }
            });
            Ok(s)
        })),
    );
    let events = stream.collect_all().await;
    let messages = stream.result().await;

    assert_eq!(llm_calls.load(Ordering::SeqCst), 1);
    assert_eq!(*executed.lock().unwrap(), vec!["hello"]);
    assert_eq!(steering_polls.load(Ordering::SeqCst), 1);
    assert_eq!(follow_up_polls.load(Ordering::SeqCst), 0);
    assert_eq!(*callback_tr_ids.lock().unwrap(), vec!["tool-1"]);
    assert_eq!(
        *callback_roles.lock().unwrap(),
        vec!["system", "user", "assistant", "toolResult"]
    );
    let msg_roles: Vec<&str> = messages.iter().map(AgentMessage::role).collect();
    assert_eq!(msg_roles, vec!["system", "user", "assistant", "toolResult"]);
    let ev_types: Vec<&str> = events.iter().map(AgentEvent::event_type).collect();
    assert_eq!(
        ev_types,
        vec![
            "agent_start",
            "turn_start",
            "message_start",
            "message_end",
            "message_start",
            "message_end",
            "message_start",
            "message_end",
            "tool_execution_start",
            "tool_execution_end",
            "message_start",
            "message_end",
            "turn_end",
            "agent_end",
        ]
    );
}

#[tokio::test]
async fn should_stop_after_a_tool_batch_when_every_tool_result_sets_terminate_true() {
    let tool: Arc<dyn AgentTool> = Arc::new(FnTool::new(
        "echo",
        "Echo",
        "Echo tool",
        obj_value_schema(),
        |_id, params, _s, _u| async move {
            let val = params["value"].as_str().unwrap().to_string();
            Ok(AgentToolResult::text(format!("echoed: {val}")).with_terminate(true))
        },
    ));
    let llm_calls = Arc::new(AtomicUsize::new(0));
    let lc = Arc::clone(&llm_calls);
    let stream = agent_loop(
        vec![common::create_user_message("echo something")],
        AgentContext {
            messages: vec![],
            tools: vec![tool],
        },
        AgentLoopConfig::new(common::create_model(), common::identity_converter()),
        None,
        Some(stream_fn_sync(move |_m, _ctx, _opts| {
            lc.fetch_add(1, Ordering::SeqCst);
            let s = create_assistant_message_event_stream();
            let sc = s.clone();
            tokio::spawn(async move {
                sc.push(AssistantMessageEvent::Done {
                    reason: StopReason::ToolUse,
                    message: common::create_assistant_message(
                        vec![ContentBlock::ToolCall(make_tool_call(
                            "tool-1",
                            "echo",
                            json!({ "value": "hello" }),
                        ))],
                        StopReason::ToolUse,
                    ),
                });
            });
            Ok(s)
        })),
    );
    let events = stream.collect_all().await;
    let messages = stream.result().await;

    assert_eq!(llm_calls.load(Ordering::SeqCst), 1);
    let roles: Vec<&str> = messages.iter().map(AgentMessage::role).collect();
    assert_eq!(roles, vec!["system", "user", "assistant", "toolResult"]);
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, AgentEvent::TurnEnd { .. }))
            .count(),
        1
    );
}

#[tokio::test]
async fn should_stop_after_a_blocked_tool_call_when_before_tool_call_sets_terminate_true() {
    let executed = Arc::new(AtomicBool::new(false));
    let ex = Arc::clone(&executed);
    let tool: Arc<dyn AgentTool> = Arc::new(FnTool::new(
        "echo",
        "Echo",
        "Echo tool",
        obj_value_schema(),
        move |_id, _p, _s, _u| {
            let ex = Arc::clone(&ex);
            async move {
                ex.store(true, Ordering::SeqCst);
                Ok(AgentToolResult::text("should not execute"))
            }
        },
    ));
    let mut config = AgentLoopConfig::new(common::create_model(), common::identity_converter());
    config.before_tool_call = Some(Arc::new(|_ctx, _sig| {
        Box::pin(async {
            Ok(Some(BeforeToolCallResult {
                block: true,
                reason: Some("Blocked by policy".to_string()),
                terminate: Some(true),
                args: None,
            }))
        })
    }));

    let llm_calls = Arc::new(AtomicUsize::new(0));
    let lc = Arc::clone(&llm_calls);
    let stream = agent_loop(
        vec![common::create_user_message("echo something")],
        AgentContext {
            messages: vec![],
            tools: vec![tool],
        },
        config,
        None,
        Some(stream_fn_sync(move |_m, _ctx, _opts| {
            let n = lc.fetch_add(1, Ordering::SeqCst) + 1;
            let s = create_assistant_message_event_stream();
            let sc = s.clone();
            tokio::spawn(async move {
                let (reason, msg) = if n == 1 {
                    (
                        StopReason::ToolUse,
                        common::create_assistant_message(
                            vec![ContentBlock::ToolCall(make_tool_call(
                                "tool-1",
                                "echo",
                                json!({ "value": "hello" }),
                            ))],
                            StopReason::ToolUse,
                        ),
                    )
                } else {
                    (
                        StopReason::Stop,
                        common::create_assistant_message(
                            vec![ContentBlock::text("should not run")],
                            StopReason::Stop,
                        ),
                    )
                };
                sc.push(AssistantMessageEvent::Done {
                    reason,
                    message: msg,
                });
            });
            Ok(s)
        })),
    );
    let _ = stream.collect_all().await;
    let messages = stream.result().await;
    let tr = messages
        .iter()
        .find_map(AgentMessage::as_tool_result)
        .expect("tool result");
    assert!(!executed.load(Ordering::SeqCst));
    assert_eq!(llm_calls.load(Ordering::SeqCst), 1);
    assert!(tr.is_error);
    assert!(tr.content.contains(&UserContentBlock::text("Blocked by policy")));
}

#[tokio::test]
async fn should_continue_after_a_mixed_batch_with_one_terminating_blocked_call() {
    let executed = Arc::new(Mutex::new(Vec::<String>::new()));
    let ex = Arc::clone(&executed);
    let tool: Arc<dyn AgentTool> = Arc::new(FnTool::new(
        "echo",
        "Echo",
        "Echo tool",
        obj_value_schema(),
        move |_id, params, _s, _u| {
            let ex = Arc::clone(&ex);
            async move {
                let val = params["value"].as_str().unwrap().to_string();
                ex.lock().unwrap().push(val.clone());
                Ok(AgentToolResult::text(format!("echoed: {val}")))
            }
        },
    ));
    let mut config = AgentLoopConfig::new(common::create_model(), common::identity_converter());
    config.tool_execution = Some(ToolExecutionMode::Parallel);
    config.before_tool_call = Some(Arc::new(|ctx, _sig| {
        Box::pin(async move {
            if ctx.args.get("value").and_then(JsonValue::as_str) == Some("first") {
                Ok(Some(BeforeToolCallResult {
                    block: true,
                    reason: Some("Blocked first".to_string()),
                    terminate: Some(true),
                    args: None,
                }))
            } else {
                Ok(None)
            }
        })
    }));

    let llm_calls = Arc::new(AtomicUsize::new(0));
    let lc = Arc::clone(&llm_calls);
    let stream = agent_loop(
        vec![common::create_user_message("echo both")],
        AgentContext {
            messages: vec![],
            tools: vec![tool],
        },
        config,
        None,
        Some(stream_fn_sync(move |_m, _ctx, _opts| {
            let n = lc.fetch_add(1, Ordering::SeqCst) + 1;
            let s = create_assistant_message_event_stream();
            let sc = s.clone();
            tokio::spawn(async move {
                let (reason, msg) = if n == 1 {
                    (
                        StopReason::ToolUse,
                        common::create_assistant_message(
                            vec![
                                ContentBlock::ToolCall(make_tool_call(
                                    "tool-1",
                                    "echo",
                                    json!({ "value": "first" }),
                                )),
                                ContentBlock::ToolCall(make_tool_call(
                                    "tool-2",
                                    "echo",
                                    json!({ "value": "second" }),
                                )),
                            ],
                            StopReason::ToolUse,
                        ),
                    )
                } else {
                    (
                        StopReason::Stop,
                        common::create_assistant_message(
                            vec![ContentBlock::text("done")],
                            StopReason::Stop,
                        ),
                    )
                };
                sc.push(AssistantMessageEvent::Done {
                    reason,
                    message: msg,
                });
            });
            Ok(s)
        })),
    );
    let _ = stream.collect_all().await;

    assert_eq!(*executed.lock().unwrap(), vec!["second"]);
    assert_eq!(llm_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn should_continue_after_parallel_tool_calls_when_not_all_tool_results_terminate() {
    let tool: Arc<dyn AgentTool> = Arc::new(FnTool::new(
        "echo",
        "Echo",
        "Echo tool",
        obj_value_schema(),
        |_id, params, _s, _u| async move {
            let val = params["value"].as_str().unwrap().to_string();
            let term = val == "first";
            Ok(AgentToolResult::text(format!("echoed: {val}")).with_terminate(term))
        },
    ));
    let mut config = AgentLoopConfig::new(common::create_model(), common::identity_converter());
    config.tool_execution = Some(ToolExecutionMode::Parallel);

    let call_idx = Arc::new(AtomicUsize::new(0));
    let ci = Arc::clone(&call_idx);
    let stream = agent_loop(
        vec![common::create_user_message("echo both")],
        AgentContext {
            messages: vec![],
            tools: vec![tool],
        },
        config,
        None,
        Some(stream_fn_sync(move |_m, _ctx, _opts| {
            let idx = ci.fetch_add(1, Ordering::SeqCst);
            let s = create_assistant_message_event_stream();
            let sc = s.clone();
            tokio::spawn(async move {
                let (reason, msg) = if idx == 0 {
                    (
                        StopReason::ToolUse,
                        common::create_assistant_message(
                            vec![
                                ContentBlock::ToolCall(make_tool_call(
                                    "tool-1",
                                    "echo",
                                    json!({ "value": "first" }),
                                )),
                                ContentBlock::ToolCall(make_tool_call(
                                    "tool-2",
                                    "echo",
                                    json!({ "value": "second" }),
                                )),
                            ],
                            StopReason::ToolUse,
                        ),
                    )
                } else {
                    (
                        StopReason::Stop,
                        common::create_assistant_message(
                            vec![ContentBlock::text("done")],
                            StopReason::Stop,
                        ),
                    )
                };
                sc.push(AssistantMessageEvent::Done {
                    reason,
                    message: msg,
                });
            });
            Ok(s)
        })),
    );
    let _ = stream.collect_all().await;
    let messages = stream.result().await;

    assert_eq!(call_idx.load(Ordering::SeqCst), 2);
    let roles: Vec<&str> = messages.iter().map(AgentMessage::role).collect();
    assert_eq!(
        roles,
        vec![
            "system",
            "user",
            "assistant",
            "toolResult",
            "toolResult",
            "assistant"
        ]
    );
}

#[tokio::test]
async fn should_allow_after_tool_call_to_mark_a_tool_batch_as_terminating() {
    let tool: Arc<dyn AgentTool> = Arc::new(FnTool::new(
        "echo",
        "Echo",
        "Echo tool",
        obj_value_schema(),
        |_id, params, _s, _u| async move {
            let val = params["value"].as_str().unwrap().to_string();
            Ok(AgentToolResult::text(format!("echoed: {val}")))
        },
    ));
    let mut config = AgentLoopConfig::new(common::create_model(), common::identity_converter());
    config.after_tool_call = Some(Arc::new(|_ctx, _sig| {
        Box::pin(async {
            Ok(Some(AfterToolCallResult {
                terminate: Some(true),
                ..Default::default()
            }))
        })
    }));

    let llm_calls = Arc::new(AtomicUsize::new(0));
    let lc = Arc::clone(&llm_calls);
    let stream = agent_loop(
        vec![common::create_user_message("echo something")],
        AgentContext {
            messages: vec![],
            tools: vec![tool],
        },
        config,
        None,
        Some(stream_fn_sync(move |_m, _ctx, _opts| {
            lc.fetch_add(1, Ordering::SeqCst);
            let s = create_assistant_message_event_stream();
            let sc = s.clone();
            tokio::spawn(async move {
                sc.push(AssistantMessageEvent::Done {
                    reason: StopReason::ToolUse,
                    message: common::create_assistant_message(
                        vec![ContentBlock::ToolCall(make_tool_call(
                            "tool-1",
                            "echo",
                            json!({ "value": "hello" }),
                        ))],
                        StopReason::ToolUse,
                    ),
                });
            });
            Ok(s)
        })),
    );
    let _ = stream.collect_all().await;

    assert_eq!(llm_calls.load(Ordering::SeqCst), 1);
}

// ---------------------------------------------------------------------------
// 36-38. agentLoopContinue with AgentMessage
// ---------------------------------------------------------------------------

#[test]
fn agent_loop_continue_should_throw_when_context_has_no_messages() {
    let context = AgentContext::default();
    let config = AgentLoopConfig::new(common::create_model(), common::identity_converter());
    let err = agent_loop_continue(
        context,
        config,
        None,
        Some(stream_fn_sync(|_m, _ctx, _opts| {
            panic!("Unexpected stream call");
        })),
    )
    .err()
    .expect("should error on empty context");
    assert!(err
        .to_string()
        .contains("Cannot continue: no messages in context"));
}

#[tokio::test]
async fn agent_loop_continue_should_continue_from_existing_context_without_emitting_user_message_events() {
    let context = AgentContext {
        messages: vec![common::create_user_message("Hello")],
        tools: vec![],
    };
    let config = AgentLoopConfig::new(common::create_model(), common::identity_converter());
    let stream = agent_loop_continue(
        context,
        config,
        None,
        Some(stream_fn_sync(|_m, _ctx, _opts| {
            let s = create_assistant_message_event_stream();
            let sc = s.clone();
            tokio::spawn(async move {
                sc.push(AssistantMessageEvent::Done {
                    reason: StopReason::Stop,
                    message: common::create_assistant_message(
                        vec![ContentBlock::text("Response")],
                        StopReason::Stop,
                    ),
                });
            });
            Ok(s)
        })),
    )
    .unwrap();

    let events = stream.collect_all().await;
    let messages = stream.result().await;

    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].role(), "assistant");

    let msg_ends: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::MessageEnd { message } => Some(message.role()),
            _ => None,
        })
        .collect();
    assert_eq!(msg_ends, vec!["assistant"]);
}

#[tokio::test]
async fn agent_loop_continue_should_allow_custom_message_types_as_last_message() {
    let custom = AgentMessage::Custom(json!({
        "role": "custom",
        "text": "Hook content",
        "timestamp": now_millis()
    }));
    let context = AgentContext {
        messages: vec![custom],
        tools: vec![],
    };
    let config = AgentLoopConfig::new(
        common::create_model(),
        Arc::new(|messages| {
            Box::pin(async move {
                messages
                    .into_iter()
                    .filter_map(|m| {
                        if m.role() == "custom" {
                            let text = m
                                .as_custom()
                                .and_then(|v| v.get("text"))
                                .and_then(JsonValue::as_str)
                                .unwrap_or("")
                                .to_string();
                            Some(Message::User(UserMessage {
                                content: UserContent::Text(text),
                                timestamp: m.timestamp(),
                            }))
                        } else {
                            m.into_llm()
                        }
                    })
                    .collect()
            })
        }),
    );

    let stream = agent_loop_continue(
        context,
        config,
        None,
        Some(stream_fn_sync(|_m, _ctx, _opts| {
            let s = create_assistant_message_event_stream();
            let sc = s.clone();
            tokio::spawn(async move {
                sc.push(AssistantMessageEvent::Done {
                    reason: StopReason::Stop,
                    message: common::create_assistant_message(
                        vec![ContentBlock::text("Response to custom message")],
                        StopReason::Stop,
                    ),
                });
            });
            Ok(s)
        })),
    )
    .unwrap();
    let _ = stream.collect_all().await;
    let messages = stream.result().await;

    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].role(), "assistant");
}

// ---------------------------------------------------------------------------
// 39-41. runToolCall
// ---------------------------------------------------------------------------

fn make_echo_tool() -> Arc<dyn AgentTool> {
    let mut tool = FnTool::new("echo", "Echo", "Echo tool", obj_value_schema(), |_id, params, _s, on_update| async move {
        if let Some(cb) = on_update {
            cb(AgentToolResult::text("partial").with_details(json!({})));
        }
        let val = params["value"].as_str().unwrap().to_string();
        Ok(AgentToolResult::text(val.clone())
            .with_details(json!({}))
            .with_structured_content(json!({ "value": val })))
    });
    tool.output_schema = Some(obj_value_schema());
    Arc::new(tool)
}

fn make_failing_tool() -> Arc<dyn AgentTool> {
    Arc::new(FnTool::new(
        "failing",
        "Failing",
        "Returns an error result",
        empty_obj_schema(),
        |_id, _p, _s, _u| async move {
            Ok(AgentToolResult::text("bad")
                .with_details(json!({ "partial": true }))
                .with_is_error(true))
        },
    ))
}

#[tokio::test]
async fn run_tool_call_validates_runs_hooks_and_reports_failures_as_error_outcomes() {
    let echo = make_echo_tool();
    let failing = make_failing_tool();
    let assistant_message = common::create_assistant_message(vec![], StopReason::ToolUse);
    let hook_calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let updates = Arc::new(Mutex::new(Vec::<AgentToolResult>::new()));

    let hc1 = Arc::clone(&hook_calls);
    let hc2 = Arc::clone(&hook_calls);
    let up = Arc::clone(&updates);

    let options = RunToolCallOptions {
        tools: vec![echo, failing],
        assistant_message,
        context: AgentContext::default(),
        signal: None,
        before_tool_call: Some(Arc::new(move |ctx, _sig| {
            let hc1 = Arc::clone(&hc1);
            Box::pin(async move {
                hc1.lock().unwrap().push(format!("before {}", ctx.tool_call.id));
                if ctx.args.get("value").and_then(JsonValue::as_str) == Some("blocked") {
                    Ok(Some(BeforeToolCallResult {
                        block: true,
                        reason: Some("nope".to_string()),
                        ..Default::default()
                    }))
                } else {
                    Ok(None)
                }
            })
        })),
        after_tool_call: Some(Arc::new(move |ctx, _sig| {
            let hc2 = Arc::clone(&hc2);
            Box::pin(async move {
                hc2.lock().unwrap().push(format!("after {}", ctx.tool_call.id));
                Ok(None)
            })
        })),
        missing_tool_error: None,
        on_update: Some(Arc::new(move |partial| {
            let up = Arc::clone(&up);
            Box::pin(async move {
                up.lock().unwrap().push(partial);
            })
        })),
    };

    let a = run_tool_call(make_tool_call("a", "echo", json!({ "value": "a" })), options.clone()).await;
    assert_eq!(a.tool_call.id, "a");
    assert_eq!(a.result.structured_content, Some(json!({ "value": "a" })));
    assert!(!a.is_error);

    let b = run_tool_call(
        make_tool_call("b", "echo", json!({ "value": { "nested": true } })),
        options.clone(),
    )
    .await;
    assert!(b.is_error);

    let c = run_tool_call(
        make_tool_call("c", "echo", json!({ "value": "blocked" })),
        options.clone(),
    )
    .await;
    assert!(c.is_error);
    assert_eq!(c.result.content, vec![UserContentBlock::text("nope")]);

    let d = run_tool_call(make_tool_call("d", "missing", json!({})), options.clone()).await;
    assert!(d.is_error);
    assert_eq!(
        d.result.content,
        vec![UserContentBlock::text("Tool missing not found")]
    );

    let e = run_tool_call(make_tool_call("e", "failing", json!({})), options.clone()).await;
    assert!(e.is_error);
    assert_eq!(e.result.details, json!({ "partial": true }));

    assert_eq!(
        *updates.lock().unwrap(),
        vec![AgentToolResult::text("partial").with_details(json!({}))]
    );
    assert_eq!(
        *hook_calls.lock().unwrap(),
        vec!["before a", "after a", "before c", "before e", "after e"]
    );
}

#[tokio::test]
async fn run_tool_call_answers_missing_tool_with_missing_tool_error_else_not_found() {
    let options = RunToolCallOptions {
        tools: vec![make_echo_tool()],
        assistant_message: common::create_assistant_message(vec![], StopReason::ToolUse),
        context: AgentContext::default(),
        signal: None,
        before_tool_call: None,
        after_tool_call: None,
        missing_tool_error: Some(Arc::new(|tc| {
            if tc.name == "hidden" {
                Some("Call hidden from a script".to_string())
            } else {
                None
            }
        })),
        on_update: None,
    };

    let a = run_tool_call(make_tool_call("a", "hidden", json!({})), options.clone()).await;
    assert!(a.is_error);
    assert_eq!(
        a.result.content,
        vec![UserContentBlock::text("Call hidden from a script")]
    );

    let b = run_tool_call(make_tool_call("b", "missing", json!({})), options).await;
    assert!(b.is_error);
    assert_eq!(
        b.result.content,
        vec![UserContentBlock::text("Tool missing not found")]
    );
}

#[tokio::test]
async fn run_tool_call_lets_after_tool_call_replace_structured_content_and_drops_when_only_content_replaced() {
    let redacted = vec![UserContentBlock::text("redacted")];
    let after_cases = vec![
        AfterToolCallResult {
            content: Some(redacted.clone()),
            ..Default::default()
        },
        AfterToolCallResult {
            structured_content: Some(json!({ "value": "replaced" })),
            ..Default::default()
        },
        AfterToolCallResult {
            content: Some(redacted),
            structured_content: Some(json!({ "value": "both" })),
            ..Default::default()
        },
        AfterToolCallResult {
            details: Some(json!({ "note": "kept" })),
            ..Default::default()
        },
    ];

    let mut seen = Vec::new();
    for after_result in after_cases {
        let ar = after_result.clone();
        let outcome = run_tool_call(
            make_tool_call("x", "echo", json!({ "value": "original" })),
            RunToolCallOptions {
                tools: vec![make_echo_tool()],
                assistant_message: common::create_assistant_message(vec![], StopReason::ToolUse),
                context: AgentContext::default(),
                signal: None,
                before_tool_call: None,
                after_tool_call: Some(Arc::new(move |_ctx, _sig| {
                    let ar = ar.clone();
                    Box::pin(async move { Ok(Some(ar)) })
                })),
                missing_tool_error: None,
                on_update: None,
            },
        )
        .await;
        seen.push(outcome.result.structured_content);
    }

    assert_eq!(
        seen,
        vec![
            None,
            Some(json!({ "value": "replaced" })),
            Some(json!({ "value": "both" })),
            Some(json!({ "value": "original" })),
        ]
    );
}
