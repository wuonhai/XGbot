use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pi_ai::{
    deepseek_retry_delay_ms, deepseek_retry_policy, faux_assistant_message, faux_assistant_text,
    faux_text, format_provider_error, is_empty_stop_response, is_retryable_assistant_error,
    is_retryable_provider_error, normalize_provider_error, resolve_sse_idle_timeout_ms,
    retry_assistant_call, retry_delay_ms, retry_delay_ms_with_jitter, retry_provider_request,
    with_cause_detail, AbortController, FauxAssistantMessageOptions, ProviderResponse,
    ProviderRetryError, ProviderRetryOptions, RawSdkError, RetryCallbacks, RetryPolicy, StopReason,
    DEEPSEEK_RETRY_BASE_DELAY_MS, DEEPSEEK_RETRY_JITTER_RATIO, DEEPSEEK_RETRY_MAX_DELAY_MS,
    DEFAULT_EMPTY_RESPONSE_MAX_RETRIES, DEFAULT_SSE_IDLE_TIMEOUT_MS, MAX_PROVIDER_ERROR_BODY_CHARS,
};
use serde_json::json;

fn err_msg(text: &str) -> pi_ai::AssistantMessage {
    faux_assistant_message(
        vec![faux_text("")],
        FauxAssistantMessageOptions {
            stop_reason: Some(StopReason::Error),
            error_message: Some(text.to_string()),
            ..Default::default()
        },
    )
}

#[test]
fn retry_classification_retryable_cases() {
    let retryable = [
        "Codex error: Responses websocket connection limit reached (60 minutes). Create a new websocket connection to continue.",
        "Codex error: websocket_connection_limit_reached",
        "An error occurred while processing your request. You can retry your request, or contact us through our help center.",
        r#"{"message":"The system encountered an unexpected error during processing. Try your request again."}"#,
        "ResourceExhausted: Worker local total request limit reached (288/48)",
        "The socket connection was closed unexpectedly.",
        "Error: exceeded request buffer limit while retrying upstream",
        "The pending stream has been canceled (caused by: getaddrinfo ENOTFOUND bedrock-runtime.us-east-1.amazonaws.com)",
        "connect ENOTFOUND api.example.com",
        "EAI_AGAIN api.example.com",
        "getaddrinfo failed for api.example.com",
        "read ECONNRESET",
        "connect ETIMEDOUT 140.82.113.3:443",
        "write EPIPE",
        "connect ECONNREFUSED 127.0.0.1:443",
        "ECONNABORTED",
        "Connection reset by peer",
        "The pending stream has been canceled",
        "The service is temporarily unavailable. Please retry later.",
        "Service unavailable: The service is temporarily unavailable.",
        "request to https://oauth2.googleapis.com/token failed, reason:",
        "request to https://oauth2.googleapis.com/token failed, reason: connect ECONNREFUSED 127.0.0.1:9",
        "unknown: Unable to forward upstream stream",
        "upstream_error: Upstream request failed",
        "upstream_stream_read_error: Upstream response stream was interrupted",
        "Upstream HTTP/2 stream failed",
        "upstream_error: upstream SSE stream failed",
        "Claude Code's stream from Anthropic was cut short after the reply had begun",
        "The provider is temporarily unavailable. Retry shortly.",
        "The upstream provider is temporarily unavailable. Try again shortly.",
        "The provider ended the response before it was complete.",
        "The connection to the provider was reset. Retry shortly.",
        "The provider reported a failure while generating the response.",
        r#"{"type":"error","error":{"type":"api_error","message":"Connection closed."}}"#,
        "Your request rate increased too quickly",
        "OpenAI Responses stream ended before a terminal response event",
        "The system is currently experiencing high demand and cannot process your request.",
        "subscription_sharing_usage_unavailable: Usage cannot be checked.",
        "subscription_sharing_user_unavailable: User cannot be loaded.",
        "overloaded_error",
        "520 status code (no body)",
        "524 status code (no body)",
        "525 <!DOCTYPE html><title>SSL handshake failed</title>",
        "Unable to process request. Repeat the request later.",
        "waited 73.4s in queue, reaching this model's admission ceiling of 60s; retry after the hinted delay",
        r#"{"type":"error","error":{"details":null,"type":"api_error","message":"Unable to complete this request right now. Please try again."}}"#,
        "Provider finish_reason: error",
        "Provider stopped with: MALFORMED_RESPONSE",
        "Provider returned an empty response",
        "Upstream error from Relace: The model stopped before completing the response.",
        "Throttling error: Too many tokens, please wait before trying again.",
        "Throttling error: Too many requests, please wait before trying again.",
    ];

    for msg in retryable {
        assert!(
            is_retryable_assistant_error(&err_msg(msg)),
            "expected retryable: {msg}"
        );
    }
}

#[test]
fn retry_classification_non_retryable_cases() {
    let non_retryable = [
        "connection limit reached",
        "Invalid value EXECONNRESET",
        "Unknown field ETIMEDOUTX",
        "Invalid key ERR_EPIPE_ID",
        "Provider unavailable for this model",
        "The provider is unavailable in your region",
        "429 quota exceeded",
        r#"OpenAI API error (429): {"code":"subscription_sharing_usage_limit_exceeded","message":"Usage limit reached."}"#,
        r#"OpenAI API error (429): {"code":"subscription_sharing_workplace_individual_usage_limit_exceeded","message":"Usage limit reached."}"#,
        r#"429 {"error":{"code":"1308","message":"usage limit reached"}}"#,
        r#"401 {"type":"error","error":{"type":"authentication_error","message":"invalid x-api-key"},"request_id":"req_011CU503xyz"}"#,
        "400 image exceeds 5 MB maximum: 5316784 bytes > 5242880 bytes",
        "Validation error: unexpected Throttling error: prefix",
        "The operation was aborted",
        r#"{"type":"error","error":{"type":"invalid_request_error","message":"messages: at least one message is required"}}"#,
        "Provider finish_reason: content_filter",
        "Provider stopped with: MALFORMED_FUNCTION_CALL",
        "Provider stopped with: SAFETY",
        r#"{"type":"error","error":{"type":"api_error","message":"Monthly quota exceeded"}}"#,
    ];

    for msg in non_retryable {
        assert!(
            !is_retryable_assistant_error(&err_msg(msg)),
            "expected non-retryable: {msg}"
        );
    }
    assert!(!is_retryable_assistant_error(&faux_assistant_text(
        "not an error"
    )));
}

#[test]
fn retry_delay_ms_caps_delay() {
    let default_cap = RetryPolicy {
        enabled: true,
        max_retries: 10,
        base_delay_ms: 2000,
        max_agent_delay_ms: None,
    };
    assert_eq!(retry_delay_ms(&default_cap, 6), 60_000);

    let custom_cap = RetryPolicy {
        max_agent_delay_ms: Some(5000),
        ..default_cap.clone()
    };
    assert_eq!(retry_delay_ms(&custom_cap, 5), 5000);

    let zero_cap = RetryPolicy {
        max_agent_delay_ms: Some(0),
        ..default_cap
    };
    assert_eq!(retry_delay_ms(&zero_cap, 5), 0);
}

#[tokio::test]
async fn retry_assistant_call_lifecycle_cases() {
    let enabled = RetryPolicy {
        enabled: true,
        max_retries: 3,
        base_delay_ms: 0,
        max_agent_delay_ms: None,
    };
    let disabled = RetryPolicy {
        enabled: false,
        max_retries: 3,
        base_delay_ms: 0,
        max_agent_delay_ms: None,
    };

    // Immediate success
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_c = Arc::clone(&calls);
    let res = retry_assistant_call(
        move || {
            calls_c.fetch_add(1, Ordering::SeqCst);
            async { faux_assistant_text("ok") }
        },
        Some(&enabled),
        None,
        None,
    )
    .await;
    assert_eq!(res.content, vec![faux_text("ok")]);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Does not retry aborted
    let scheduled = Arc::new(AtomicUsize::new(0));
    let sched_c = Arc::clone(&scheduled);
    let res = retry_assistant_call(
        || async {
            faux_assistant_message(
                vec![faux_text("")],
                FauxAssistantMessageOptions {
                    stop_reason: Some(StopReason::Aborted),
                    ..Default::default()
                },
            )
        },
        Some(&enabled),
        None,
        Some(&RetryCallbacks {
            on_retry_scheduled: Some(Arc::new(move |_, _, _, _| {
                sched_c.fetch_add(1, Ordering::SeqCst);
            })),
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(res.stop_reason, StopReason::Aborted);
    assert_eq!(scheduled.load(Ordering::SeqCst), 0);

    // Does not retry quota/billing error
    let res = retry_assistant_call(
        || async { err_msg("insufficient_quota") },
        Some(&enabled),
        None,
        None,
    )
    .await;
    assert_eq!(res.stop_reason, StopReason::Error);

    // Bounded retries then returns final error
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_c = Arc::clone(&calls);
    let finished = Arc::new(Mutex::new(None));
    let fin_c = Arc::clone(&finished);
    let res = retry_assistant_call(
        move || {
            calls_c.fetch_add(1, Ordering::SeqCst);
            async { err_msg("terminated") }
        },
        Some(&enabled),
        None,
        Some(&RetryCallbacks {
            on_retry_finished: Some(Arc::new(move |ok, attempt, err| {
                *fin_c.lock().unwrap() = Some((ok, attempt, err));
            })),
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(res.stop_reason, StopReason::Error);
    assert_eq!(calls.load(Ordering::SeqCst), 4);
    assert_eq!(
        *finished.lock().unwrap(),
        Some((false, 3, Some("terminated".to_string())))
    );

    // Disabled policy does not retry
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_c = Arc::clone(&calls);
    let res = retry_assistant_call(
        move || {
            calls_c.fetch_add(1, Ordering::SeqCst);
            async { err_msg("terminated") }
        },
        Some(&disabled),
        None,
        None,
    )
    .await;
    assert_eq!(res.stop_reason, StopReason::Error);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Emits on_retry_attempt_start after backoff in exact order and reports capped delays
    let events = Arc::new(Mutex::new(Vec::<String>::new()));
    let delays = Arc::new(Mutex::new(Vec::<u64>::new()));
    let n = Arc::new(AtomicUsize::new(0));
    let events_p = Arc::clone(&events);
    let n_p = Arc::clone(&n);
    let events_s = Arc::clone(&events);
    let delays_s = Arc::clone(&delays);
    let events_a = Arc::clone(&events);
    let policy = RetryPolicy {
        enabled: true,
        max_retries: 4,
        base_delay_ms: 1,
        max_agent_delay_ms: Some(2),
    };
    let res = retry_assistant_call(
        move || {
            let cur = n_p.fetch_add(1, Ordering::SeqCst);
            events_p.lock().unwrap().push(format!("produce:{cur}"));
            async move {
                if cur < 2 {
                    err_msg("terminated")
                } else {
                    faux_assistant_text("recovered")
                }
            }
        },
        Some(&policy),
        None,
        Some(&RetryCallbacks {
            on_retry_scheduled: Some(Arc::new(move |attempt, _, delay, _| {
                events_s.lock().unwrap().push(format!("retry:{attempt}"));
                delays_s.lock().unwrap().push(delay);
            })),
            on_retry_attempt_start: Some(Arc::new(move || {
                events_a.lock().unwrap().push("attempt-start".to_string());
            })),
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(res.content, vec![faux_text("recovered")]);
    assert_eq!(*delays.lock().unwrap(), vec![1, 2]);
    assert_eq!(
        *events.lock().unwrap(),
        vec![
            "produce:0",
            "retry:1",
            "attempt-start",
            "produce:1",
            "retry:2",
            "attempt-start",
            "produce:2",
        ]
    );

    // Abort during backoff sleep normalizes to aborted with no error_message
    let controller = AbortController::new();
    let signal = controller.signal();
    let finished = Arc::new(Mutex::new(None));
    let fin_c = Arc::clone(&finished);
    let long_policy = RetryPolicy {
        enabled: true,
        max_retries: 5,
        base_delay_ms: 10_000,
        max_agent_delay_ms: None,
    };
    let ctrl_abort = controller.clone();
    let handle = tokio::spawn(async move {
        retry_assistant_call(
            || async { err_msg("terminated") },
            Some(&long_policy),
            Some(&signal),
            Some(&RetryCallbacks {
                on_retry_finished: Some(Arc::new(move |ok, attempt, err| {
                    *fin_c.lock().unwrap() = Some((ok, attempt, err));
                })),
                ..Default::default()
            }),
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    ctrl_abort.abort();
    let res = handle.await.unwrap();
    assert_eq!(res.stop_reason, StopReason::Aborted);
    assert_eq!(res.error_message, None);
    assert_eq!(
        *finished.lock().unwrap(),
        Some((false, 1, Some("terminated".to_string())))
    );
}

fn provider_error(status: Option<u16>, headers: &[(&str, &str)]) -> ProviderRetryError {
    let map: HashMap<String, String> = headers
        .iter()
        .map(|(k, v)| (k.to_lowercase(), (*v).to_string()))
        .collect();
    ProviderRetryError::http(
        status,
        map,
        format!("Provider error: {}", status.map(|s| s.to_string()).unwrap_or_default()),
    )
}

#[tokio::test]
async fn retry_provider_request_cases() {
    // 1. Retries retryable provider errors honoring retry-after-ms
    let attempt = Arc::new(AtomicUsize::new(0));
    let att_c = Arc::clone(&attempt);
    let res = retry_provider_request(
        move || {
            let n = att_c.fetch_add(1, Ordering::SeqCst);
            async move {
                if n == 0 {
                    Err(provider_error(Some(429), &[("retry-after-ms", "1")]))
                } else {
                    Ok("ok")
                }
            }
        },
        ProviderRetryOptions {
            max_retries: Some(1),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(res, Ok("ok"));
    assert_eq!(attempt.load(Ordering::SeqCst), 2);

    // 2. Respects x-should-retry: false
    let err = retry_provider_request::<&str, _, _>(
        || async { Err(provider_error(Some(429), &[("x-should-retry", "false")])) },
        ProviderRetryOptions {
            max_retries: Some(2),
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(err, ProviderRetryError::Http { status: Some(429), .. }));

    // 3. Respects no_retry_statuses
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_c = Arc::clone(&calls);
    let _ = retry_provider_request::<&str, _, _>(
        move || {
            calls_c.fetch_add(1, Ordering::SeqCst);
            async { Err(provider_error(Some(504), &[("retry-after-ms", "0")])) }
        },
        ProviderRetryOptions {
            max_retries: Some(2),
            no_retry_statuses: Some(vec![504]),
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // 4. Rejects server delay above max_retry_delay_ms
    let err = retry_provider_request::<&str, _, _>(
        || async { Err(provider_error(Some(429), &[("retry-after", "277403")])) },
        ProviderRetryOptions {
            max_retries: Some(1),
            max_retry_delay_ms: Some(1000),
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert!(
        err.to_string()
            .contains("Server requested 277403s retry delay (max: 1s)"),
        "got: {err}"
    );

    // 5. Aborts provider-requested retry delay when signal aborts
    let controller = AbortController::new();
    let signal = controller.signal();
    let ctrl_c = controller.clone();
    let handle = tokio::spawn(async move {
        retry_provider_request::<&str, _, _>(
            || async { Err(provider_error(Some(429), &[("retry-after", "277403")])) },
            ProviderRetryOptions {
                max_retries: Some(2),
                max_retry_delay_ms: Some(0),
                signal: Some(signal),
                ..Default::default()
            },
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    ctrl_c.abort();
    assert_eq!(handle.await.unwrap(), Err(ProviderRetryError::Aborted));

    // 6. Reports each failed attempt via on_error_response before retrying
    let seen = Arc::new(Mutex::new(Vec::<ProviderResponse>::new()));
    let seen_c = Arc::clone(&seen);
    let attempt = Arc::new(AtomicUsize::new(0));
    let att_c = Arc::clone(&attempt);
    let res = retry_provider_request(
        move || {
            let n = att_c.fetch_add(1, Ordering::SeqCst);
            async move {
                match n {
                    0 => Err(provider_error(Some(429), &[("retry-after-ms", "0")])),
                    1 => Err(provider_error(Some(503), &[("retry-after-ms", "0")])),
                    _ => Ok("ok"),
                }
            }
        },
        ProviderRetryOptions {
            max_retries: Some(2),
            on_error_response: Some(Arc::new(move |resp| {
                seen_c.lock().unwrap().push(resp);
                Box::pin(async { Ok(()) })
            })),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(res, Ok("ok"));
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].status, 429);
        assert_eq!(seen[1].status, 503);
    }

    // 7. Callback error propagates and stops retrying
    let err = retry_provider_request::<&str, _, _>(
        || async { Err(provider_error(Some(429), &[("retry-after-ms", "0")])) },
        ProviderRetryOptions {
            max_retries: Some(2),
            on_error_response: Some(Arc::new(|_| {
                Box::pin(async { Err("callback failed".to_string()) })
            })),
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert_eq!(err.to_string(), "callback failed");
}

#[test]
fn error_body_normalization_and_formatting_cases() {
    // Mistral-shaped error
    let mut mistral = RawSdkError::new("Mistral request failed");
    mistral.status_code = Some(403);
    mistral.body = Some(r#"{"error":"blocked by gateway WAF"}"#.to_string());
    let norm = normalize_provider_error(&mistral);
    assert_eq!(norm.status, Some(403));
    assert_eq!(
        norm.body.as_deref(),
        Some(r#"{"error":"blocked by gateway WAF"}"#)
    );
    assert!(!norm.message_carries_body);
    assert_eq!(
        format_provider_error(&norm, Some("OpenAI API error")),
        r#"OpenAI API error (403): {"error":"blocked by gateway WAF"}"#
    );

    // Empty parsed body object treated as no body
    let mut empty = RawSdkError::new("403 status code (no body)");
    empty.status = Some(403);
    empty.error_json = Some(json!({}));
    let norm = normalize_provider_error(&empty);
    assert_eq!(norm.body, None);
    assert!(norm.message_carries_body);

    // Truncates long body at cap
    let mut long = RawSdkError::new("failed");
    long.status_code = Some(500);
    long.body = Some("x".repeat(MAX_PROVIDER_ERROR_BODY_CHARS + 50));
    let norm = normalize_provider_error(&long);
    assert!(norm.body.unwrap().contains("... [truncated 50 chars]"));

    // Deepest cause detail + code
    assert_eq!(
        with_cause_detail(
            "Connection error.",
            &[
                ("fetch failed".to_string(), None),
                (
                    "connect ECONNREFUSED 127.0.0.1:8080".to_string(),
                    Some("ECONNREFUSED".to_string())
                )
            ]
        ),
        "Connection error.: connect ECONNREFUSED 127.0.0.1:8080"
    );
    assert_eq!(
        with_cause_detail(
            "Connection error.",
            &[(
                "other side closed".to_string(),
                Some("UND_ERR_SOCKET".to_string())
            )]
        ),
        "Connection error.: other side closed (UND_ERR_SOCKET)"
    );
}

#[tokio::test]
async fn empty_stop_response_retryable_bounded_and_deepseek_jitter_policy() {
    // 1. 0-block Stop response classification
    let empty_stop = faux_assistant_message(
        vec![],
        FauxAssistantMessageOptions {
            stop_reason: Some(StopReason::Stop),
            ..Default::default()
        },
    );
    assert!(is_empty_stop_response(&empty_stop));
    assert!(is_retryable_assistant_error(&empty_stop));
    assert!(!is_empty_stop_response(&faux_assistant_text("hello")));
    assert!(!is_retryable_assistant_error(&faux_assistant_text("hello")));

    // 2. retry_assistant_call recovers from empty Stop responses
    let policy = RetryPolicy {
        enabled: true,
        max_retries: DEFAULT_EMPTY_RESPONSE_MAX_RETRIES,
        base_delay_ms: 0,
        max_agent_delay_ms: Some(0),
    };
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_c = Arc::clone(&calls);
    let scheduled_reasons = Arc::new(Mutex::new(Vec::<String>::new()));
    let reasons_c = Arc::clone(&scheduled_reasons);
    let recovered = retry_assistant_call(
        move || {
            let n = calls_c.fetch_add(1, Ordering::SeqCst);
            async move {
                if n < 2 {
                    faux_assistant_message(
                        vec![],
                        FauxAssistantMessageOptions {
                            stop_reason: Some(StopReason::Stop),
                            ..Default::default()
                        },
                    )
                } else {
                    faux_assistant_text("recovered")
                }
            }
        },
        Some(&policy),
        None,
        Some(&RetryCallbacks {
            on_retry_scheduled: Some(Arc::new(move |_, _, _, reason| {
                reasons_c.lock().unwrap().push(reason);
            })),
            ..Default::default()
        }),
    )
    .await;
    assert_eq!(recovered.stop_reason, StopReason::Stop);
    assert_eq!(recovered.content, vec![faux_text("recovered")]);
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert_eq!(scheduled_reasons.lock().unwrap().len(), 2);
    assert!(scheduled_reasons.lock().unwrap()[0].contains("EMPTY_RESPONSE"));

    // 3. Bounded retry: never loops infinitely if all 5 retries return empty Stop
    let bounded_calls = Arc::new(AtomicUsize::new(0));
    let bc_c = Arc::clone(&bounded_calls);
    let finished = Arc::new(Mutex::new(None));
    let fin_c = Arc::clone(&finished);
    let exhausted = retry_assistant_call(
        move || {
            bc_c.fetch_add(1, Ordering::SeqCst);
            async {
                faux_assistant_message(
                    vec![],
                    FauxAssistantMessageOptions {
                        stop_reason: Some(StopReason::Stop),
                        ..Default::default()
                    },
                )
            }
        },
        Some(&policy),
        None,
        Some(&RetryCallbacks {
            on_retry_finished: Some(Arc::new(move |ok, attempt, err| {
                *fin_c.lock().unwrap() = Some((ok, attempt, err));
            })),
            ..Default::default()
        }),
    )
    .await;
    assert!(is_empty_stop_response(&exhausted));
    assert_eq!(
        bounded_calls.load(Ordering::SeqCst),
        (DEFAULT_EMPTY_RESPONSE_MAX_RETRIES + 1) as usize
    );
    assert_eq!(
        *finished.lock().unwrap(),
        Some((
            false,
            DEFAULT_EMPTY_RESPONSE_MAX_RETRIES,
            Some("EMPTY_RESPONSE: provider returned an empty response".to_string())
        ))
    );

    // 4. DeepSeek retry policy (max_retries = 5, 500ms..10s ±10% jitter)
    let ds_policy = deepseek_retry_policy();
    assert!(ds_policy.enabled);
    assert_eq!(ds_policy.max_retries, 5);
    assert_eq!(ds_policy.base_delay_ms, 500);
    assert_eq!(ds_policy.max_agent_delay_ms, Some(10_000));

    assert_eq!(
        retry_delay_ms_with_jitter(
            1,
            DEEPSEEK_RETRY_BASE_DELAY_MS,
            DEEPSEEK_RETRY_MAX_DELAY_MS,
            DEEPSEEK_RETRY_JITTER_RATIO,
            -1.0
        ),
        450
    );
    assert_eq!(
        retry_delay_ms_with_jitter(
            1,
            DEEPSEEK_RETRY_BASE_DELAY_MS,
            DEEPSEEK_RETRY_MAX_DELAY_MS,
            DEEPSEEK_RETRY_JITTER_RATIO,
            1.0
        ),
        550
    );
    assert_eq!(
        retry_delay_ms_with_jitter(
            10,
            DEEPSEEK_RETRY_BASE_DELAY_MS,
            DEEPSEEK_RETRY_MAX_DELAY_MS,
            DEEPSEEK_RETRY_JITTER_RATIO,
            -1.0
        ),
        9_000
    );
    assert_eq!(
        retry_delay_ms_with_jitter(
            10,
            DEEPSEEK_RETRY_BASE_DELAY_MS,
            DEEPSEEK_RETRY_MAX_DELAY_MS,
            DEEPSEEK_RETRY_JITTER_RATIO,
            1.0
        ),
        11_000
    );
    for attempt in 1..=6 {
        let d = deepseek_retry_delay_ms(attempt);
        let base = (500u64 << (attempt - 1)).min(10_000);
        let lo = (base as f64 * 0.9).floor() as u64;
        let hi = (base as f64 * 1.1).ceil() as u64;
        assert!(
            (lo..=hi).contains(&d),
            "attempt {attempt}: {d} not in [{lo}, {hi}]"
        );
    }

    // 5. SSE idle timeout resolution (default 300_000ms, env override, explicit override)
    assert_eq!(DEFAULT_SSE_IDLE_TIMEOUT_MS, 300_000);
    assert_eq!(resolve_sse_idle_timeout_ms(None, None), 300_000);
    let mut env = HashMap::new();
    env.insert("PI_SSE_IDLE_TIMEOUT_MS".to_string(), "45000".to_string());
    assert_eq!(resolve_sse_idle_timeout_ms(None, Some(&env)), 45_000);
    assert_eq!(resolve_sse_idle_timeout_ms(Some(250), Some(&env)), 250);
}

#[test]
fn reqwest_transport_and_stream_decode_errors_are_retryable() {
    let cases = [
        "error sending request for url (https://api.deepseek.com/anthropic/v1/messages)",
        "Stream read error: error decoding response body",
        "error reading a body from connection: connection reset",
        "stream read error: unexpected EOF",
        "write error: broken pipe",
        "unexpected eof while reading headers",
        "tls handshake failure",
        "tls handshake eof",
        "connection reset by remote host",
        "http2 error: stream reset",
        "received GOAWAY frame from peer",
    ];
    for msg in cases {
        assert!(
            is_retryable_provider_error(msg),
            "expected is_retryable_provider_error=true for: {msg}"
        );
        assert!(
            is_retryable_assistant_error(&err_msg(msg)),
            "expected is_retryable_assistant_error=true for: {msg}"
        );
    }

    // Non-retryable billing/quota errors must stay non-retryable even if combined with transport words
    let non_retryable = [
        "insufficient_quota: error sending request",
        "quota exceeded while streaming",
        "billing account disabled",
    ];
    for msg in non_retryable {
        assert!(
            !is_retryable_provider_error(msg),
            "expected is_retryable_provider_error=false for: {msg}"
        );
        assert!(
            !is_retryable_assistant_error(&err_msg(msg)),
            "expected is_retryable_assistant_error=false for: {msg}"
        );
    }
}
