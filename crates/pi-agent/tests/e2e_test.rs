//! Port of `pi-mono/packages/agent/test/e2e.test.ts` (100% offline via `pi_ai::faux::register_faux_provider`).

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use pi_agent::{
    stream_simple_fn, Agent, AgentEvent, AgentInitialState, AgentMessage, AgentOptions,
    ThinkingLevel,
};
use pi_ai::{
    faux_assistant_message, faux_assistant_text, faux_text, faux_thinking, faux_tool_call,
    now_millis, register_faux_provider, AssistantMessage, ContentBlock, FauxAssistantMessageOptions,
    FauxModelDefinition, FauxProviderRegistration, FauxResponseStep, FauxTokenSize, JsonObject,
    Message, Model, RegisterFauxProviderOptions, StopReason, ToolCall, ToolResultMessage,
    UserContent, UserContentBlock, UserMessage,
};
use serde_json::json;

struct GuardedFaux(FauxProviderRegistration);

impl Drop for GuardedFaux {
    fn drop(&mut self) {
        self.0.unregister();
    }
}

fn create_faux(options: RegisterFauxProviderOptions) -> GuardedFaux {
    GuardedFaux(register_faux_provider(options))
}

async fn basic_prompt(model: Model) {
    let agent = Agent::new(AgentOptions {
        stream_fn: Some(stream_simple_fn()),
        initial_state: Some(AgentInitialState {
            system_prompt: Some(
                "You are a helpful assistant. Keep your responses concise.".to_string(),
            ),
            model: Some(model),
            thinking_level: Some(ThinkingLevel::Off),
            tools: Some(vec![]),
            ..Default::default()
        }),
        ..Default::default()
    })
    .unwrap();

    agent
        .prompt("What is 2+2? Answer with just the number.")
        .await
        .unwrap();

    let state = agent.state();
    assert!(!state.is_streaming);
    assert_eq!(state.messages.len(), 3);
    assert_eq!(state.messages[0].role(), "system");
    assert_eq!(state.messages[1].role(), "user");
    assert_eq!(state.messages[2].role(), "assistant");

    let assistant = state.messages[2]
        .as_assistant()
        .expect("Expected assistant message");
    assert!(common::get_assistant_text(assistant).contains('4'));
}

async fn tool_execution(model: Model) {
    let agent = Agent::new(AgentOptions {
        stream_fn: Some(stream_simple_fn()),
        initial_state: Some(AgentInitialState {
            system_prompt: Some(
                "You are a helpful assistant. Always use the calculator tool for math.".to_string(),
            ),
            model: Some(model),
            thinking_level: Some(ThinkingLevel::Off),
            tools: Some(vec![common::calculate_tool()]),
            ..Default::default()
        }),
        ..Default::default()
    })
    .unwrap();

    type PendingLog = Vec<(String, Vec<String>)>;
    let pending_during_events: Arc<Mutex<PendingLog>> = Arc::new(Mutex::new(Vec::new()));
    {
        let agent_ref = agent.clone();
        let pending_ref = Arc::clone(&pending_during_events);
        agent.subscribe_sync(move |event, _signal| {
            if matches!(
                event,
                AgentEvent::ToolExecutionStart { .. } | AgentEvent::ToolExecutionEnd { .. }
            ) {
                let mut ids: Vec<String> = agent_ref
                    .state()
                    .pending_tool_calls
                    .into_iter()
                    .collect();
                ids.sort();
                pending_ref
                    .lock()
                    .unwrap()
                    .push((event.event_type().to_string(), ids));
            }
        });
    }

    agent
        .prompt("Calculate 123 * 456 using the calculator tool.")
        .await
        .unwrap();

    let state = agent.state();
    assert!(!state.is_streaming);
    assert!(state.messages.len() >= 4);

    let tool_result_msg = state
        .messages
        .iter()
        .find_map(AgentMessage::as_tool_result)
        .expect("Expected tool result message");
    assert!(common::get_tool_result_text(tool_result_msg).contains("123 * 456 = 56088"));

    let final_msg = state
        .messages
        .last()
        .and_then(AgentMessage::as_assistant)
        .expect("Expected final assistant message");
    assert!(common::get_assistant_text(final_msg).contains("56088"));
    assert_eq!(state.pending_tool_calls.len(), 0);
    assert_eq!(
        *pending_during_events.lock().unwrap(),
        vec![
            ("tool_execution_start".to_string(), vec!["calc-1".to_string()]),
            ("tool_execution_end".to_string(), vec![]),
        ]
    );
}

async fn abort_execution(model: Model) {
    let agent = Agent::new(AgentOptions {
        stream_fn: Some(stream_simple_fn()),
        initial_state: Some(AgentInitialState {
            system_prompt: Some("You are a helpful assistant.".to_string()),
            model: Some(model),
            thinking_level: Some(ThinkingLevel::Off),
            tools: Some(vec![]),
            ..Default::default()
        }),
        ..Default::default()
    })
    .unwrap();

    let abort_agent = agent.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        abort_agent.abort();
    });

    agent.prompt("Count slowly from 1 to 20.").await.unwrap();

    let state = agent.state();
    assert!(!state.is_streaming);
    assert!(state.messages.len() >= 2);

    let last = state
        .messages
        .last()
        .and_then(AgentMessage::as_assistant)
        .expect("Expected assistant message");
    assert_eq!(last.stop_reason, StopReason::Aborted);
    assert!(last.error_message.is_some());
    assert_eq!(state.error_message, last.error_message);
}

async fn state_updates(model: Model) {
    let agent = Agent::new(AgentOptions {
        stream_fn: Some(stream_simple_fn()),
        initial_state: Some(AgentInitialState {
            system_prompt: Some("You are a helpful assistant.".to_string()),
            model: Some(model),
            thinking_level: Some(ThinkingLevel::Off),
            tools: Some(vec![]),
            ..Default::default()
        }),
        ..Default::default()
    })
    .unwrap();

    let events: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    {
        let events_ref = Arc::clone(&events);
        agent.subscribe_sync(move |event, _signal| {
            events_ref
                .lock()
                .unwrap()
                .push(event.event_type().to_string());
        });
    }

    agent.prompt("Count from 1 to 5.").await.unwrap();

    let recorded = events.lock().unwrap().clone();
    for expected in [
        "agent_start",
        "turn_start",
        "message_start",
        "message_update",
        "message_end",
        "turn_end",
        "agent_end",
    ] {
        assert!(
            recorded.iter().any(|e| e == expected),
            "missing event {expected} in {recorded:?}"
        );
    }
    let idx = |name: &str| recorded.iter().position(|e| e == name).unwrap();
    let last_idx = |name: &str| recorded.iter().rposition(|e| e == name).unwrap();
    assert!(idx("agent_start") < idx("message_start"));
    assert!(idx("message_start") < idx("message_end"));
    assert!(idx("message_end") < last_idx("agent_end"));

    let state = agent.state();
    assert!(!state.is_streaming);
    assert_eq!(state.messages.len(), 3);
}

async fn multi_turn_conversation(model: Model) {
    let agent = Agent::new(AgentOptions {
        stream_fn: Some(stream_simple_fn()),
        initial_state: Some(AgentInitialState {
            system_prompt: Some("You are a helpful assistant.".to_string()),
            model: Some(model),
            thinking_level: Some(ThinkingLevel::Off),
            tools: Some(vec![]),
            ..Default::default()
        }),
        ..Default::default()
    })
    .unwrap();

    agent.prompt("My name is Alice.").await.unwrap();
    assert_eq!(agent.state().messages.len(), 3);

    agent.prompt("What is my name?").await.unwrap();
    assert_eq!(agent.state().messages.len(), 5);

    let last = agent.state().messages[4]
        .as_assistant()
        .cloned()
        .expect("Expected assistant message");
    assert!(common::get_assistant_text(&last)
        .to_lowercase()
        .contains("alice"));
}

#[tokio::test]
async fn handles_a_basic_text_prompt() {
    let faux = create_faux(RegisterFauxProviderOptions::default());
    faux.0.set_responses(vec![faux_assistant_text("4").into()]);
    basic_prompt(faux.0.get_model()).await;
}

#[tokio::test]
async fn executes_tools_and_tracks_pending_tool_calls() {
    let faux = create_faux(RegisterFauxProviderOptions::default());
    let mut args = JsonObject::new();
    args.insert("expression".to_string(), json!("123 * 456"));
    faux.0.set_responses(vec![
        faux_assistant_message(
            vec![
                faux_text("Let me calculate that."),
                faux_tool_call("calculate", args, Some("calc-1".to_string())),
            ],
            FauxAssistantMessageOptions {
                stop_reason: Some(StopReason::ToolUse),
                ..Default::default()
            },
        )
        .into(),
        faux_assistant_text("The result is 56088.").into(),
    ]);
    tool_execution(faux.0.get_model()).await;
}

#[tokio::test]
async fn handles_abort_during_streaming() {
    let faux = create_faux(RegisterFauxProviderOptions {
        tokens_per_second: Some(20.0),
        token_size: Some(FauxTokenSize {
            min: Some(2),
            max: Some(2),
        }),
        ..Default::default()
    });
    faux.0.set_responses(vec![faux_assistant_text(
        "one two three four five six seven eight nine ten eleven twelve thirteen fourteen fifteen",
    )
    .into()]);
    abort_execution(faux.0.get_model()).await;
}

#[tokio::test]
async fn emits_lifecycle_updates_while_streaming() {
    let faux = create_faux(RegisterFauxProviderOptions {
        token_size: Some(FauxTokenSize {
            min: Some(1),
            max: Some(1),
        }),
        ..Default::default()
    });
    faux.0
        .set_responses(vec![faux_assistant_text("1 2 3 4 5").into()]);
    state_updates(faux.0.get_model()).await;
}

#[tokio::test]
async fn maintains_context_across_multiple_turns() {
    let faux = create_faux(RegisterFauxProviderOptions::default());
    faux.0.set_responses(vec![
        faux_assistant_text("Nice to meet you, Alice.").into(),
        FauxResponseStep::from_sync(|context, _opts, _state, _model| {
            let has_alice = context.messages.iter().any(|msg| match msg {
                Message::User(u) => match &u.content {
                    UserContent::Text(s) => s.contains("Alice"),
                    UserContent::Blocks(blocks) => blocks.iter().any(|b| match b {
                        UserContentBlock::Text(t) => t.text.contains("Alice"),
                        _ => false,
                    }),
                },
                _ => false,
            });
            Ok(faux_assistant_text(if has_alice {
                "Your name is Alice."
            } else {
                "I do not know your name."
            }))
        }),
    ]);
    multi_turn_conversation(faux.0.get_model()).await;
}

#[tokio::test]
async fn preserves_thinking_content_blocks() {
    let faux = create_faux(RegisterFauxProviderOptions {
        models: Some(vec![FauxModelDefinition {
            id: "faux-reasoning".to_string(),
            reasoning: Some(true),
            ..Default::default()
        }]),
        ..Default::default()
    });
    faux.0.set_responses(vec![faux_assistant_message(
        vec![faux_thinking("step by step"), faux_text("4")],
        FauxAssistantMessageOptions::default(),
    )
    .into()]);

    let agent = Agent::new(AgentOptions {
        stream_fn: Some(stream_simple_fn()),
        initial_state: Some(AgentInitialState {
            system_prompt: Some("You are a helpful assistant.".to_string()),
            model: Some(faux.0.get_model()),
            thinking_level: Some(ThinkingLevel::Low),
            tools: Some(vec![]),
            ..Default::default()
        }),
        ..Default::default()
    })
    .unwrap();

    agent.prompt("What is 2+2?").await.unwrap();

    let state = agent.state();
    let assistant = state.messages[2]
        .as_assistant()
        .expect("Expected assistant message");
    assert_eq!(
        assistant.content,
        vec![ContentBlock::thinking("step by step"), ContentBlock::text("4")]
    );
}

#[tokio::test]
async fn continue_validation_throws_when_no_messages_in_context() {
    let faux = create_faux(RegisterFauxProviderOptions::default());
    let agent = Agent::new(AgentOptions {
        stream_fn: Some(stream_simple_fn()),
        initial_state: Some(AgentInitialState {
            system_prompt: Some("Test".to_string()),
            model: Some(faux.0.get_model()),
            ..Default::default()
        }),
        ..Default::default()
    })
    .unwrap();

    let err = agent.continue_run().await.unwrap_err();
    assert!(err.to_string().contains("No messages to continue from"));
}

#[tokio::test]
async fn continue_validation_throws_when_last_message_is_assistant() {
    let faux = create_faux(RegisterFauxProviderOptions::default());
    let model = faux.0.get_model();
    let agent = Agent::new(AgentOptions {
        stream_fn: Some(stream_simple_fn()),
        initial_state: Some(AgentInitialState {
            system_prompt: Some("Test".to_string()),
            model: Some(model.clone()),
            ..Default::default()
        }),
        ..Default::default()
    })
    .unwrap();

    let assistant_message = AssistantMessage {
        content: vec![ContentBlock::text("Hello")],
        api: model.api,
        provider: model.provider,
        model: model.id,
        response_model: None,
        response_id: None,
        provider_thinking_level: None,
        thinking_level: None,
        diagnostics: None,
        usage: common::create_usage(),
        stop_reason: StopReason::Stop,
        deferred: None,
        error_message: None,
        raw_stop_reason: None,
        end_turn: None,
        timestamp: now_millis(),
        duration_ms: None,
    };
    agent.replace_messages(vec![AgentMessage::from(assistant_message)]);

    let err = agent.continue_run().await.unwrap_err();
    assert!(err
        .to_string()
        .contains("Cannot continue from message role: assistant"));
}

#[tokio::test]
async fn continue_from_user_message_continues_and_gets_a_response() {
    let faux = create_faux(RegisterFauxProviderOptions::default());
    faux.0
        .set_responses(vec![faux_assistant_text("HELLO WORLD").into()]);

    let agent = Agent::new(AgentOptions {
        stream_fn: Some(stream_simple_fn()),
        initial_state: Some(AgentInitialState {
            system_prompt: Some(
                "You are a helpful assistant. Follow instructions exactly.".to_string(),
            ),
            model: Some(faux.0.get_model()),
            thinking_level: Some(ThinkingLevel::Off),
            tools: Some(vec![]),
            ..Default::default()
        }),
        ..Default::default()
    })
    .unwrap();

    let user_msg = UserMessage {
        content: UserContent::Blocks(vec![UserContentBlock::text("Say exactly: HELLO WORLD")]),
        timestamp: now_millis(),
    };
    agent.replace_messages(vec![AgentMessage::from(user_msg)]);

    agent.continue_run().await.unwrap();

    let state = agent.state();
    assert!(!state.is_streaming);
    assert_eq!(state.messages.len(), 2);
    assert_eq!(state.messages[0].role(), "user");
    assert_eq!(state.messages[1].role(), "assistant");

    let assistant = state.messages[1]
        .as_assistant()
        .expect("Expected assistant message");
    assert!(common::get_assistant_text(assistant)
        .to_uppercase()
        .contains("HELLO WORLD"));
}

#[tokio::test]
async fn continue_from_tool_result_continues_and_processes_tool_results() {
    let faux = create_faux(RegisterFauxProviderOptions::default());
    let model = faux.0.get_model();
    faux.0
        .set_responses(vec![faux_assistant_text("The answer is 8.").into()]);

    let agent = Agent::new(AgentOptions {
        stream_fn: Some(stream_simple_fn()),
        initial_state: Some(AgentInitialState {
            system_prompt: Some(
                "You are a helpful assistant. After getting a calculation result, state the answer clearly."
                    .to_string(),
            ),
            model: Some(model.clone()),
            thinking_level: Some(ThinkingLevel::Off),
            tools: Some(vec![common::calculate_tool()]),
            ..Default::default()
        }),
        ..Default::default()
    })
    .unwrap();

    let user_message = UserMessage {
        content: UserContent::Blocks(vec![UserContentBlock::text("What is 5 + 3?")]),
        timestamp: now_millis(),
    };
    let mut calc_args = JsonObject::new();
    calc_args.insert("expression".to_string(), json!("5 + 3"));
    let assistant_message = AssistantMessage {
        content: vec![
            ContentBlock::text("Let me calculate that."),
            ContentBlock::ToolCall(ToolCall::new("calc-1", "calculate", calc_args)),
        ],
        api: model.api,
        provider: model.provider,
        model: model.id,
        response_model: None,
        response_id: None,
        provider_thinking_level: None,
        thinking_level: None,
        diagnostics: None,
        usage: common::create_usage(),
        stop_reason: StopReason::ToolUse,
        deferred: None,
        error_message: None,
        raw_stop_reason: None,
        end_turn: None,
        timestamp: now_millis(),
        duration_ms: None,
    };
    let tool_result = ToolResultMessage {
        tool_call_id: "calc-1".to_string(),
        tool_name: "calculate".to_string(),
        content: vec![UserContentBlock::text("5 + 3 = 8")],
        details: None,
        usage: None,
        is_error: false,
        timestamp: now_millis(),
        duration_ms: None,
    };

    agent.replace_messages(vec![
        AgentMessage::from(user_message),
        AgentMessage::from(assistant_message),
        AgentMessage::from(tool_result),
    ]);

    agent.continue_run().await.unwrap();

    let state = agent.state();
    assert!(!state.is_streaming);
    assert!(state.messages.len() >= 4);

    let last = state
        .messages
        .last()
        .and_then(AgentMessage::as_assistant)
        .expect("Expected assistant message");
    assert!(common::get_assistant_text(last).contains('8'));
}
