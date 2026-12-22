//! Core Pi-Agent types matching `pi-mono/packages/agent/src/types.ts`.

use std::collections::HashSet;
use std::fmt;
use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use pi_ai::{
    now_millis, AbortSignal, AssistantMessage, AssistantMessageEvent, AssistantMessageEventStream,
    ClientIdentity, JsonObject, JsonValue, Message, Model, ModelThinkingLevel,
    OnPayloadCallback, OnProviderStreamEventCallback, OnResponseCallback, PiAiError,
    ProviderEnv, ProviderHeaders, SamplingParams, SimpleStreamOptions, SystemMessage,
    TextContent, ThinkingBudgets, ThinkingLevel as PiThinkingLevel, Tool, ToolCall,
    ToolChoice, ToolConstrainedSampling, ToolResultMessage, TranscriptContext, Transport,
    Usage, UserContent, UserContentBlock, UserMessage, CacheRetention, DeferredOption,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Boxed `Send` future alias used across async hooks and callbacks.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Thinking/reasoning level for agent state (`"off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max"`).
pub type ThinkingLevel = ModelThinkingLevel;

/// Re-export `ThinkingBudgets` from `pi_ai` for convenience.
pub type AgentThinkingBudgets = ThinkingBudgets;

/// Single tool-call content block emitted by an assistant message.
pub type AgentToolCall = ToolCall;

/// Errors produced by `pi-agent`.
#[derive(Debug, Error)]
pub enum PiAgentError {
    #[error("No default stream function configured. Pass streamFn explicitly or call setDefaultStreamFn().")]
    NoDefaultStreamFn,
    #[error("{0}")]
    InvalidState(String),
    #[error("{0}")]
    Stream(String),
    #[error(transparent)]
    Ai(#[from] PiAiError),
}

/// Stream function used by the agent loop.
///
/// Receives a normalized [`TranscriptContext`] (prompt and tools live in system messages).
pub type StreamFn = Arc<
    dyn Fn(
            Model,
            TranscriptContext,
            Option<SimpleStreamOptions>,
        ) -> BoxFuture<'static, Result<AssistantMessageEventStream, PiAgentError>>
        + Send
        + Sync,
>;

/// Configuration for how tool calls from a single assistant message are executed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolExecutionMode {
    Sequential,
    #[default]
    Parallel,
}

/// Controls how many queued messages are injected at each queue drain point.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum QueueMode {
    All,
    #[default]
    OneAtATime,
}

/// Recovery policy for an effect whose durable intent exists but whose outcome is unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolReplayPolicy {
    Never,
    Safe,
}

/// Extensible agent message union: standard LLM [`Message`] or custom application JSON message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
#[allow(clippy::large_enum_variant)]
pub enum AgentMessage {
    Llm(Message),
    Custom(JsonValue),
}

impl AgentMessage {
    pub fn role(&self) -> &str {
        match self {
            AgentMessage::Llm(m) => m.role(),
            AgentMessage::Custom(v) => v
                .get("role")
                .and_then(JsonValue::as_str)
                .unwrap_or("custom"),
        }
    }

    pub fn timestamp(&self) -> u64 {
        match self {
            AgentMessage::Llm(m) => m.timestamp(),
            AgentMessage::Custom(v) => v.get("timestamp").and_then(JsonValue::as_u64).unwrap_or(0),
        }
    }

    pub fn as_llm(&self) -> Option<&Message> {
        match self {
            AgentMessage::Llm(m) => Some(m),
            AgentMessage::Custom(_) => None,
        }
    }

    pub fn into_llm(self) -> Option<Message> {
        match self {
            AgentMessage::Llm(m) => Some(m),
            AgentMessage::Custom(_) => None,
        }
    }

    pub fn as_system(&self) -> Option<&SystemMessage> {
        match self {
            AgentMessage::Llm(Message::System(m)) => Some(m),
            _ => None,
        }
    }

    pub fn as_user(&self) -> Option<&UserMessage> {
        match self {
            AgentMessage::Llm(Message::User(m)) => Some(m),
            _ => None,
        }
    }

    pub fn as_assistant(&self) -> Option<&AssistantMessage> {
        match self {
            AgentMessage::Llm(Message::Assistant(m)) => Some(m),
            _ => None,
        }
    }

    pub fn as_tool_result(&self) -> Option<&ToolResultMessage> {
        match self {
            AgentMessage::Llm(Message::ToolResult(m)) => Some(m),
            _ => None,
        }
    }

    pub fn as_custom(&self) -> Option<&JsonValue> {
        match self {
            AgentMessage::Custom(v) => Some(v),
            AgentMessage::Llm(_) => None,
        }
    }

    pub fn user_text(text: impl Into<String>) -> Self {
        AgentMessage::Llm(Message::User(UserMessage {
            content: UserContent::Text(text.into()),
            timestamp: now_millis(),
        }))
    }
}

impl From<Message> for AgentMessage {
    fn from(m: Message) -> Self {
        AgentMessage::Llm(m)
    }
}

impl From<SystemMessage> for AgentMessage {
    fn from(m: SystemMessage) -> Self {
        AgentMessage::Llm(Message::System(m))
    }
}

impl From<UserMessage> for AgentMessage {
    fn from(m: UserMessage) -> Self {
        AgentMessage::Llm(Message::User(m))
    }
}

impl From<AssistantMessage> for AgentMessage {
    fn from(m: AssistantMessage) -> Self {
        AgentMessage::Llm(Message::Assistant(m))
    }
}

impl From<ToolResultMessage> for AgentMessage {
    fn from(m: ToolResultMessage) -> Self {
        AgentMessage::Llm(Message::ToolResult(m))
    }
}

/// Final or partial result produced by an [`AgentTool`].
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentToolResult {
    /// Text or image content returned to the model.
    #[serde(default)]
    pub content: Vec<UserContentBlock>,
    /// Arbitrary structured details for logs or UI rendering.
    #[serde(default)]
    pub details: JsonValue,
    /// Machine-readable result matching the tool's `output_schema`, for programmatic callers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub structured_content: Option<JsonValue>,
    /// Usage from the final tool execution itself, if available.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    /// Report a failure without returning `Err(...)`, preserving `details` and `structured_content`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_error: Option<bool>,
    /// Hint that the agent should stop after the current tool batch when all calls set this to `true`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terminate: Option<bool>,
}

impl AgentToolResult {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            content: vec![UserContentBlock::Text(TextContent::new(text))],
            details: JsonValue::Object(JsonObject::new()),
            structured_content: None,
            usage: None,
            is_error: None,
            terminate: None,
        }
    }

    pub fn with_details(mut self, details: JsonValue) -> Self {
        self.details = details;
        self
    }

    pub fn with_structured_content(mut self, structured: JsonValue) -> Self {
        self.structured_content = Some(structured);
        self
    }

    pub fn with_usage(mut self, usage: Usage) -> Self {
        self.usage = Some(usage);
        self
    }

    pub fn with_is_error(mut self, is_error: bool) -> Self {
        self.is_error = Some(is_error);
        self
    }

    pub fn with_terminate(mut self, terminate: bool) -> Self {
        self.terminate = Some(terminate);
        self
    }
}

/// Final outcome of a tool call after hooks ran.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentToolCallOutcome {
    pub tool_call: AgentToolCall,
    pub result: AgentToolResult,
    pub is_error: bool,
    /// Milliseconds `execute()` took, measured with a monotonic clock; absent when the tool did not run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

/// Callback used by tools to stream partial execution updates.
///
/// Scoped to the current `execute()` invocation; calls made after `execute()` settles are ignored.
pub type AgentToolUpdateCallback = Arc<dyn Fn(AgentToolResult) + Send + Sync>;

/// Tool definition used by the agent runtime.
#[async_trait]
pub trait AgentTool: Send + Sync {
    /// Tool name exposed to the model.
    fn name(&self) -> &str;
    /// Human-readable label for UI display.
    fn label(&self) -> &str;
    /// Description exposed to the model.
    fn description(&self) -> &str;
    /// JSON Schema describing expected arguments.
    fn parameters(&self) -> JsonValue;

    /// Optional constrained-sampling declaration.
    fn constrained_sampling(&self) -> Option<ToolConstrainedSampling> {
        None
    }

    /// Optional JSON Schema of `structured_content` in successful results.
    fn output_schema(&self) -> Option<JsonValue> {
        None
    }

    /// Optional cooperative execution limit. The host waits for the tool to
    /// settle after signalling cancellation, even if the deadline has passed.
    fn timeout_ms(&self) -> Option<u64> {
        None
    }

    /// Optional recovery policy for durable effects.
    fn replay(&self) -> Option<ToolReplayPolicy> {
        None
    }

    /// Returns `true` when an execution error string proves the tool failed
    /// deterministically before mutating any external state. Hosts with a durable
    /// run log treat such errors as ordinary model-visible failures rather than
    /// uncertain side effects (`needs_review`).
    fn is_pre_effect_error(&self, _err: &str) -> bool {
        false
    }

    /// Only an explicit Parallel permits overlap with adjacent parallel calls.
    /// A missing mode is exclusive. Replay safety is a separate contract.
    fn execution_mode(&self) -> Option<ToolExecutionMode> {
        None
    }

    /// Optional compatibility shim for raw tool-call arguments before schema validation.
    fn prepare_arguments(&self, args: JsonValue) -> Result<JsonValue, String> {
        Ok(args)
    }

    /// Execute the tool call with validated (and possibly hook-modified) arguments.
    async fn execute(
        &self,
        tool_call_id: String,
        params: JsonValue,
        signal: Option<AbortSignal>,
        on_update: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String>;

    /// Hosts with a durable call journal supply a stable key scoped to this
    /// session, turn, step and call. External systems that support idempotency
    /// can accept it unchanged. The model-facing call id remains unmodified.
    async fn execute_effect(
        &self,
        _effect_key: &str,
        tool_call_id: String,
        params: JsonValue,
        signal: Option<AbortSignal>,
        on_update: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String> {
        self.execute(tool_call_id, params, signal, on_update).await
    }

    /// Convert to a model-facing [`pi_ai::Tool`] declaration (stripping runtime-only metadata).
    fn to_tool(&self) -> Tool {
        Tool {
            name: self.name().to_string(),
            description: self.description().to_string(),
            parameters: self.parameters(),
            constrained_sampling: self.constrained_sampling(),
        }
    }
}

type TypedPrepareFn<P> = Arc<dyn Fn(JsonValue) -> Result<P, String> + Send + Sync>;
type TypedExecuteFn<P> = Arc<
    dyn Fn(
            String,
            P,
            Option<AbortSignal>,
            Option<AgentToolUpdateCallback>,
        ) -> BoxFuture<'static, Result<AgentToolResult, String>>
        + Send
        + Sync,
>;

/// Strongly-typed tool wrapper mirroring TypeBox / `pi-schema` typed `AgentTool<TParameters>`.
pub struct TypedAgentTool<P> {
    pub name: String,
    pub label: String,
    pub description: String,
    pub parameters: JsonValue,
    pub constrained_sampling: Option<ToolConstrainedSampling>,
    pub output_schema: Option<JsonValue>,
    pub replay: Option<ToolReplayPolicy>,
    pub execution_mode: Option<ToolExecutionMode>,
    prepare_fn: Option<TypedPrepareFn<P>>,
    execute_fn: TypedExecuteFn<P>,
    _marker: PhantomData<fn() -> P>,
}

impl<P> TypedAgentTool<P>
where
    P: Serialize + DeserializeOwned + Send + Sync + 'static,
{
    pub fn new<F, Fut>(
        name: impl Into<String>,
        label: impl Into<String>,
        description: impl Into<String>,
        parameters: JsonValue,
        execute: F,
    ) -> Self
    where
        F: Fn(String, P, Option<AbortSignal>, Option<AgentToolUpdateCallback>) -> Fut
            + Send
            + Sync
            + 'static,
        Fut: Future<Output = Result<AgentToolResult, String>> + Send + 'static,
    {
        Self {
            name: name.into(),
            label: label.into(),
            description: description.into(),
            parameters,
            constrained_sampling: None,
            output_schema: None,
            replay: None,
            execution_mode: None,
            prepare_fn: None,
            execute_fn: Arc::new(move |id, params, signal, on_update| {
                Box::pin(execute(id, params, signal, on_update))
            }),
            _marker: PhantomData,
        }
    }

    pub fn with_prepare_arguments<F>(mut self, f: F) -> Self
    where
        F: Fn(JsonValue) -> Result<P, String> + Send + Sync + 'static,
    {
        self.prepare_fn = Some(Arc::new(f));
        self
    }

    pub fn with_output_schema(mut self, schema: JsonValue) -> Self {
        self.output_schema = Some(schema);
        self
    }

    pub fn with_execution_mode(mut self, mode: ToolExecutionMode) -> Self {
        self.execution_mode = Some(mode);
        self
    }

    pub fn with_replay(mut self, replay: ToolReplayPolicy) -> Self {
        self.replay = Some(replay);
        self
    }

    /// Direct typed invocation helper (useful for compile-time schema type tests).
    pub async fn execute_typed(
        &self,
        tool_call_id: String,
        params: P,
        signal: Option<AbortSignal>,
        on_update: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String> {
        (self.execute_fn)(tool_call_id, params, signal, on_update).await
    }

    /// Direct typed argument-preparation helper.
    pub fn prepare_typed(&self, args: JsonValue) -> Result<P, String> {
        if let Some(f) = &self.prepare_fn {
            f(args)
        } else {
            serde_json::from_value(args).map_err(|e| e.to_string())
        }
    }
}

#[async_trait]
impl<P> AgentTool for TypedAgentTool<P>
where
    P: Serialize + DeserializeOwned + Send + Sync + 'static,
{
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

    fn constrained_sampling(&self) -> Option<ToolConstrainedSampling> {
        self.constrained_sampling.clone()
    }

    fn output_schema(&self) -> Option<JsonValue> {
        self.output_schema.clone()
    }

    fn replay(&self) -> Option<ToolReplayPolicy> {
        self.replay
    }

    fn execution_mode(&self) -> Option<ToolExecutionMode> {
        self.execution_mode
    }

    fn prepare_arguments(&self, args: JsonValue) -> Result<JsonValue, String> {
        if let Some(f) = &self.prepare_fn {
            let typed = f(args)?;
            serde_json::to_value(typed).map_err(|e| e.to_string())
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
        let typed: P = serde_json::from_value(params).map_err(|e| e.to_string())?;
        (self.execute_fn)(tool_call_id, typed, signal, on_update).await
    }
}

/// Context snapshot passed into the low-level agent loop.
#[derive(Clone, Default)]
pub struct AgentContext {
    /// Transcript visible to the model.
    pub messages: Vec<AgentMessage>,
    /// Tools available for execution in this run.
    pub tools: Vec<Arc<dyn AgentTool>>,
}

impl fmt::Debug for AgentContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let tool_names: Vec<&str> = self.tools.iter().map(|t| t.name()).collect();
        f.debug_struct("AgentContext")
            .field("messages", &self.messages)
            .field("tools", &tool_names)
            .finish()
    }
}

/// Result returned from `before_tool_call`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BeforeToolCallResult {
    pub block: bool,
    pub reason: Option<String>,
    pub terminate: Option<bool>,
    /// Optional mutated arguments passed directly to `execute` without revalidation.
    pub args: Option<JsonValue>,
}

/// Partial field-by-field override returned from `after_tool_call`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AfterToolCallResult {
    pub content: Option<Vec<UserContentBlock>>,
    pub details: Option<JsonValue>,
    pub structured_content: Option<JsonValue>,
    pub is_error: Option<bool>,
    pub usage: Option<Usage>,
    pub terminate: Option<bool>,
}

/// Context passed to `before_tool_call`.
#[derive(Clone)]
pub struct BeforeToolCallContext {
    pub assistant_message: AssistantMessage,
    pub tool_call: AgentToolCall,
    pub args: JsonValue,
    pub context: AgentContext,
}

/// Context passed to `after_tool_call`.
#[derive(Clone)]
pub struct AfterToolCallContext {
    pub assistant_message: AssistantMessage,
    pub tool_call: AgentToolCall,
    pub args: JsonValue,
    pub result: AgentToolResult,
    pub is_error: bool,
    pub context: AgentContext,
}

/// Context passed to completed-turn callbacks (`finish_turn` and `prepare_next_turn`).
#[derive(Clone)]
pub struct AgentTurnContext {
    pub message: AssistantMessage,
    pub tool_results: Vec<ToolResultMessage>,
    pub context: AgentContext,
    pub new_messages: Vec<AgentMessage>,
}

/// Alias matching Pi's `PrepareNextTurnContext`.
pub type PrepareNextTurnContext = AgentTurnContext;

/// Decision returned by `finish_turn`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentTurnDecision {
    Continue,
    End,
}

/// Replacement runtime state before starting another provider request.
#[derive(Clone, Default)]
pub struct AgentLoopTurnUpdate {
    pub context: Option<AgentContext>,
    pub messages: Option<Vec<AgentMessage>>,
    pub model: Option<Model>,
    pub thinking_level: Option<ThinkingLevel>,
}

/// Runtime state available immediately before a conversational provider request.
#[derive(Clone)]
pub struct PrepareRequestContext {
    pub context: AgentContext,
    pub model: Model,
    pub thinking_level: ThinkingLevel,
}

/// Replacement runtime state for the provider request being prepared (no `messages`).
#[derive(Clone, Default)]
pub struct AgentRequestUpdate {
    pub context: Option<AgentContext>,
    pub model: Option<Model>,
    pub thinking_level: Option<ThinkingLevel>,
}

// Hook callback type aliases
pub type ConvertToLlmFn =
    Arc<dyn Fn(Vec<AgentMessage>) -> BoxFuture<'static, Vec<Message>> + Send + Sync>;
pub type TransformContextFn = Arc<
    dyn Fn(Vec<AgentMessage>, Option<AbortSignal>) -> BoxFuture<'static, Vec<AgentMessage>>
        + Send
        + Sync,
>;
pub type GetApiKeyFn =
    Arc<dyn Fn(String) -> BoxFuture<'static, Option<String>> + Send + Sync>;
pub type FinishTurnHook = Arc<
    dyn Fn(AgentTurnContext, Option<AbortSignal>) -> BoxFuture<'static, Option<AgentTurnDecision>>
        + Send
        + Sync,
>;
pub type PrepareRequestHook = Arc<
    dyn Fn(PrepareRequestContext, Option<AbortSignal>) -> BoxFuture<'static, Option<AgentRequestUpdate>>
        + Send
        + Sync,
>;
pub type PrepareNextTurnHook = Arc<
    dyn Fn(PrepareNextTurnContext) -> BoxFuture<'static, Option<AgentLoopTurnUpdate>> + Send + Sync,
>;
pub type LegacyPrepareNextTurnHook = Arc<
    dyn Fn(Option<AbortSignal>) -> BoxFuture<'static, Option<AgentLoopTurnUpdate>> + Send + Sync,
>;
pub type PrepareNextTurnWithContextHook = Arc<
    dyn Fn(PrepareNextTurnContext, Option<AbortSignal>) -> BoxFuture<'static, Option<AgentLoopTurnUpdate>>
        + Send
        + Sync,
>;
pub type QueuePollFn = Arc<dyn Fn() -> BoxFuture<'static, Vec<AgentMessage>> + Send + Sync>;
pub type BeforeToolCallHook = Arc<
    dyn Fn(
            BeforeToolCallContext,
            Option<AbortSignal>,
        ) -> BoxFuture<'static, Result<Option<BeforeToolCallResult>, String>>
        + Send
        + Sync,
>;
pub type AfterToolCallHook = Arc<
    dyn Fn(
            AfterToolCallContext,
            Option<AbortSignal>,
        ) -> BoxFuture<'static, Result<Option<AfterToolCallResult>, String>>
        + Send
        + Sync,
>;
pub type MissingToolErrorFn = Arc<dyn Fn(&AgentToolCall) -> Option<String> + Send + Sync>;

/// Delivery boundaries already polled by the agent loop.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InboxKind {
    Interrupt,
    Steer,
    FollowUp,
}

/// Fail closed at model boundaries. Implementations must commit the request before
/// returning and commit a completed answer before any tool is dispatched.
pub trait StepRecorder: Send + Sync {
    /// Before preparing a new step or retrying its frozen input. Never on answer replay.
    fn pre_step(&self, _retry: bool) -> Result<bool, PiAgentError> {
        Ok(true)
    }
    /// Final admission immediately before invoking the provider.
    fn dispatch_model(&self) -> Result<bool, PiAgentError> {
        Ok(true)
    }
    /// After a failed answer is durable, the host may admit a new attempt
    /// and return the original frozen input. No new step or inbox poll.
    fn retry_model<'a>(
        &'a self,
        _answer: &'a AssistantMessage,
        _signal: Option<AbortSignal>,
    ) -> BoxFuture<'a, Result<Option<TranscriptContext>, PiAgentError>> {
        Box::pin(async { Ok(None) })
    }
    /// Limit the next group of unsatisfied calls. Zero leaves it pending.
    fn tool_window(&self) -> usize {
        usize::MAX
    }
    /// Settle unstarted calls with a durable synthetic receipt when directed by the host.
    fn skip_tool(&self) -> Option<AgentToolResult> {
        None
    }
    /// The host parked a call while awaiting approval, before execution.
    fn tool_deferred(&self, _id: &str) -> bool {
        false
    }

    /// Claim one durable message. Only a committed request consumes it.
    fn claim_inbox(&self, _kind: InboxKind) -> Option<AgentMessage> {
        None
    }

    /// Finalize and persist exactly the transcript passed to the provider adapter.
    /// Request-only additions must not mutate the continuing conversation.
    fn request(
        &self,
        context: &AgentContext,
        input: &mut TranscriptContext,
        thinking: ThinkingLevel,
    ) -> Result<(), PiAgentError>;
    fn answer(&self, answer: &AssistantMessage) -> Result<(), PiAgentError>;

    /// Pause between tool groups or before the next request if effects are uncertain.
    fn must_pause(&self) -> bool {
        false
    }
}

/// A single previously prepared model request. Completed calls are projected
/// back into the conversation without executing tools or running hooks again.
#[derive(Clone, Default)]
pub struct StepRecovery {
    pub input: TranscriptContext,
    pub thinking: ThinkingLevel,
    pub answer: Option<AssistantMessage>,
    /// Already accepted continuation of a truncated answer, for the next step only.
    pub continuation: Option<AgentMessage>,
    pub results: std::collections::HashMap<String, (ToolResultMessage, bool)>,
}

/// Configuration for the low-level agent loop (`agent_loop`, `agent_loop_continue`, `run_agent_loop`, `run_agent_loop_continue`).
#[derive(Clone)]
pub struct AgentLoopConfig {
    pub step_recorder: Option<Arc<dyn StepRecorder>>,
    pub recovery: Option<StepRecovery>,
    pub model: Model,
    pub convert_to_llm: ConvertToLlmFn,
    pub transform_context: Option<TransformContextFn>,
    pub get_api_key: Option<GetApiKeyFn>,
    pub finish_turn: Option<FinishTurnHook>,
    pub prepare_request: Option<PrepareRequestHook>,
    pub prepare_next_turn: Option<PrepareNextTurnHook>,
    pub get_steering_messages: Option<QueuePollFn>,
    pub get_follow_up_messages: Option<QueuePollFn>,
    pub tool_execution: Option<ToolExecutionMode>,
    pub before_tool_call: Option<BeforeToolCallHook>,
    pub after_tool_call: Option<AfterToolCallHook>,
    pub missing_tool_error: Option<MissingToolErrorFn>,

    // SimpleStreamOptions fields
    pub api_key: Option<String>,
    pub env: Option<ProviderEnv>,
    pub on_payload: Option<OnPayloadCallback>,
    pub on_response: Option<OnResponseCallback>,
    pub on_provider_stream_event: Option<OnProviderStreamEventCallback>,
    pub headers: Option<ProviderHeaders>,
    pub identity: Option<ClientIdentity>,
    pub timeout_ms: Option<u64>,
    pub max_retries: Option<u32>,
    pub max_retry_delay_ms: Option<u64>,
    pub temperature: Option<f64>,
    pub sampling_params: Option<SamplingParams>,
    pub max_tokens: Option<u64>,
    pub transport: Option<Transport>,
    pub cache_retention: Option<CacheRetention>,
    pub session_id: Option<String>,
    pub disable_continuation: Option<bool>,
    pub metadata: Option<JsonObject>,
    pub tool_choice: Option<ToolChoice>,
    pub reasoning: Option<PiThinkingLevel>,
    pub deferred: Option<DeferredOption>,
    pub thinking_budgets: Option<ThinkingBudgets>,
}

impl AgentLoopConfig {
    pub fn new(model: Model, convert_to_llm: ConvertToLlmFn) -> Self {
        Self {
            step_recorder: None,
            recovery: None,
            model,
            convert_to_llm,
            transform_context: None,
            get_api_key: None,
            finish_turn: None,
            prepare_request: None,
            prepare_next_turn: None,
            get_steering_messages: None,
            get_follow_up_messages: None,
            tool_execution: None,
            before_tool_call: None,
            after_tool_call: None,
            missing_tool_error: None,
            api_key: None,
            env: None,
            on_payload: None,
            on_response: None,
            on_provider_stream_event: None,
            headers: None,
            identity: None,
            timeout_ms: None,
            max_retries: None,
            max_retry_delay_ms: None,
            temperature: None,
            sampling_params: None,
            max_tokens: None,
            transport: None,
            cache_retention: None,
            session_id: None,
            disable_continuation: None,
            metadata: None,
            tool_choice: None,
            reasoning: None,
            deferred: None,
            thinking_budgets: None,
        }
    }
}

/// Public snapshot of [`crate::Agent`] state.
#[derive(Clone)]
pub struct AgentState {
    /// Current system prompt replayed from the transcript's system messages.
    pub system_prompt: String,
    /// Active model used for future turns.
    pub model: Model,
    /// Requested reasoning level for future turns.
    pub thinking_level: ThinkingLevel,
    /// Executable tools (cloned slice).
    pub tools: Vec<Arc<dyn AgentTool>>,
    /// Conversation transcript (cloned slice).
    pub messages: Vec<AgentMessage>,
    /// True while the agent is processing a prompt or continuation (until `agent_end` listeners settle).
    pub is_streaming: bool,
    /// Partial assistant message for the current streamed response, if any.
    pub streaming_message: Option<AgentMessage>,
    /// Tool call IDs currently executing.
    pub pending_tool_calls: HashSet<String>,
    /// Error message from the most recent failed or aborted assistant turn, if any.
    pub error_message: Option<String>,
}

impl fmt::Debug for AgentState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let tool_names: Vec<&str> = self.tools.iter().map(|t| t.name()).collect();
        f.debug_struct("AgentState")
            .field("system_prompt", &self.system_prompt)
            .field("model", &self.model)
            .field("thinking_level", &self.thinking_level)
            .field("tools", &tool_names)
            .field("messages", &self.messages)
            .field("is_streaming", &self.is_streaming)
            .field("streaming_message", &self.streaming_message)
            .field("pending_tool_calls", &self.pending_tool_calls)
            .field("error_message", &self.error_message)
            .finish()
    }
}

/// Initial state for [`crate::Agent`].
#[derive(Clone, Default)]
pub struct AgentInitialState {
    pub system_prompt: Option<String>,
    pub model: Option<Model>,
    pub thinking_level: Option<ThinkingLevel>,
    pub tools: Option<Vec<Arc<dyn AgentTool>>>,
    pub messages: Option<Vec<AgentMessage>>,
}

/// Options for constructing an [`crate::Agent`].
#[derive(Clone, Default)]
pub struct AgentOptions {
    pub initial_state: Option<AgentInitialState>,
    pub convert_to_llm: Option<ConvertToLlmFn>,
    pub transform_context: Option<TransformContextFn>,
    pub stream_fn: Option<StreamFn>,
    pub get_api_key: Option<GetApiKeyFn>,
    pub on_payload: Option<OnPayloadCallback>,
    pub on_response: Option<OnResponseCallback>,
    pub on_provider_stream_event: Option<OnProviderStreamEventCallback>,
    pub before_tool_call: Option<BeforeToolCallHook>,
    pub after_tool_call: Option<AfterToolCallHook>,
    pub missing_tool_error: Option<MissingToolErrorFn>,
    pub finish_turn: Option<FinishTurnHook>,
    pub prepare_request: Option<PrepareRequestHook>,
    pub prepare_next_turn: Option<LegacyPrepareNextTurnHook>,
    pub prepare_next_turn_with_context: Option<PrepareNextTurnWithContextHook>,
    pub steering_mode: Option<QueueMode>,
    pub follow_up_mode: Option<QueueMode>,
    pub session_id: Option<String>,
    pub thinking_budgets: Option<ThinkingBudgets>,
    pub transport: Option<Transport>,
    pub max_retry_delay_ms: Option<u64>,
    pub tool_execution: Option<ToolExecutionMode>,
    pub identity: Option<ClientIdentity>,
}

/// Lifecycle events emitted by the Agent and low-level agent loop.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub enum AgentEvent {
    AgentStart,
    AgentEnd {
        messages: Vec<AgentMessage>,
    },
    TurnStart,
    TurnEnd {
        message: AgentMessage,
        #[serde(rename = "toolResults")]
        tool_results: Vec<ToolResultMessage>,
    },
    MessageStart {
        message: AgentMessage,
    },
    MessageUpdate {
        message: AgentMessage,
        #[serde(rename = "assistantMessageEvent")]
        assistant_message_event: AssistantMessageEvent,
    },
    MessageEnd {
        message: AgentMessage,
    },
    ToolExecutionStart {
        #[serde(rename = "toolCallId")]
        tool_call_id: String,
        #[serde(rename = "toolName")]
        tool_name: String,
        args: JsonValue,
    },
    ToolExecutionUpdate {
        #[serde(rename = "toolCallId")]
        tool_call_id: String,
        #[serde(rename = "toolName")]
        tool_name: String,
        args: JsonValue,
        #[serde(rename = "partialResult")]
        partial_result: AgentToolResult,
    },
    ToolExecutionEnd {
        #[serde(rename = "toolCallId")]
        tool_call_id: String,
        #[serde(rename = "toolName")]
        tool_name: String,
        result: AgentToolResult,
        #[serde(rename = "isError")]
        is_error: bool,
        #[serde(rename = "durationMs", skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
    },
}

impl AgentEvent {
    pub fn event_type(&self) -> &'static str {
        match self {
            AgentEvent::AgentStart => "agent_start",
            AgentEvent::AgentEnd { .. } => "agent_end",
            AgentEvent::TurnStart => "turn_start",
            AgentEvent::TurnEnd { .. } => "turn_end",
            AgentEvent::MessageStart { .. } => "message_start",
            AgentEvent::MessageUpdate { .. } => "message_update",
            AgentEvent::MessageEnd { .. } => "message_end",
            AgentEvent::ToolExecutionStart { .. } => "tool_execution_start",
            AgentEvent::ToolExecutionUpdate { .. } => "tool_execution_update",
            AgentEvent::ToolExecutionEnd { .. } => "tool_execution_end",
        }
    }
}
