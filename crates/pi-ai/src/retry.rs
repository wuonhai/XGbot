//! Assistant-level and HTTP provider-level retry policies + provider error formatting
//! matching `pi-mono/packages/ai/src/utils/retry.ts`, `utils/provider-retry.ts`, and `utils/error-body.ts`.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use chrono::{DateTime, Utc};
use rand::Rng;
use regex::Regex;
use thiserror::Error;

use crate::types::{
    AbortSignal, AssistantMessage, JsonValue, ProviderEnv, ProviderResponse, StopReason,
};

pub const DEFAULT_MAX_AGENT_RETRY_DELAY_MS: u64 = 60_000;
pub const DEFAULT_MAX_RETRY_DELAY_MS: u64 = 60_000;
pub const MAX_PROVIDER_ERROR_BODY_CHARS: usize = 4000;
pub const DEFAULT_SSE_IDLE_TIMEOUT_MS: u64 = 300_000;
pub const DEFAULT_EMPTY_RESPONSE_MAX_RETRIES: u32 = 5;
pub const DEEPSEEK_RETRY_BASE_DELAY_MS: u64 = 500;
pub const DEEPSEEK_RETRY_MAX_DELAY_MS: u64 = 10_000;
pub const DEEPSEEK_RETRY_JITTER_RATIO: f64 = 0.10;
pub const DEFAULT_HTTP_CONNECT_TIMEOUT_SECS: u64 = 30;
pub const DEFAULT_HTTP_TCP_KEEPALIVE_SECS: u64 = 30;
pub const DEFAULT_HTTP_POOL_IDLE_TIMEOUT_SECS: u64 = 30;

static NON_RETRYABLE_PROVIDER_LIMIT_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    let parts = [
        r"GoUsageLimitError",
        r"FreeUsageLimitError",
        r"Monthly usage limit reached",
        r"available balance",
        r"insufficient_quota",
        r"out of budget",
        r"quota exceeded",
        r"billing",
        r"subscription_sharing_usage_limit_exceeded",
        r"subscription_sharing_workplace_individual_usage_limit_exceeded",
        r#""code"\s*:\s*"?1308(?:$|[^0-9])"#,
        r"reached (?:your monthly|today's) .*?(?:allowance|limit)",
        r"Monthly Google AI Ultra allowance reached",
        r"is not available on the Google AI Ultra plan",
    ];
    Regex::new(&format!("(?i)(?:{})", parts.join("|"))).expect("non-retryable regex")
});

static RETRYABLE_PROVIDER_ERROR_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    let parts = [
        r"overloaded",
        r"server_busy",
        r"servers are currently busy",
        r"currently experiencing high demand",
        r"model is at capacity",
        r"admission ceiling",
        r"rate.?limit",
        r"too many requests",
        r"^throttling error:",
        r"rate increased too quickly",
        r"(?:^|[^a-z0-9])(?:408|429|500|502|503|504|52[0-9])(?:$|[^a-z0-9])",
        r"service.?(?:is.?)?(?:temporarily.?)?unavailable",
        r"provider.?(?:is.?)?temporarily.?unavailable",
        r"server.?error",
        r"internal.?error",
        r"provider.?returned.?(?:an.?)?error",
        r#""type"\s*:\s*"api_error""#,
        r"exceeded request buffer limit while retrying upstream",
        r"unable to forward upstream",
        r"upstream.?request.?failed",
        r"upstream_stream_read_error",
        r"stream was interrupted",
        r"http/?2 stream failed",
        r"upstream.?sse.?stream.?failed",
        r"network.?error",
        r"connection.?error",
        r"connection.?refused",
        r"connection.?lost",
        r"connection.?closed",
        r"other side closed",
        r"fetch failed",
        r"request to \S+ failed, reason:",
        r"getaddrinfo",
        r"(?:^|[^a-z0-9_])(?:ECONNRESET|ECONNABORTED|ECONNREFUSED|ETIMEDOUT|EPIPE)(?:$|[^a-z0-9_])",
        r"connection reset by peer",
        r"ENOTFOUND",
        r"EAI_AGAIN",
        r"upstream.?connect",
        r"reset before headers",
        r"socket hang up",
        r"socket connection was closed",
        r"timed? out",
        r"timeout",
        r"terminated",
        r"websocket.?closed",
        r"websocket.?error",
        r"websocket.?connection.?limit.?reached",
        r"ended without",
        r"stream ended before message_stop",
        r"stream ended before a terminal response event",
        r"http2 request did not get a response",
        r"provider finish_reason: error",
        r"provider stopped with: error",
        r"provider stopped with: malformed_response",
        r"returned an empty response",
        r"stopped before completing the response",
        r"stream disconnected before completion",
        r"cut short after the reply had begun",
        r"ended the response before it was complete",
        r"connection to the provider was reset",
        r"reported a failure while generating the response",
        r"pending stream has been canceled",
        r"retry delay",
        r"you can retry your request",
        r"try your request again",
        r"please retry your request",
        r"repeat the request later",
        r"ResourceExhausted",
        r"subscription_sharing_usage_unavailable",
        r"subscription_sharing_user_unavailable",
        // Rust / reqwest / HTTP2 / TLS transport & stream decode errors
        r"error sending request",
        r"error decoding response body",
        r"error reading a body from connection",
        r"stream read error",
        r"broken pipe",
        r"unexpected eof",
        r"tls handshake",
        r"handshake eof",
        r"connection reset",
        r"http2 error",
        r"goaway",
    ];
    Regex::new(&format!("(?i)(?:{})", parts.join("|"))).expect("retryable regex")
});

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetryPolicy {
    pub enabled: bool,
    pub max_retries: u32,
    pub base_delay_ms: u64,
    pub max_agent_delay_ms: Option<u64>,
}

pub type OnRetryScheduledFn = Arc<dyn Fn(u32, u32, u64, String) + Send + Sync>;
pub type OnRetryAttemptStartFn = Arc<dyn Fn() + Send + Sync>;
pub type OnRetryFinishedFn = Arc<dyn Fn(bool, u32, Option<String>) + Send + Sync>;

#[derive(Clone, Default)]
pub struct RetryCallbacks {
    pub on_retry_scheduled: Option<OnRetryScheduledFn>,
    pub on_retry_attempt_start: Option<OnRetryAttemptStartFn>,
    pub on_retry_finished: Option<OnRetryFinishedFn>,
}

/// Returns `true` when the assistant stopped normally with zero content blocks (`EMPTY_RESPONSE`).
pub fn is_empty_stop_response(message: &AssistantMessage) -> bool {
    message.stop_reason == StopReason::Stop && message.content.is_empty()
}

/// Resolves the per-chunk SSE idle timeout in milliseconds (explicit option -> `PI_SSE_IDLE_TIMEOUT_MS` env -> 300s default).
pub fn resolve_sse_idle_timeout_ms(explicit_ms: Option<u64>, env: Option<&ProviderEnv>) -> u64 {
    if let Some(ms) = explicit_ms.filter(|&v| v > 0) {
        return ms;
    }
    if let Some(raw) = env.and_then(|m| m.get("PI_SSE_IDLE_TIMEOUT_MS")) {
        if let Ok(ms) = raw.trim().parse::<u64>() {
            if ms > 0 {
                return ms;
            }
        }
    }
    DEFAULT_SSE_IDLE_TIMEOUT_MS
}

/// Default DeepSeek-tuned assistant retry policy (`max_retries = 5`, `500ms..10s`).
pub fn deepseek_retry_policy() -> RetryPolicy {
    RetryPolicy {
        enabled: true,
        max_retries: DEFAULT_EMPTY_RESPONSE_MAX_RETRIES,
        base_delay_ms: DEEPSEEK_RETRY_BASE_DELAY_MS,
        max_agent_delay_ms: Some(DEEPSEEK_RETRY_MAX_DELAY_MS),
    }
}

/// Computes exponential backoff capped at `max_delay_ms` with deterministic ±`jitter_ratio` given `jitter_unit` in `[-1.0, 1.0]`.
pub fn retry_delay_ms_with_jitter(
    attempt: u32,
    base_delay_ms: u64,
    max_delay_ms: u64,
    jitter_ratio: f64,
    jitter_unit: f64,
) -> u64 {
    let exp = attempt.saturating_sub(1);
    let factor = 1u64.checked_shl(exp).unwrap_or(u64::MAX);
    let base = base_delay_ms.saturating_mul(factor).min(max_delay_ms);
    let ratio = jitter_ratio.clamp(0.0, 1.0);
    let unit = jitter_unit.clamp(-1.0, 1.0);
    let jittered = (base as f64) * (1.0 + unit * ratio);
    jittered.round().max(0.0) as u64
}

/// Computes DeepSeek exponential backoff (`500ms..10s` ±10% random jitter).
pub fn deepseek_retry_delay_ms(attempt: u32) -> u64 {
    let unit: f64 = rand::thread_rng().gen_range(-1.0..=1.0);
    retry_delay_ms_with_jitter(
        attempt,
        DEEPSEEK_RETRY_BASE_DELAY_MS,
        DEEPSEEK_RETRY_MAX_DELAY_MS,
        DEEPSEEK_RETRY_JITTER_RATIO,
        unit,
    )
}

/// Quota/billing failures must not be retried on a generic rate-limit status.
pub fn is_provider_limit_error(message: &str) -> bool {
    NON_RETRYABLE_PROVIDER_LIMIT_PATTERN.is_match(message)
}

/// Classifies whether a raw provider error message represents a transient retryable error.
pub fn is_retryable_provider_error(error_message: &str) -> bool {
    if error_message.is_empty() {
        return false;
    }
    if is_provider_limit_error(error_message) {
        return false;
    }
    RETRYABLE_PROVIDER_ERROR_PATTERN.is_match(error_message)
}

/// Builds a `reqwest::Client` configured with sane keep-alive and pool-idle hygiene
/// (`connect_timeout = 30s`, `tcp_keepalive = 30s`, `pool_idle_timeout = 30s`) so half-closed
/// upstream sockets do not linger across 100+ turn agent sessions.
pub fn build_provider_http_client(timeout_ms: Option<u64>) -> Result<reqwest::Client, String> {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(DEFAULT_HTTP_CONNECT_TIMEOUT_SECS))
        .tcp_keepalive(Duration::from_secs(DEFAULT_HTTP_TCP_KEEPALIVE_SECS))
        .pool_idle_timeout(Duration::from_secs(DEFAULT_HTTP_POOL_IDLE_TIMEOUT_SECS));
    if let Some(ms) = timeout_ms {
        builder = builder.timeout(Duration::from_millis(ms));
    }
    builder
        .build()
        .map_err(|e| format!("Failed to build HTTP client: {e}"))
}

/// Computes bounded exponential backoff with ±10% jitter (`500ms..10s`), optionally capped by
/// `max_retry_delay_ms` when `Some(cap)` with `cap > 0`.
pub fn compute_transport_retry_delay_ms(attempt: u32, max_retry_delay_ms: Option<u64>) -> u64 {
    let delay = deepseek_retry_delay_ms(attempt.max(1));
    match max_retry_delay_ms {
        Some(cap) if cap > 0 => delay.min(cap),
        _ => delay,
    }
}

/// Returns `true` when an error encountered after HTTP headers (during SSE stream consumption)
/// is a transient transport/decode/watchdog/truncation failure safe to retry from scratch.
pub fn is_retryable_mid_stream_error(error_message: &str) -> bool {
    if !is_retryable_provider_error(error_message) {
        return false;
    }
    let lower = error_message.to_lowercase();
    lower.contains("stream read error")
        || lower.contains("error decoding response body")
        || lower.contains("error reading a body from connection")
        || lower.contains("sse stream idle timeout")
        || lower.contains("stream ended before message_stop")
        || lower.contains("stream ended without a stop reason")
        || lower.contains("stream ended before a terminal response event")
        || lower.contains("broken pipe")
        || lower.contains("unexpected eof")
        || lower.contains("connection reset")
        || lower.contains("http2 error")
        || lower.contains("goaway")
        || lower.contains("error sending request")
        || lower.contains("tls handshake")
        || lower.contains("handshake eof")
}

/// Classifies whether a failed assistant message represents a transient retryable error.
pub fn is_retryable_assistant_error(message: &AssistantMessage) -> bool {
    if is_empty_stop_response(message) {
        return true;
    }
    if message.stop_reason != StopReason::Error {
        return false;
    }
    message
        .error_message
        .as_deref()
        .is_some_and(is_retryable_provider_error)
}

/// Computes capped exponential backoff delay `min(base_delay_ms * 2^(max(0, attempt - 1)), max_agent_delay_ms ?? 60_000)`.
pub fn retry_delay_ms(policy: &RetryPolicy, attempt: u32) -> u64 {
    let exp = attempt.saturating_sub(1);
    let factor = 1u64.checked_shl(exp).unwrap_or(u64::MAX);
    let delay = policy.base_delay_ms.saturating_mul(factor);
    let cap = policy
        .max_agent_delay_ms
        .unwrap_or(DEFAULT_MAX_AGENT_RETRY_DELAY_MS);
    delay.min(cap)
}

pub(crate) async fn sleep_abortable(ms: u64, signal: Option<&AbortSignal>) -> Result<(), ()> {
    if let Some(sig) = signal {
        if sig.is_aborted() {
            return Err(());
        }
        tokio::select! {
            _ = sig.cancelled() => Err(()),
            _ = tokio::time::sleep(Duration::from_millis(ms)) => Ok(()),
        }
    } else {
        if ms > 0 {
            tokio::time::sleep(Duration::from_millis(ms)).await;
        }
        Ok(())
    }
}

/// Runs a single assistant-producing call with bounded retry on transient errors.
pub async fn retry_assistant_call<F, Fut>(
    mut produce: F,
    policy: Option<&RetryPolicy>,
    signal: Option<&AbortSignal>,
    callbacks: Option<&RetryCallbacks>,
) -> AssistantMessage
where
    F: FnMut() -> Fut,
    Fut: Future<Output = AssistantMessage>,
{
    let max_attempts = match policy {
        Some(p) if p.enabled => p.max_retries,
        _ => 0,
    };

    let mut attempt = 0u32;
    let mut last_retry: Option<(u32, String)> = None;

    loop {
        let mut response = produce().await;

        if response.stop_reason == StopReason::Aborted {
            if let Some((last_attempt, _)) = &last_retry {
                if let Some(cb) = callbacks.and_then(|c| c.on_retry_finished.as_ref()) {
                    cb(false, *last_attempt, None);
                }
            }
            return response;
        }

        let is_empty_stop = is_empty_stop_response(&response);
        if response.stop_reason != StopReason::Error && !is_empty_stop {
            if let Some((last_attempt, _)) = &last_retry {
                if let Some(cb) = callbacks.and_then(|c| c.on_retry_finished.as_ref()) {
                    cb(true, *last_attempt, None);
                }
            }
            return response;
        }

        if attempt >= max_attempts || !is_retryable_assistant_error(&response) {
            if let Some((last_attempt, _)) = &last_retry {
                if let Some(cb) = callbacks.and_then(|c| c.on_retry_finished.as_ref()) {
                    let final_err = response.error_message.clone().or_else(|| {
                        is_empty_stop.then(|| {
                            "EMPTY_RESPONSE: provider returned an empty response".to_string()
                        })
                    });
                    cb(false, *last_attempt, final_err);
                }
            }
            return response;
        }

        attempt += 1;
        let err_msg = response
            .error_message
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                if is_empty_stop {
                    "EMPTY_RESPONSE: provider returned an empty response".to_string()
                } else {
                    "Unknown error".to_string()
                }
            });
        last_retry = Some((attempt, err_msg.clone()));

        let delay_ms = retry_delay_ms(policy.expect("policy enabled"), attempt);
        if let Some(cb) = callbacks.and_then(|c| c.on_retry_scheduled.as_ref()) {
            cb(attempt, max_attempts, delay_ms, err_msg.clone());
        }

        if sleep_abortable(delay_ms, signal).await.is_err() {
            if let Some(cb) = callbacks.and_then(|c| c.on_retry_finished.as_ref()) {
                cb(false, attempt, Some(err_msg));
            }
            response.stop_reason = StopReason::Aborted;
            response.error_message = None;
            return response;
        }

        if let Some(cb) = callbacks.and_then(|c| c.on_retry_attempt_start.as_ref()) {
            cb();
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ProviderRetryError {
    #[error("Request aborted")]
    Aborted,
    #[error("{message}")]
    Http {
        status: Option<u16>,
        headers: HashMap<String, String>,
        message: String,
    },
    #[error("{0}")]
    DelayExceeded(String),
    #[error("{0}")]
    Callback(String),
    #[error("{0}")]
    Other(String),
}

impl ProviderRetryError {
    pub fn http(
        status: Option<u16>,
        headers: HashMap<String, String>,
        message: impl Into<String>,
    ) -> Self {
        Self::Http {
            status,
            headers,
            message: message.into(),
        }
    }
}

pub type OnErrorResponseFn = Arc<
    dyn Fn(ProviderResponse) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>>
        + Send
        + Sync,
>;

#[derive(Clone, Default)]
pub struct ProviderRetryOptions {
    pub max_retries: Option<u32>,
    pub max_retry_delay_ms: Option<u64>,
    pub signal: Option<AbortSignal>,
    pub no_retry_statuses: Option<Vec<u16>>,
    pub on_error_response: Option<OnErrorResponseFn>,
}

fn header_ci<'a>(headers: &'a HashMap<String, String>, name: &str) -> Option<&'a str> {
    if let Some(v) = headers.get(name) {
        return Some(v.as_str());
    }
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

/// Parses `retry-after-ms` or `retry-after` (seconds or RFC-2822 HTTP-date) headers into milliseconds.
pub fn parse_retry_after_ms(headers: &HashMap<String, String>) -> Option<f64> {
    if let Some(raw_ms) = header_ci(headers, "retry-after-ms") {
        if let Ok(val) = raw_ms.trim().parse::<f64>() {
            if val.is_finite() {
                return Some(val);
            }
        }
    }
    if let Some(raw) = header_ci(headers, "retry-after") {
        let trimmed = raw.trim();
        if let Ok(secs) = trimmed.parse::<f64>() {
            if secs.is_finite() {
                return Some(secs * 1000.0);
            }
        }
        if let Ok(dt) = DateTime::parse_from_rfc2822(trimmed) {
            let diff_ms = (dt.with_timezone(&Utc) - Utc::now()).num_milliseconds();
            return Some(diff_ms as f64);
        }
    }
    None
}

pub fn is_retryable_http_error(status: Option<u16>, headers: &HashMap<String, String>) -> bool {
    if let Some(should) = header_ci(headers, "x-should-retry") {
        if should.eq_ignore_ascii_case("true") {
            return true;
        }
        if should.eq_ignore_ascii_case("false") {
            return false;
        }
    }
    match status {
        None => true,
        Some(408 | 409 | 429) => true,
        Some(s) if s >= 500 => true,
        Some(_) => false,
    }
}

fn compute_provider_retry_delay(
    headers: &HashMap<String, String>,
    message: &str,
    retry_index: u32,
    max_retry_delay_ms: Option<u64>,
) -> Result<u64, ProviderRetryError> {
    if let Some(server_ms) = parse_retry_after_ms(headers) {
        let max_delay_ms = max_retry_delay_ms.unwrap_or(DEFAULT_MAX_RETRY_DELAY_MS);
        if max_delay_ms > 0 && server_ms > (max_delay_ms as f64) {
            let req_s = (server_ms / 1000.0).ceil() as u64;
            let max_s = ((max_delay_ms as f64) / 1000.0).ceil() as u64;
            return Err(ProviderRetryError::DelayExceeded(format!(
                "Server requested {req_s}s retry delay (max: {max_s}s). {message}"
            )));
        }
        return Ok(server_ms.max(0.0) as u64);
    }

    Ok(compute_transport_retry_delay_ms(
        retry_index.saturating_add(1),
        max_retry_delay_ms,
    ))
}

/// Wraps an HTTP provider request with SDK-compatible retry policy, server delay cap, and interruptible backoff.
pub async fn retry_provider_request<T, F, Fut>(
    mut request: F,
    options: ProviderRetryOptions,
) -> Result<T, ProviderRetryError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, ProviderRetryError>>,
{
    let max_retries = options.max_retries.unwrap_or(0);
    let mut retries_remaining = max_retries;

    loop {
        match request().await {
            Ok(val) => return Ok(val),
            Err(err) => {
                if options.signal.as_ref().is_some_and(AbortSignal::is_aborted) {
                    return Err(ProviderRetryError::Aborted);
                }

                let ProviderRetryError::Http {
                    status,
                    ref headers,
                    ref message,
                } = err
                else {
                    return Err(err);
                };

                if let Some(code) = status {
                    if let Some(cb) = &options.on_error_response {
                        let resp = ProviderResponse {
                            status: code,
                            headers: headers.clone(),
                        };
                        if let Err(cb_err) = cb(resp).await {
                            return Err(ProviderRetryError::Callback(cb_err));
                        }
                    }
                }

                if retries_remaining == 0 || !is_retryable_http_error(status, headers) {
                    return Err(err);
                }
                if let Some(code) = status {
                    if options
                        .no_retry_statuses
                        .as_ref()
                        .is_some_and(|list| list.contains(&code))
                    {
                        return Err(err);
                    }
                }

                let retry_index = max_retries - retries_remaining;
                retries_remaining -= 1;

                let delay_ms = compute_provider_retry_delay(
                    headers,
                    message,
                    retry_index,
                    options.max_retry_delay_ms,
                )?;

                if sleep_abortable(delay_ms, options.signal.as_ref())
                    .await
                    .is_err()
                {
                    return Err(ProviderRetryError::Aborted);
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawSdkError {
    pub message: String,
    pub status_code: Option<u16>,
    pub status: Option<u16>,
    pub body: Option<String>,
    pub error_json: Option<JsonValue>,
    pub metadata_status_code: Option<u16>,
    pub response_status_code: Option<u16>,
    pub response_body: Option<JsonValue>,
    pub causes: Vec<(String, Option<String>)>,
}

impl RawSdkError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            status_code: None,
            status: None,
            body: None,
            error_json: None,
            metadata_status_code: None,
            response_status_code: None,
            response_body: None,
            causes: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalizedProviderError {
    pub status: Option<u16>,
    pub body: Option<String>,
    pub message: String,
    pub message_carries_body: bool,
}

fn is_non_empty_json_object(value: &JsonValue) -> bool {
    value.as_object().is_some_and(|obj| !obj.is_empty())
}

fn pick_body_text(error: &RawSdkError) -> Option<String> {
    if let Some(body) = &error.body {
        return Some(body.clone());
    }
    if let Some(err_json) = &error.error_json {
        if is_non_empty_json_object(err_json) {
            return serde_json::to_string(err_json).ok();
        }
    }
    if let Some(resp_body) = &error.response_body {
        if let Some(s) = resp_body.as_str() {
            return Some(s.to_string());
        }
        if is_non_empty_json_object(resp_body) {
            return serde_json::to_string(resp_body).ok();
        }
    }
    None
}

pub fn normalize_provider_error(error: &RawSdkError) -> NormalizedProviderError {
    let status = error
        .status_code
        .or(error.status)
        .or(error.metadata_status_code)
        .or(error.response_status_code);

    let body = pick_body_text(error).and_then(|raw| {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(truncate_error_text(trimmed, MAX_PROVIDER_ERROR_BODY_CHARS))
        }
    });

    let message_carries_body = match &body {
        None => true,
        Some(b) => error.message.contains(b.as_str()),
    };

    let message = if status.is_none() && body.is_none() {
        with_cause_detail(&error.message, &error.causes)
    } else {
        error.message.clone()
    };

    NormalizedProviderError {
        status,
        body,
        message,
        message_carries_body,
    }
}

pub fn format_provider_error(norm: &NormalizedProviderError, prefix: Option<&str>) -> String {
    if norm.message_carries_body || norm.status.is_none() || norm.body.is_none() {
        if let (Some(p), Some(s)) = (prefix, norm.status) {
            return format!("{p} ({s}): {}", norm.message);
        }
        return norm.message.clone();
    }
    let status = norm.status.expect("checked above");
    let body = norm.body.as_deref().expect("checked above");
    match prefix {
        Some(p) => format!("{p} ({status}): {body}"),
        None => format!("{status}: {body}"),
    }
}

pub fn truncate_error_text(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    let prefix: String = text.chars().take(max_chars).collect();
    format!("{prefix}... [truncated {} chars]", count - max_chars)
}

pub fn with_cause_detail(message: &str, causes: &[(String, Option<String>)]) -> String {
    let Some((deepest_msg, deepest_code)) = causes.iter().take(5).next_back() else {
        return message.to_string();
    };
    let mut detail = deepest_msg.trim().to_string();
    if let Some(code) = deepest_code {
        if !detail.contains(code.as_str()) {
            detail = if detail.is_empty() {
                code.clone()
            } else {
                format!("{detail} ({code})")
            };
        }
    }
    if detail.is_empty() || message.contains(detail.as_str()) {
        return message.to_string();
    }
    if message.is_empty() {
        detail
    } else {
        format!("{message}: {detail}")
    }
}
