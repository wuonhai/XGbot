//! Scriptable offline `FauxProvider` matching `pi-mono/packages/ai/src/providers/faux.ts`.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rand::Rng;

use crate::event_stream::{create_assistant_message_event_stream, AssistantMessageEventStream};
use crate::providers::{register_api_provider, unregister_api_providers, ApiProvider};
use crate::streaming_json::ToolCallArgumentsStream;
use crate::transcript::get_system_message_text;
use crate::types::{
    now_millis, AbortSignal, AssistantMessage, AssistantMessageEvent, CacheRetention, ContentBlock,
    DeferredHandle, JsonObject, Message, Model, ModelCost, ModelInputLimits, ModelInputModality,
    ProviderResponse, SimpleStreamOptions, StopReason, StreamOptions, TextContent, ThinkingContent,
    ToolCall, ToolResultMessage, TranscriptContext, Usage, UsageCost, UserContent,
    UserContentBlock,
};

const DEFAULT_API: &str = "faux";
const DEFAULT_PROVIDER: &str = "faux";
const DEFAULT_MODEL_ID: &str = "faux-1";
const DEFAULT_MODEL_NAME: &str = "Faux Model";
const DEFAULT_BASE_URL: &str = "http://localhost:0";
const DEFAULT_MIN_TOKEN_SIZE: usize = 3;
const DEFAULT_MAX_TOKEN_SIZE: usize = 5;

#[derive(Debug, Clone, Default)]
pub struct FauxModelDefinition {
    pub id: String,
    pub name: Option<String>,
    pub reasoning: Option<bool>,
    pub input: Option<Vec<ModelInputModality>>,
    pub input_limits: Option<ModelInputLimits>,
    pub cost: Option<ModelCost>,
    pub context_window: Option<u64>,
    pub max_tokens: Option<u64>,
    pub rank: Option<i32>,
    pub label: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct FauxAssistantMessageOptions {
    pub stop_reason: Option<StopReason>,
    pub deferred: Option<DeferredHandle>,
    pub error_message: Option<String>,
    pub response_id: Option<String>,
    pub timestamp: Option<u64>,
}

#[derive(Debug, Clone, Default)]
pub struct FauxProviderState {
    pub call_count: usize,
    pub deferred_fetch_count: usize,
    pub cancelled_deferred: Vec<DeferredHandle>,
}

pub type FauxAsyncFactory = Arc<
    dyn Fn(
            TranscriptContext,
            Option<SimpleStreamOptions>,
            FauxProviderState,
            Model,
        ) -> Pin<Box<dyn Future<Output = Result<AssistantMessage, String>> + Send>>
        + Send
        + Sync,
>;

pub enum FauxResponseStep {
    Message(Box<AssistantMessage>),
    Factory(FauxAsyncFactory),
}

impl FauxResponseStep {
    pub fn from_sync<F>(f: F) -> Self
    where
        F: Fn(
                &TranscriptContext,
                Option<&SimpleStreamOptions>,
                &FauxProviderState,
                &Model,
            ) -> Result<AssistantMessage, String>
            + Send
            + Sync
            + 'static,
    {
        let f = Arc::new(f);
        Self::Factory(Arc::new(move |ctx, opts, state, model| {
            let f = Arc::clone(&f);
            Box::pin(async move { f(&ctx, opts.as_ref(), &state, &model) })
        }))
    }

    pub fn from_async<F, Fut>(f: F) -> Self
    where
        F: Fn(TranscriptContext, Option<SimpleStreamOptions>, FauxProviderState, Model) -> Fut
            + Send
            + Sync
            + 'static,
        Fut: Future<Output = Result<AssistantMessage, String>> + Send + 'static,
    {
        let f = Arc::new(f);
        Self::Factory(Arc::new(move |ctx, opts, state, model| {
            let f = Arc::clone(&f);
            Box::pin(async move { f(ctx, opts, state, model).await })
        }))
    }
}

impl From<AssistantMessage> for FauxResponseStep {
    fn from(msg: AssistantMessage) -> Self {
        Self::Message(Box::new(msg))
    }
}

#[derive(Debug, Clone, Default)]
pub struct FauxTokenSize {
    pub min: Option<usize>,
    pub max: Option<usize>,
}

#[derive(Debug, Clone, Default)]
pub struct FauxDeferredConfig {
    pub pending_fetches: Option<usize>,
    pub poll_after_ms: Option<u64>,
}

#[derive(Debug, Clone, Default)]
pub struct RegisterFauxProviderOptions {
    pub api: Option<String>,
    pub provider: Option<String>,
    pub models: Option<Vec<FauxModelDefinition>>,
    pub deferred: Option<FauxDeferredConfig>,
    pub tokens_per_second: Option<f64>,
    pub token_size: Option<FauxTokenSize>,
}

fn random_id(prefix: &str) -> String {
    format!("{prefix}:{}:{}", now_millis(), uuid::Uuid::new_v4().simple())
}

pub fn faux_text(text: impl Into<String>) -> ContentBlock {
    ContentBlock::Text(TextContent::new(text))
}

pub fn faux_thinking(thinking: impl Into<String>) -> ContentBlock {
    ContentBlock::Thinking(ThinkingContent::new(thinking))
}

pub fn faux_tool_call(
    name: impl Into<String>,
    arguments: JsonObject,
    id: Option<String>,
) -> ContentBlock {
    ContentBlock::ToolCall(ToolCall::new(
        id.unwrap_or_else(|| random_id("tool")),
        name,
        arguments,
    ))
}

pub fn faux_text_block(text: impl Into<String>) -> TextContent {
    TextContent::new(text)
}

pub fn faux_thinking_block(thinking: impl Into<String>) -> ThinkingContent {
    ThinkingContent::new(thinking)
}

pub fn faux_tool_call_block(
    name: impl Into<String>,
    arguments: JsonObject,
    id: Option<String>,
) -> ToolCall {
    ToolCall::new(id.unwrap_or_else(|| random_id("tool")), name, arguments)
}

pub fn faux_assistant_message(
    content: Vec<ContentBlock>,
    options: FauxAssistantMessageOptions,
) -> AssistantMessage {
    AssistantMessage {
        content,
        api: DEFAULT_API.to_string(),
        provider: DEFAULT_PROVIDER.to_string(),
        model: DEFAULT_MODEL_ID.to_string(),
        response_model: None,
        response_id: options.response_id,
        provider_thinking_level: None,
        thinking_level: None,
        diagnostics: None,
        usage: Usage::default(),
        stop_reason: options.stop_reason.unwrap_or(StopReason::Stop),
        deferred: options.deferred,
        error_message: options.error_message,
        raw_stop_reason: None,
        end_turn: None,
        timestamp: options.timestamp.unwrap_or_else(now_millis),
        duration_ms: None,
    }
}

pub fn faux_assistant_text(text: impl Into<String>) -> AssistantMessage {
    faux_assistant_message(vec![faux_text(text)], FauxAssistantMessageOptions::default())
}

fn estimate_tokens(text: &str) -> u64 {
    (text.encode_utf16().count() as u64).div_ceil(4)
}

fn user_blocks_to_text(blocks: &[UserContentBlock]) -> String {
    blocks
        .iter()
        .map(|b| match b {
            UserContentBlock::Text(t) => t.text.clone(),
            UserContentBlock::Image(img) => format!("[image:{}:{}]", img.mime_type, img.data.len()),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn user_content_to_text(content: &UserContent) -> String {
    match content {
        UserContent::Text(s) => s.clone(),
        UserContent::Blocks(blocks) => user_blocks_to_text(blocks),
    }
}

fn assistant_content_to_text(content: &[ContentBlock]) -> String {
    content
        .iter()
        .map(|b| match b {
            ContentBlock::Text(t) => t.text.clone(),
            ContentBlock::Thinking(th) => th.thinking.clone(),
            ContentBlock::ToolCall(tc) => format!(
                "{}:{}",
                tc.name,
                serde_json::to_string(&tc.arguments).unwrap_or_else(|_| "{}".to_string())
            ),
            ContentBlock::Image(img) => format!("[image:{}:{}]", img.mime_type, img.data.len()),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn tool_result_to_text(message: &ToolResultMessage) -> String {
    let mut parts = vec![message.tool_name.clone()];
    for block in &message.content {
        parts.push(user_blocks_to_text(std::slice::from_ref(block)));
    }
    parts.join("\n")
}

fn message_to_text(message: &Message) -> String {
    match message {
        Message::System(sys) => {
            let mut parts = Vec::new();
            let base = get_system_message_text(sys);
            if !base.is_empty() {
                parts.push(base);
            }
            if let Some(removed) = &sys.tools_removed {
                for t in removed {
                    parts.push(format!(
                        "tool-:{}",
                        serde_json::to_string(t).unwrap_or_default()
                    ));
                }
            }
            if let Some(added) = &sys.tools_added {
                for t in added {
                    parts.push(format!(
                        "tool+:{}",
                        serde_json::to_string(t).unwrap_or_default()
                    ));
                }
            }
            parts.join("\n")
        }
        Message::User(u) => user_content_to_text(&u.content),
        Message::Assistant(a) => assistant_content_to_text(&a.content),
        Message::ToolResult(tr) => tool_result_to_text(tr),
    }
}

fn joined_len_utf16(messages: &[String], count: usize) -> usize {
    let mut len = if count > 0 { (count - 1) * 2 } else { 0 };
    for m in messages.iter().take(count) {
        len += m.encode_utf16().count();
    }
    len
}

fn common_prefix_len_utf16(a: &str, b: &str) -> usize {
    a.encode_utf16()
        .zip(b.encode_utf16())
        .take_while(|(x, y)| x == y)
        .count()
}

fn common_prompt_prefix_len(previous: &[String], current: &[String]) -> usize {
    let mut idx = 0usize;
    while idx < previous.len() && idx < current.len() && previous[idx] == current[idx] {
        idx += 1;
    }
    let rest = |msgs: &[String]| -> String {
        if idx == msgs.len() {
            String::new()
        } else {
            let joined = msgs[idx..].join("\n\n");
            if idx > 0 {
                format!("\n\n{joined}")
            } else {
                joined
            }
        }
    };
    joined_len_utf16(previous, idx) + common_prefix_len_utf16(&rest(previous), &rest(current))
}

fn with_usage_estimate(
    mut message: AssistantMessage,
    context: &TranscriptContext,
    options: Option<&StreamOptions>,
    prompt_cache: &Mutex<HashMap<String, Vec<String>>>,
) -> AssistantMessage {
    let prompt: Vec<String> = context
        .messages
        .iter()
        .map(|m| format!("{}:{}", m.role(), message_to_text(m)))
        .collect();
    let prompt_len = joined_len_utf16(&prompt, prompt.len());
    let prompt_tokens = (prompt_len as u64).div_ceil(4);
    let output_tokens = estimate_tokens(&assistant_content_to_text(&message.content));

    let mut input = prompt_tokens;
    let mut cache_read = 0u64;
    let mut cache_write = 0u64;

    let session_id = options.and_then(|o| o.session_id.as_deref());
    let retention = options.and_then(|o| o.cache_retention);

    if let Some(sid) = session_id {
        if retention != Some(CacheRetention::None) {
            let mut cache = prompt_cache.lock().expect("faux prompt cache lock");
            if let Some(prev) = cache.get(sid) {
                let cached_chars = common_prompt_prefix_len(prev, &prompt);
                cache_read = (cached_chars as u64).div_ceil(4);
                cache_write = prompt_tokens.saturating_sub(cache_read);
            } else {
                cache_write = prompt_tokens;
            }
            input = 0;
            cache.insert(sid.to_string(), prompt);
        }
    }

    message.usage = Usage {
        input,
        output: output_tokens,
        cache_read,
        cache_write,
        cache_write_1h: None,
        reasoning: None,
        image_output: None,
        total_tokens: input + output_tokens + cache_read + cache_write,
        cost: UsageCost::default(),
    };
    message
}

fn split_string_by_token_size(text: &str, min_tok: usize, max_tok: usize) -> Vec<String> {
    if text.is_empty() {
        return vec![String::new()];
    }
    let chars: Vec<char> = text.chars().collect();
    let mut chunks = Vec::new();
    let mut rng = rand::thread_rng();
    let mut idx = 0usize;
    while idx < chars.len() {
        let tok_size = if min_tok == max_tok {
            min_tok
        } else {
            rng.gen_range(min_tok..=max_tok)
        };
        let char_size = (tok_size * 4).max(1);
        let end = (idx + char_size).min(chars.len());
        chunks.push(chars[idx..end].iter().collect());
        idx = end;
    }
    chunks
}

fn create_error_message(error: &str, api: &str, provider: &str, model_id: &str) -> AssistantMessage {
    AssistantMessage {
        content: Vec::new(),
        api: api.to_string(),
        provider: provider.to_string(),
        model: model_id.to_string(),
        response_model: None,
        response_id: None,
        provider_thinking_level: None,
        thinking_level: None,
        diagnostics: None,
        usage: Usage::default(),
        stop_reason: StopReason::Error,
        deferred: None,
        error_message: Some(error.to_string()),
        raw_stop_reason: None,
        end_turn: None,
        timestamp: now_millis(),
        duration_ms: None,
    }
}

fn create_aborted_message(partial: &AssistantMessage) -> AssistantMessage {
    let mut msg = partial.clone();
    msg.stop_reason = StopReason::Aborted;
    msg.error_message = Some("Request was aborted".to_string());
    msg.timestamp = now_millis();
    msg
}

async fn schedule_chunk(chunk: &str, tokens_per_second: Option<f64>) {
    match tokens_per_second {
        Some(tps) if tps > 0.0 => {
            let delay_ms = ((estimate_tokens(chunk) as f64) / tps) * 1000.0;
            tokio::time::sleep(Duration::from_millis(delay_ms.max(1.0) as u64)).await;
        }
        _ => {
            tokio::task::yield_now().await;
        }
    }
}

async fn stream_with_deltas(
    stream: &AssistantMessageEventStream,
    message: AssistantMessage,
    min_token_size: usize,
    max_token_size: usize,
    tokens_per_second: Option<f64>,
    signal: Option<&AbortSignal>,
) -> Result<(), String> {
    let mut partial = message.clone();
    partial.content.clear();
    partial.stop_reason = StopReason::Pending;

    if signal.is_some_and(AbortSignal::is_aborted) {
        let aborted = create_aborted_message(&partial);
        stream.push(AssistantMessageEvent::Error {
            reason: StopReason::Aborted,
            error: aborted.clone(),
        });
        stream.end(Some(aborted));
        return Ok(());
    }

    stream.push(AssistantMessageEvent::Start {
        partial: partial.clone(),
    });

    for (index, block) in message.content.iter().enumerate() {
        if signal.is_some_and(AbortSignal::is_aborted) {
            let aborted = create_aborted_message(&partial);
            stream.push(AssistantMessageEvent::Error {
                reason: StopReason::Aborted,
                error: aborted.clone(),
            });
            stream.end(Some(aborted));
            return Ok(());
        }

        match block {
            ContentBlock::Thinking(th) => {
                partial
                    .content
                    .push(ContentBlock::Thinking(ThinkingContent::new("")));
                stream.push(AssistantMessageEvent::ThinkingStart {
                    content_index: index,
                    partial: partial.clone(),
                });
                for chunk in split_string_by_token_size(&th.thinking, min_token_size, max_token_size)
                {
                    schedule_chunk(&chunk, tokens_per_second).await;
                    if signal.is_some_and(AbortSignal::is_aborted) {
                        let aborted = create_aborted_message(&partial);
                        stream.push(AssistantMessageEvent::Error {
                            reason: StopReason::Aborted,
                            error: aborted.clone(),
                        });
                        stream.end(Some(aborted));
                        return Ok(());
                    }
                    if let ContentBlock::Thinking(t) = &mut partial.content[index] {
                        t.thinking.push_str(&chunk);
                    }
                    stream.push(AssistantMessageEvent::ThinkingDelta {
                        content_index: index,
                        delta: chunk,
                        partial: partial.clone(),
                    });
                }
                stream.push(AssistantMessageEvent::ThinkingEnd {
                    content_index: index,
                    content: th.thinking.clone(),
                    partial: partial.clone(),
                });
            }
            ContentBlock::Text(t) => {
                partial.content.push(ContentBlock::Text(TextContent::new("")));
                stream.push(AssistantMessageEvent::TextStart {
                    content_index: index,
                    partial: partial.clone(),
                });
                for chunk in split_string_by_token_size(&t.text, min_token_size, max_token_size) {
                    schedule_chunk(&chunk, tokens_per_second).await;
                    if signal.is_some_and(AbortSignal::is_aborted) {
                        let aborted = create_aborted_message(&partial);
                        stream.push(AssistantMessageEvent::Error {
                            reason: StopReason::Aborted,
                            error: aborted.clone(),
                        });
                        stream.end(Some(aborted));
                        return Ok(());
                    }
                    if let ContentBlock::Text(pt) = &mut partial.content[index] {
                        pt.text.push_str(&chunk);
                    }
                    stream.push(AssistantMessageEvent::TextDelta {
                        content_index: index,
                        delta: chunk,
                        partial: partial.clone(),
                    });
                }
                stream.push(AssistantMessageEvent::TextEnd {
                    content_index: index,
                    content: t.text.clone(),
                    partial: partial.clone(),
                });
            }
            ContentBlock::ToolCall(tc) => {
                partial.content.push(ContentBlock::ToolCall(ToolCall::new(
                    tc.id.clone(),
                    tc.name.clone(),
                    JsonObject::new(),
                )));
                stream.push(AssistantMessageEvent::ToolcallStart {
                    content_index: index,
                    partial: partial.clone(),
                });
                let mut tool_args = ToolCallArgumentsStream::new();
                let args_json =
                    serde_json::to_string(&tc.arguments).unwrap_or_else(|_| "{}".to_string());
                for chunk in split_string_by_token_size(&args_json, min_token_size, max_token_size) {
                    schedule_chunk(&chunk, tokens_per_second).await;
                    if signal.is_some_and(AbortSignal::is_aborted) {
                        let aborted = create_aborted_message(&partial);
                        stream.push(AssistantMessageEvent::Error {
                            reason: StopReason::Aborted,
                            error: aborted.clone(),
                        });
                        stream.end(Some(aborted));
                        return Ok(());
                    }
                    let partial_args = tool_args.append(&chunk).clone();
                    if let ContentBlock::ToolCall(ptc) = &mut partial.content[index] {
                        ptc.arguments = partial_args;
                    }
                    stream.push(AssistantMessageEvent::ToolcallDelta {
                        content_index: index,
                        delta: chunk,
                        partial: partial.clone(),
                    });
                }
                if let ContentBlock::ToolCall(ptc) = &mut partial.content[index] {
                    ptc.arguments = tc.arguments.clone();
                }
                stream.push(AssistantMessageEvent::ToolcallEnd {
                    content_index: index,
                    tool_call: tc.clone(),
                    partial: partial.clone(),
                });
            }
            ContentBlock::Image(img) => {
                partial.content.push(ContentBlock::Image(img.clone()));
            }
        }
    }

    if message.stop_reason == StopReason::Pending {
        return Err("Faux response ended without a stop reason".to_string());
    }
    if matches!(message.stop_reason, StopReason::Error | StopReason::Aborted) {
        stream.push(AssistantMessageEvent::Error {
            reason: message.stop_reason,
            error: message.clone(),
        });
        stream.end(Some(message));
        return Ok(());
    }

    stream.push(AssistantMessageEvent::Done {
        reason: message.stop_reason,
        message: message.clone(),
    });
    stream.end(Some(message));
    Ok(())
}

struct FauxCore {
    api: String,
    provider: String,
    min_token_size: usize,
    max_token_size: usize,
    tokens_per_second: Option<f64>,
    state: Arc<Mutex<FauxProviderState>>,
    pending_responses: Arc<Mutex<VecDeque<FauxResponseStep>>>,
    prompt_cache: Arc<Mutex<HashMap<String, Vec<String>>>>,
}

impl FauxCore {
    fn run_stream(
        &self,
        request_model: &Model,
        context: &TranscriptContext,
        simple_options: Option<&SimpleStreamOptions>,
        base_options: Option<&StreamOptions>,
    ) -> AssistantMessageEventStream {
        let outer = create_assistant_message_event_stream();
        let step = {
            let mut q = self.pending_responses.lock().expect("faux queue lock");
            q.pop_front()
        };
        let state_snapshot = {
            let mut st = self.state.lock().expect("faux state lock");
            st.call_count += 1;
            st.clone()
        };

        let outer_clone = outer.clone();
        let api = self.api.clone();
        let provider = self.provider.clone();
        let min_token_size = self.min_token_size;
        let max_token_size = self.max_token_size;
        let tokens_per_second = self.tokens_per_second;
        let prompt_cache = Arc::clone(&self.prompt_cache);
        let model = request_model.clone();
        let ctx = context.clone();
        let simple_opts = simple_options.cloned();
        let stream_opts = base_options
            .cloned()
            .or_else(|| simple_opts.as_ref().map(|o| o.base.clone()));

        tokio::spawn(async move {
            if let Some(on_resp) = stream_opts.as_ref().and_then(|o| o.on_response.as_ref()) {
                on_resp(
                    ProviderResponse {
                        status: 200,
                        headers: HashMap::new(),
                    },
                    &model,
                );
            }

            let Some(step) = step else {
                let mut err = create_error_message(
                    "No more faux responses queued",
                    &api,
                    &provider,
                    &model.id,
                );
                err = with_usage_estimate(err, &ctx, stream_opts.as_ref(), &prompt_cache);
                outer_clone.push(AssistantMessageEvent::Error {
                    reason: StopReason::Error,
                    error: err.clone(),
                });
                outer_clone.end(Some(err));
                return;
            };

            let resolved_res = match step {
                FauxResponseStep::Message(msg) => Ok(*msg),
                FauxResponseStep::Factory(f) => {
                    f(ctx.clone(), simple_opts.clone(), state_snapshot, model.clone()).await
                }
            };

            let mut msg = match resolved_res {
                Ok(m) => m,
                Err(e) => {
                    let err = create_error_message(&e, &api, &provider, &model.id);
                    outer_clone.push(AssistantMessageEvent::Error {
                        reason: StopReason::Error,
                        error: err.clone(),
                    });
                    outer_clone.end(Some(err));
                    return;
                }
            };

            msg.api = api.clone();
            msg.provider = provider.clone();
            msg.model = model.id.clone();
            msg = with_usage_estimate(msg, &ctx, stream_opts.as_ref(), &prompt_cache);

            let signal = stream_opts.as_ref().and_then(|o| o.signal.as_ref());
            if let Err(e) = stream_with_deltas(
                &outer_clone,
                msg,
                min_token_size,
                max_token_size,
                tokens_per_second,
                signal,
            )
            .await
            {
                let err = create_error_message(&e, &api, &provider, &model.id);
                outer_clone.push(AssistantMessageEvent::Error {
                    reason: StopReason::Error,
                    error: err.clone(),
                });
                outer_clone.end(Some(err));
            }
        });

        outer
    }
}

struct FauxApiProvider {
    core: Arc<FauxCore>,
}

impl ApiProvider for FauxApiProvider {
    fn api(&self) -> &str {
        &self.core.api
    }

    fn stream(
        &self,
        model: &Model,
        context: &TranscriptContext,
        options: Option<&StreamOptions>,
    ) -> AssistantMessageEventStream {
        self.core.run_stream(model, context, None, options)
    }

    fn stream_simple(
        &self,
        model: &Model,
        context: &TranscriptContext,
        options: Option<&SimpleStreamOptions>,
    ) -> AssistantMessageEventStream {
        self.core
            .run_stream(model, context, options, options.map(|o| &o.base))
    }
}

pub struct FauxProviderRegistration {
    pub api: String,
    pub models: Vec<Model>,
    pub(crate) state: Arc<Mutex<FauxProviderState>>,
    pub(crate) pending_responses: Arc<Mutex<VecDeque<FauxResponseStep>>>,
    pub(crate) source_id: String,
}

impl FauxProviderRegistration {
    pub fn get_model(&self) -> Model {
        self.models[0].clone()
    }

    pub fn get_model_by_id(&self, model_id: &str) -> Option<Model> {
        self.models.iter().find(|m| m.id == model_id).cloned()
    }

    pub fn state(&self) -> FauxProviderState {
        self.state.lock().expect("faux state lock").clone()
    }

    pub fn set_responses(&self, responses: Vec<FauxResponseStep>) {
        let mut q = self.pending_responses.lock().expect("faux queue lock");
        *q = responses.into();
    }

    pub fn append_responses(&self, responses: Vec<FauxResponseStep>) {
        let mut q = self.pending_responses.lock().expect("faux queue lock");
        q.extend(responses);
    }

    pub fn get_pending_response_count(&self) -> usize {
        self.pending_responses.lock().expect("faux queue lock").len()
    }

    pub fn unregister(&self) {
        unregister_api_providers(&self.source_id);
    }
}

pub fn register_faux_provider(options: RegisterFauxProviderOptions) -> FauxProviderRegistration {
    let api = options.api.unwrap_or_else(|| random_id(DEFAULT_API));
    let provider = options
        .provider
        .unwrap_or_else(|| DEFAULT_PROVIDER.to_string());
    let req_min = options
        .token_size
        .as_ref()
        .and_then(|t| t.min)
        .unwrap_or(DEFAULT_MIN_TOKEN_SIZE);
    let req_max = options
        .token_size
        .as_ref()
        .and_then(|t| t.max)
        .unwrap_or(DEFAULT_MAX_TOKEN_SIZE);
    let min_token_size = 1.max(req_min.min(req_max));
    let max_token_size = min_token_size.max(req_max);

    let defs = match options.models {
        Some(list) if !list.is_empty() => list,
        _ => vec![FauxModelDefinition {
            id: DEFAULT_MODEL_ID.to_string(),
            name: Some(DEFAULT_MODEL_NAME.to_string()),
            reasoning: Some(false),
            input: Some(vec![ModelInputModality::Text, ModelInputModality::Image]),
            cost: Some(ModelCost::default()),
            context_window: Some(128_000),
            max_tokens: Some(16_384),
            ..Default::default()
        }],
    };

    let models: Vec<Model> = defs
        .into_iter()
        .map(|d| Model {
            name: d.name.unwrap_or_else(|| d.id.clone()),
            id: d.id,
            api: api.clone(),
            provider: provider.clone(),
            base_url: DEFAULT_BASE_URL.to_string(),
            reasoning: d.reasoning.unwrap_or(false),
            input: d
                .input
                .unwrap_or_else(|| vec![ModelInputModality::Text, ModelInputModality::Image]),
            input_limits: d.input_limits,
            cost: d.cost.unwrap_or_default(),
            context_window: d.context_window.unwrap_or(128_000),
            max_tokens: d.max_tokens.unwrap_or(16_384),
            rank: d.rank,
            label: d.label,
            ..Default::default()
        })
        .collect();

    let state = Arc::new(Mutex::new(FauxProviderState::default()));
    let pending_responses = Arc::new(Mutex::new(VecDeque::new()));
    let core = Arc::new(FauxCore {
        api: api.clone(),
        provider,
        min_token_size,
        max_token_size,
        tokens_per_second: options.tokens_per_second,
        state: Arc::clone(&state),
        pending_responses: Arc::clone(&pending_responses),
        prompt_cache: Arc::new(Mutex::new(HashMap::new())),
    });

    let source_id = format!("faux-provider-{}", uuid::Uuid::new_v4().simple());
    register_api_provider(Arc::new(FauxApiProvider { core }), Some(source_id.clone()));

    FauxProviderRegistration {
        api,
        models,
        state,
        pending_responses,
        source_id,
    }
}
