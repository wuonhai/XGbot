use pi_ai::{
    complete, faux_assistant_message, faux_assistant_text, faux_text, faux_thinking,
    faux_tool_call, now_millis, register_faux_provider, stream, AbortController,
    AssistantMessageEvent, CacheRetention, ContentBlock, Context, FauxAssistantMessageOptions,
    FauxModelDefinition, FauxResponseStep, FauxTokenSize, Message, RegisterFauxProviderOptions,
    StopReason, StreamOptions, Tool, ToolResultMessage, UserContent, UserContentBlock, UserMessage,
};
use serde_json::json;

fn user_msg(text: &str) -> Message {
    Message::User(UserMessage::text(text, now_millis()))
}

#[tokio::test]
async fn registers_custom_provider_and_estimates_usage() {
    let reg = register_faux_provider(RegisterFauxProviderOptions::default());
    reg.set_responses(vec![faux_assistant_text("hello world").into()]);

    let ctx = Context {
        system_prompt: Some("Be concise.".to_string()),
        messages: vec![user_msg("hi there")],
        tools: None,
    };

    let response = complete(&reg.get_model(), &ctx, None).await.unwrap();
    assert_eq!(response.content, vec![faux_text("hello world")]);
    assert!(response.usage.input > 0);
    assert!(response.usage.output > 0);
    assert_eq!(
        response.usage.total_tokens,
        response.usage.input + response.usage.output
    );
    assert_eq!(reg.state().call_count, 1);
    reg.unregister();
}

#[tokio::test]
async fn supports_helper_blocks_for_text_thinking_and_tool_calls() {
    let reg = register_faux_provider(RegisterFauxProviderOptions::default());
    let mut args = serde_json::Map::new();
    args.insert("text".to_string(), json!("hi"));
    reg.set_responses(vec![faux_assistant_message(
        vec![
            faux_thinking("think"),
            faux_tool_call("echo", args.clone(), None),
            faux_text("done"),
        ],
        FauxAssistantMessageOptions {
            stop_reason: Some(StopReason::ToolUse),
            ..Default::default()
        },
    )
    .into()]);

    let response = complete(
        &reg.get_model(),
        &Context {
            messages: vec![user_msg("hi")],
            ..Default::default()
        },
        None,
    )
    .await
    .unwrap();

    assert_eq!(response.content.len(), 3);
    assert_eq!(response.content[0], faux_thinking("think"));
    match &response.content[1] {
        ContentBlock::ToolCall(tc) => {
            assert!(!tc.id.is_empty());
            assert_eq!(tc.name, "echo");
            assert_eq!(tc.arguments, args);
        }
        other => panic!("expected toolCall, got {other:?}"),
    }
    assert_eq!(response.content[2], faux_text("done"));
    assert_eq!(response.stop_reason, StopReason::ToolUse);
    reg.unregister();
}

#[tokio::test]
async fn supports_multiple_models_with_per_model_reasoning_and_factories() {
    let reg = register_faux_provider(RegisterFauxProviderOptions {
        models: Some(vec![
            FauxModelDefinition {
                id: "faux-fast".to_string(),
                name: Some("Faux Fast".to_string()),
                reasoning: Some(false),
                ..Default::default()
            },
            FauxModelDefinition {
                id: "faux-thinker".to_string(),
                name: Some("Faux Thinker".to_string()),
                reasoning: Some(true),
                ..Default::default()
            },
        ]),
        ..Default::default()
    });
    reg.set_responses(vec![
        FauxResponseStep::from_sync(|_, _, _, model| {
            Ok(faux_assistant_text(format!("{}:{}", model.id, model.reasoning)))
        }),
        FauxResponseStep::from_sync(|_, _, _, model| {
            Ok(faux_assistant_text(format!("{}:{}", model.id, model.reasoning)))
        }),
    ]);

    assert_eq!(
        reg.models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        vec!["faux-fast", "faux-thinker"]
    );
    assert_eq!(reg.get_model().id, "faux-fast");
    assert!(!reg.get_model_by_id("faux-fast").unwrap().reasoning);
    assert!(reg.get_model_by_id("faux-thinker").unwrap().reasoning);

    let ctx = Context {
        messages: vec![user_msg("hi")],
        ..Default::default()
    };
    let fast = complete(&reg.get_model_by_id("faux-fast").unwrap(), &ctx, None)
        .await
        .unwrap();
    let thinker = complete(&reg.get_model_by_id("faux-thinker").unwrap(), &ctx, None)
        .await
        .unwrap();
    assert_eq!(fast.content, vec![faux_text("faux-fast:false")]);
    assert_eq!(thinker.content, vec![faux_text("faux-thinker:true")]);
    reg.unregister();
}

#[tokio::test]
async fn rewrites_api_provider_and_model_on_returned_messages() {
    let reg = register_faux_provider(RegisterFauxProviderOptions {
        api: Some("faux:test-rewrite".to_string()),
        provider: Some("faux-provider".to_string()),
        models: Some(vec![FauxModelDefinition {
            id: "faux-model".to_string(),
            ..Default::default()
        }]),
        ..Default::default()
    });
    reg.set_responses(vec![faux_assistant_text("hello").into()]);
    let res = complete(
        &reg.get_model(),
        &Context {
            messages: vec![user_msg("hi")],
            ..Default::default()
        },
        None,
    )
    .await
    .unwrap();
    assert_eq!(res.api, "faux:test-rewrite");
    assert_eq!(res.provider, "faux-provider");
    assert_eq!(res.model, "faux-model");
    reg.unregister();
}

#[tokio::test]
async fn consumes_queued_responses_in_order_and_errors_when_exhausted() {
    let reg = register_faux_provider(RegisterFauxProviderOptions::default());
    reg.set_responses(vec![
        faux_assistant_text("first").into(),
        faux_assistant_text("second").into(),
    ]);
    let ctx = Context {
        messages: vec![user_msg("hi")],
        ..Default::default()
    };

    let first = complete(&reg.get_model(), &ctx, None).await.unwrap();
    let second = complete(&reg.get_model(), &ctx, None).await.unwrap();
    let exhausted = complete(&reg.get_model(), &ctx, None).await.unwrap();

    assert_eq!(first.content, vec![faux_text("first")]);
    assert_eq!(second.content, vec![faux_text("second")]);
    assert_eq!(exhausted.stop_reason, StopReason::Error);
    assert_eq!(
        exhausted.error_message.as_deref(),
        Some("No more faux responses queued")
    );
    assert_eq!(reg.get_pending_response_count(), 0);
    assert_eq!(reg.state().call_count, 3);
    reg.unregister();
}

#[tokio::test]
async fn can_replace_and_append_queued_responses() {
    let reg = register_faux_provider(RegisterFauxProviderOptions::default());
    let ctx = Context {
        messages: vec![user_msg("hi")],
        ..Default::default()
    };
    reg.set_responses(vec![faux_assistant_text("first").into()]);
    assert_eq!(
        complete(&reg.get_model(), &ctx, None).await.unwrap().content,
        vec![faux_text("first")]
    );
    assert_eq!(reg.get_pending_response_count(), 0);

    reg.set_responses(vec![faux_assistant_text("second").into()]);
    assert_eq!(reg.get_pending_response_count(), 1);
    assert_eq!(
        complete(&reg.get_model(), &ctx, None).await.unwrap().content,
        vec![faux_text("second")]
    );

    reg.append_responses(vec![
        faux_assistant_text("third").into(),
        faux_assistant_text("fourth").into(),
    ]);
    assert_eq!(reg.get_pending_response_count(), 2);
    assert_eq!(
        complete(&reg.get_model(), &ctx, None).await.unwrap().content,
        vec![faux_text("third")]
    );
    assert_eq!(
        complete(&reg.get_model(), &ctx, None).await.unwrap().content,
        vec![faux_text("fourth")]
    );
    assert_eq!(reg.get_pending_response_count(), 0);
    reg.unregister();
}

#[tokio::test]
async fn supports_async_factory_factory_error_and_pending_stop_reason_rejection() {
    let reg = register_faux_provider(RegisterFauxProviderOptions::default());
    let ctx = Context {
        messages: vec![user_msg("hi")],
        ..Default::default()
    };

    // Async factory
    reg.set_responses(vec![FauxResponseStep::from_async(|ctx, _, state, _| async move {
        Ok(faux_assistant_text(format!(
            "{}:{}",
            ctx.messages.len(),
            state.call_count
        )))
    })]);
    let res = complete(&reg.get_model(), &ctx, None).await.unwrap();
    assert_eq!(res.content, vec![faux_text("1:1")]);

    // Factory error
    reg.set_responses(vec![FauxResponseStep::from_sync(|_, _, _, _| {
        Err("boom".to_string())
    })]);
    let events = stream(&reg.get_model(), &ctx, None)
        .unwrap()
        .collect_all()
        .await;
    assert_eq!(events.len(), 1);
    match &events[0] {
        AssistantMessageEvent::Error { error, .. } => {
            assert_eq!(error.stop_reason, StopReason::Error);
            assert_eq!(error.error_message.as_deref(), Some("boom"));
        }
        other => panic!("expected error, got {other:?}"),
    }

    // Rejects stopReason: pending
    reg.set_responses(vec![faux_assistant_message(
        vec![faux_text("partial")],
        FauxAssistantMessageOptions {
            stop_reason: Some(StopReason::Pending),
            ..Default::default()
        },
    )
    .into()]);
    let events = stream(&reg.get_model(), &ctx, None)
        .unwrap()
        .collect_all()
        .await;
    assert!(!events.iter().any(|e| matches!(e, AssistantMessageEvent::Done { .. })));
    match events.last().unwrap() {
        AssistantMessageEvent::Error { error, .. } => {
            assert_eq!(error.stop_reason, StopReason::Error);
            assert_eq!(
                error.error_message.as_deref(),
                Some("Faux response ended without a stop reason")
            );
        }
        other => panic!("expected error, got {other:?}"),
    }
    reg.unregister();
}

#[tokio::test]
async fn simulates_prompt_caching_per_session_and_common_prefix() {
    let reg = register_faux_provider(RegisterFauxProviderOptions::default());
    reg.set_responses(vec![
        faux_assistant_text("a").into(),
        faux_assistant_text("b").into(),
        faux_assistant_text("c").into(),
        faux_assistant_text("d").into(),
    ]);
    let opts = StreamOptions {
        session_id: Some("session-1".to_string()),
        cache_retention: Some(CacheRetention::Short),
        ..Default::default()
    };

    // "user:hello world" (16 chars -> 4 tokens)
    let first = complete(
        &reg.get_model(),
        &Context {
            messages: vec![Message::User(UserMessage::text("hello world", 1))],
            ..Default::default()
        },
        Some(&opts),
    )
    .await
    .unwrap();
    assert_eq!(first.usage.input, 0);
    assert_eq!(first.usage.cache_read, 0);
    assert_eq!(first.usage.cache_write, 4);

    // 16 + 2 + 9 = 27 chars -> 7 tokens (4 read + 3 write)
    let extended = complete(
        &reg.get_model(),
        &Context {
            messages: vec![
                Message::User(UserMessage::text("hello world", 1)),
                Message::User(UserMessage::text("next", 2)),
            ],
            ..Default::default()
        },
        Some(&opts),
    )
    .await
    .unwrap();
    assert_eq!(extended.usage.input, 0);
    assert_eq!(extended.usage.cache_read, 4);
    assert_eq!(extended.usage.cache_write, 3);

    // Differs after "user:hello w" (12 chars -> 3 tokens read, 4 write)
    let edited = complete(
        &reg.get_model(),
        &Context {
            messages: vec![
                Message::User(UserMessage::text("hello wide", 1)),
                Message::User(UserMessage::text("next", 2)),
            ],
            ..Default::default()
        },
        Some(&opts),
    )
    .await
    .unwrap();
    assert_eq!(edited.usage.input, 0);
    assert_eq!(edited.usage.cache_read, 3);
    assert_eq!(edited.usage.cache_write, 4);

    // cacheRetention: none disables cache simulation
    let no_cache_opts = StreamOptions {
        session_id: Some("session-1".to_string()),
        cache_retention: Some(CacheRetention::None),
        ..Default::default()
    };
    let uncached = complete(
        &reg.get_model(),
        &Context {
            messages: vec![Message::User(UserMessage::text("hello wide", 1))],
            ..Default::default()
        },
        Some(&no_cache_opts),
    )
    .await
    .unwrap();
    assert_eq!(uncached.usage.cache_read, 0);
    assert_eq!(uncached.usage.cache_write, 0);
    reg.unregister();
}

#[tokio::test]
async fn streams_exact_event_order_and_tool_call_deltas() {
    let reg = register_faux_provider(RegisterFauxProviderOptions {
        token_size: Some(FauxTokenSize {
            min: Some(1),
            max: Some(1),
        }),
        ..Default::default()
    });
    reg.set_responses(vec![faux_assistant_message(
        vec![
            faux_thinking("go"),
            faux_text("ok"),
            faux_tool_call("echo", serde_json::Map::new(), Some("tool-1".to_string())),
        ],
        FauxAssistantMessageOptions {
            stop_reason: Some(StopReason::ToolUse),
            ..Default::default()
        },
    )
    .into()]);

    let events = stream(
        &reg.get_model(),
        &Context {
            messages: vec![user_msg("hi")],
            ..Default::default()
        },
        None,
    )
    .unwrap()
    .collect_all()
    .await;

    match &events[0] {
        AssistantMessageEvent::Start { partial } => {
            assert_eq!(partial.stop_reason, StopReason::Pending);
        }
        other => panic!("expected start, got {other:?}"),
    }
    let types: Vec<&str> = events.iter().map(|e| e.event_type()).collect();
    assert_eq!(
        types,
        vec![
            "start",
            "thinking_start",
            "thinking_delta",
            "thinking_end",
            "text_start",
            "text_delta",
            "text_end",
            "toolcall_start",
            "toolcall_delta",
            "toolcall_end",
            "done",
        ]
    );

    // Multi-tool-call + usage with images & tool results
    let mut args1 = serde_json::Map::new();
    args1.insert("text".to_string(), json!("one"));
    let mut args2 = serde_json::Map::new();
    args2.insert("text".to_string(), json!("two"));
    reg.set_responses(vec![faux_assistant_message(
        vec![
            faux_tool_call("echo", args1, Some("tool-1".to_string())),
            faux_tool_call("echo", args2, Some("tool-2".to_string())),
        ],
        FauxAssistantMessageOptions {
            stop_reason: Some(StopReason::ToolUse),
            ..Default::default()
        },
    )
    .into()]);
    let rich_ctx = Context {
        system_prompt: Some("sys".to_string()),
        messages: vec![
            Message::User(UserMessage {
                content: UserContent::Blocks(vec![
                    UserContentBlock::text("hello"),
                    UserContentBlock::image("abcd", "image/png"),
                ]),
                timestamp: 1,
            }),
            Message::ToolResult(ToolResultMessage {
                tool_call_id: "t0".to_string(),
                tool_name: "echo".to_string(),
                content: vec![UserContentBlock::text("tool out")],
                details: None,
                usage: None,
                is_error: false,
                timestamp: 2,
                duration_ms: None,
            }),
        ],
        tools: Some(vec![Tool::new(
            "echo",
            "Echo back text",
            json!({ "type": "object", "properties": { "text": { "type": "string" } } }),
        )]),
    };
    let events = stream(&reg.get_model(), &rich_ctx, None)
        .unwrap()
        .collect_all()
        .await;
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, AssistantMessageEvent::ToolcallStart { .. }))
            .count(),
        2
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, AssistantMessageEvent::ToolcallEnd { .. }))
            .count(),
        2
    );
    reg.unregister();
}

#[tokio::test]
async fn supports_aborting_before_and_during_paced_streams_and_unregister() {
    let reg = register_faux_provider(RegisterFauxProviderOptions {
        tokens_per_second: Some(100.0),
        token_size: Some(FauxTokenSize {
            min: Some(3),
            max: Some(3),
        }),
        ..Default::default()
    });

    // Abort before first chunk
    reg.set_responses(vec![faux_assistant_text("abcdefghijklmnopqrstuvwxyz").into()]);
    let controller = AbortController::new();
    controller.abort();
    let events = stream(
        &reg.get_model(),
        &Context {
            messages: vec![user_msg("hi")],
            ..Default::default()
        },
        Some(&StreamOptions {
            signal: Some(controller.signal()),
            ..Default::default()
        }),
    )
    .unwrap()
    .collect_all()
    .await;
    assert_eq!(events.len(), 1);
    match &events[0] {
        AssistantMessageEvent::Error { reason, error } => {
            assert_eq!(*reason, StopReason::Aborted);
            assert_eq!(error.stop_reason, StopReason::Aborted);
        }
        other => panic!("expected aborted error, got {other:?}"),
    }

    // Abort mid-text stream
    reg.set_responses(vec![faux_assistant_text("abcdefghijklmnopqrstuvwxyz").into()]);
    let controller = AbortController::new();
    let s = stream(
        &reg.get_model(),
        &Context {
            messages: vec![user_msg("hi")],
            ..Default::default()
        },
        Some(&StreamOptions {
            signal: Some(controller.signal()),
            ..Default::default()
        }),
    )
    .unwrap();
    let mut types = Vec::new();
    let mut text_deltas = 0;
    while let Some(ev) = s.next_event().await {
        types.push(ev.event_type());
        if matches!(ev, AssistantMessageEvent::TextDelta { .. }) {
            text_deltas += 1;
            controller.abort();
        }
    }
    assert_eq!(text_deltas, 1);
    assert!(types.contains(&"text_start"));
    assert!(types.contains(&"error"));
    assert!(!types.contains(&"text_end"));

    // Abort mid-thinking stream
    reg.set_responses(vec![faux_assistant_message(
        vec![faux_thinking("abcdefghijklmnopqrstuvwxyz")],
        FauxAssistantMessageOptions::default(),
    )
    .into()]);
    let controller = AbortController::new();
    let s = stream(
        &reg.get_model(),
        &Context {
            messages: vec![user_msg("hi")],
            ..Default::default()
        },
        Some(&StreamOptions {
            signal: Some(controller.signal()),
            ..Default::default()
        }),
    )
    .unwrap();
    let mut types = Vec::new();
    let mut thinking_deltas = 0;
    while let Some(ev) = s.next_event().await {
        types.push(ev.event_type());
        if matches!(ev, AssistantMessageEvent::ThinkingDelta { .. }) {
            thinking_deltas += 1;
            controller.abort();
        }
    }
    assert_eq!(thinking_deltas, 1);
    assert!(types.contains(&"thinking_start"));
    assert!(types.contains(&"error"));
    assert!(!types.contains(&"thinking_end"));

    // Abort mid-toolcall stream
    let mut args = serde_json::Map::new();
    args.insert("text".to_string(), json!("abcdefghijklmnopqrstuvwxyz"));
    args.insert("count".to_string(), json!(123456789));
    reg.set_responses(vec![faux_assistant_message(
        vec![faux_tool_call("echo", args, Some("tool-1".to_string()))],
        FauxAssistantMessageOptions {
            stop_reason: Some(StopReason::ToolUse),
            ..Default::default()
        },
    )
    .into()]);
    let controller = AbortController::new();
    let s = stream(
        &reg.get_model(),
        &Context {
            messages: vec![user_msg("hi")],
            ..Default::default()
        },
        Some(&StreamOptions {
            signal: Some(controller.signal()),
            ..Default::default()
        }),
    )
    .unwrap();
    let mut types = Vec::new();
    let mut tool_deltas = 0;
    while let Some(ev) = s.next_event().await {
        types.push(ev.event_type());
        if matches!(ev, AssistantMessageEvent::ToolcallDelta { .. }) {
            tool_deltas += 1;
            controller.abort();
        }
    }
    assert_eq!(tool_deltas, 1);
    assert!(types.contains(&"toolcall_start"));
    assert!(types.contains(&"error"));
    assert!(!types.contains(&"toolcall_end"));

    // Unregister causes error
    let api_name = reg.api.clone();
    let model = reg.get_model();
    reg.unregister();
    let err = complete(
        &model,
        &Context {
            messages: vec![user_msg("hi")],
            ..Default::default()
        },
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(
        err.to_string(),
        format!("No API provider registered for api: {api_name}")
    );
}
