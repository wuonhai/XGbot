//! SSE proxy stream client matching `pi-mono/packages/agent/src/proxy.ts`.

use std::collections::HashMap;

use futures_util::StreamExt;
use pi_ai::{
    create_assistant_message_event_stream, now_millis, AbortSignal, AssistantMessage,
    AssistantMessageEvent, AssistantMessageEventStream, CacheRetention, ContentBlock, JsonObject,
    JsonValue, Model, ProviderHeaders, SamplingParams, StopReason, StreamingJsonParser,
    TextContent, ThinkingBudgets, ThinkingContent, ThinkingLevel, ToolCall, TranscriptContext,
    Transport, Usage,
};
use serde::{Deserialize, Serialize};

/// Bandwidth-stripped SSE proxy wire events reconstructed client-side.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ProxyAssistantMessageEvent {
    Start,
    TextStart {
        #[serde(rename = "contentIndex")]
        content_index: usize,
    },
    TextDelta {
        #[serde(rename = "contentIndex")]
        content_index: usize,
        delta: String,
    },
    TextEnd {
        #[serde(rename = "contentIndex")]
        content_index: usize,
        #[serde(rename = "contentSignature", skip_serializing_if = "Option::is_none")]
        content_signature: Option<String>,
    },
    ThinkingStart {
        #[serde(rename = "contentIndex")]
        content_index: usize,
    },
    ThinkingDelta {
        #[serde(rename = "contentIndex")]
        content_index: usize,
        delta: String,
    },
    ThinkingEnd {
        #[serde(rename = "contentIndex")]
        content_index: usize,
        #[serde(rename = "contentSignature", skip_serializing_if = "Option::is_none")]
        content_signature: Option<String>,
    },
    #[serde(rename = "toolcall_start")]
    ToolcallStart {
        #[serde(rename = "contentIndex")]
        content_index: usize,
        id: String,
        #[serde(rename = "toolName")]
        tool_name: String,
    },
    #[serde(rename = "toolcall_delta")]
    ToolcallDelta {
        #[serde(rename = "contentIndex")]
        content_index: usize,
        delta: String,
    },
    #[serde(rename = "toolcall_end")]
    ToolcallEnd {
        #[serde(rename = "contentIndex")]
        content_index: usize,
        #[serde(rename = "toolCall")]
        tool_call: ToolCall,
    },
    Done {
        reason: StopReason,
        usage: Usage,
        #[serde(rename = "providerThinkingLevel", skip_serializing_if = "Option::is_none")]
        provider_thinking_level: Option<String>,
    },
    Error {
        reason: StopReason,
        #[serde(rename = "errorMessage", skip_serializing_if = "Option::is_none")]
        error_message: Option<String>,
        usage: Usage,
        #[serde(rename = "providerThinkingLevel", skip_serializing_if = "Option::is_none")]
        provider_thinking_level: Option<String>,
    },
}

/// Options for [`stream_proxy`].
#[derive(Debug, Clone, Default)]
pub struct ProxyStreamOptions {
    pub auth_token: String,
    pub proxy_url: String,
    pub signal: Option<AbortSignal>,
    pub temperature: Option<f64>,
    pub sampling_params: Option<SamplingParams>,
    pub max_tokens: Option<u64>,
    pub reasoning: Option<ThinkingLevel>,
    pub cache_retention: Option<CacheRetention>,
    pub session_id: Option<String>,
    pub disable_continuation: Option<bool>,
    pub headers: Option<ProviderHeaders>,
    pub metadata: Option<JsonObject>,
    pub transport: Option<Transport>,
    pub thinking_budgets: Option<ThinkingBudgets>,
    pub max_retry_delay_ms: Option<u64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ProxySerializableStreamOptions<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sampling_params: Option<&'a SamplingParams>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<ThinkingLevel>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_retention: Option<CacheRetention>,
    #[serde(skip_serializing_if = "Option::is_none")]
    session_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    disable_continuation: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    headers: Option<&'a ProviderHeaders>,
    #[serde(skip_serializing_if = "Option::is_none")]
    metadata: Option<&'a JsonObject>,
    #[serde(skip_serializing_if = "Option::is_none")]
    transport: Option<Transport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking_budgets: Option<&'a ThinkingBudgets>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_retry_delay_ms: Option<u64>,
}

#[derive(Serialize)]
struct ProxyRequestBody<'a> {
    model: &'a Model,
    context: &'a TranscriptContext,
    options: ProxySerializableStreamOptions<'a>,
}

fn build_proxy_request_options(options: &ProxyStreamOptions) -> ProxySerializableStreamOptions<'_> {
    ProxySerializableStreamOptions {
        temperature: options.temperature,
        sampling_params: options.sampling_params.as_ref(),
        max_tokens: options.max_tokens,
        reasoning: options.reasoning,
        cache_retention: options.cache_retention,
        session_id: options.session_id.as_deref(),
        disable_continuation: options.disable_continuation,
        headers: options.headers.as_ref(),
        metadata: options.metadata.as_ref(),
        transport: options.transport,
        thinking_budgets: options.thinking_budgets.as_ref(),
        max_retry_delay_ms: options.max_retry_delay_ms,
    }
}

/// Decode complete UTF-8 prefix from `pending` bytes, keeping any incomplete trailing sequence in `pending`.
fn decode_utf8_stream(pending: &mut Vec<u8>, chunk: &[u8]) -> String {
    pending.extend_from_slice(chunk);
    match std::str::from_utf8(pending) {
        Ok(valid) => {
            let s = valid.to_string();
            pending.clear();
            s
        }
        Err(err) => {
            let valid_up_to = err.valid_up_to();
            let mut out = String::from_utf8(pending[..valid_up_to].to_vec()).unwrap_or_default();
            if let Some(error_len) = err.error_len() {
                // Invalid UTF-8 bytes; replace and continue decoding remainder.
                out.push('\u{FFFD}');
                let rest = pending.split_off(valid_up_to + error_len);
                pending.clear();
                if !rest.is_empty() {
                    out.push_str(&decode_utf8_stream(pending, &rest));
                }
            } else {
                // Incomplete trailing multi-byte sequence; keep in `pending`.
                let rem = pending.split_off(valid_up_to);
                *pending = rem;
            }
            out
        }
    }
}

fn set_content_slot(content: &mut Vec<ContentBlock>, index: usize, block: ContentBlock) {
    if index < content.len() {
        content[index] = block;
    } else {
        while content.len() < index {
            content.push(ContentBlock::Text(TextContent::new("")));
        }
        content.push(block);
    }
}

struct ProxyToolArgumentsState {
    parser: StreamingJsonParser,
    total_bytes: usize,
    copy_credit: usize,
}

impl ProxyToolArgumentsState {
    fn new() -> Self {
        Self {
            parser: StreamingJsonParser::new(),
            total_bytes: 0,
            copy_credit: 4096,
        }
    }

    fn append(&mut self, delta: &str) -> Option<JsonObject> {
        self.total_bytes = self.total_bytes.saturating_add(delta.len());
        self.copy_credit = self
            .copy_credit
            .saturating_add(delta.len().saturating_mul(8));
        self.parser.append(delta);

        let should_refresh =
            self.total_bytes <= 4096 || self.copy_credit >= self.total_bytes || delta.contains('}');
        if !should_refresh {
            return None;
        }
        self.copy_credit = self.copy_credit.saturating_sub(self.total_bytes);
        match self.parser.snapshot_ref() {
            Some(JsonValue::Object(map)) => Some(map.clone()),
            _ => Some(JsonObject::new()),
        }
    }
}

fn process_proxy_event(
    proxy_event: ProxyAssistantMessageEvent,
    partial: &mut AssistantMessage,
    tool_arguments: &mut HashMap<usize, ProxyToolArgumentsState>,
) -> Result<Option<AssistantMessageEvent>, String> {
    match proxy_event {
        ProxyAssistantMessageEvent::Start => Ok(Some(AssistantMessageEvent::Start {
            partial: partial.clone(),
        })),

        ProxyAssistantMessageEvent::TextStart { content_index } => {
            set_content_slot(
                &mut partial.content,
                content_index,
                ContentBlock::Text(TextContent::new("")),
            );
            Ok(Some(AssistantMessageEvent::TextStart {
                content_index,
                partial: partial.clone(),
            }))
        }

        ProxyAssistantMessageEvent::TextDelta {
            content_index,
            delta,
        } => {
            if let Some(ContentBlock::Text(text)) = partial.content.get_mut(content_index) {
                text.text.push_str(&delta);
                Ok(Some(AssistantMessageEvent::TextDelta {
                    content_index,
                    delta,
                    partial: partial.clone(),
                }))
            } else {
                Err("Received text_delta for non-text content".to_string())
            }
        }

        ProxyAssistantMessageEvent::TextEnd {
            content_index,
            content_signature,
        } => {
            if let Some(ContentBlock::Text(text)) = partial.content.get_mut(content_index) {
                text.text_signature = content_signature;
                let final_text = text.text.clone();
                Ok(Some(AssistantMessageEvent::TextEnd {
                    content_index,
                    content: final_text,
                    partial: partial.clone(),
                }))
            } else {
                Err("Received text_end for non-text content".to_string())
            }
        }

        ProxyAssistantMessageEvent::ThinkingStart { content_index } => {
            set_content_slot(
                &mut partial.content,
                content_index,
                ContentBlock::Thinking(ThinkingContent::new("")),
            );
            Ok(Some(AssistantMessageEvent::ThinkingStart {
                content_index,
                partial: partial.clone(),
            }))
        }

        ProxyAssistantMessageEvent::ThinkingDelta {
            content_index,
            delta,
        } => {
            if let Some(ContentBlock::Thinking(th)) = partial.content.get_mut(content_index) {
                th.thinking.push_str(&delta);
                Ok(Some(AssistantMessageEvent::ThinkingDelta {
                    content_index,
                    delta,
                    partial: partial.clone(),
                }))
            } else {
                Err("Received thinking_delta for non-thinking content".to_string())
            }
        }

        ProxyAssistantMessageEvent::ThinkingEnd {
            content_index,
            content_signature,
        } => {
            if let Some(ContentBlock::Thinking(th)) = partial.content.get_mut(content_index) {
                th.thinking_signature = content_signature;
                let final_thinking = th.thinking.clone();
                Ok(Some(AssistantMessageEvent::ThinkingEnd {
                    content_index,
                    content: final_thinking,
                    partial: partial.clone(),
                }))
            } else {
                Err("Received thinking_end for non-thinking content".to_string())
            }
        }

        ProxyAssistantMessageEvent::ToolcallStart {
            content_index,
            id,
            tool_name,
        } => {
            set_content_slot(
                &mut partial.content,
                content_index,
                ContentBlock::ToolCall(ToolCall::new(id, tool_name, JsonObject::new())),
            );
            tool_arguments.insert(content_index, ProxyToolArgumentsState::new());
            Ok(Some(AssistantMessageEvent::ToolcallStart {
                content_index,
                partial: partial.clone(),
            }))
        }

        ProxyAssistantMessageEvent::ToolcallDelta {
            content_index,
            delta,
        } => {
            let Some(args_state) = tool_arguments.get_mut(&content_index) else {
                return Err("Received toolcall_delta for non-toolCall content".to_string());
            };
            if let Some(ContentBlock::ToolCall(tc)) = partial.content.get_mut(content_index) {
                if let Some(updated_args) = args_state.append(&delta) {
                    tc.arguments = updated_args;
                }
                Ok(Some(AssistantMessageEvent::ToolcallDelta {
                    content_index,
                    delta,
                    partial: partial.clone(),
                }))
            } else {
                Err("Received toolcall_delta for non-toolCall content".to_string())
            }
        }

        ProxyAssistantMessageEvent::ToolcallEnd {
            content_index,
            tool_call,
        } => {
            if let Some(ContentBlock::ToolCall(tc)) = partial.content.get_mut(content_index) {
                *tc = tool_call;
                let merged = tc.clone();
                tool_arguments.remove(&content_index);
                Ok(Some(AssistantMessageEvent::ToolcallEnd {
                    content_index,
                    tool_call: merged,
                    partial: partial.clone(),
                }))
            } else {
                Ok(None)
            }
        }

        ProxyAssistantMessageEvent::Done {
            reason,
            usage,
            provider_thinking_level,
        } => {
            partial.stop_reason = reason;
            partial.usage = usage;
            if let Some(level) = provider_thinking_level {
                partial.provider_thinking_level = Some(level);
            }
            Ok(Some(AssistantMessageEvent::Done {
                reason,
                message: partial.clone(),
            }))
        }

        ProxyAssistantMessageEvent::Error {
            reason,
            error_message,
            usage,
            provider_thinking_level,
        } => {
            partial.stop_reason = reason;
            partial.error_message = error_message;
            partial.usage = usage;
            if let Some(level) = provider_thinking_level {
                partial.provider_thinking_level = Some(level);
            }
            Ok(Some(AssistantMessageEvent::Error {
                reason,
                error: partial.clone(),
            }))
        }
    }
}

/// Stream an assistant response through a proxy server (`POST {proxy_url}/api/stream`).
pub fn stream_proxy(
    model: Model,
    context: TranscriptContext,
    options: ProxyStreamOptions,
) -> AssistantMessageEventStream {
    let stream = create_assistant_message_event_stream();
    let stream_task = stream.clone();

    tokio::spawn(async move {
        let mut partial = AssistantMessage {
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
            timestamp: now_millis(),
            duration_ms: None,
        };

        let result: Result<(), String> = async {
            if options.signal.as_ref().is_some_and(AbortSignal::is_aborted) {
                return Err("Request aborted by user".to_string());
            }

            let url = format!("{}/api/stream", options.proxy_url.trim_end_matches('/'));
            let body = ProxyRequestBody {
                model: &model,
                context: &context,
                options: build_proxy_request_options(&options),
            };
            let client = reqwest::Client::new();
            let req = client
                .post(&url)
                .header("Authorization", format!("Bearer {}", options.auth_token))
                .header("Content-Type", "application/json")
                .json(&body);

            let response = if let Some(sig) = &options.signal {
                tokio::select! {
                    biased;
                    _ = sig.cancelled() => return Err("Request aborted by user".to_string()),
                    res = req.send() => res.map_err(|e| e.to_string())?,
                }
            } else {
                req.send().await.map_err(|e| e.to_string())?
            };

            if !response.status().is_success() {
                let status = response.status();
                let mut err_msg = format!(
                    "Proxy error: {} {}",
                    status.as_u16(),
                    status.canonical_reason().unwrap_or("")
                );
                if let Ok(text) = response.text().await {
                    if let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) {
                        if let Some(e) = json.get("error").and_then(|v| v.as_str()) {
                            err_msg = format!("Proxy error: {e}");
                        }
                    }
                }
                return Err(err_msg);
            }

            let mut byte_stream = response.bytes_stream();
            let mut utf8_pending: Vec<u8> = Vec::new();
            let mut buffer = String::new();
            let mut saw_terminal_event = false;
            let mut tool_arguments: HashMap<usize, ProxyToolArgumentsState> = HashMap::new();

            let mut process_line = |line: &str| -> Result<(), String> {
                let line = line.trim_end_matches('\r');
                let Some(rest) = line.strip_prefix("data: ") else {
                    return Ok(());
                };
                let data = rest.trim();
                if data.is_empty() {
                    return Ok(());
                }
                let proxy_event: ProxyAssistantMessageEvent =
                    serde_json::from_str(data).map_err(|e| e.to_string())?;
                if let Some(event) =
                    process_proxy_event(proxy_event, &mut partial, &mut tool_arguments)?
                {
                    if matches!(
                        event,
                        AssistantMessageEvent::Done { .. } | AssistantMessageEvent::Error { .. }
                    ) {
                        saw_terminal_event = true;
                    }
                    stream_task.push(event);
                }
                Ok(())
            };

            loop {
                let next_chunk = if let Some(sig) = &options.signal {
                    tokio::select! {
                        biased;
                        _ = sig.cancelled() => return Err("Request aborted by user".to_string()),
                        chunk = byte_stream.next() => chunk,
                    }
                } else {
                    byte_stream.next().await
                };

                let Some(chunk_res) = next_chunk else {
                    break;
                };
                let chunk = chunk_res.map_err(|e| e.to_string())?;

                if options.signal.as_ref().is_some_and(AbortSignal::is_aborted) {
                    return Err("Request aborted by user".to_string());
                }

                let decoded = decode_utf8_stream(&mut utf8_pending, &chunk);
                let mut parts = decoded.split('\n');
                if let Some(first) = parts.next() {
                    buffer.push_str(first);
                    let mut prev = String::new();
                    let mut had_newline = false;
                    for next in parts {
                        if !had_newline {
                            had_newline = true;
                            let line = std::mem::take(&mut buffer);
                            process_line(&line)?;
                            prev = next.to_string();
                        } else {
                            process_line(&prev)?;
                            prev = next.to_string();
                        }
                    }
                    if had_newline {
                        buffer = prev;
                    }
                }
                tokio::task::yield_now().await;
            }

            if options.signal.as_ref().is_some_and(AbortSignal::is_aborted) {
                return Err("Request aborted by user".to_string());
            }

            if !utf8_pending.is_empty() {
                buffer.push_str(&String::from_utf8_lossy(&utf8_pending));
                utf8_pending.clear();
            }
            if !buffer.is_empty() {
                let tail = std::mem::take(&mut buffer);
                process_line(&tail)?;
            }

            if !saw_terminal_event {
                partial.stop_reason = StopReason::Error;
                partial.error_message = Some(
                    "Connection closed by proxy server before the response completed".to_string(),
                );
                stream_task.push(AssistantMessageEvent::Error {
                    reason: StopReason::Error,
                    error: partial.clone(),
                });
            }

            stream_task.end(None);
            Ok(())
        }
        .await;

        if let Err(err_msg) = result {
            let reason = if options.signal.as_ref().is_some_and(AbortSignal::is_aborted) {
                StopReason::Aborted
            } else {
                StopReason::Error
            };
            partial.stop_reason = reason;
            partial.error_message = Some(err_msg);
            stream_task.push(AssistantMessageEvent::Error {
                reason,
                error: partial,
            });
            stream_task.end(None);
        }
    });

    stream
}
