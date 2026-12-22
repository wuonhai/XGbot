//! Low-level agent loop matching `pi-mono/packages/agent/src/agent-loop.ts`.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use futures_util::future::join_all;
use pi_ai::{
    get_current_tools, get_tool_state_changes, merge_client_identity, normalize_context,
    now_millis, pi_attribution, to_tool_declaration, validate_tool_arguments, AbortSignal,
    AssistantMessage, AssistantMessageEvent, ClientIdentity, ContentBlock, Context, EventStream,
    JsonObject, JsonValue, Message, SimpleStreamOptions, StopReason, StreamOptions, SystemContent,
    SystemMessage, ThinkingLevel as PiThinkingLevel, Tool, ToolResultMessage, ToolStateChanges,
    UserContentBlock,
};
use tokio::sync::mpsc;

use crate::stream_fn::get_default_stream_fn;
use crate::types::{
    AfterToolCallContext, AfterToolCallHook, AgentContext, AgentEvent, AgentLoopConfig,
    AgentMessage, AgentTool, AgentToolCall, AgentToolCallOutcome, AgentToolResult,
    AgentToolUpdateCallback, AgentTurnContext, AgentTurnDecision, BeforeToolCallContext,
    BeforeToolCallHook, BoxFuture, MissingToolErrorFn, PiAgentError, PrepareNextTurnContext,
    PrepareRequestContext, StreamFn, ThinkingLevel, ToolExecutionMode,
};

/// Async event sink consumed by `run_agent_loop` and `run_agent_loop_continue`.
pub type AgentEventSink = Arc<dyn Fn(AgentEvent) -> BoxFuture<'static, ()> + Send + Sync>;

/// Async update sink consumed by `run_tool_call`.
pub type ToolUpdateSink = Arc<dyn Fn(AgentToolResult) -> BoxFuture<'static, ()> + Send + Sync>;

/// Request identity of agent loops: `pi-ai`'s defaults with `client: "pi-agent-core"` and provider attribution to pi.
pub fn default_agent_identity() -> ClientIdentity {
    ClientIdentity {
        user_agent: None,
        attribution: Some(Some(pi_attribution())),
        version: None,
        client: Some("pi-agent-core".to_string()),
    }
}

/// Options for [`run_tool_call`].
#[derive(Clone)]
pub struct RunToolCallOptions {
    pub tools: Vec<Arc<dyn AgentTool>>,
    pub assistant_message: AssistantMessage,
    pub context: AgentContext,
    pub signal: Option<AbortSignal>,
    pub before_tool_call: Option<BeforeToolCallHook>,
    pub after_tool_call: Option<AfterToolCallHook>,
    pub missing_tool_error: Option<MissingToolErrorFn>,
    pub on_update: Option<ToolUpdateSink>,
}

#[derive(Clone, Default)]
struct ToolCallHooks {
    before_tool_call: Option<BeforeToolCallHook>,
    after_tool_call: Option<AfterToolCallHook>,
    missing_tool_error: Option<MissingToolErrorFn>,
}

impl ToolCallHooks {
    fn from_config(config: &AgentLoopConfig) -> Self {
        Self {
            before_tool_call: config.before_tool_call.clone(),
            after_tool_call: config.after_tool_call.clone(),
            missing_tool_error: config.missing_tool_error.clone(),
        }
    }

    fn from_run_options(options: &RunToolCallOptions) -> Self {
        Self {
            before_tool_call: options.before_tool_call.clone(),
            after_tool_call: options.after_tool_call.clone(),
            missing_tool_error: options.missing_tool_error.clone(),
        }
    }
}

fn create_agent_stream() -> EventStream<AgentEvent, Vec<AgentMessage>> {
    EventStream::new(
        |event: &AgentEvent| matches!(event, AgentEvent::AgentEnd { .. }),
        |event: &AgentEvent| match event {
            AgentEvent::AgentEnd { messages } => messages.clone(),
            _ => Vec::new(),
        },
    )
}

/// Start an agent loop with new prompt messages, returning an `EventStream`.
pub fn agent_loop(
    prompts: Vec<AgentMessage>,
    context: AgentContext,
    config: AgentLoopConfig,
    signal: Option<AbortSignal>,
    stream_fn: Option<StreamFn>,
) -> EventStream<AgentEvent, Vec<AgentMessage>> {
    let stream = create_agent_stream();
    let stream_clone = stream.clone();
    let emit_stream = stream.clone();

    tokio::spawn(async move {
        let emit: AgentEventSink = Arc::new(move |event| {
            let emit_stream = emit_stream.clone();
            Box::pin(async move {
                emit_stream.push(event);
            })
        });
        match run_agent_loop(prompts, context, config, emit, signal, stream_fn).await {
            Ok(messages) => stream_clone.end(Some(messages)),
            Err(_) => stream_clone.end(Some(Vec::new())),
        }
    });

    stream
}

/// Continue an agent loop from existing context without adding a new message.
pub fn agent_loop_continue(
    context: AgentContext,
    config: AgentLoopConfig,
    signal: Option<AbortSignal>,
    stream_fn: Option<StreamFn>,
) -> Result<EventStream<AgentEvent, Vec<AgentMessage>>, PiAgentError> {
    if context.messages.is_empty() {
        return Err(PiAgentError::InvalidState(
            "Cannot continue: no messages in context".to_string(),
        ));
    }
    if context
        .messages
        .last()
        .is_some_and(|m| m.role() == "assistant")
    {
        return Err(PiAgentError::InvalidState(
            "Cannot continue from message role: assistant".to_string(),
        ));
    }

    let stream = create_agent_stream();
    let stream_clone = stream.clone();
    let emit_stream = stream.clone();

    tokio::spawn(async move {
        let emit: AgentEventSink = Arc::new(move |event| {
            let emit_stream = emit_stream.clone();
            Box::pin(async move {
                emit_stream.push(event);
            })
        });
        match run_agent_loop_continue(context, config, emit, signal, stream_fn).await {
            Ok(messages) => stream_clone.end(Some(messages)),
            Err(_) => stream_clone.end(Some(Vec::new())),
        }
    });

    Ok(stream)
}

/// Low-level driver for starting an agent loop with an explicit event sink.
pub async fn run_agent_loop(
    prompts: Vec<AgentMessage>,
    context: AgentContext,
    config: AgentLoopConfig,
    emit: AgentEventSink,
    signal: Option<AbortSignal>,
    stream_fn: Option<StreamFn>,
) -> Result<Vec<AgentMessage>, PiAgentError> {
    let initial_messages = declare_tool_changes(&context, &prompts);
    let mut new_messages = initial_messages.clone();
    let mut current_context = AgentContext {
        messages: [context.messages, initial_messages.clone()].concat(),
        tools: context.tools,
    };

    emit(AgentEvent::AgentStart).await;
    emit(AgentEvent::TurnStart).await;
    for message in initial_messages {
        emit(AgentEvent::MessageStart {
            message: message.clone(),
        })
        .await;
        emit(AgentEvent::MessageEnd { message }).await;
    }

    let resolved_stream_fn = match stream_fn {
        Some(f) => f,
        None => get_default_stream_fn()?,
    };
    run_loop(
        &mut current_context,
        &mut new_messages,
        config,
        signal,
        emit,
        resolved_stream_fn,
    )
    .await?;
    Ok(new_messages)
}

/// Low-level driver for continuing an agent loop from existing context with an explicit event sink.
pub async fn run_agent_loop_continue(
    context: AgentContext,
    config: AgentLoopConfig,
    emit: AgentEventSink,
    signal: Option<AbortSignal>,
    stream_fn: Option<StreamFn>,
) -> Result<Vec<AgentMessage>, PiAgentError> {
    if context.messages.is_empty() {
        return Err(PiAgentError::InvalidState(
            "Cannot continue: no messages in context".to_string(),
        ));
    }
    if context
        .messages
        .last()
        .is_some_and(|m| m.role() == "assistant")
    {
        return Err(PiAgentError::InvalidState(
            "Cannot continue from message role: assistant".to_string(),
        ));
    }

    let mut new_messages = Vec::new();
    let mut current_context = context;

    emit(AgentEvent::AgentStart).await;
    emit(AgentEvent::TurnStart).await;

    let resolved_stream_fn = match stream_fn {
        Some(f) => f,
        None => get_default_stream_fn()?,
    };
    run_loop(
        &mut current_context,
        &mut new_messages,
        config,
        signal,
        emit,
        resolved_stream_fn,
    )
    .await?;
    Ok(new_messages)
}

fn apply_thinking_level_update(
    current_reasoning: Option<PiThinkingLevel>,
    update: Option<ThinkingLevel>,
) -> Option<PiThinkingLevel> {
    match update {
        None => current_reasoning,
        Some(ThinkingLevel::Off) => None,
        Some(other) => PiThinkingLevel::try_from(other).ok(),
    }
}

async fn run_loop(
    current_context: &mut AgentContext,
    new_messages: &mut Vec<AgentMessage>,
    mut config: AgentLoopConfig,
    signal: Option<AbortSignal>,
    emit: AgentEventSink,
    stream_function: StreamFn,
) -> Result<(), PiAgentError> {
    let mut last_completed_turn: Option<PrepareNextTurnContext> = None;
    let mut explicit_continuation = false;
    let mut pending_messages = match &config.get_steering_messages {
        Some(f) => f().await,
        None => Vec::new(),
    };

    'run: loop {
        let mut has_more_tool_calls = true;

        while has_more_tool_calls || !pending_messages.is_empty() {
            if let Some(recorder) = &config.step_recorder {
                let saved = config.recovery.as_ref();
                if saved.is_none_or(|r| r.answer.is_none())
                    && !recorder.pre_step(saved.is_some())?
                {
                    break 'run;
                }
            }
            let mut prepared_messages: Vec<AgentMessage> = Vec::new();
            if let Some(prev_turn) = last_completed_turn.take() {
                if let Some(prepare_next) = &config.prepare_next_turn {
                    if let Some(snapshot) = prepare_next(prev_turn).await {
                        if let Some(ctx) = snapshot.context {
                            *current_context = ctx;
                        }
                        if let Some(msgs) = snapshot.messages {
                            prepared_messages = msgs;
                        }
                        if let Some(model) = snapshot.model {
                            config.model = model;
                        }
                        config.reasoning =
                            apply_thinking_level_update(config.reasoning, snapshot.thinking_level);
                    }
                }
                if pending_messages.is_empty() {
                    if let Some(poll_steering) = &config.get_steering_messages {
                        pending_messages = poll_steering().await;
                    }
                }
                emit(AgentEvent::TurnStart).await;
            }

            let combined: Vec<AgentMessage> = prepared_messages
                .into_iter()
                .chain(pending_messages.drain(..))
                .collect();
            for message in declare_tool_changes(current_context, &combined) {
                emit(AgentEvent::MessageStart {
                    message: message.clone(),
                })
                .await;
                emit(AgentEvent::MessageEnd {
                    message: message.clone(),
                })
                .await;
                current_context.messages.push(message.clone());
                new_messages.push(message);
            }

            let mut recovery = config.recovery.take();
            if let Some(prepare_req) = config
                .prepare_request
                .as_ref()
                .filter(|_| recovery.is_none())
            {
                let req_ctx = PrepareRequestContext {
                    context: current_context.clone(),
                    model: config.model.clone(),
                    thinking_level: config
                        .reasoning
                        .map(Into::into)
                        .unwrap_or(ThinkingLevel::Off),
                };
                if let Some(update) = prepare_req(req_ctx, signal.clone()).await {
                    if let Some(ctx) = update.context {
                        *current_context = ctx;
                    }
                    if let Some(model) = update.model {
                        config.model = model;
                    }
                    config.reasoning =
                        apply_thinking_level_update(config.reasoning, update.thinking_level);
                }
            }

            let frozen = recovery.as_mut().map(|saved| {
                config.reasoning = PiThinkingLevel::try_from(saved.thinking).ok();
                std::mem::take(&mut saved.input)
            });
            let message = if let Some(saved) = recovery.as_ref().and_then(|s| s.answer.as_ref()) {
                let message = AgentMessage::from(saved.clone());
                emit(AgentEvent::MessageStart {
                    message: message.clone(),
                })
                .await;
                current_context.messages.push(message.clone());
                emit(AgentEvent::MessageEnd { message }).await;
                saved.clone()
            } else {
                let Some(answer) = stream_assistant_response(
                    current_context,
                    frozen,
                    &config,
                    signal.clone(),
                    Arc::clone(&emit),
                    Arc::clone(&stream_function),
                )
                .await?
                else {
                    break 'run;
                };
                answer
            };
            new_messages.push(AgentMessage::from(message.clone()));

            if matches!(message.stop_reason, StopReason::Error | StopReason::Aborted) {
                let completed = AgentTurnContext {
                    message: message.clone(),
                    tool_results: Vec::new(),
                    context: current_context.clone(),
                    new_messages: new_messages.clone(),
                };
                if let Some(finish_turn) = &config.finish_turn {
                    let _ = finish_turn(completed, signal.clone()).await;
                }
                emit(AgentEvent::TurnEnd {
                    message: AgentMessage::from(message),
                    tool_results: Vec::new(),
                })
                .await;
                emit(AgentEvent::AgentEnd {
                    messages: new_messages.clone(),
                })
                .await;
                return Ok(());
            }

            let tool_calls: Vec<AgentToolCall> = message
                .content
                .iter()
                .filter_map(|c| match c {
                    ContentBlock::ToolCall(tc) => Some(tc.clone()),
                    _ => None,
                })
                .collect();

            let mut tool_results: Vec<ToolResultMessage> = Vec::new();
            has_more_tool_calls = false;
            if !tool_calls.is_empty() {
                let batch = execute_tool_calls(
                    current_context,
                    &message,
                    &tool_calls,
                    &config,
                    recovery.as_ref(),
                    signal.clone(),
                    &emit,
                )
                .await;
                has_more_tool_calls = !batch.terminate;
                for result in batch.messages {
                    current_context
                        .messages
                        .push(AgentMessage::from(result.clone()));
                    new_messages.push(AgentMessage::from(result.clone()));
                    tool_results.push(result);
                }
            }

            let completed = AgentTurnContext {
                message: message.clone(),
                tool_results: tool_results.clone(),
                context: current_context.clone(),
                new_messages: new_messages.clone(),
            };
            let decision = match &config.finish_turn {
                Some(f) => f(completed.clone(), signal.clone()).await,
                None => None,
            };
            last_completed_turn = Some(completed);
            let truncated = message.stop_reason == StopReason::Length;

            emit(AgentEvent::TurnEnd {
                message: AgentMessage::from(message),
                tool_results,
            })
            .await;

            // Managed turns settle a truncated answer before accepting a new request.
            // Standalone Pi loops retain their automatic retry for skipped tool calls.
            let continuation = recovery.and_then(|saved| saved.continuation);
            let output_limit =
                truncated && config.step_recorder.is_some() && continuation.is_none();
            if output_limit
                || decision == Some(AgentTurnDecision::End)
                || config
                    .step_recorder
                    .as_ref()
                    .is_some_and(|r| r.must_pause())
            {
                emit(AgentEvent::AgentEnd {
                    messages: new_messages.clone(),
                })
                .await;
                return Ok(());
            }

            explicit_continuation = decision == Some(AgentTurnDecision::Continue);
            pending_messages = match &config.get_steering_messages {
                Some(f) => f().await,
                None => Vec::new(),
            };
            pending_messages.extend(continuation);
            if has_more_tool_calls || !pending_messages.is_empty() {
                explicit_continuation = false;
            }
        }

        let follow_up_messages = match &config.get_follow_up_messages {
            Some(f) => f().await,
            None => Vec::new(),
        };
        if !follow_up_messages.is_empty() {
            explicit_continuation = false;
            pending_messages = follow_up_messages;
            continue;
        }

        if explicit_continuation {
            explicit_continuation = false;
            continue;
        }

        break;
    }

    emit(AgentEvent::AgentEnd {
        messages: new_messages.clone(),
    })
    .await;
    Ok(())
}

fn with_tool_changes(message: &SystemMessage, changes: ToolStateChanges) -> SystemMessage {
    SystemMessage {
        content: message.content.clone(),
        sections: message.sections.clone(),
        tools_added: if changes.tools_added.is_empty() {
            None
        } else {
            Some(changes.tools_added)
        },
        tools_removed: if changes.tools_removed.is_empty() {
            None
        } else {
            Some(changes.tools_removed)
        },
        timestamp: message.timestamp,
    }
}

fn declare_tool_changes(
    context: &AgentContext,
    pending_messages: &[AgentMessage],
) -> Vec<AgentMessage> {
    let system_index = pending_messages
        .iter()
        .rposition(|m| m.as_system().is_some());

    let pending_sys = system_index.and_then(|idx| pending_messages[idx].as_system());
    let baseline: Vec<AgentMessage> = if let (Some(idx), Some(sys)) = (system_index, pending_sys) {
        let cleared = with_tool_changes(
            sys,
            ToolStateChanges {
                tools_added: Vec::new(),
                tools_removed: Vec::new(),
            },
        );
        pending_messages
            .iter()
            .enumerate()
            .map(|(i, m)| {
                if i == idx {
                    AgentMessage::from(cleared.clone())
                } else {
                    m.clone()
                }
            })
            .collect()
    } else {
        pending_messages.to_vec()
    };

    let all_llm: Vec<Message> = context
        .messages
        .iter()
        .chain(baseline.iter())
        .filter_map(|m| m.as_llm().cloned())
        .collect();
    let declared = get_current_tools(&all_llm);
    let executable: Vec<Tool> = context
        .tools
        .iter()
        .map(|t| to_tool_declaration(&t.to_tool()))
        .collect();
    let changes = get_tool_state_changes(&declared, &executable);
    let unchanged = changes.tools_added.is_empty() && changes.tools_removed.is_empty();

    if let (Some(idx), Some(sys)) = (system_index, pending_sys) {
        let pending_empty_deltas = sys.tools_added.as_ref().is_none_or(Vec::is_empty)
            && sys.tools_removed.as_ref().is_none_or(Vec::is_empty);
        if unchanged && pending_empty_deltas {
            return pending_messages.to_vec();
        }
        let updated = with_tool_changes(sys, changes);
        return baseline
            .into_iter()
            .enumerate()
            .map(|(i, m)| {
                if i == idx {
                    AgentMessage::from(updated.clone())
                } else {
                    m
                }
            })
            .collect();
    }

    if unchanged {
        return pending_messages.to_vec();
    }

    let update = with_tool_changes(
        &SystemMessage {
            content: SystemContent::Text(String::new()),
            sections: None,
            tools_added: None,
            tools_removed: None,
            timestamp: now_millis(),
        },
        changes,
    );
    let insert_index = pending_messages
        .iter()
        .position(|m| m.role() != "system")
        .unwrap_or(pending_messages.len());
    let mut out = Vec::with_capacity(pending_messages.len() + 1);
    out.extend_from_slice(&pending_messages[..insert_index]);
    out.push(AgentMessage::from(update));
    out.extend_from_slice(&pending_messages[insert_index..]);
    out
}

async fn stream_assistant_response(
    context: &mut AgentContext,
    frozen: Option<pi_ai::TranscriptContext>,
    config: &AgentLoopConfig,
    signal: Option<AbortSignal>,
    emit: AgentEventSink,
    stream_function: StreamFn,
) -> Result<Option<AssistantMessage>, PiAgentError> {
    let requested_thinking = config
        .reasoning
        .map(Into::into)
        .unwrap_or(ThinkingLevel::Off);
    let mut llm_context = if let Some(saved) = frozen {
        saved
    } else {
        let mut messages = context.messages.clone();
        if let Some(transform) = &config.transform_context {
            messages = transform(messages, signal.clone()).await;
        }
        let mut input = normalize_context(&Context {
            system_prompt: None,
            messages: (config.convert_to_llm)(messages).await,
            tools: None,
        });
        if let Some(recorder) = &config.step_recorder {
            recorder.request(context, &mut input, requested_thinking)?;
        }
        input
    };

    let resolved_api_key = match &config.get_api_key {
        Some(f) => f(config.model.provider.clone())
            .await
            .or_else(|| config.api_key.clone()),
        None => config.api_key.clone(),
    };

    let default_id = default_agent_identity();
    let merged_identity = merge_client_identity(Some(&default_id), config.identity.as_ref());

    let stream_options = SimpleStreamOptions {
        base: StreamOptions {
            signal,
            api_key: resolved_api_key,
            env: config.env.clone(),
            on_payload: config.on_payload.clone(),
            on_response: config.on_response.clone(),
            on_provider_stream_event: config.on_provider_stream_event.clone(),
            headers: config.headers.clone(),
            identity: merged_identity,
            timeout_ms: config.timeout_ms,
            max_retries: config.max_retries,
            max_retry_delay_ms: config.max_retry_delay_ms,
            temperature: config.temperature,
            sampling_params: config.sampling_params.clone(),
            max_tokens: config.max_tokens,
            transport: config.transport,
            cache_retention: config.cache_retention,
            session_id: config.session_id.clone(),
            disable_continuation: config.disable_continuation,
            metadata: config.metadata.clone(),
        },
        tool_choice: config.tool_choice,
        reasoning: config.reasoning,
        deferred: config.deferred.clone(),
        thinking_budgets: config.thinking_budgets.clone(),
    };

    loop {
        if let Some(recorder) = &config.step_recorder {
            if !recorder.dispatch_model()? {
                return Ok(None);
            }
        }
        let response = stream_function(
            config.model.clone(),
            llm_context,
            Some(stream_options.clone()),
        )
        .await?;
        let mut final_msg = read_attempt(&response, &emit).await;
        final_msg.thinking_level = Some(requested_thinking);
        if let Some(recorder) = &config.step_recorder {
            if pi_ai::is_empty_stop_response(&final_msg) {
                final_msg.stop_reason = StopReason::Error;
                final_msg.error_message = Some("Provider returned an empty response".into());
            }
            recorder.answer(&final_msg)?;
            if final_msg.stop_reason == StopReason::Error {
                let signal = stream_options.base.signal.clone();
                if let Some(input) = recorder.retry_model(&final_msg, signal.clone()).await? {
                    if !recorder.pre_step(true)? {
                        return Ok(None);
                    }
                    llm_context = input;
                    continue;
                }
                if signal.as_ref().is_some_and(AbortSignal::is_aborted) {
                    final_msg.stop_reason = StopReason::Aborted;
                }
            }
        }

        // Only the terminal attempt belongs to the conversation. Streaming
        // snapshots are already delivered to listeners through MessageUpdate.
        context.messages.push(AgentMessage::from(final_msg.clone()));
        emit(AgentEvent::MessageEnd {
            message: AgentMessage::from(final_msg.clone()),
        })
        .await;
        return Ok(Some(final_msg));
    }
}

async fn read_attempt(
    response: &pi_ai::AssistantMessageEventStream,
    emit: &AgentEventSink,
) -> AssistantMessage {
    let mut started = false;
    while let Some(event) = response.next_event().await {
        match &event {
            AssistantMessageEvent::Start { partial } => {
                started = true;
                emit(AgentEvent::MessageStart {
                    message: AgentMessage::from(partial.clone()),
                })
                .await;
            }
            AssistantMessageEvent::TextStart { partial, .. }
            | AssistantMessageEvent::TextDelta { partial, .. }
            | AssistantMessageEvent::TextEnd { partial, .. }
            | AssistantMessageEvent::ThinkingStart { partial, .. }
            | AssistantMessageEvent::ThinkingDelta { partial, .. }
            | AssistantMessageEvent::ThinkingEnd { partial, .. }
            | AssistantMessageEvent::ToolcallStart { partial, .. }
            | AssistantMessageEvent::ToolcallDelta { partial, .. }
            | AssistantMessageEvent::ToolcallEnd { partial, .. } => {
                if started {
                    emit(AgentEvent::MessageUpdate {
                        message: AgentMessage::from(partial.clone()),
                        assistant_message_event: event,
                    })
                    .await;
                }
            }
            AssistantMessageEvent::Done { .. } | AssistantMessageEvent::Error { .. } => break,
        }
    }
    let answer = response.result().await;
    if !started {
        emit(AgentEvent::MessageStart {
            message: AgentMessage::from(answer.clone()),
        })
        .await;
    }
    answer
}

struct ExecutedToolCallBatch {
    messages: Vec<ToolResultMessage>,
    terminate: bool,
}

// Plan from the original call sequence, including saved results. A replayed
// exclusive call must still separate the read groups on either side of it.
const MAX_PARALLEL_TOOL_CALLS: usize = 4;

enum ToolSlot {
    Settled(Box<ToolResultMessage>, bool),
    Run(Box<PreparedToolCall>),
}

async fn execute_tool_calls(
    context: &AgentContext,
    answer: &AssistantMessage,
    calls: &[AgentToolCall],
    config: &AgentLoopConfig,
    recovery: Option<&crate::StepRecovery>,
    signal: Option<AbortSignal>,
    emit: &AgentEventSink,
) -> ExecutedToolCallBatch {
    let hooks = ToolCallHooks::from_config(config);
    let parallel = |call: &AgentToolCall| {
        config.tool_execution != Some(ToolExecutionMode::Sequential)
            && context
                .tools
                .iter()
                .find(|tool| tool.name() == call.name)
                .and_then(|tool| tool.execution_mode())
                == Some(ToolExecutionMode::Parallel)
    };
    let mut messages = Vec::with_capacity(calls.len());
    let mut terminate = !calls.is_empty();
    let mut remaining = calls;
    while !remaining.is_empty() {
        // Only prepare the current window. An approval, an unknown effect or a
        // journal fault cannot be overtaken by a later exclusive operation.
        let width = remaining
            .iter()
            .take(MAX_PARALLEL_TOOL_CALLS)
            .take_while(|tc| parallel(tc))
            .count()
            .max(1);
        // Receipts and skipped truncated calls never need a dispatch permit.
        let saved = |c: &AgentToolCall| recovery.is_some_and(|r| r.results.contains_key(&c.id));
        let width =
            if answer.stop_reason == StopReason::Length || remaining[..width].iter().all(saved) {
                width
            } else {
                let allowance = config
                    .step_recorder
                    .as_ref()
                    .map_or(width, |r| r.tool_window());
                remaining[..width]
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| !saved(c))
                    .nth(allowance.min(width))
                    .map_or(width, |(index, _)| index)
            };
        // A group may start with settled receipts even when no new call fits.
        if width == 0 {
            break;
        }
        let (group, rest) = remaining.split_at(width);
        remaining = rest;
        let mut slots = Vec::with_capacity(width);
        for call in group {
            if let Some((receipt, stop)) = recovery.and_then(|s| s.results.get(&call.id)) {
                slots.push(ToolSlot::Settled(Box::new(receipt.clone()), *stop));
                continue;
            }
            let truncated = answer.stop_reason == StopReason::Length;
            let skip = config.step_recorder.as_ref().and_then(|r| r.skip_tool());
            if truncated || skip.is_none() {
                emit(AgentEvent::ToolExecutionStart {
                    tool_call_id: call.id.clone(),
                    tool_name: call.name.clone(),
                    args: JsonValue::Object(call.arguments.clone()),
                })
                .await;
            }
            let preparation = if truncated {
                ToolPreparation::Immediate {
                    result: create_error_tool_result(format!(
                        "Tool call \"{}\" was not executed: the response hit the output token limit, so its arguments may be truncated. Re-issue the tool call with complete arguments.",
                        call.name
                    )).with_details(serde_json::json!({"skipped": "output_limit"})),
                    is_error: true,
                }
            } else if let Some(result) = skip {
                ToolPreparation::Immediate {
                    result,
                    is_error: true,
                }
            } else {
                prepare_tool_call(
                    context,
                    answer,
                    call,
                    &hooks,
                    signal.clone(),
                    &context.tools,
                )
                .await
            };
            match preparation {
                ToolPreparation::Immediate { result, is_error } => {
                    let outcome = AgentToolCallOutcome {
                        tool_call: call.clone(),
                        result,
                        is_error,
                        duration_ms: None,
                    };
                    emit_tool_execution_end(&outcome, emit).await;
                    slots.push(ToolSlot::Settled(
                        Box::new(create_tool_result_message(&outcome)),
                        outcome.result.terminate == Some(true),
                    ));
                }
                ToolPreparation::Prepared(tool) => slots.push(ToolSlot::Run(Box::new(tool))),
            }
        }

        let pending = slots.into_iter().map(|slot| async {
            let prepared = match slot {
                ToolSlot::Settled(message, stop) => return Some((*message, stop)),
                ToolSlot::Run(tool) => tool,
            };
            let outcome = if signal.as_ref().is_some_and(AbortSignal::is_aborted) {
                AgentToolCallOutcome {
                    tool_call: prepared.tool_call.clone(),
                    result: create_error_tool_result("Operation aborted".into()),
                    is_error: true,
                    duration_ms: None,
                }
            } else {
                let executed = execute_prepared_tool_call(
                    &prepared,
                    signal.clone(),
                    Some(emit_tool_execution_update(
                        prepared.tool_call.clone(),
                        Arc::clone(emit),
                    )),
                )
                .await;
                if let Some(recorder) = config
                    .step_recorder
                    .as_ref()
                    .filter(|r| r.tool_deferred(&prepared.tool_call.id))
                {
                    // A pause parks the call. An interruption settles it without
                    // invoking post-execution hooks for an effect that never ran.
                    AgentToolCallOutcome {
                        tool_call: prepared.tool_call.clone(),
                        result: recorder.skip_tool()?,
                        is_error: true,
                        duration_ms: None,
                    }
                } else {
                    finalize_executed_tool_call(
                        context,
                        answer,
                        &prepared,
                        executed,
                        &hooks,
                        signal.clone(),
                    )
                    .await
                }
            };
            emit_tool_execution_end(&outcome, emit).await;
            Some((
                create_tool_result_message(&outcome),
                outcome.result.terminate == Some(true),
            ))
        });

        // Completion events and durable receipts are immediate. The model sees
        // messages in declaration order, including any replayed receipts.
        for (message, stop) in join_all(pending).await.into_iter().flatten() {
            emit_tool_result_message(&message, emit).await;
            messages.push(message);
            terminate &= stop;
        }
        if config
            .step_recorder
            .as_ref()
            .is_some_and(|r| r.must_pause())
        {
            break;
        }
    }
    ExecutedToolCallBatch {
        messages,
        terminate,
    }
}

struct PreparedToolCall {
    tool_call: AgentToolCall,
    tool: Arc<dyn AgentTool>,
    args: JsonValue,
}

enum ToolPreparation {
    Prepared(PreparedToolCall),
    Immediate {
        result: AgentToolResult,
        is_error: bool,
    },
}

struct ExecutedToolCallOutcome {
    result: AgentToolResult,
    is_error: bool,
    duration_ms: u64,
}

fn prepare_tool_call_arguments(
    tool: &dyn AgentTool,
    tool_call: &AgentToolCall,
) -> Result<AgentToolCall, String> {
    let raw = JsonValue::Object(tool_call.arguments.clone());
    let prepared = tool.prepare_arguments(raw)?;
    match prepared {
        JsonValue::Object(map) => {
            let mut copy = tool_call.clone();
            copy.arguments = map;
            Ok(copy)
        }
        other => Err(format!(
            "Prepared tool arguments must be a JSON object, got {other}"
        )),
    }
}

async fn prepare_tool_call(
    current_context: &AgentContext,
    assistant_message: &AssistantMessage,
    tool_call: &AgentToolCall,
    hooks: &ToolCallHooks,
    signal: Option<AbortSignal>,
    tools: &[Arc<dyn AgentTool>],
) -> ToolPreparation {
    if signal.as_ref().is_some_and(AbortSignal::is_aborted) {
        return ToolPreparation::Immediate {
            result: create_error_tool_result("Operation aborted".to_string()),
            is_error: true,
        };
    }

    let Some(tool) = tools.iter().find(|t| t.name() == tool_call.name).cloned() else {
        let msg = hooks
            .missing_tool_error
            .as_ref()
            .and_then(|f| f(tool_call))
            .unwrap_or_else(|| format!("Tool {} not found", tool_call.name));
        return ToolPreparation::Immediate {
            result: create_error_tool_result(msg),
            is_error: true,
        };
    };

    let prepared_tc = match prepare_tool_call_arguments(tool.as_ref(), tool_call) {
        Ok(tc) => tc,
        Err(err) => {
            return ToolPreparation::Immediate {
                result: create_error_tool_result(err),
                is_error: true,
            };
        }
    };

    let mut validated_args = match validate_tool_arguments(&tool.to_tool(), &prepared_tc) {
        Ok(args) => args,
        Err(err) => {
            return ToolPreparation::Immediate {
                result: create_error_tool_result(err.to_string()),
                is_error: true,
            };
        }
    };

    if let Some(before_hook) = &hooks.before_tool_call {
        let before_res = before_hook(
            BeforeToolCallContext {
                assistant_message: assistant_message.clone(),
                tool_call: tool_call.clone(),
                args: validated_args.clone(),
                context: current_context.clone(),
            },
            signal.clone(),
        )
        .await;

        if signal.as_ref().is_some_and(AbortSignal::is_aborted) {
            return ToolPreparation::Immediate {
                result: create_error_tool_result("Operation aborted".to_string()),
                is_error: true,
            };
        }

        match before_res {
            Err(err) => {
                return ToolPreparation::Immediate {
                    result: create_error_tool_result(err),
                    is_error: true,
                };
            }
            Ok(Some(res)) => {
                if res.block {
                    let mut result = create_error_tool_result(
                        res.reason
                            .unwrap_or_else(|| "Tool execution was blocked".to_string()),
                    );
                    if res.terminate == Some(true) {
                        result.terminate = Some(true);
                    }
                    return ToolPreparation::Immediate {
                        result,
                        is_error: true,
                    };
                }
                if let Some(modified_args) = res.args {
                    validated_args = modified_args;
                }
            }
            Ok(None) => {}
        }
    }

    ToolPreparation::Prepared(PreparedToolCall {
        tool_call: tool_call.clone(),
        tool,
        args: validated_args,
    })
}

fn emit_tool_execution_update(tool_call: AgentToolCall, emit: AgentEventSink) -> ToolUpdateSink {
    Arc::new(move |partial_result| {
        let tool_call = tool_call.clone();
        let emit = Arc::clone(&emit);
        Box::pin(async move {
            emit(AgentEvent::ToolExecutionUpdate {
                tool_call_id: tool_call.id,
                tool_name: tool_call.name,
                args: JsonValue::Object(tool_call.arguments),
                partial_result,
            })
            .await;
        })
    })
}

/// Run a single tool call through preparation, validation, `before_tool_call`, `execute`, and `after_tool_call`.
pub async fn run_tool_call(
    tool_call: AgentToolCall,
    options: RunToolCallOptions,
) -> AgentToolCallOutcome {
    let hooks = ToolCallHooks::from_run_options(&options);
    let preparation = prepare_tool_call(
        &options.context,
        &options.assistant_message,
        &tool_call,
        &hooks,
        options.signal.clone(),
        &options.tools,
    )
    .await;

    match preparation {
        ToolPreparation::Immediate { result, is_error } => AgentToolCallOutcome {
            tool_call,
            result,
            is_error,
            duration_ms: None,
        },
        ToolPreparation::Prepared(prepared) => {
            let executed =
                execute_prepared_tool_call(&prepared, options.signal.clone(), options.on_update)
                    .await;
            finalize_executed_tool_call(
                &options.context,
                &options.assistant_message,
                &prepared,
                executed,
                &hooks,
                options.signal,
            )
            .await
        }
    }
}

type UpdateChannelHolder = Arc<Mutex<Option<mpsc::UnboundedSender<AgentToolResult>>>>;

async fn execute_prepared_tool_call(
    prepared: &PreparedToolCall,
    signal: Option<AbortSignal>,
    on_update_sink: Option<ToolUpdateSink>,
) -> ExecutedToolCallOutcome {
    let (tx_holder, drainer_handle, update_cb): (
        UpdateChannelHolder,
        Option<tokio::task::JoinHandle<()>>,
        Option<AgentToolUpdateCallback>,
    ) = if let Some(sink) = on_update_sink {
        let (tx, mut rx) = mpsc::unbounded_channel::<AgentToolResult>();
        let holder = Arc::new(Mutex::new(Some(tx)));
        let holder_cb = Arc::clone(&holder);
        let cb: AgentToolUpdateCallback = Arc::new(move |partial| {
            let guard = holder_cb.lock().expect("update sender lock");
            if let Some(sender) = guard.as_ref() {
                let _ = sender.send(partial);
            }
        });
        let handle = tokio::spawn(async move {
            while let Some(partial) = rx.recv().await {
                sink(partial).await;
            }
        });
        (holder, Some(handle), Some(cb))
    } else {
        (Arc::new(Mutex::new(None)), None, None)
    };

    let started_at = Instant::now();
    let exec_result = prepared
        .tool
        .execute(
            prepared.tool_call.id.clone(),
            prepared.args.clone(),
            signal,
            update_cb,
        )
        .await;
    let duration_ms = started_at.elapsed().as_millis() as u64;

    // Close the update channel so any calls to `on_update` after settle are silently ignored.
    {
        let mut guard = tx_holder.lock().expect("update sender lock");
        let _ = guard.take();
    }
    if let Some(handle) = drainer_handle {
        let _ = handle.await;
    }

    match exec_result {
        Ok(result) => {
            let is_error = result.is_error == Some(true);
            ExecutedToolCallOutcome {
                result,
                is_error,
                duration_ms,
            }
        }
        Err(err) => ExecutedToolCallOutcome {
            result: create_error_tool_result(err),
            is_error: true,
            duration_ms,
        },
    }
}

async fn finalize_executed_tool_call(
    current_context: &AgentContext,
    assistant_message: &AssistantMessage,
    prepared: &PreparedToolCall,
    executed: ExecutedToolCallOutcome,
    hooks: &ToolCallHooks,
    signal: Option<AbortSignal>,
) -> AgentToolCallOutcome {
    let mut result = executed.result;
    let mut is_error = executed.is_error;

    if let Some(after_hook) = &hooks.after_tool_call {
        let after_res = after_hook(
            AfterToolCallContext {
                assistant_message: assistant_message.clone(),
                tool_call: prepared.tool_call.clone(),
                args: prepared.args.clone(),
                result: result.clone(),
                is_error,
                context: current_context.clone(),
            },
            signal,
        )
        .await;

        match after_res {
            Ok(Some(override_res)) => {
                // If `content` is replaced without `structured_content`, drop `structured_content`.
                let structured_content = override_res.structured_content.or_else(|| {
                    if override_res.content.is_some() {
                        None
                    } else {
                        result.structured_content.clone()
                    }
                });
                if let Some(content) = override_res.content {
                    result.content = content;
                }
                if let Some(details) = override_res.details {
                    result.details = details;
                }
                if let Some(usage) = override_res.usage {
                    result.usage = Some(usage);
                }
                if let Some(terminate) = override_res.terminate {
                    result.terminate = Some(terminate);
                }
                result.structured_content = structured_content;
                if let Some(err_flag) = override_res.is_error {
                    is_error = err_flag;
                }
            }
            Ok(None) => {}
            Err(err) => {
                result = create_error_tool_result(err);
                is_error = true;
            }
        }
    }

    AgentToolCallOutcome {
        tool_call: prepared.tool_call.clone(),
        result,
        is_error,
        duration_ms: Some(executed.duration_ms),
    }
}

fn create_error_tool_result(message: String) -> AgentToolResult {
    AgentToolResult {
        content: vec![UserContentBlock::text(message)],
        details: JsonValue::Object(JsonObject::new()),
        structured_content: None,
        usage: None,
        is_error: None,
        terminate: None,
    }
}

async fn emit_tool_execution_end(finalized: &AgentToolCallOutcome, emit: &AgentEventSink) {
    emit(AgentEvent::ToolExecutionEnd {
        tool_call_id: finalized.tool_call.id.clone(),
        tool_name: finalized.tool_call.name.clone(),
        result: finalized.result.clone(),
        is_error: finalized.is_error,
        duration_ms: finalized.duration_ms,
    })
    .await;
}

fn create_tool_result_message(finalized: &AgentToolCallOutcome) -> ToolResultMessage {
    ToolResultMessage {
        tool_call_id: finalized.tool_call.id.clone(),
        tool_name: finalized.tool_call.name.clone(),
        content: finalized.result.content.clone(),
        details: Some(finalized.result.details.clone()),
        usage: finalized.result.usage.clone(),
        is_error: finalized.is_error,
        timestamp: now_millis(),
        duration_ms: finalized.duration_ms,
    }
}

async fn emit_tool_result_message(tool_result_message: &ToolResultMessage, emit: &AgentEventSink) {
    emit(AgentEvent::MessageStart {
        message: AgentMessage::from(tool_result_message.clone()),
    })
    .await;
    emit(AgentEvent::MessageEnd {
        message: AgentMessage::from(tool_result_message.clone()),
    })
    .await;
}
