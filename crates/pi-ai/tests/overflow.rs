use pi_ai::{
    build_base_options, clamp_max_tokens_to_context, estimate_context_tokens, get_model,
    get_overflow_patterns, is_context_overflow, is_recoverable_length, normalize_context,
    now_millis, AssistantMessage, ContentBlock, Context, ContextUsageEstimate, Message, Model,
    ModelCost, ModelInputModality, StopReason, TranscriptContext, Usage, UsageCost, UserContent,
    UserMessage,
};

fn create_error_message(error_message: &str, provider: &str) -> AssistantMessage {
    AssistantMessage {
        content: Vec::new(),
        api: "openai-completions".to_string(),
        provider: provider.to_string(),
        model: "qwen3.5:35b".to_string(),
        response_model: None,
        response_id: None,
        provider_thinking_level: None,
        thinking_level: None,
        diagnostics: None,
        usage: Usage::default(),
        stop_reason: StopReason::Error,
        deferred: None,
        error_message: Some(error_message.to_string()),
        raw_stop_reason: None,
        end_turn: None,
        timestamp: now_millis(),
        duration_ms: None,
    }
}

fn create_length_stop_message(
    input: u64,
    cache_read: u64,
    output: u64,
    cache_write: u64,
    provider: &str,
) -> AssistantMessage {
    AssistantMessage {
        content: Vec::new(),
        api: "openai-completions".to_string(),
        provider: provider.to_string(),
        model: "test-model".to_string(),
        response_model: None,
        response_id: None,
        provider_thinking_level: None,
        thinking_level: None,
        diagnostics: None,
        usage: Usage {
            input,
            output,
            cache_read,
            cache_write,
            total_tokens: input + cache_read + cache_write + output,
            cost: UsageCost::default(),
            ..Default::default()
        },
        stop_reason: StopReason::Length,
        deferred: None,
        error_message: None,
        raw_stop_reason: None,
        end_turn: None,
        timestamp: now_millis(),
        duration_ms: None,
    }
}

#[test]
fn detects_provider_independent_413_request_size_overflow() {
    let cases = [
        r#"github-copilot API error (413): {"message":"failed to parse request","code":""}"#,
        "custom-provider API error (413): Payload Too Large",
        r#"413 {"error":{"message":"failed to parse request","code":""}}"#,
        r#"413: {"code":"plugin_request_too_large","message":"request too large"}"#,
        "413",
    ];
    for error_message in cases {
        assert!(
            is_context_overflow(&create_error_message(error_message, "ollama"), Some(1_000_000)),
            "failed for: {error_message}"
        );
        assert!(
            is_context_overflow(&create_error_message(error_message, "ollama"), None),
            "failed without window for: {error_message}"
        );
    }
    assert!(get_overflow_patterns().len() >= 28);
}

#[test]
fn detects_opencode_go_request_body_size_overflow_sent_as_400() {
    let error_message = r#"400: {"param":null,"type":"invalid_request_error","code":"invalid_request_error","message":"Upstream request failed: [invalid_request_error] decoded body exceeds 50331648 bytes (request_id: gw-ede9672ddf8c-33635dd)"}"#;
    assert!(is_context_overflow(
        &create_error_message(error_message, "opencode-go"),
        Some(1_000_000)
    ));
}

#[test]
fn detects_complete_request_too_large_and_rejects_embedded_identifiers() {
    for msg in [
        "request_too_large",
        r#"400 {"error":{"type":"request_too_large","message":"Request exceeds the maximum size"}}"#,
        "Anthropic error: REQUEST_TOO_LARGE",
    ] {
        assert!(is_context_overflow(&create_error_message(msg, "ollama"), None));
    }

    for msg in [
        r#"400 {"code":"plugin_request_too_large","message":"plugin input rejected"}"#,
        "400 invalid_request_error: my_plugin_request_too_large_flag was set",
        "Unknown error code xrequest_too_large",
        "Unknown error code request_too_large2",
        "Unknown error code request_too_large_flag",
    ] {
        assert!(
            !is_context_overflow(&create_error_message(msg, "ollama"), Some(200_000)),
            "should not match: {msg}"
        );
    }
}

#[test]
fn does_not_mistake_unrelated_errors_for_request_size_overflow() {
    for msg in [
        r#"github-copilot API error (400): {"message":"failed to parse request","code":""}"#,
        "custom-provider API error (429): Too many requests",
        r#"github-copilot API error (400): {"message":"failed to parse request: invalid value 413"}"#,
        "custom-provider API error (400): upstream mentioned OpenAI API error (413): invalid input",
        "custom-provider API error (4130): invalid input",
        "4130 failed to parse request",
    ] {
        assert!(
            !is_context_overflow(&create_error_message(msg, "ollama"), None),
            "should not match: {msg}"
        );
    }
}

#[test]
fn limits_http_status_matching_to_failed_responses() {
    let mut msg = create_error_message(
        r#"OpenAI API error (413): {"message":"failed to parse request"}"#,
        "ollama",
    );
    msg.stop_reason = StopReason::Aborted;
    assert!(!is_context_overflow(&msg, None));
    msg.stop_reason = StopReason::Stop;
    assert!(!is_context_overflow(&msg, None));
}

#[test]
fn detects_provider_specific_overflow_patterns() {
    assert!(is_context_overflow(
        &create_error_message(
            "400 `prompt too long; exceeded max context length by 100918 tokens`",
            "ollama"
        ),
        Some(32_768)
    ));
    assert!(is_context_overflow(
        &create_error_message(r#"400 {"code":"1261","message":"Prompt too long"}"#, "zai"),
        Some(1_048_576)
    ));
    assert!(is_context_overflow(
        &create_error_message(
            r#"400 {"code":"1261","message":"Prompt exceeds max length"}"#,
            "zai"
        ),
        Some(1_048_576)
    ));
    assert!(is_context_overflow(
        &create_error_message(
            "400 The input (516368 tokens) is longer than the model's context length (262144 tokens).",
            "together"
        ),
        Some(262_144)
    ));
    assert!(is_context_overflow(
        &create_error_message(
            "Error: 503 litellm.ServiceUnavailableError: litellm.MidStreamFallbackError: litellm.APIConnectionError: APIConnectionError: OpenAIException - Requested token count exceeds the model's maximum context length of 131072 tokens.",
            "ollama"
        ),
        Some(131_072)
    ));
    assert!(is_context_overflow(
        &create_error_message(
            r#"400: {"message":"litellm.ContextWindowExceededError: litellm.BadRequestError: litellm._pre_call_checks: Context Window exceeded for given call."}"#,
            "ollama"
        ),
        Some(262_144)
    ));
    assert!(is_context_overflow(
        &create_error_message(
            "Error: 400 Input length (265330) exceeds model's maximum context length (262144).",
            "ollama"
        ),
        Some(262_144)
    ));
    assert!(is_context_overflow(
        &create_error_message(
            "Provider returned error: Input length 131393 exceeds the maximum allowed input length of 131040 tokens.",
            "openrouter"
        ),
        Some(131_072)
    ));
    assert!(is_context_overflow(
        &create_error_message(
            "400 Prompt has 256468 tokens, but the configured context size is 256000 tokens",
            "ollama"
        ),
        Some(256_000)
    ));
    assert!(is_context_overflow(
        &create_error_message(
            "Prompt has 5,958,968 tokens, but the configured context size is 256,000 tokens",
            "ollama"
        ),
        Some(256_000)
    ));
    assert!(!is_context_overflow(
        &create_error_message("500 `model runner crashed unexpectedly`", "ollama"),
        Some(32_768)
    ));
}

#[test]
fn only_treats_bodyless_400_as_overflow_for_cerebras() {
    let err = "400 status code (no body)";
    assert!(is_context_overflow(
        &create_error_message(err, "cerebras"),
        Some(131_072)
    ));
    assert!(!is_context_overflow(
        &create_error_message(err, "opencode-go"),
        Some(1_000_000)
    ));
}

#[test]
fn excludes_non_overflow_throttling_and_rate_limit_errors() {
    for msg in [
        "Throttling error: Too many tokens, please wait before trying again.",
        "Service unavailable: The service is temporarily unavailable.",
        "Rate limit exceeded, please retry after 30 seconds.",
        "Too many requests. Please slow down.",
    ] {
        assert!(
            !is_context_overflow(&create_error_message(msg, "ollama"), Some(200_000)),
            "should be excluded: {msg}"
        );
    }
}

#[test]
fn detects_silent_overflow_and_xiaomi_length_overflow_and_recoverable_length() {
    // Silent overflow (z.ai style)
    let mut silent = create_length_stop_message(200_001, 0, 10, 0, "zai");
    silent.stop_reason = StopReason::Stop;
    assert!(is_context_overflow(&silent, Some(200_000)));

    // Xiaomi-style zero-output length overflow
    let xiaomi = create_length_stop_message(58, 1_048_512, 0, 0, "xiaomi");
    assert!(is_context_overflow(&xiaomi, Some(1_048_576)));

    // Recoverable length below desired output
    let partial = create_length_stop_message(3, 253_584, 16, 25_554, "openai");
    assert!(is_recoverable_length(&partial, 128_000));

    // Not recoverable when output reached desired limit
    let reached = create_length_stop_message(4062, 0, 1024, 0, "test-provider");
    assert!(!is_recoverable_length(&reached, 1024));

    // Zero-output length is recoverable
    let zero_out = create_length_stop_message(100, 0, 0, 0, "test-provider");
    assert!(is_recoverable_length(&zero_out, 128_000));

    // Normal length stop with output is not overflow
    let normal_len = create_length_stop_message(1000, 0, 4096, 0, "test-provider");
    assert!(!is_context_overflow(&normal_len, Some(200_000)));

    // Zero-output far below context is not overflow
    assert!(!is_context_overflow(&zero_out, Some(200_000)));
}

const WINDOW: u64 = 1_048_576;

fn model_with(max_tokens: u64, context_window: u64) -> Model {
    let mut base = get_model("openai", "gpt-4o-mini").unwrap();
    base.api = "openai-completions".to_string();
    base.context_window = context_window;
    base.max_tokens = max_tokens;
    base
}

fn context_with_input(input_tokens: u64) -> TranscriptContext {
    let assistant = AssistantMessage {
        content: vec![ContentBlock::text("ok")],
        api: "openai-completions".to_string(),
        provider: "openai".to_string(),
        model: "gpt-4o-mini".to_string(),
        response_model: None,
        response_id: None,
        provider_thinking_level: None,
        thinking_level: None,
        diagnostics: None,
        usage: Usage {
            input: input_tokens,
            total_tokens: input_tokens,
            ..Default::default()
        },
        stop_reason: StopReason::Stop,
        deferred: None,
        error_message: None,
        raw_stop_reason: None,
        end_turn: None,
        timestamp: 2,
        duration_ms: None,
    };
    normalize_context(&Context {
        system_prompt: None,
        messages: vec![
            Message::User(UserMessage::text("hi", 1)),
            Message::Assistant(assistant),
        ],
        tools: None,
    })
}

#[test]
fn clamp_max_tokens_to_context_cases() {
    let max_tokens =
        clamp_max_tokens_to_context(&model_with(943_718, WINDOW), &context_with_input(220_815), 943_718);
    assert_eq!(max_tokens, WINDOW - 220_815 - 33_123);
    assert!(229_747 + max_tokens <= WINDOW);

    assert_eq!(
        clamp_max_tokens_to_context(&model_with(WINDOW, WINDOW), &context_with_input(10_000), WINDOW),
        WINDOW - 10_000 - 4096
    );
    assert_eq!(
        clamp_max_tokens_to_context(&model_with(64_000, WINDOW), &context_with_input(100_000), 64_000),
        64_000
    );
    assert_eq!(
        clamp_max_tokens_to_context(&model_with(943_718, WINDOW), &context_with_input(912_000), 943_718),
        32_768
    );
    assert_eq!(
        clamp_max_tokens_to_context(
            &model_with(943_718, WINDOW),
            &context_with_input(1_030_000),
            943_718
        ),
        WINDOW - 1_030_000 - 4096
    );
    assert_eq!(
        clamp_max_tokens_to_context(&model_with(32_768, 32_768), &context_with_input(20_000), 32_768),
        32_768 - 20_000 - 4096
    );
    assert_eq!(
        clamp_max_tokens_to_context(
            &model_with(943_718, WINDOW),
            &context_with_input(1_050_000),
            943_718
        ),
        1
    );
}

#[test]
fn context_token_estimation_cases() {
    let make_asst = |timestamp: u64, total_tokens: u64| {
        Message::Assistant(AssistantMessage {
            content: vec![ContentBlock::text("kept")],
            api: "openai-responses".to_string(),
            provider: "openai".to_string(),
            model: "test-model".to_string(),
            response_model: None,
            response_id: None,
            provider_thinking_level: None,
            thinking_level: None,
            diagnostics: None,
            usage: Usage {
                input: total_tokens,
                total_tokens,
                ..Default::default()
            },
            stop_reason: StopReason::Stop,
            deferred: None,
            error_message: None,
            raw_stop_reason: None,
            end_turn: None,
            timestamp,
            duration_ms: None,
        })
    };
    let model = Model {
        id: "test-model".to_string(),
        name: "Test Model".to_string(),
        api: "openai-responses".to_string(),
        provider: "openai".to_string(),
        base_url: "https://api.openai.com/v1".to_string(),
        reasoning: false,
        input: vec![ModelInputModality::Text],
        cost: ModelCost::default(),
        context_window: 10_000,
        max_tokens: 8_000,
        ..Default::default()
    };

    // 1. Reserves 3.5 chars/token
    let ctx1 = normalize_context(&Context {
        system_prompt: None,
        messages: vec![
            make_asst(100, 2_000),
            Message::User(UserMessage {
                content: UserContent::Text("x".repeat(3_500)),
                timestamp: 200,
            }),
        ],
        tools: None,
    });
    assert_eq!(
        estimate_context_tokens(&ctx1),
        ContextUsageEstimate {
            tokens: 3_000,
            usage_tokens: 2_000,
            trailing_tokens: 1_000,
            last_usage_index: Some(0),
        }
    );
    assert_eq!(build_base_options(&model, &ctx1, None, None).max_tokens, Some(2_904));

    // 2. Ignores stale assistant usage after a newer prefix message
    let ctx2 = normalize_context(&Context {
        system_prompt: Some("system".to_string()),
        messages: vec![
            Message::User(UserMessage::text("summary", 200)),
            make_asst(100, 9_500),
            Message::User(UserMessage::text("x".repeat(4_000), 300)),
        ],
        tools: None,
    });
    assert_eq!(
        estimate_context_tokens(&ctx2),
        ContextUsageEstimate {
            tokens: 1_149,
            usage_tokens: 0,
            trailing_tokens: 1_149,
            last_usage_index: None,
        }
    );
    assert_eq!(build_base_options(&model, &ctx2, None, None).max_tokens, Some(4_755));

    // 3. Re-anchors after a response to the inserted context
    let ctx3 = normalize_context(&Context {
        system_prompt: None,
        messages: vec![
            Message::User(UserMessage::text("summary", 200)),
            make_asst(100, 9_500),
            Message::User(UserMessage::text("new prompt", 300)),
            make_asst(400, 2_000),
            Message::User(UserMessage::text("tail", 500)),
        ],
        tools: None,
    });
    assert_eq!(
        estimate_context_tokens(&ctx3),
        ContextUsageEstimate {
            tokens: 2_002,
            usage_tokens: 2_000,
            trailing_tokens: 2,
            last_usage_index: Some(3),
        }
    );
}
