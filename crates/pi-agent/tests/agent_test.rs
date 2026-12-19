//! Full 1:1 port of `pi-mono/packages/agent/test/agent.test.ts` (41 concrete cases).

mod common;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use indexmap::IndexMap;
use pi_agent::{
    set_default_stream_fn, stream_fn_sync, Agent, AgentEvent, AgentInitialState, AgentMessage,
    AgentOptions, AgentTool, AgentToolResult, AgentToolUpdateCallback, AgentTurnDecision,
    PiAgentError, QueueMode, StreamFn, ThinkingLevel,
};
use pi_ai::{
    create_assistant_message_event_stream, get_current_system_message, get_model, now_millis,
    pi_attribution, to_tool_declaration, AbortSignal, AssistantMessage, AssistantMessageEvent,
    ClientAttribution, ClientIdentity, ContentBlock, JsonObject, JsonValue, Message, StopReason,
    SystemContent, SystemMessage, ToolCall, ToolReference, ToolResultMessage, UserAgentMode,
    UserAgentPreset, UserContent, UserContentBlock, UserMessage,
};
use serde_json::json;
use tokio::sync::Notify;

fn unused_stream_fn() -> StreamFn {
    stream_fn_sync(|_m, _ctx, _opts| panic!("Unexpected stream call"))
}

fn ok_stream_fn(text: &'static str) -> StreamFn {
    stream_fn_sync(move |_m, _ctx, _opts| {
        let s = create_assistant_message_event_stream();
        let sc = s.clone();
        tokio::spawn(async move {
            sc.push(AssistantMessageEvent::Done {
                reason: StopReason::Stop,
                message: common::create_assistant_message(
                    vec![ContentBlock::text(text)],
                    StopReason::Stop,
                ),
            });
        });
        Ok(s)
    })
}

fn create_assistant_text(text: &str) -> AssistantMessage {
    common::create_assistant_message(vec![ContentBlock::text(text)], StopReason::Stop)
}

fn create_assistant_tool_use(calls: Vec<ToolCall>) -> AssistantMessage {
    common::create_assistant_message(
        calls.into_iter().map(ContentBlock::ToolCall).collect(),
        StopReason::ToolUse,
    )
}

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

struct SimpleTool {
    name: String,
    label: String,
    description: String,
    exec: ToolExecFn,
}

#[async_trait]
impl AgentTool for SimpleTool {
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
        json!({ "type": "object", "properties": {} })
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

fn create_tool(name: &str) -> Arc<dyn AgentTool> {
    let n = name.to_string();
    Arc::new(SimpleTool {
        name: name.to_string(),
        label: name.to_string(),
        description: format!("{name} tool"),
        exec: Arc::new(move |_id, _p, _s, _u| {
            let n = n.clone();
            Box::pin(async move { Ok(AgentToolResult::text(n).with_details(json!({}))) })
        }),
    })
}

fn create_echo_tool() -> Arc<dyn AgentTool> {
    Arc::new(SimpleTool {
        name: "echo".to_string(),
        label: "Echo".to_string(),
        description: "Echo input".to_string(),
        exec: Arc::new(|_id, _p, _s, _u| {
            Box::pin(async move { Ok(AgentToolResult::text("echo").with_details(json!({}))) })
        }),
    })
}

fn abortable_stream_fn() -> StreamFn {
    stream_fn_sync(|_m, _ctx, opts| {
        let s = create_assistant_message_event_stream();
        let sc = s.clone();
        let signal = opts.and_then(|o| o.base.signal);
        tokio::spawn(async move {
            sc.push(AssistantMessageEvent::Start {
                partial: create_assistant_text(""),
            });
            if let Some(sig) = signal {
                sig.cancelled().await;
            }
            let mut msg = create_assistant_text("Aborted");
            msg.stop_reason = StopReason::Aborted;
            sc.push(AssistantMessageEvent::Error {
                reason: StopReason::Aborted,
                error: msg,
            });
        });
        Ok(s)
    })
}

// ---------------------------------------------------------------------------
// 1. Default streamFn fallback
// ---------------------------------------------------------------------------

#[tokio::test]
async fn uses_the_configured_default_when_a_legacy_caller_omits_stream_fn() {
    let calls = Arc::new(AtomicUsize::new(0));
    let c = Arc::clone(&calls);
    set_default_stream_fn(Some(stream_fn_sync(move |_m, _ctx, _opts| {
        c.fetch_add(1, Ordering::SeqCst);
        let s = create_assistant_message_event_stream();
        let sc = s.clone();
        tokio::spawn(async move {
            sc.push(AssistantMessageEvent::Done {
                reason: StopReason::Stop,
                message: create_assistant_text("fallback"),
            });
        });
        Ok(s)
    })));

    let agent = Agent::new(AgentOptions::default()).unwrap();
    let res = agent.prompt("Hello").await;
    set_default_stream_fn(None);
    res.unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

// ---------------------------------------------------------------------------
// 2-8. Initial state, transcript conversion, tool loadouts, reset
// ---------------------------------------------------------------------------

#[test]
fn should_create_an_agent_instance_with_default_state() {
    let agent = Agent::new(AgentOptions {
        stream_fn: Some(unused_stream_fn()),
        ..Default::default()
    })
    .unwrap();
    let state = agent.state();
    assert_eq!(state.model.id, "unknown");
    assert_eq!(state.thinking_level, ThinkingLevel::Off);
    assert!(state.tools.is_empty());
    assert!(state.messages.is_empty());
    assert!(!state.is_streaming);
    assert!(state.streaming_message.is_none());
    assert!(state.pending_tool_calls.is_empty());
    assert!(state.error_message.is_none());
}

#[test]
fn should_create_an_agent_instance_with_custom_initial_state() {
    let custom_model = get_model("openai", "gpt-4o-mini").unwrap();
    let agent = Agent::new(AgentOptions {
        stream_fn: Some(unused_stream_fn()),
        initial_state: Some(AgentInitialState {
            system_prompt: Some("You are a helpful assistant.".to_string()),
            model: Some(custom_model.clone()),
            thinking_level: Some(ThinkingLevel::Low),
            ..Default::default()
        }),
        ..Default::default()
    })
    .unwrap();

    let state = agent.state();
    assert_eq!(
        state.messages,
        vec![AgentMessage::from(SystemMessage {
            content: SystemContent::Text("You are a helpful assistant.".to_string()),
            sections: None,
            tools_added: None,
            tools_removed: None,
            timestamp: 0,
        })]
    );
    assert_eq!(state.model, custom_model);
    assert_eq!(state.thinking_level, ThinkingLevel::Low);
}

#[test]
fn converts_initial_prompt_and_tools_into_transcript_state() {
    let agent = Agent::new(AgentOptions {
        initial_state: Some(AgentInitialState {
            system_prompt: Some("You are helpful.".to_string()),
            tools: Some(vec![create_echo_tool()]),
            ..Default::default()
        }),
        stream_fn: Some(unused_stream_fn()),
        ..Default::default()
    })
    .unwrap();

    let state = agent.state();
    let initial = state.messages[0]
        .as_system()
        .expect("expected initial system message");
    assert_eq!(initial.content, SystemContent::Text("You are helpful.".to_string()));
    let added: Vec<&str> = initial
        .tools_added
        .as_ref()
        .unwrap()
        .iter()
        .map(|t| t.name.as_str())
        .collect();
    assert_eq!(added, vec!["echo"]);
}

#[tokio::test]
async fn declares_tool_loadout_changes_to_the_model_before_the_next_request() {
    let first = create_tool("first");
    let second = create_tool("second");
    let requests = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
    let req_c = Arc::clone(&requests);

    let agent = Agent::new(AgentOptions {
        initial_state: Some(AgentInitialState {
            system_prompt: Some("You are helpful.".to_string()),
            tools: Some(vec![first]),
            ..Default::default()
        }),
        stream_fn: Some(stream_fn_sync(move |_m, ctx, _opts| {
            let mut deltas = Vec::new();
            for m in &ctx.messages {
                if let Message::System(sys) = m {
                    let added = sys
                        .tools_added
                        .as_deref()
                        .unwrap_or(&[])
                        .iter()
                        .map(|t| t.name.as_str())
                        .collect::<Vec<_>>()
                        .join(",");
                    let removed = sys
                        .tools_removed
                        .as_deref()
                        .unwrap_or(&[])
                        .iter()
                        .map(|t| t.name.as_str())
                        .collect::<Vec<_>>()
                        .join(",");
                    deltas.push(format!("+{added}"));
                    deltas.push(format!("-{removed}"));
                }
            }
            req_c.lock().unwrap().push(deltas);
            let s = create_assistant_message_event_stream();
            let sc = s.clone();
            tokio::spawn(async move {
                sc.push(AssistantMessageEvent::Done {
                    reason: StopReason::Stop,
                    message: create_assistant_text("done"),
                });
            });
            Ok(s)
        })),
        ..Default::default()
    })
    .unwrap();

    agent.prompt("one").await.unwrap();
    agent.set_tools(vec![second]);
    agent.prompt("two").await.unwrap();
    agent.prompt("three").await.unwrap();

    assert_eq!(
        *requests.lock().unwrap(),
        vec![
            vec!["+first", "-"],
            vec!["+first", "-", "+second", "-first"],
            vec!["+first", "-", "+second", "-first"],
        ]
    );

    let state = agent.state();
    let update = state
        .messages
        .iter()
        .find_map(|m| m.as_system().filter(|s| s.tools_removed.is_some()))
        .expect("system tool update message");
    assert_eq!(update.content, SystemContent::Text(String::new()));
    assert_eq!(
        update.tools_added.as_ref().unwrap()[0],
        pi_ai::Tool::new("second", "second tool", json!({ "type": "object", "properties": {} }))
    );
    assert_eq!(
        update.tools_removed,
        Some(vec![ToolReference {
            name: "first".to_string()
        }])
    );

    let initial = state.messages[0].as_system().unwrap();
    let serialized = serde_json::to_value(&initial.tools_added.as_ref().unwrap()[0]).unwrap();
    assert!(serialized.get("execute").is_none());
}

#[tokio::test]
async fn merges_tool_changes_into_a_pending_system_message() {
    let echo = create_echo_tool();
    let agent = Agent::new(AgentOptions {
        initial_state: Some(AgentInitialState {
            system_prompt: Some("You are helpful.".to_string()),
            ..Default::default()
        }),
        stream_fn: Some(stream_fn_sync(|_m, ctx, _opts| {
            let sys_count = ctx
                .messages
                .iter()
                .filter(|m| matches!(m, Message::System(_)))
                .count();
            assert_eq!(sys_count, 2);
            let s = create_assistant_message_event_stream();
            let sc = s.clone();
            tokio::spawn(async move {
                sc.push(AssistantMessageEvent::Done {
                    reason: StopReason::Stop,
                    message: create_assistant_text("done"),
                });
            });
            Ok(s)
        })),
        ..Default::default()
    })
    .unwrap();

    agent.set_tools(vec![echo]);
    let mut sections = IndexMap::new();
    sections.insert("skills".to_string(), Some("<skills>x</skills>".to_string()));
    agent
        .prompt(vec![
            AgentMessage::from(SystemMessage {
                content: SystemContent::Text(String::new()),
                sections: Some(sections.clone()),
                tools_added: None,
                tools_removed: None,
                timestamp: 1,
            }),
            AgentMessage::from(UserMessage {
                content: UserContent::Text("hi".to_string()),
                timestamp: 2,
            }),
        ])
        .await
        .unwrap();

    let state = agent.state();
    assert_eq!(
        state.messages[1],
        AgentMessage::from(SystemMessage {
            content: SystemContent::Text(String::new()),
            sections: Some(sections),
            tools_added: Some(vec![pi_ai::Tool::new(
                "echo",
                "Echo input",
                json!({ "type": "object", "properties": {} }),
            )]),
            tools_removed: None,
            timestamp: 1,
        })
    );
}

#[tokio::test]
async fn rewrites_pending_tool_declarations_to_match_the_executable_set() {
    let agent = Agent::new(AgentOptions {
        initial_state: Some(AgentInitialState {
            system_prompt: Some("You are helpful.".to_string()),
            tools: Some(vec![create_tool("first")]),
            ..Default::default()
        }),
        stream_fn: Some(ok_stream_fn("done")),
        ..Default::default()
    })
    .unwrap();

    let mut sections = IndexMap::new();
    sections.insert("note".to_string(), Some("<note>x</note>".to_string()));
    agent
        .prompt(vec![
            AgentMessage::from(SystemMessage {
                content: SystemContent::Text(String::new()),
                sections: Some(sections.clone()),
                tools_added: Some(vec![to_tool_declaration(&create_tool("second").to_tool())]),
                tools_removed: Some(vec![ToolReference {
                    name: "first".to_string(),
                }]),
                timestamp: 1,
            }),
            AgentMessage::from(UserMessage {
                content: UserContent::Text("hi".to_string()),
                timestamp: 2,
            }),
        ])
        .await
        .unwrap();

    let state = agent.state();
    assert_eq!(
        state.messages[1],
        AgentMessage::from(SystemMessage {
            content: SystemContent::Text(String::new()),
            sections: Some(sections),
            tools_added: None,
            tools_removed: None,
            timestamp: 1,
        })
    );
    let llm_msgs: Vec<Message> = state
        .messages
        .iter()
        .filter_map(|m| m.as_llm().cloned())
        .collect();
    let current_tools: Vec<String> = get_current_system_message(&llm_msgs)
        .unwrap()
        .tools_added
        .unwrap()
        .into_iter()
        .map(|t| t.name)
        .collect();
    assert_eq!(current_tools, vec!["first"]);
}

#[test]
fn restores_the_transcript_baseline_when_reset() {
    let agent = Agent::new(AgentOptions {
        initial_state: Some(AgentInitialState {
            system_prompt: Some("You are helpful.".to_string()),
            tools: Some(vec![create_echo_tool()]),
            messages: Some(vec![AgentMessage::from(UserMessage {
                content: UserContent::Text("old".to_string()),
                timestamp: 1,
            })]),
            ..Default::default()
        }),
        stream_fn: Some(unused_stream_fn()),
        ..Default::default()
    })
    .unwrap();

    agent.reset().unwrap();

    let state = agent.state();
    assert_eq!(state.messages.len(), 1);
    let initial = state.messages[0]
        .as_system()
        .expect("expected initial system message");
    assert_eq!(initial.content, SystemContent::Text("You are helpful.".to_string()));
    let names: Vec<&str> = initial
        .tools_added
        .as_ref()
        .unwrap()
        .iter()
        .map(|t| t.name.as_str())
        .collect();
    assert_eq!(names, vec!["echo"]);
}

// ---------------------------------------------------------------------------
// 9-15. Subscriptions, failures, async settlement, abort signals, late updates
// ---------------------------------------------------------------------------

#[test]
fn should_subscribe_to_events() {
    let agent = Agent::new(AgentOptions {
        stream_fn: Some(unused_stream_fn()),
        ..Default::default()
    })
    .unwrap();

    let event_count = Arc::new(AtomicUsize::new(0));
    let ec = Arc::clone(&event_count);
    let unsubscribe = agent.subscribe_sync(move |_ev, _sig| {
        ec.fetch_add(1, Ordering::SeqCst);
    });

    assert_eq!(event_count.load(Ordering::SeqCst), 0);
    agent.set_thinking_level(ThinkingLevel::Low);
    assert_eq!(event_count.load(Ordering::SeqCst), 0);
    assert_eq!(agent.state().thinking_level, ThinkingLevel::Low);

    unsubscribe.unsubscribe();
    agent.set_thinking_level(ThinkingLevel::High);
    assert_eq!(event_count.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn emits_full_lifecycle_events_for_thrown_run_failures() {
    let agent = Agent::new(AgentOptions {
        stream_fn: Some(stream_fn_sync(|_m, _ctx, _opts| {
            Err(PiAgentError::Stream("provider exploded".to_string()))
        })),
        ..Default::default()
    })
    .unwrap();
    let events = Arc::new(Mutex::new(Vec::<String>::new()));
    let ev_c = Arc::clone(&events);
    agent.subscribe_sync(move |event, _sig| {
        ev_c.lock().unwrap().push(event.event_type().to_string());
    });

    agent.prompt("hello").await.unwrap();

    assert_eq!(
        *events.lock().unwrap(),
        vec![
            "agent_start",
            "turn_start",
            "message_start",
            "message_end",
            "message_start",
            "message_end",
            "turn_end",
            "agent_end",
        ]
    );
    let state = agent.state();
    let last = state
        .messages
        .last()
        .and_then(AgentMessage::as_assistant)
        .expect("Expected assistant message");
    assert_eq!(last.stop_reason, StopReason::Error);
    assert_eq!(last.error_message.as_deref(), Some("provider exploded"));
    assert_eq!(state.error_message.as_deref(), Some("provider exploded"));
}

#[tokio::test]
async fn should_await_async_subscribers_before_prompt_resolves() {
    let barrier = Arc::new(Notify::new());
    let agent = Agent::new(AgentOptions {
        stream_fn: Some(ok_stream_fn("ok")),
        ..Default::default()
    })
    .unwrap();

    let listener_finished = Arc::new(AtomicBool::new(false));
    let lf = Arc::clone(&listener_finished);
    let b_sub = Arc::clone(&barrier);
    agent.subscribe(Arc::new(move |event, _sig| {
        let lf = Arc::clone(&lf);
        let b_sub = Arc::clone(&b_sub);
        Box::pin(async move {
            if matches!(event, AgentEvent::AgentEnd { .. }) {
                b_sub.notified().await;
                lf.store(true, Ordering::SeqCst);
            }
        })
    }));

    let prompt_resolved = Arc::new(AtomicBool::new(false));
    let pr = Arc::clone(&prompt_resolved);
    let agent_task = agent.clone();
    let handle = tokio::spawn(async move {
        agent_task.prompt("hello").await.unwrap();
        pr.store(true, Ordering::SeqCst);
    });

    tokio::time::sleep(Duration::from_millis(15)).await;
    assert!(!prompt_resolved.load(Ordering::SeqCst));
    assert!(!listener_finished.load(Ordering::SeqCst));
    assert!(agent.state().is_streaming);

    barrier.notify_one();
    handle.await.unwrap();

    assert!(listener_finished.load(Ordering::SeqCst));
    assert!(prompt_resolved.load(Ordering::SeqCst));
    assert!(!agent.state().is_streaming);
}

#[tokio::test]
async fn wait_for_idle_should_wait_for_async_subscribers() {
    let barrier = Arc::new(Notify::new());
    let agent = Agent::new(AgentOptions {
        stream_fn: Some(ok_stream_fn("ok")),
        ..Default::default()
    })
    .unwrap();

    let b_sub = Arc::clone(&barrier);
    agent.subscribe(Arc::new(move |event, _sig| {
        let b_sub = Arc::clone(&b_sub);
        Box::pin(async move {
            if let AgentEvent::MessageEnd { message } = event {
                if message.role() == "assistant" {
                    b_sub.notified().await;
                }
            }
        })
    }));

    let agent_p = agent.clone();
    let prompt_handle = tokio::spawn(async move {
        agent_p.prompt("hello").await.unwrap();
    });

    tokio::time::sleep(Duration::from_millis(10)).await;
    let idle_resolved = Arc::new(AtomicBool::new(false));
    let ir = Arc::clone(&idle_resolved);
    let agent_idle = agent.clone();
    let idle_handle = tokio::spawn(async move {
        agent_idle.wait_for_idle().await;
        ir.store(true, Ordering::SeqCst);
    });

    tokio::time::sleep(Duration::from_millis(15)).await;
    assert!(!idle_resolved.load(Ordering::SeqCst));
    assert!(agent.state().is_streaming);

    barrier.notify_one();
    let _ = tokio::join!(prompt_handle, idle_handle);

    assert!(idle_resolved.load(Ordering::SeqCst));
    assert!(!agent.state().is_streaming);
}

#[tokio::test]
async fn should_pass_the_active_abort_signal_to_subscribers() {
    let received_signal = Arc::new(Mutex::new(None::<AbortSignal>));
    let agent = Agent::new(AgentOptions {
        stream_fn: Some(abortable_stream_fn()),
        ..Default::default()
    })
    .unwrap();

    let rs = Arc::clone(&received_signal);
    agent.subscribe_sync(move |event, signal| {
        if matches!(event, AgentEvent::AgentStart) {
            *rs.lock().unwrap() = Some(signal);
        }
    });

    let agent_p = agent.clone();
    let handle = tokio::spawn(async move {
        agent_p.prompt("hello").await.unwrap();
    });

    tokio::time::sleep(Duration::from_millis(15)).await;
    let sig = received_signal
        .lock()
        .unwrap()
        .clone()
        .expect("received signal");
    assert!(!sig.is_aborted());

    agent.abort();
    handle.await.unwrap();
    assert!(sig.is_aborted());
}

#[tokio::test]
async fn should_ignore_tool_updates_after_the_tool_execution_settles() {
    let delayed_update: Arc<Mutex<Option<AgentToolUpdateCallback>>> = Arc::new(Mutex::new(None));
    let du = Arc::clone(&delayed_update);
    let tool: Arc<dyn AgentTool> = Arc::new(SimpleTool {
        name: "delayed_tool".to_string(),
        label: "Delayed Tool".to_string(),
        description: "Captures progress callbacks".to_string(),
        exec: Arc::new(move |_id, _p, _s, on_update| {
            let du = Arc::clone(&du);
            Box::pin(async move {
                *du.lock().unwrap() = on_update.clone();
                if let Some(cb) = on_update {
                    cb(AgentToolResult::text("running")
                        .with_details(json!({ "status": "running" })));
                }
                Ok(AgentToolResult::text("ok")
                    .with_details(json!({ "status": "done" }))
                    .with_terminate(true))
            })
        }),
    });

    let agent = Agent::new(AgentOptions {
        initial_state: Some(AgentInitialState {
            tools: Some(vec![tool]),
            ..Default::default()
        }),
        stream_fn: Some(stream_fn_sync(|_m, _ctx, _opts| {
            let s = create_assistant_message_event_stream();
            let sc = s.clone();
            tokio::spawn(async move {
                sc.push(AssistantMessageEvent::Done {
                    reason: StopReason::ToolUse,
                    message: create_assistant_tool_use(vec![ToolCall::new(
                        "call-1",
                        "delayed_tool",
                        JsonObject::new(),
                    )]),
                });
            });
            Ok(s)
        })),
        ..Default::default()
    })
    .unwrap();

    let events = Arc::new(Mutex::new(Vec::<AgentEvent>::new()));
    let ev_c = Arc::clone(&events);
    agent.subscribe_sync(move |event, _sig| {
        ev_c.lock().unwrap().push(event);
    });

    agent.prompt("run tool").await.unwrap();
    let count_after_prompt = events.lock().unwrap().len();

    if let Some(cb) = delayed_update.lock().unwrap().clone() {
        cb(AgentToolResult::text("late").with_details(json!({ "status": "late" })));
    }
    common::wait_for_tick().await;

    let recorded = events.lock().unwrap();
    assert_eq!(
        recorded
            .iter()
            .filter(|e| matches!(e, AgentEvent::ToolExecutionUpdate { .. }))
            .count(),
        1
    );
    assert_eq!(recorded.len(), count_after_prompt);
}

#[tokio::test]
async fn should_ignore_a_settled_parallel_tool_update_while_another_tool_is_still_running() {
    let slow_started = Arc::new(Notify::new());
    let settled_ended = Arc::new(Notify::new());
    let release_slow = Arc::new(Notify::new());
    let settled_update: Arc<Mutex<Option<AgentToolUpdateCallback>>> = Arc::new(Mutex::new(None));

    let su = Arc::clone(&settled_update);
    let settled_tool: Arc<dyn AgentTool> = Arc::new(SimpleTool {
        name: "settled_tool".to_string(),
        label: "Settled Tool".to_string(),
        description: "Captures progress callbacks".to_string(),
        exec: Arc::new(move |_id, _p, _s, on_update| {
            let su = Arc::clone(&su);
            Box::pin(async move {
                *su.lock().unwrap() = on_update;
                Ok(AgentToolResult::text("done")
                    .with_details(json!({ "status": "done" }))
                    .with_terminate(true))
            })
        }),
    });

    let ss = Arc::clone(&slow_started);
    let rs = Arc::clone(&release_slow);
    let slow_tool: Arc<dyn AgentTool> = Arc::new(SimpleTool {
        name: "slow_tool".to_string(),
        label: "Slow Tool".to_string(),
        description: "Keeps the agent run active".to_string(),
        exec: Arc::new(move |_id, _p, _s, _u| {
            let ss = Arc::clone(&ss);
            let rs = Arc::clone(&rs);
            Box::pin(async move {
                ss.notify_one();
                rs.notified().await;
                Ok(AgentToolResult::text("done")
                    .with_details(json!({ "status": "done" }))
                    .with_terminate(true))
            })
        }),
    });

    let agent = Agent::new(AgentOptions {
        initial_state: Some(AgentInitialState {
            tools: Some(vec![settled_tool, slow_tool]),
            ..Default::default()
        }),
        stream_fn: Some(stream_fn_sync(|_m, _ctx, _opts| {
            let s = create_assistant_message_event_stream();
            let sc = s.clone();
            tokio::spawn(async move {
                sc.push(AssistantMessageEvent::Done {
                    reason: StopReason::ToolUse,
                    message: create_assistant_tool_use(vec![
                        ToolCall::new("call-1", "settled_tool", JsonObject::new()),
                        ToolCall::new("call-2", "slow_tool", JsonObject::new()),
                    ]),
                });
            });
            Ok(s)
        })),
        ..Default::default()
    })
    .unwrap();

    let events = Arc::new(Mutex::new(Vec::<AgentEvent>::new()));
    let ev_c = Arc::clone(&events);
    let se_c = Arc::clone(&settled_ended);
    agent.subscribe_sync(move |event, _sig| {
        let is_settled_end = matches!(
            &event,
            AgentEvent::ToolExecutionEnd { tool_call_id, .. } if tool_call_id == "call-1"
        );
        ev_c.lock().unwrap().push(event);
        if is_settled_end {
            se_c.notify_one();
        }
    });

    let agent_p = agent.clone();
    let handle = tokio::spawn(async move {
        agent_p.prompt("run tools").await.unwrap();
    });

    tokio::join!(slow_started.notified(), settled_ended.notified());
    let count_before_late = events.lock().unwrap().len();

    if let Some(cb) = settled_update.lock().unwrap().clone() {
        cb(AgentToolResult::text("late").with_details(json!({ "status": "late" })));
    }
    common::wait_for_tick().await;
    assert_eq!(events.lock().unwrap().len(), count_before_late);

    release_slow.notify_one();
    handle.await.unwrap();
    assert_eq!(
        events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| matches!(e, AgentEvent::ToolExecutionUpdate { .. }))
            .count(),
        0
    );
}

// ---------------------------------------------------------------------------
// 16-22. Mutators, queues, abort, concurrent rejection
// ---------------------------------------------------------------------------

#[test]
fn should_update_state_with_mutators() {
    let agent = Agent::new(AgentOptions {
        stream_fn: Some(unused_stream_fn()),
        ..Default::default()
    })
    .unwrap();

    let new_model = get_model("openai", "gpt-4o").unwrap();
    agent.set_model(new_model.clone());
    assert_eq!(agent.state().model, new_model);

    agent.set_thinking_level(ThinkingLevel::High);
    assert_eq!(agent.state().thinking_level, ThinkingLevel::High);

    let tools = vec![create_tool("test")];
    agent.set_tools(tools);
    assert_eq!(agent.state().tools.len(), 1);
    assert_eq!(agent.state().tools[0].name(), "test");

    let msg1 = common::create_user_message("Hello");
    agent.replace_messages(vec![msg1.clone()]);
    assert_eq!(agent.state().messages, vec![msg1]);

    let msg2 = AgentMessage::from(create_assistant_text("Hi"));
    agent.append_message(msg2.clone());
    assert_eq!(agent.state().messages.len(), 2);
    assert_eq!(agent.state().messages[1], msg2);

    agent.clear_messages();
    assert!(agent.state().messages.is_empty());
}

#[test]
fn should_support_steering_message_queue() {
    let agent = Agent::new(AgentOptions {
        stream_fn: Some(unused_stream_fn()),
        ..Default::default()
    })
    .unwrap();
    let msg = common::create_user_message("Steering message");
    agent.steer(msg.clone());
    assert!(!agent.state().messages.contains(&msg));
}

#[test]
fn should_support_follow_up_message_queue() {
    let agent = Agent::new(AgentOptions {
        stream_fn: Some(unused_stream_fn()),
        ..Default::default()
    })
    .unwrap();
    let msg = common::create_user_message("Follow-up message");
    agent.follow_up(msg.clone());
    assert!(!agent.state().messages.contains(&msg));
}

#[test]
fn should_handle_abort_controller() {
    let agent = Agent::new(AgentOptions {
        stream_fn: Some(unused_stream_fn()),
        ..Default::default()
    })
    .unwrap();
    agent.abort();
}

#[tokio::test]
async fn should_reject_reset_while_processing_without_corrupting_the_transcript() {
    let stream_started = Arc::new(Notify::new());
    let release_response = Arc::new(Notify::new());
    let ss = Arc::clone(&stream_started);
    let rr = Arc::clone(&release_response);

    let agent = Agent::new(AgentOptions {
        stream_fn: Some(stream_fn_sync(move |_m, _ctx, _opts| {
            let s = create_assistant_message_event_stream();
            let sc = s.clone();
            let ss = Arc::clone(&ss);
            let rr = Arc::clone(&rr);
            tokio::spawn(async move {
                sc.push(AssistantMessageEvent::Start {
                    partial: create_assistant_text(""),
                });
                ss.notify_one();
                rr.notified().await;
                sc.push(AssistantMessageEvent::Done {
                    reason: StopReason::Stop,
                    message: create_assistant_text("Done"),
                });
            });
            Ok(s)
        })),
        ..Default::default()
    })
    .unwrap();

    let agent_p = agent.clone();
    let handle = tokio::spawn(async move {
        agent_p.prompt("Hello").await.unwrap();
    });

    stream_started.notified().await;
    assert!(agent.state().is_streaming);
    let state_mid = agent.state();
    let roles_mid: Vec<&str> = state_mid.messages.iter().map(AgentMessage::role).collect();
    assert_eq!(roles_mid, vec!["user"]);

    let err = agent.reset().unwrap_err();
    assert!(err
        .to_string()
        .contains("Agent is already processing. Wait for completion before resetting."));
    assert!(agent.state().is_streaming);
    let state_after_err = agent.state();
    let roles_after_err: Vec<&str> = state_after_err
        .messages
        .iter()
        .map(AgentMessage::role)
        .collect();
    assert_eq!(roles_after_err, vec!["user"]);

    release_response.notify_one();
    handle.await.unwrap();

    assert!(!agent.state().is_streaming);
    let state_final = agent.state();
    let roles_final: Vec<&str> = state_final.messages.iter().map(AgentMessage::role).collect();
    assert_eq!(roles_final, vec!["user", "assistant"]);
}

#[tokio::test]
async fn should_throw_when_prompt_called_while_streaming() {
    let agent = Agent::new(AgentOptions {
        stream_fn: Some(abortable_stream_fn()),
        ..Default::default()
    })
    .unwrap();

    let agent_p = agent.clone();
    let handle = tokio::spawn(async move {
        let _ = agent_p.prompt("First message").await;
    });

    tokio::time::sleep(Duration::from_millis(15)).await;
    assert!(agent.state().is_streaming);

    let err = agent.prompt("Second message").await.unwrap_err();
    assert!(err.to_string().contains(
        "Agent is already processing a prompt. Use steer() or followUp() to queue messages, or wait for completion."
    ));

    agent.abort();
    handle.await.unwrap();
}

#[tokio::test]
async fn should_throw_when_continue_called_while_streaming() {
    let agent = Agent::new(AgentOptions {
        stream_fn: Some(abortable_stream_fn()),
        ..Default::default()
    })
    .unwrap();

    let agent_p = agent.clone();
    let handle = tokio::spawn(async move {
        let _ = agent_p.prompt("First message").await;
    });

    tokio::time::sleep(Duration::from_millis(15)).await;
    assert!(agent.state().is_streaming);

    let err = agent.continue_run().await.unwrap_err();
    assert!(err
        .to_string()
        .contains("Agent is already processing. Wait for completion before continuing."));

    agent.abort();
    handle.await.unwrap();
}

// ---------------------------------------------------------------------------
// 23-38. continue(), queue modes, hooks, queue preservation, peek
// ---------------------------------------------------------------------------

#[tokio::test]
async fn continue_should_process_queued_follow_up_messages_after_an_assistant_turn() {
    let agent = Agent::new(AgentOptions {
        stream_fn: Some(ok_stream_fn("Processed")),
        ..Default::default()
    })
    .unwrap();

    agent.replace_messages(vec![
        AgentMessage::from(UserMessage {
            content: UserContent::Blocks(vec![UserContentBlock::text("Initial")]),
            timestamp: now_millis().saturating_sub(10),
        }),
        AgentMessage::from(create_assistant_text("Initial response")),
    ]);
    agent.follow_up(AgentMessage::from(UserMessage {
        content: UserContent::Blocks(vec![UserContentBlock::text("Queued follow-up")]),
        timestamp: now_millis(),
    }));

    agent.continue_run().await.unwrap();

    let state = agent.state();
    let has_follow_up = state.messages.iter().any(|m| match m.as_user() {
        Some(UserMessage {
            content: UserContent::Text(t),
            ..
        }) => t == "Queued follow-up",
        Some(UserMessage {
            content: UserContent::Blocks(bs),
            ..
        }) => bs
            .iter()
            .any(|b| matches!(b, UserContentBlock::Text(t) if t.text == "Queued follow-up")),
        None => false,
    });
    assert!(has_follow_up);
    assert_eq!(state.messages.last().unwrap().role(), "assistant");
}

async fn assert_assistant_tail_steering_mode(mode: QueueMode, expected_requests: usize) {
    let requests = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
    let rc = Arc::clone(&requests);
    let agent = Agent::new(AgentOptions {
        steering_mode: Some(mode),
        stream_fn: Some(stream_fn_sync(move |_m, ctx, _opts| {
            let users: Vec<String> = ctx
                .messages
                .iter()
                .filter_map(|m| match m {
                    Message::User(UserMessage {
                        content: UserContent::Text(t),
                        ..
                    }) => Some(t.clone()),
                    _ => None,
                })
                .collect();
            rc.lock().unwrap().push(users);
            let s = create_assistant_message_event_stream();
            let sc = s.clone();
            tokio::spawn(async move {
                sc.push(AssistantMessageEvent::Done {
                    reason: StopReason::Stop,
                    message: create_assistant_text("Processed"),
                });
            });
            Ok(s)
        })),
        ..Default::default()
    })
    .unwrap();

    agent.replace_messages(vec![
        common::create_user_message("Initial"),
        AgentMessage::from(create_assistant_text("Initial response")),
    ]);
    agent.steer(common::create_user_message("Steering 1"));
    agent.steer(common::create_user_message("Steering 2"));

    agent.continue_run().await.unwrap();

    let reqs = requests.lock().unwrap();
    assert_eq!(reqs.len(), expected_requests);
    assert!(reqs[0].contains(&"Steering 1".to_string()));
    if mode == QueueMode::OneAtATime {
        assert!(!reqs[0].contains(&"Steering 2".to_string()));
        assert!(reqs[1].contains(&"Steering 2".to_string()));
    } else {
        assert!(reqs[0].contains(&"Steering 2".to_string()));
    }
}

#[tokio::test]
async fn continue_keeps_one_at_a_time_steering_semantics_for_assistant_tail_fallback() {
    assert_assistant_tail_steering_mode(QueueMode::OneAtATime, 2).await;
}

#[tokio::test]
async fn continue_keeps_all_steering_semantics_for_assistant_tail_fallback() {
    assert_assistant_tail_steering_mode(QueueMode::All, 1).await;
}

#[tokio::test]
async fn keeps_legacy_prepare_next_turn_signal_callback_behavior() {
    let tool = create_tool("noop");
    let request_count = Arc::new(AtomicUsize::new(0));
    let saw_signal = Arc::new(AtomicBool::new(false));

    let ss = Arc::clone(&saw_signal);
    let rc = Arc::clone(&request_count);
    let agent = Agent::new(AgentOptions {
        initial_state: Some(AgentInitialState {
            tools: Some(vec![tool]),
            ..Default::default()
        }),
        prepare_next_turn: Some(Arc::new(move |signal| {
            let ss = Arc::clone(&ss);
            Box::pin(async move {
                ss.store(signal.is_some(), Ordering::SeqCst);
                None
            })
        })),
        stream_fn: Some(stream_fn_sync(move |_m, _ctx, _opts| {
            let n = rc.fetch_add(1, Ordering::SeqCst) + 1;
            let s = create_assistant_message_event_stream();
            let sc = s.clone();
            tokio::spawn(async move {
                if n == 1 {
                    sc.push(AssistantMessageEvent::Done {
                        reason: StopReason::ToolUse,
                        message: create_assistant_tool_use(vec![ToolCall::new(
                            "tool-1",
                            "noop",
                            JsonObject::new(),
                        )]),
                    });
                } else {
                    sc.push(AssistantMessageEvent::Done {
                        reason: StopReason::Stop,
                        message: create_assistant_text("done"),
                    });
                }
            });
            Ok(s)
        })),
        ..Default::default()
    })
    .unwrap();

    agent.prompt("start").await.unwrap();
    assert_eq!(request_count.load(Ordering::SeqCst), 2);
    assert!(saw_signal.load(Ordering::SeqCst));
}

#[tokio::test]
async fn forwards_finish_turn_through_agent_options_with_the_active_abort_signal() {
    let tool = create_tool("noop");
    let request_count = Arc::new(AtomicUsize::new(0));
    let saw_signal = Arc::new(AtomicBool::new(false));
    let callback_roles = Arc::new(Mutex::new(Vec::<String>::new()));

    let ss = Arc::clone(&saw_signal);
    let cr = Arc::clone(&callback_roles);
    let rc = Arc::clone(&request_count);
    let agent = Agent::new(AgentOptions {
        initial_state: Some(AgentInitialState {
            tools: Some(vec![tool]),
            ..Default::default()
        }),
        finish_turn: Some(Arc::new(move |turn, signal| {
            let ss = Arc::clone(&ss);
            let cr = Arc::clone(&cr);
            Box::pin(async move {
                ss.store(signal.is_some(), Ordering::SeqCst);
                *cr.lock().unwrap() = turn
                    .context
                    .messages
                    .iter()
                    .map(|m| m.role().to_string())
                    .collect();
                Some(AgentTurnDecision::End)
            })
        })),
        stream_fn: Some(stream_fn_sync(move |_m, _ctx, _opts| {
            let n = rc.fetch_add(1, Ordering::SeqCst) + 1;
            let s = create_assistant_message_event_stream();
            let sc = s.clone();
            tokio::spawn(async move {
                if n == 1 {
                    sc.push(AssistantMessageEvent::Done {
                        reason: StopReason::ToolUse,
                        message: create_assistant_tool_use(vec![ToolCall::new(
                            "tool-1",
                            "noop",
                            JsonObject::new(),
                        )]),
                    });
                } else {
                    sc.push(AssistantMessageEvent::Done {
                        reason: StopReason::Stop,
                        message: create_assistant_text("should not run"),
                    });
                }
            });
            Ok(s)
        })),
        ..Default::default()
    })
    .unwrap();

    agent.prompt("start").await.unwrap();
    assert_eq!(request_count.load(Ordering::SeqCst), 1);
    assert!(saw_signal.load(Ordering::SeqCst));
    assert_eq!(
        *callback_roles.lock().unwrap(),
        vec!["system", "user", "assistant", "toolResult"]
    );
}

async fn assert_rejects_queued_continuation_without_draining(messages: Vec<AgentMessage>) {
    let agent = Agent::new(AgentOptions {
        initial_state: Some(AgentInitialState {
            messages: Some(messages),
            ..Default::default()
        }),
        stream_fn: Some(unused_stream_fn()),
        ..Default::default()
    })
    .unwrap();
    let steering = common::create_user_message("steering");
    let follow_up = common::create_user_message("follow-up");
    agent.steer(steering.clone());
    agent.follow_up(follow_up.clone());

    let err = agent.continue_run().await.unwrap_err();
    assert!(err.to_string().contains("No messages to continue from"));
    assert_eq!(agent.peek_queued_messages(), vec![steering]);
    agent.clear_steering_queue();
    assert_eq!(agent.peek_queued_messages(), vec![follow_up]);
}

#[tokio::test]
async fn rejects_a_queued_continuation_from_empty_context_without_draining_queues() {
    assert_rejects_queued_continuation_without_draining(vec![]).await;
}

#[tokio::test]
async fn rejects_a_queued_continuation_from_system_only_context_without_draining_queues() {
    assert_rejects_queued_continuation_without_draining(vec![AgentMessage::from(SystemMessage {
        content: SystemContent::Text("system only".to_string()),
        sections: None,
        tools_added: None,
        tools_removed: None,
        timestamp: 1,
    })])
    .await;
}

async fn assert_defers_follow_up_on_first_continuation(messages: Vec<AgentMessage>) {
    let requests = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
    let rc = Arc::clone(&requests);
    let agent = Agent::new(AgentOptions {
        initial_state: Some(AgentInitialState {
            messages: Some(messages),
            ..Default::default()
        }),
        stream_fn: Some(stream_fn_sync(move |_m, ctx, _opts| {
            let users: Vec<String> = ctx
                .messages
                .iter()
                .filter_map(|m| match m {
                    Message::User(UserMessage {
                        content: UserContent::Text(t),
                        ..
                    }) => Some(t.clone()),
                    _ => None,
                })
                .collect();
            rc.lock().unwrap().push(users);
            let s = create_assistant_message_event_stream();
            let sc = s.clone();
            tokio::spawn(async move {
                sc.push(AssistantMessageEvent::Done {
                    reason: StopReason::Stop,
                    message: create_assistant_text("done"),
                });
            });
            Ok(s)
        })),
        ..Default::default()
    })
    .unwrap();
    agent.follow_up(common::create_user_message("follow-up"));

    agent.continue_run().await.unwrap();

    let reqs = requests.lock().unwrap();
    assert_eq!(reqs.len(), 2);
    assert!(!reqs[0].contains(&"follow-up".to_string()));
    assert!(reqs[1].contains(&"follow-up".to_string()));
}

#[tokio::test]
async fn defers_follow_up_input_on_the_first_continuation_request_from_a_user_tail() {
    assert_defers_follow_up_on_first_continuation(vec![common::create_user_message(
        "existing user",
    )])
    .await;
}

#[tokio::test]
async fn defers_follow_up_input_on_the_first_continuation_request_from_a_tool_result_tail() {
    assert_defers_follow_up_on_first_continuation(vec![
        common::create_user_message("existing user"),
        AgentMessage::from(create_assistant_tool_use(vec![ToolCall::new(
            "call-1",
            "noop",
            JsonObject::new(),
        )])),
        AgentMessage::from(ToolResultMessage {
            tool_call_id: "call-1".to_string(),
            tool_name: "noop".to_string(),
            content: vec![UserContentBlock::text("done")],
            details: None,
            usage: None,
            is_error: false,
            timestamp: 1,
            duration_ms: None,
        }),
    ])
    .await;
}

async fn assert_polls_steering_at_continuation_startup(mode: QueueMode, expected_requests: usize) {
    let requests = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
    let rc = Arc::clone(&requests);
    let agent = Agent::new(AgentOptions {
        initial_state: Some(AgentInitialState {
            messages: Some(vec![common::create_user_message("existing")]),
            ..Default::default()
        }),
        steering_mode: Some(mode),
        stream_fn: Some(stream_fn_sync(move |_m, ctx, _opts| {
            let users: Vec<String> = ctx
                .messages
                .iter()
                .filter_map(|m| match m {
                    Message::User(UserMessage {
                        content: UserContent::Text(t),
                        ..
                    }) => Some(t.clone()),
                    _ => None,
                })
                .collect();
            rc.lock().unwrap().push(users);
            let s = create_assistant_message_event_stream();
            let sc = s.clone();
            tokio::spawn(async move {
                sc.push(AssistantMessageEvent::Done {
                    reason: StopReason::Stop,
                    message: create_assistant_text("done"),
                });
            });
            Ok(s)
        })),
        ..Default::default()
    })
    .unwrap();
    agent.steer(common::create_user_message("first"));
    agent.steer(common::create_user_message("second"));

    agent.continue_run().await.unwrap();

    let reqs = requests.lock().unwrap();
    assert_eq!(reqs.len(), expected_requests);
    assert!(reqs[0].contains(&"first".to_string()));
    if mode == QueueMode::OneAtATime {
        assert!(!reqs[0].contains(&"second".to_string()));
        assert!(reqs[1].contains(&"second".to_string()));
    } else {
        assert!(reqs[0].contains(&"second".to_string()));
    }
}

#[tokio::test]
async fn polls_one_at_a_time_steering_at_continuation_startup() {
    assert_polls_steering_at_continuation_startup(QueueMode::OneAtATime, 2).await;
}

#[tokio::test]
async fn polls_all_steering_at_continuation_startup() {
    assert_polls_steering_at_continuation_startup(QueueMode::All, 1).await;
}

#[tokio::test]
async fn keeps_steering_ahead_of_follow_up_from_a_non_assistant_continuation_tail() {
    let requests = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
    let rc = Arc::clone(&requests);
    let agent = Agent::new(AgentOptions {
        initial_state: Some(AgentInitialState {
            messages: Some(vec![common::create_user_message("existing")]),
            ..Default::default()
        }),
        stream_fn: Some(stream_fn_sync(move |_m, ctx, _opts| {
            let users: Vec<String> = ctx
                .messages
                .iter()
                .filter_map(|m| match m {
                    Message::User(UserMessage {
                        content: UserContent::Text(t),
                        ..
                    }) => Some(t.clone()),
                    _ => None,
                })
                .collect();
            rc.lock().unwrap().push(users);
            let s = create_assistant_message_event_stream();
            let sc = s.clone();
            tokio::spawn(async move {
                sc.push(AssistantMessageEvent::Done {
                    reason: StopReason::Stop,
                    message: create_assistant_text("done"),
                });
            });
            Ok(s)
        })),
        ..Default::default()
    })
    .unwrap();
    agent.steer(common::create_user_message("steering"));
    agent.follow_up(common::create_user_message("follow-up"));

    agent.continue_run().await.unwrap();

    let reqs = requests.lock().unwrap();
    assert_eq!(reqs.len(), 2);
    assert!(reqs[0].contains(&"steering".to_string()));
    assert!(!reqs[0].contains(&"follow-up".to_string()));
    assert!(reqs[1].contains(&"follow-up".to_string()));
}

async fn assert_keeps_queues_on_hard_exit(stop_reason: StopReason) {
    let queued_during = common::create_user_message("steering");
    let follow_up = common::create_user_message("follow-up");
    let agent = Agent::new(AgentOptions {
        finish_turn: Some(Arc::new(|_t, _s| {
            Box::pin(async { Some(AgentTurnDecision::Continue) })
        })),
        stream_fn: Some(stream_fn_sync(move |_m, _ctx, _opts| {
            let s = create_assistant_message_event_stream();
            let sc = s.clone();
            tokio::spawn(async move {
                let mut err = create_assistant_text(&format!("{stop_reason:?}"));
                err.stop_reason = stop_reason;
                err.error_message = Some(format!("{stop_reason:?}"));
                sc.push(AssistantMessageEvent::Error {
                    reason: stop_reason,
                    error: err,
                });
            });
            Ok(s)
        })),
        ..Default::default()
    })
    .unwrap();

    agent.follow_up(follow_up.clone());
    {
        let agent_sub = agent.clone();
        let qd = queued_during.clone();
        agent.subscribe_sync(move |event, _sig| {
            if let AgentEvent::MessageEnd { message } = event {
                if message.role() == "assistant" {
                    agent_sub.steer(qd.clone());
                }
            }
        });
    }

    agent.prompt("start").await.unwrap();

    assert_eq!(agent.peek_queued_messages(), vec![queued_during]);
    agent.clear_steering_queue();
    assert_eq!(agent.peek_queued_messages(), vec![follow_up]);
}

#[tokio::test]
async fn keeps_queues_on_error_response_even_when_finish_turn_requests_continuation() {
    assert_keeps_queues_on_hard_exit(StopReason::Error).await;
}

#[tokio::test]
async fn keeps_queues_on_aborted_response_even_when_finish_turn_requests_continuation() {
    assert_keeps_queues_on_hard_exit(StopReason::Aborted).await;
}

#[tokio::test]
async fn keeps_queues_when_finish_turn_ends_the_run() {
    let queued_during = common::create_user_message("steering");
    let follow_up = common::create_user_message("follow-up");
    let agent = Agent::new(AgentOptions {
        finish_turn: Some(Arc::new(|_t, _s| {
            Box::pin(async { Some(AgentTurnDecision::End) })
        })),
        stream_fn: Some(ok_stream_fn("done")),
        ..Default::default()
    })
    .unwrap();

    agent.follow_up(follow_up.clone());
    {
        let agent_sub = agent.clone();
        let qd = queued_during.clone();
        agent.subscribe_sync(move |event, _sig| {
            if let AgentEvent::MessageEnd { message } = event {
                if message.role() == "assistant" {
                    agent_sub.steer(qd.clone());
                }
            }
        });
    }

    agent.prompt("start").await.unwrap();

    assert_eq!(agent.peek_queued_messages(), vec![queued_during]);
    agent.clear_steering_queue();
    assert_eq!(agent.peek_queued_messages(), vec![follow_up]);
}

#[test]
fn previews_the_next_selected_queued_messages_without_consuming_them() {
    let agent = Agent::new(AgentOptions {
        steering_mode: Some(QueueMode::OneAtATime),
        follow_up_mode: Some(QueueMode::All),
        stream_fn: Some(stream_fn_sync(|_m, _ctx, _opts| {
            Ok(create_assistant_message_event_stream())
        })),
        ..Default::default()
    })
    .unwrap();
    let first = common::create_user_message("first steering");
    let second = common::create_user_message("second steering");
    let follow_up = common::create_user_message("follow-up");
    agent.steer(first.clone());
    agent.steer(second);
    agent.follow_up(follow_up.clone());

    assert_eq!(agent.peek_queued_messages(), vec![first.clone()]);
    assert_eq!(agent.peek_queued_messages(), vec![first]);
    agent.clear_steering_queue();
    assert_eq!(agent.peek_queued_messages(), vec![follow_up]);
}

// ---------------------------------------------------------------------------
// 39-41. Option forwarding: onProviderStreamEvent, sessionId, identity
// ---------------------------------------------------------------------------

#[tokio::test]
async fn forwards_provider_stream_event_observers_through_agent_options() {
    let provider_events = Arc::new(Mutex::new(Vec::<JsonValue>::new()));
    let pe = Arc::clone(&provider_events);
    let agent = Agent::new(AgentOptions {
        on_provider_stream_event: Some(Arc::new(move |data, _model| {
            pe.lock().unwrap().push(data);
        })),
        stream_fn: Some(stream_fn_sync(|model, _ctx, opts| {
            let s = create_assistant_message_event_stream();
            let sc = s.clone();
            tokio::spawn(async move {
                if let Some(cb) = opts.and_then(|o| o.base.on_provider_stream_event) {
                    cb(json!({ "request_cost": 0.01 }), &model);
                }
                sc.push(AssistantMessageEvent::Done {
                    reason: StopReason::Stop,
                    message: create_assistant_text("ok"),
                });
            });
            Ok(s)
        })),
        ..Default::default()
    })
    .unwrap();

    agent.prompt("hello").await.unwrap();
    assert_eq!(
        *provider_events.lock().unwrap(),
        vec![json!({ "request_cost": 0.01 })]
    );
}

#[tokio::test]
async fn forwards_session_id_to_stream_function_options() {
    let received_session_id = Arc::new(Mutex::new(None::<String>));
    let rsid = Arc::clone(&received_session_id);
    let agent = Agent::new(AgentOptions {
        session_id: Some("session-abc".to_string()),
        stream_fn: Some(stream_fn_sync(move |_m, _ctx, opts| {
            *rsid.lock().unwrap() = opts.and_then(|o| o.base.session_id);
            let s = create_assistant_message_event_stream();
            let sc = s.clone();
            tokio::spawn(async move {
                sc.push(AssistantMessageEvent::Done {
                    reason: StopReason::Stop,
                    message: create_assistant_text("ok"),
                });
            });
            Ok(s)
        })),
        ..Default::default()
    })
    .unwrap();

    agent.prompt("hello").await.unwrap();
    assert_eq!(
        received_session_id.lock().unwrap().as_deref(),
        Some("session-abc")
    );

    agent.set_session_id(Some("session-def".to_string()));
    assert_eq!(agent.session_id().as_deref(), Some("session-def"));

    agent.prompt("hello again").await.unwrap();
    assert_eq!(
        received_session_id.lock().unwrap().as_deref(),
        Some("session-def")
    );
}

#[tokio::test]
async fn attributes_requests_to_pi_by_default_and_merges_a_configured_identity_over_it() {
    let received = Arc::new(Mutex::new(Vec::<Option<ClientIdentity>>::new()));
    let rc = Arc::clone(&received);
    let agent = Agent::new(AgentOptions {
        stream_fn: Some(stream_fn_sync(move |_m, _ctx, opts| {
            rc.lock()
                .unwrap()
                .push(opts.and_then(|o| o.base.identity));
            let s = create_assistant_message_event_stream();
            let sc = s.clone();
            tokio::spawn(async move {
                sc.push(AssistantMessageEvent::Done {
                    reason: StopReason::Stop,
                    message: create_assistant_text("ok"),
                });
            });
            Ok(s)
        })),
        ..Default::default()
    })
    .unwrap();

    agent.prompt("hello").await.unwrap();

    let acme = ClientAttribution {
        name: "acme".to_string(),
        url: "https://acme.example".to_string(),
        categories: None,
    };
    agent.set_identity(Some(ClientIdentity {
        user_agent: Some(UserAgentMode::Preset(UserAgentPreset::Short)),
        attribution: Some(Some(acme.clone())),
        version: None,
        client: None,
    }));
    agent.prompt("hello again").await.unwrap();

    agent.set_identity(Some(ClientIdentity {
        user_agent: Some(UserAgentMode::Preset(UserAgentPreset::Short)),
        attribution: None,
        version: None,
        client: None,
    }));
    agent.prompt("and again").await.unwrap();

    assert_eq!(
        *received.lock().unwrap(),
        vec![
            Some(ClientIdentity {
                user_agent: None,
                attribution: Some(Some(pi_attribution())),
                version: None,
                client: Some("pi-agent-core".to_string()),
            }),
            Some(ClientIdentity {
                user_agent: Some(UserAgentMode::Preset(UserAgentPreset::Short)),
                attribution: Some(Some(acme)),
                version: None,
                client: Some("pi-agent-core".to_string()),
            }),
            Some(ClientIdentity {
                user_agent: Some(UserAgentMode::Preset(UserAgentPreset::Short)),
                attribution: Some(Some(pi_attribution())),
                version: None,
                client: Some("pi-agent-core".to_string()),
            }),
        ]
    );
}
