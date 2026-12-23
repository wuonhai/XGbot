//! Stateful `Agent` wrapper matching `pi-mono/packages/agent/src/agent.ts`.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use pi_ai::{
    create_initial_system_message, get_current_system_message, get_current_system_prompt,
    now_millis, to_tool_declaration, AbortController, AbortSignal, AssistantMessage,
    ClientIdentity, ContentBlock, ImageContent, Message, Model, ModelCost,
    OnPayloadCallback, OnProviderStreamEventCallback, OnResponseCallback, StopReason,
    SystemContent, SystemMessage, ThinkingBudgets, ThinkingLevel as PiThinkingLevel, Transport,
    Usage, UserContent, UserContentBlock, UserMessage,
};
use tokio::sync::watch;

use crate::agent_loop::{run_agent_loop, run_agent_loop_continue, AgentEventSink};
use crate::stream_fn::get_default_stream_fn;
use crate::types::{
    AfterToolCallHook, AgentContext, AgentEvent, AgentInitialState, AgentLoopConfig, AgentMessage,
    AgentOptions, AgentState, AgentTool, BeforeToolCallHook, BoxFuture, ConvertToLlmFn,
    FinishTurnHook, GetApiKeyFn, LegacyPrepareNextTurnHook, MissingToolErrorFn, PiAgentError,
    PrepareNextTurnHook, PrepareNextTurnWithContextHook, PrepareRequestHook, QueueMode, StreamFn,
    ThinkingLevel, ToolExecutionMode, TransformContextFn,
};

/// Async event listener registered via [`Agent::subscribe`].
pub type AgentEventListener =
    Arc<dyn Fn(AgentEvent, AbortSignal) -> BoxFuture<'static, ()> + Send + Sync>;

/// Handle returned by [`Agent::subscribe`] to remove a registered listener.
pub struct UnsubscribeHandle(Option<Box<dyn FnOnce() + Send + Sync>>);

impl UnsubscribeHandle {
    pub fn new(f: impl FnOnce() + Send + Sync + 'static) -> Self {
        Self(Some(Box::new(f)))
    }

    pub fn unsubscribe(mut self) {
        if let Some(f) = self.0.take() {
            f();
        }
    }
}

/// Backwards-compatible alias for [`UnsubscribeHandle`].
pub type UnsubscribeFn = UnsubscribeHandle;

/// Input accepted by [`Agent::prompt`].
#[derive(Debug, Clone)]
pub enum PromptInput {
    Text {
        text: String,
        images: Option<Vec<ImageContent>>,
    },
    Message(Box<AgentMessage>),
    Messages(Vec<AgentMessage>),
}

impl From<&str> for PromptInput {
    fn from(s: &str) -> Self {
        PromptInput::Text {
            text: s.to_string(),
            images: None,
        }
    }
}

impl From<String> for PromptInput {
    fn from(text: String) -> Self {
        PromptInput::Text { text, images: None }
    }
}

impl From<AgentMessage> for PromptInput {
    fn from(message: AgentMessage) -> Self {
        PromptInput::Message(Box::new(message))
    }
}

impl From<Vec<AgentMessage>> for PromptInput {
    fn from(messages: Vec<AgentMessage>) -> Self {
        PromptInput::Messages(messages)
    }
}

/// Default placeholder model used when `AgentOptions::initial_state.model` is omitted.
pub fn default_model() -> Model {
    Model {
        id: "unknown".to_string(),
        name: "unknown".to_string(),
        api: "unknown".to_string(),
        provider: "unknown".to_string(),
        base_url: String::new(),
        reasoning: false,
        input: Vec::new(),
        cost: ModelCost::default(),
        context_window: 0,
        max_tokens: 0,
        ..Model::default()
    }
}

/// Default `convert_to_llm` filter keeping standard LLM messages and dropping custom roles.
pub fn default_convert_to_llm(messages: &[AgentMessage]) -> Vec<Message> {
    messages.iter().filter_map(|m| m.as_llm().cloned()).collect()
}

struct PendingMessageQueue {
    messages: Vec<AgentMessage>,
    mode: QueueMode,
}

impl PendingMessageQueue {
    fn new(mode: QueueMode) -> Self {
        Self {
            messages: Vec::new(),
            mode,
        }
    }

    fn enqueue(&mut self, message: AgentMessage) {
        self.messages.push(message);
    }

    fn has_items(&self) -> bool {
        !self.messages.is_empty()
    }

    fn peek(&self) -> Vec<AgentMessage> {
        match self.mode {
            QueueMode::All => self.messages.clone(),
            QueueMode::OneAtATime => self.messages.first().cloned().into_iter().collect(),
        }
    }

    fn drain(&mut self) -> Vec<AgentMessage> {
        let drained = self.peek();
        if !drained.is_empty() {
            self.messages.drain(..drained.len());
        }
        drained
    }

    fn clear(&mut self) {
        self.messages.clear();
    }
}

struct ActiveRun {
    done_tx: watch::Sender<bool>,
    done_rx: watch::Receiver<bool>,
    abort_controller: AbortController,
}

struct AgentInnerState {
    step_recorder: Option<Arc<dyn crate::StepRecorder>>,
    model: Model,
    thinking_level: ThinkingLevel,
    tools: Vec<Arc<dyn AgentTool>>,
    messages: Vec<AgentMessage>,
    is_streaming: bool,
    streaming_message: Option<AgentMessage>,
    pending_tool_calls: HashSet<String>,
    error_message: Option<String>,

    steering_queue: PendingMessageQueue,
    follow_up_queue: PendingMessageQueue,
    active_run: Option<ActiveRun>,

    listeners: Vec<(u64, AgentEventListener)>,
    next_listener_id: u64,

    // Configurable runtime options
    convert_to_llm: ConvertToLlmFn,
    transform_context: Option<TransformContextFn>,
    stream_function: StreamFn,
    get_api_key: Option<GetApiKeyFn>,
    on_payload: Option<OnPayloadCallback>,
    on_response: Option<OnResponseCallback>,
    on_provider_stream_event: Option<OnProviderStreamEventCallback>,
    before_tool_call: Option<BeforeToolCallHook>,
    after_tool_call: Option<AfterToolCallHook>,
    missing_tool_error: Option<MissingToolErrorFn>,
    finish_turn: Option<FinishTurnHook>,
    prepare_request: Option<PrepareRequestHook>,
    prepare_next_turn: Option<LegacyPrepareNextTurnHook>,
    prepare_next_turn_with_context: Option<PrepareNextTurnWithContextHook>,
    session_id: Option<String>,
    thinking_budgets: Option<ThinkingBudgets>,
    transport: Transport,
    max_retry_delay_ms: Option<u64>,
    tool_execution: ToolExecutionMode,
    identity: Option<ClientIdentity>,
}

fn llm_messages_of(messages: &[AgentMessage]) -> Vec<Message> {
    messages.iter().filter_map(|m| m.as_llm().cloned()).collect()
}

/// Stateful wrapper around the low-level agent loop.
#[derive(Clone)]
pub struct Agent {
    inner: Arc<Mutex<AgentInnerState>>,
}

impl Agent {
    pub fn new(options: AgentOptions) -> Result<Self, PiAgentError> {
        let stream_function = match options.stream_fn {
            Some(f) => f,
            None => get_default_stream_fn()?,
        };
        let init: AgentInitialState = options.initial_state.unwrap_or_default();
        let tools = init.tools.unwrap_or_default();
        let mut messages = init.messages.unwrap_or_default();

        let tool_decls: Vec<_> = tools
            .iter()
            .map(|t| to_tool_declaration(&t.to_tool()))
            .collect();
        let initial_system = create_initial_system_message(
            init.system_prompt.as_deref(),
            if tool_decls.is_empty() {
                None
            } else {
                Some(&tool_decls)
            },
        );
        if messages.first().is_none_or(|m| m.role() != "system") {
            if let Some(sys) = initial_system {
                messages.insert(0, AgentMessage::from(sys));
            }
        }

        let convert_to_llm = options.convert_to_llm.unwrap_or_else(|| {
            Arc::new(|msgs: Vec<AgentMessage>| {
                Box::pin(async move { default_convert_to_llm(&msgs) })
            })
        });

        let state = AgentInnerState {
            step_recorder: None,
            model: init.model.unwrap_or_else(default_model),
            thinking_level: init.thinking_level.unwrap_or(ThinkingLevel::Off),
            tools,
            messages,
            is_streaming: false,
            streaming_message: None,
            pending_tool_calls: HashSet::new(),
            error_message: None,
            steering_queue: PendingMessageQueue::new(
                options.steering_mode.unwrap_or(QueueMode::OneAtATime),
            ),
            follow_up_queue: PendingMessageQueue::new(
                options.follow_up_mode.unwrap_or(QueueMode::OneAtATime),
            ),
            active_run: None,
            listeners: Vec::new(),
            next_listener_id: 1,
            convert_to_llm,
            transform_context: options.transform_context,
            stream_function,
            get_api_key: options.get_api_key,
            on_payload: options.on_payload,
            on_response: options.on_response,
            on_provider_stream_event: options.on_provider_stream_event,
            before_tool_call: options.before_tool_call,
            after_tool_call: options.after_tool_call,
            missing_tool_error: options.missing_tool_error,
            finish_turn: options.finish_turn,
            prepare_request: options.prepare_request,
            prepare_next_turn: options.prepare_next_turn,
            prepare_next_turn_with_context: options.prepare_next_turn_with_context,
            session_id: options.session_id,
            thinking_budgets: options.thinking_budgets,
            transport: options.transport.unwrap_or(Transport::Auto),
            max_retry_delay_ms: options.max_retry_delay_ms,
            tool_execution: options.tool_execution.unwrap_or(ToolExecutionMode::Parallel),
            identity: options.identity,
        };

        Ok(Self {
            inner: Arc::new(Mutex::new(state)),
        })
    }

    pub fn subscribe(&self, listener: AgentEventListener) -> UnsubscribeFn {
        let id = {
            let mut guard = self.inner.lock().expect("agent state lock");
            let id = guard.next_listener_id;
            guard.next_listener_id += 1;
            guard.listeners.push((id, listener));
            id
        };
        let inner = Arc::clone(&self.inner);
        UnsubscribeHandle::new(move || {
            let mut guard = inner.lock().expect("agent state lock");
            guard.listeners.retain(|(entry_id, _)| *entry_id != id);
        })
    }

    pub fn subscribe_sync<F>(&self, listener: F) -> UnsubscribeFn
    where
        F: Fn(AgentEvent, AbortSignal) + Send + Sync + 'static,
    {
        let listener = Arc::new(listener);
        self.subscribe(Arc::new(move |event, signal| {
            let listener = Arc::clone(&listener);
            Box::pin(async move {
                listener(event, signal);
            })
        }))
    }

    pub fn state(&self) -> AgentState {
        let guard = self.inner.lock().expect("agent state lock");
        let llm = llm_messages_of(&guard.messages);
        AgentState {
            system_prompt: get_current_system_prompt(&llm),
            model: guard.model.clone(),
            thinking_level: guard.thinking_level,
            tools: guard.tools.clone(),
            messages: guard.messages.clone(),
            is_streaming: guard.is_streaming,
            streaming_message: guard.streaming_message.clone(),
            pending_tool_calls: guard.pending_tool_calls.clone(),
            error_message: guard.error_message.clone(),
        }
    }

    pub fn set_system_prompt(&self, prompt: impl Into<String>) {
        let prompt = prompt.into();
        let mut guard = self.inner.lock().expect("agent state lock");
        if let Some(AgentMessage::Llm(Message::System(sys))) = guard.messages.first_mut() {
            sys.content = SystemContent::Text(prompt);
        } else if !prompt.is_empty() {
            let tool_decls: Vec<_> = guard
                .tools
                .iter()
                .map(|t| to_tool_declaration(&t.to_tool()))
                .collect();
            let sys = SystemMessage {
                content: SystemContent::Text(prompt),
                sections: None,
                tools_added: if tool_decls.is_empty() {
                    None
                } else {
                    Some(tool_decls)
                },
                tools_removed: None,
                timestamp: 0,
            };
            guard.messages.insert(0, AgentMessage::from(sys));
        }
    }

    pub fn set_model(&self, model: Model) {
        self.inner.lock().expect("agent state lock").model = model;
    }

    pub fn set_thinking_level(&self, level: ThinkingLevel) {
        self.inner.lock().expect("agent state lock").thinking_level = level;
    }

    pub fn set_step_recorder(&self, recorder: Arc<dyn crate::StepRecorder>) {
        self.inner.lock().expect("agent state lock").step_recorder = Some(recorder);
    }

    pub fn set_get_api_key(&self, get_api_key: Option<GetApiKeyFn>) {
        self.inner.lock().expect("agent state lock").get_api_key = get_api_key;
    }

    pub fn set_tools(&self, tools: Vec<Arc<dyn AgentTool>>) {
        self.inner.lock().expect("agent state lock").tools = tools;
    }

    pub fn replace_messages(&self, messages: Vec<AgentMessage>) {
        self.inner.lock().expect("agent state lock").messages = messages;
    }

    pub fn append_message(&self, message: AgentMessage) {
        self.inner
            .lock()
            .expect("agent state lock")
            .messages
            .push(message);
    }

    pub fn clear_messages(&self) {
        self.inner
            .lock()
            .expect("agent state lock")
            .messages
            .clear();
    }

    pub fn steering_mode(&self) -> QueueMode {
        self.inner
            .lock()
            .expect("agent state lock")
            .steering_queue
            .mode
    }

    pub fn set_steering_mode(&self, mode: QueueMode) {
        self.inner
            .lock()
            .expect("agent state lock")
            .steering_queue
            .mode = mode;
    }

    pub fn follow_up_mode(&self) -> QueueMode {
        self.inner
            .lock()
            .expect("agent state lock")
            .follow_up_queue
            .mode
    }

    pub fn set_follow_up_mode(&self, mode: QueueMode) {
        self.inner
            .lock()
            .expect("agent state lock")
            .follow_up_queue
            .mode = mode;
    }

    pub fn session_id(&self) -> Option<String> {
        self.inner
            .lock()
            .expect("agent state lock")
            .session_id
            .clone()
    }

    pub fn set_session_id(&self, session_id: Option<String>) {
        self.inner.lock().expect("agent state lock").session_id = session_id;
    }

    pub fn thinking_budgets(&self) -> Option<ThinkingBudgets> {
        self.inner
            .lock()
            .expect("agent state lock")
            .thinking_budgets
            .clone()
    }

    pub fn set_thinking_budgets(&self, budgets: Option<ThinkingBudgets>) {
        self.inner
            .lock()
            .expect("agent state lock")
            .thinking_budgets = budgets;
    }

    pub fn transport(&self) -> Transport {
        self.inner.lock().expect("agent state lock").transport
    }

    pub fn set_transport(&self, transport: Transport) {
        self.inner.lock().expect("agent state lock").transport = transport;
    }

    pub fn max_retry_delay_ms(&self) -> Option<u64> {
        self.inner
            .lock()
            .expect("agent state lock")
            .max_retry_delay_ms
    }

    pub fn set_max_retry_delay_ms(&self, ms: Option<u64>) {
        self.inner
            .lock()
            .expect("agent state lock")
            .max_retry_delay_ms = ms;
    }

    pub fn tool_execution(&self) -> ToolExecutionMode {
        self.inner.lock().expect("agent state lock").tool_execution
    }

    pub fn set_tool_execution(&self, mode: ToolExecutionMode) {
        self.inner.lock().expect("agent state lock").tool_execution = mode;
    }

    pub fn identity(&self) -> Option<ClientIdentity> {
        self.inner
            .lock()
            .expect("agent state lock")
            .identity
            .clone()
    }

    pub fn set_identity(&self, identity: Option<ClientIdentity>) {
        self.inner.lock().expect("agent state lock").identity = identity;
    }

    pub fn steer(&self, message: AgentMessage) {
        self.inner
            .lock()
            .expect("agent state lock")
            .steering_queue
            .enqueue(message);
    }

    pub fn follow_up(&self, message: AgentMessage) {
        self.inner
            .lock()
            .expect("agent state lock")
            .follow_up_queue
            .enqueue(message);
    }

    pub fn clear_steering_queue(&self) {
        self.inner
            .lock()
            .expect("agent state lock")
            .steering_queue
            .clear();
    }

    pub fn clear_follow_up_queue(&self) {
        self.inner
            .lock()
            .expect("agent state lock")
            .follow_up_queue
            .clear();
    }

    pub fn clear_all_queues(&self) {
        let mut guard = self.inner.lock().expect("agent state lock");
        guard.steering_queue.clear();
        guard.follow_up_queue.clear();
    }

    pub fn has_queued_messages(&self) -> bool {
        let guard = self.inner.lock().expect("agent state lock");
        guard.steering_queue.has_items() || guard.follow_up_queue.has_items()
    }

    pub fn peek_queued_messages(&self) -> Vec<AgentMessage> {
        let guard = self.inner.lock().expect("agent state lock");
        let steering = guard.steering_queue.peek();
        if !steering.is_empty() {
            steering
        } else {
            guard.follow_up_queue.peek()
        }
    }

    pub fn signal(&self) -> Option<AbortSignal> {
        self.inner
            .lock()
            .expect("agent state lock")
            .active_run
            .as_ref()
            .map(|run| run.abort_controller.signal())
    }

    pub fn abort(&self) {
        if let Some(run) = self
            .inner
            .lock()
            .expect("agent state lock")
            .active_run
            .as_ref()
        {
            run.abort_controller.abort();
        }
    }

    pub async fn wait_for_idle(&self) {
        let rx_opt = {
            let guard = self.inner.lock().expect("agent state lock");
            guard.active_run.as_ref().map(|run| run.done_rx.clone())
        };
        if let Some(mut rx) = rx_opt {
            let _ = rx.wait_for(|&done| done).await;
        }
    }

    pub fn reset(&self) -> Result<(), PiAgentError> {
        let mut guard = self.inner.lock().expect("agent state lock");
        if guard.active_run.is_some() {
            return Err(PiAgentError::InvalidState(
                "Agent is already processing. Wait for completion before resetting.".to_string(),
            ));
        }
        let llm = llm_messages_of(&guard.messages);
        let baseline = get_current_system_message(&llm);
        guard.messages = baseline.map(AgentMessage::from).into_iter().collect();
        guard.is_streaming = false;
        guard.streaming_message = None;
        guard.pending_tool_calls.clear();
        guard.error_message = None;
        guard.follow_up_queue.clear();
        guard.steering_queue.clear();
        Ok(())
    }

    pub async fn prompt(&self, input: impl Into<PromptInput>) -> Result<(), PiAgentError> {
        {
            let guard = self.inner.lock().expect("agent state lock");
            if guard.active_run.is_some() {
                return Err(PiAgentError::InvalidState(
                    "Agent is already processing a prompt. Use steer() or followUp() to queue messages, or wait for completion.".to_string(),
                ));
            }
        }
        let messages = normalize_prompt_input(input.into());
        self.run_prompt_messages(messages, false).await
    }

    pub async fn prompt_with_images(
        &self,
        input: impl Into<String>,
        images: Vec<ImageContent>,
    ) -> Result<(), PiAgentError> {
        self.prompt(PromptInput::Text {
            text: input.into(),
            images: Some(images),
        })
        .await
    }

    pub async fn continue_run(&self) -> Result<(), PiAgentError> {
        enum ContinueAction {
            Prompt {
                messages: Vec<AgentMessage>,
                skip_initial_steering_poll: bool,
            },
            Continue,
        }

        let action = {
            let mut guard = self.inner.lock().expect("agent state lock");
            if guard.active_run.is_some() {
                return Err(PiAgentError::InvalidState(
                    "Agent is already processing. Wait for completion before continuing."
                        .to_string(),
                ));
            }

            let last_role = guard.messages.last().map(|m| m.role().to_string());
            let all_system = guard.messages.iter().all(|m| m.role() == "system");
            if last_role.is_none() || all_system {
                return Err(PiAgentError::InvalidState(
                    "No messages to continue from".to_string(),
                ));
            }

            if last_role.as_deref() == Some("assistant") {
                let queued_steering = guard.steering_queue.drain();
                if !queued_steering.is_empty() {
                    ContinueAction::Prompt {
                        messages: queued_steering,
                        skip_initial_steering_poll: true,
                    }
                } else {
                    let queued_follow_ups = guard.follow_up_queue.drain();
                    if !queued_follow_ups.is_empty() {
                        ContinueAction::Prompt {
                            messages: queued_follow_ups,
                            skip_initial_steering_poll: false,
                        }
                    } else {
                        return Err(PiAgentError::InvalidState(
                            "Cannot continue from message role: assistant".to_string(),
                        ));
                    }
                }
            } else {
                ContinueAction::Continue
            }
        };

        match action {
            ContinueAction::Prompt {
                messages,
                skip_initial_steering_poll,
            } => {
                self.run_prompt_messages(messages, skip_initial_steering_poll)
                    .await
            }
            ContinueAction::Continue => self.run_continuation(None).await,
        }
    }

    async fn run_prompt_messages(
        &self,
        messages: Vec<AgentMessage>,
        skip_initial_steering_poll: bool,
    ) -> Result<(), PiAgentError> {
        let signal = self.begin_run()?;
        let (context, config, stream_fn) =
            self.create_run_inputs(skip_initial_steering_poll, signal.clone());
        let emit = self.event_sink();

        let res = run_agent_loop(
            messages,
            context,
            config,
            emit,
            Some(signal.clone()),
            Some(stream_fn),
        )
        .await;

        if let Err(err) = res {
            self.handle_run_failure(&err.to_string(), signal.is_aborted())
                .await;
        }
        self.finish_run();
        Ok(())
    }

    /// Resume from the already prepared messages, bypassing the initial queue
    /// drain and compaction exactly once.
    pub async fn resume_step(&self, recovery: crate::StepRecovery) -> Result<(), PiAgentError> {
        self.run_continuation(Some(recovery)).await
    }

    async fn run_continuation(
        &self,
        recovery: Option<crate::StepRecovery>,
    ) -> Result<(), PiAgentError> {
        let signal = self.begin_run()?;
        let (context, mut config, stream_fn) =
            self.create_run_inputs(recovery.is_some(), signal.clone());
        config.recovery = recovery;
        let emit = self.event_sink();

        let res = run_agent_loop_continue(
            context,
            config,
            emit,
            Some(signal.clone()),
            Some(stream_fn),
        )
        .await;

        if let Err(err) = res {
            self.handle_run_failure(&err.to_string(), signal.is_aborted())
                .await;
        }
        self.finish_run();
        Ok(())
    }

    fn begin_run(&self) -> Result<AbortSignal, PiAgentError> {
        let mut guard = self.inner.lock().expect("agent state lock");
        if guard.active_run.is_some() {
            return Err(PiAgentError::InvalidState(
                "Agent is already processing.".to_string(),
            ));
        }
        let abort_controller = AbortController::new();
        let signal = abort_controller.signal();
        let (done_tx, done_rx) = watch::channel(false);
        guard.active_run = Some(ActiveRun {
            done_tx,
            done_rx,
            abort_controller,
        });
        guard.is_streaming = true;
        guard.streaming_message = None;
        guard.error_message = None;
        Ok(signal)
    }

    fn create_run_inputs(
        &self,
        skip_initial_steering_poll: bool,
        active_signal: AbortSignal,
    ) -> (AgentContext, AgentLoopConfig, StreamFn) {
        let guard = self.inner.lock().expect("agent state lock");
        let context = AgentContext {
            messages: guard.messages.clone(),
            tools: guard.tools.clone(),
        };

        let prepare_next_turn: Option<PrepareNextTurnHook> = if guard
            .prepare_next_turn_with_context
            .is_some()
            || guard.prepare_next_turn.is_some()
        {
            let with_ctx = guard.prepare_next_turn_with_context.clone();
            let legacy = guard.prepare_next_turn.clone();
            let sig = active_signal.clone();
            Some(Arc::new(move |turn_ctx| {
                let with_ctx = with_ctx.clone();
                let legacy = legacy.clone();
                let sig = sig.clone();
                Box::pin(async move {
                    if let Some(f) = with_ctx {
                        return f(turn_ctx, Some(sig)).await;
                    }
                    if let Some(f) = legacy {
                        return f(Some(sig)).await;
                    }
                    None
                })
            }))
        } else {
            None
        };

        let skip_flag = Arc::new(std::sync::atomic::AtomicBool::new(
            skip_initial_steering_poll,
        ));
        let inner_steer = Arc::clone(&self.inner);
        let steer_log = guard.step_recorder.clone();
        let get_steering_messages = Arc::new(move || {
            let log = steer_log.clone();
            let skip_flag = Arc::clone(&skip_flag);
            let inner_steer = Arc::clone(&inner_steer);
            Box::pin(async move {
                if skip_flag.swap(false, std::sync::atomic::Ordering::SeqCst) {
                    return Vec::new();
                }
                if let Some(message) = log.and_then(|r| r.claim_inbox(crate::InboxKind::Steer)) {
                    return vec![message];
                }
                inner_steer
                    .lock()
                    .expect("agent state lock")
                    .steering_queue
                    .drain()
            }) as BoxFuture<'static, Vec<AgentMessage>>
        });

        let inner_follow = Arc::clone(&self.inner);
        let follow_log = guard.step_recorder.clone();
        let get_follow_up_messages = Arc::new(move || {
            let log = follow_log.clone();
            let inner_follow = Arc::clone(&inner_follow);
            Box::pin(async move {
                if let Some(message) = log.and_then(|r| r.claim_inbox(crate::InboxKind::FollowUp)) {
                    return vec![message];
                }
                inner_follow
                    .lock()
                    .expect("agent state lock")
                    .follow_up_queue
                    .drain()
            }) as BoxFuture<'static, Vec<AgentMessage>>
        });

        let reasoning = match guard.thinking_level {
            ThinkingLevel::Off => None,
            other => PiThinkingLevel::try_from(other).ok(),
        };

        let mut config =
            AgentLoopConfig::new(guard.model.clone(), Arc::clone(&guard.convert_to_llm));
        config.step_recorder = guard.step_recorder.clone();
        config.reasoning = reasoning;
        config.session_id = guard.session_id.clone();
        config.on_payload = guard.on_payload.clone();
        config.on_response = guard.on_response.clone();
        config.on_provider_stream_event = guard.on_provider_stream_event.clone();
        config.transport = Some(guard.transport);
        config.thinking_budgets = guard.thinking_budgets.clone();
        config.max_retry_delay_ms = guard.max_retry_delay_ms;
        config.identity = guard.identity.clone();
        config.tool_execution = Some(guard.tool_execution);
        config.before_tool_call = guard.before_tool_call.clone();
        config.after_tool_call = guard.after_tool_call.clone();
        config.missing_tool_error = guard.missing_tool_error.clone();
        config.finish_turn = guard.finish_turn.clone();
        config.prepare_request = guard.prepare_request.clone();
        config.prepare_next_turn = prepare_next_turn;
        config.transform_context = guard.transform_context.clone();
        config.get_api_key = guard.get_api_key.clone();
        config.get_steering_messages = Some(get_steering_messages);
        config.get_follow_up_messages = Some(get_follow_up_messages);

        let stream_fn = Arc::clone(&guard.stream_function);
        (context, config, stream_fn)
    }

    fn event_sink(&self) -> AgentEventSink {
        let agent = self.clone();
        Arc::new(move |event| {
            let agent = agent.clone();
            Box::pin(async move {
                agent.process_events(event).await;
            })
        })
    }

    async fn handle_run_failure(&self, error_message: &str, aborted: bool) {
        let model = self.inner.lock().expect("agent state lock").model.clone();
        let failure_message = AgentMessage::from(AssistantMessage {
            content: vec![ContentBlock::text("")],
            api: model.api,
            provider: model.provider,
            model: model.id,
            response_model: None,
            response_id: None,
            provider_thinking_level: None,
            thinking_level: None,
            diagnostics: None,
            usage: Usage::default(),
            stop_reason: if aborted {
                StopReason::Aborted
            } else {
                StopReason::Error
            },
            deferred: None,
            error_message: Some(error_message.to_string()),
            raw_stop_reason: None,
            end_turn: None,
            timestamp: now_millis(),
            duration_ms: None,
        });
        self.process_events(AgentEvent::MessageStart {
            message: failure_message.clone(),
        })
        .await;
        self.process_events(AgentEvent::MessageEnd {
            message: failure_message.clone(),
        })
        .await;
        self.process_events(AgentEvent::TurnEnd {
            message: failure_message.clone(),
            tool_results: Vec::new(),
        })
        .await;
        self.process_events(AgentEvent::AgentEnd {
            messages: vec![failure_message],
        })
        .await;
    }

    fn finish_run(&self) {
        let done_tx = {
            let mut guard = self.inner.lock().expect("agent state lock");
            guard.is_streaming = false;
            guard.streaming_message = None;
            guard.pending_tool_calls.clear();
            guard.active_run.take().map(|run| run.done_tx)
        };
        if let Some(tx) = done_tx {
            let _ = tx.send(true);
        }
    }

    async fn process_events(&self, event: AgentEvent) {
        let (signal, listeners) = {
            let mut guard = self.inner.lock().expect("agent state lock");
            match &event {
                AgentEvent::MessageStart { message } | AgentEvent::MessageUpdate { message, .. } => {
                    guard.streaming_message = Some(message.clone());
                }
                AgentEvent::MessageEnd { message } => {
                    guard.streaming_message = None;
                    guard.messages.push(message.clone());
                }
                AgentEvent::ToolExecutionStart { tool_call_id, .. } => {
                    guard.pending_tool_calls.insert(tool_call_id.clone());
                }
                AgentEvent::ToolExecutionEnd { tool_call_id, .. } => {
                    guard.pending_tool_calls.remove(tool_call_id);
                }
                AgentEvent::TurnEnd { message, .. } => {
                    if let Some(asst) = message.as_assistant() {
                        if let Some(err) = &asst.error_message {
                            guard.error_message = Some(err.clone());
                        }
                    }
                }
                AgentEvent::AgentEnd { .. } => {
                    guard.streaming_message = None;
                }
                AgentEvent::AgentStart
                | AgentEvent::TurnStart
                | AgentEvent::ToolExecutionUpdate { .. } => {}
            }

            let signal = guard
                .active_run
                .as_ref()
                .map(|r| r.abort_controller.signal())
                .expect("Agent listener invoked outside active run");
            let listeners: Vec<AgentEventListener> = guard
                .listeners
                .iter()
                .map(|(_, l)| Arc::clone(l))
                .collect();
            (signal, listeners)
        };

        for listener in listeners {
            listener(event.clone(), signal.clone()).await;
        }
    }
}

fn normalize_prompt_input(input: PromptInput) -> Vec<AgentMessage> {
    match input {
        PromptInput::Messages(msgs) => msgs,
        PromptInput::Message(msg) => vec![*msg],
        PromptInput::Text { text, images } => {
            let mut content = vec![UserContentBlock::text(text)];
            if let Some(imgs) = images {
                for img in imgs {
                    content.push(UserContentBlock::Image(img));
                }
            }
            vec![AgentMessage::from(UserMessage {
                content: UserContent::Blocks(content),
                timestamp: now_millis(),
            })]
        }
    }
}
