use pi_ai::{
    normalize_anthropic_tool_call_id, normalize_openai_tool_call_id, now_millis,
    split_error_tool_result_images, transform_messages, AssistantMessage, ContentBlock, Message,
    Model, ModelCost, ModelInputModality, StopReason, SystemContent, SystemMessage, TextContent,
    ThinkingContent, ToolCall, ToolResultMessage, Usage, UserContent, UserContentBlock,
    UserMessage,
};
use serde_json::{json, Map};

fn kimi_model() -> Model {
    Model {
        id: "moonshotai/Kimi-K3".to_string(),
        name: "Kimi K3".to_string(),
        api: "openai-completions".to_string(),
        provider: "sference".to_string(),
        base_url: "https://api.sference.com/v1".to_string(),
        reasoning: true,
        input: vec![ModelInputModality::Text, ModelInputModality::Image],
        cost: ModelCost::default(),
        context_window: 1_048_576,
        max_tokens: 32_768,
        ..Default::default()
    }
}

fn copilot_claude_model() -> Model {
    Model {
        id: "claude-sonnet-4.6".to_string(),
        name: "Claude Sonnet 4.6".to_string(),
        api: "anthropic-messages".to_string(),
        provider: "github-copilot".to_string(),
        base_url: "https://api.individual.githubcopilot.com".to_string(),
        reasoning: true,
        input: vec![ModelInputModality::Text, ModelInputModality::Image],
        cost: ModelCost::default(),
        context_window: 128_000,
        max_tokens: 16_000,
        ..Default::default()
    }
}

fn assistant_msg(
    api: &str,
    provider: &str,
    model: &str,
    stop_reason: StopReason,
    content: Vec<ContentBlock>,
) -> AssistantMessage {
    AssistantMessage {
        content,
        api: api.to_string(),
        provider: provider.to_string(),
        model: model.to_string(),
        response_model: None,
        response_id: None,
        provider_thinking_level: None,
        thinking_level: None,
        diagnostics: None,
        usage: Usage::default(),
        stop_reason,
        deferred: None,
        error_message: None,
        raw_stop_reason: None,
        end_turn: None,
        timestamp: now_millis(),
        duration_ms: None,
    }
}

#[test]
fn drops_cross_model_thinking_instead_of_sending_as_text() {
    let mut bash_args = Map::new();
    bash_args.insert("command".to_string(), json!("curl -v"));

    let messages = vec![
        Message::User(UserMessage::text("Why does curl work but node fails?", 1)),
        Message::Assistant(assistant_msg(
            "openai-completions",
            "sference",
            "zai-org/GLM-5.3",
            StopReason::ToolUse,
            vec![
                ContentBlock::Thinking(ThinkingContent {
                    thinking: "The user asks about ECONNRESET.".to_string(),
                    thinking_signature: Some("reasoning_content".to_string()),
                    redacted: None,
                }),
                ContentBlock::text("Let me check the TLS versions."),
                ContentBlock::tool_call("call_1", "bash", bash_args.clone()),
            ],
        )),
        Message::ToolResult(ToolResultMessage {
            tool_call_id: "call_1".to_string(),
            tool_name: "bash".to_string(),
            content: vec![UserContentBlock::text("TLSv1.2")],
            details: None,
            usage: None,
            is_error: false,
            timestamp: 2,
            duration_ms: None,
        }),
    ];

    let result = transform_messages(&messages, &kimi_model(), None);
    let asst = result
        .iter()
        .find_map(|m| match m {
            Message::Assistant(a) => Some(a),
            _ => None,
        })
        .unwrap();

    assert_eq!(
        asst.content,
        vec![
            ContentBlock::text("Let me check the TLS versions."),
            ContentBlock::tool_call("call_1", "bash", bash_args),
        ]
    );
}

#[test]
fn keeps_thinking_only_from_target_model_when_models_alternate() {
    let mk_thinking = |text: &str| {
        ContentBlock::Thinking(ThinkingContent {
            thinking: text.to_string(),
            thinking_signature: Some("reasoning_content".to_string()),
            redacted: None,
        })
    };
    let messages = vec![
        Message::User(UserMessage::text("1", 1)),
        Message::Assistant(assistant_msg(
            "openai-completions",
            "sference",
            "moonshotai/Kimi-K3",
            StopReason::Stop,
            vec![mk_thinking("kimi 1"), ContentBlock::text("a")],
        )),
        Message::User(UserMessage::text("2", 2)),
        Message::Assistant(assistant_msg(
            "openai-completions",
            "sference",
            "zai-org/GLM-5.3",
            StopReason::Stop,
            vec![mk_thinking("glm 1"), ContentBlock::text("b")],
        )),
        Message::User(UserMessage::text("3", 3)),
        Message::Assistant(assistant_msg(
            "openai-completions",
            "sference",
            "moonshotai/Kimi-K3",
            StopReason::Stop,
            vec![mk_thinking("kimi 2"), ContentBlock::text("c")],
        )),
        Message::User(UserMessage::text("4", 4)),
        Message::Assistant(assistant_msg(
            "openai-completions",
            "sference",
            "zai-org/GLM-5.3",
            StopReason::Stop,
            vec![mk_thinking("glm 2"), ContentBlock::text("d")],
        )),
        Message::User(UserMessage::text("hi", 5)),
    ];

    let result = transform_messages(&messages, &kimi_model(), None);
    let contents: Vec<Vec<ContentBlock>> = result
        .into_iter()
        .filter_map(|m| match m {
            Message::Assistant(a) => Some(a.content),
            _ => None,
        })
        .collect();
    assert_eq!(
        contents,
        vec![
            vec![mk_thinking("kimi 1"), ContentBlock::text("a")],
            vec![ContentBlock::text("b")],
            vec![mk_thinking("kimi 2"), ContentBlock::text("c")],
            vec![ContentBlock::text("d")],
        ]
    );
}

#[test]
fn strips_thought_signature_and_synthesizes_orphaned_tool_results() {
    let model = copilot_claude_model();
    let mut ls_args = Map::new();
    ls_args.insert("command".to_string(), json!("ls"));
    let mut tc = ToolCall::new("call_123", "bash", ls_args);
    tc.thought_signature = Some(r#"{"type":"reasoning.encrypted","id":"call_123"}"#.to_string());

    let messages = vec![
        Message::User(UserMessage::text("run a command", 1)),
        Message::Assistant(assistant_msg(
            "openai-responses",
            "github-copilot",
            "gpt-5",
            StopReason::ToolUse,
            vec![ContentBlock::ToolCall(tc)],
        )),
        Message::ToolResult(ToolResultMessage {
            tool_call_id: "call_123".to_string(),
            tool_name: "bash".to_string(),
            content: vec![UserContentBlock::text("output")],
            details: None,
            usage: None,
            is_error: false,
            timestamp: 2,
            duration_ms: None,
        }),
    ];

    let result = transform_messages(&messages, &model, Some(&normalize_anthropic_tool_call_id));
    let asst = result
        .iter()
        .find_map(|m| match m {
            Message::Assistant(a) => Some(a),
            _ => None,
        })
        .unwrap();
    match &asst.content[0] {
        ContentBlock::ToolCall(tc) => assert_eq!(tc.thought_signature, None),
        other => panic!("unexpected: {other:?}"),
    }

    // Trailing orphaned tool call with pipe ID normalized
    let orphan_msgs = vec![
        Message::User(UserMessage::text("read the file", 1)),
        Message::Assistant(assistant_msg(
            "openai-responses",
            "github-copilot",
            "gpt-5",
            StopReason::ToolUse,
            vec![ContentBlock::tool_call(
                "call_123|fc_123",
                "read",
                Map::new(),
            )],
        )),
    ];
    let result = transform_messages(&orphan_msgs, &model, Some(&normalize_anthropic_tool_call_id));
    match result.last().unwrap() {
        Message::ToolResult(tr) => {
            assert_eq!(tr.tool_call_id, "call_123_fc_123");
            assert_eq!(tr.tool_name, "read");
            assert!(tr.is_error);
            assert_eq!(tr.content, vec![UserContentBlock::text("No result provided")]);
        }
        other => panic!("expected synthetic toolResult, got {other:?}"),
    }

    // Partial batch: synthesizes only for missing calls
    let partial_msgs = vec![
        Message::User(UserMessage::text("run commands", 1)),
        Message::Assistant(assistant_msg(
            "openai-responses",
            "github-copilot",
            "gpt-5",
            StopReason::ToolUse,
            vec![
                ContentBlock::tool_call("call_1|fc_1", "read", Map::new()),
                ContentBlock::tool_call("call_2|fc_2", "bash", Map::new()),
            ],
        )),
        Message::ToolResult(ToolResultMessage {
            tool_call_id: "call_1|fc_1".to_string(),
            tool_name: "read".to_string(),
            content: vec![UserContentBlock::text("done")],
            details: None,
            usage: None,
            is_error: false,
            timestamp: 2,
            duration_ms: None,
        }),
    ];
    let result = transform_messages(&partial_msgs, &model, Some(&normalize_anthropic_tool_call_id));
    let synthetic: Vec<&ToolResultMessage> = result
        .iter()
        .filter_map(|m| match m {
            Message::ToolResult(tr) if tr.is_error => Some(tr),
            _ => None,
        })
        .collect();
    assert_eq!(synthetic.len(), 1);
    assert_eq!(synthetic[0].tool_call_id, "call_2_fc_2");
    assert_eq!(synthetic[0].tool_name, "bash");
}

#[test]
fn holds_intervening_system_messages_and_skips_errored_aborted_assistants() {
    let model = kimi_model();
    let messages = vec![
        Message::User(UserMessage::text("start", 1)),
        Message::Assistant(assistant_msg(
            "openai-completions",
            "sference",
            "moonshotai/Kimi-K3",
            StopReason::ToolUse,
            vec![ContentBlock::tool_call("call_1", "bash", Map::new())],
        )),
        Message::System(SystemMessage {
            content: SystemContent::Text("mid-turn guidance".to_string()),
            sections: None,
            tools_added: None,
            tools_removed: None,
            timestamp: 2,
        }),
        Message::ToolResult(ToolResultMessage {
            tool_call_id: "call_1".to_string(),
            tool_name: "bash".to_string(),
            content: vec![UserContentBlock::text("ok")],
            details: None,
            usage: None,
            is_error: false,
            timestamp: 3,
            duration_ms: None,
        }),
        Message::Assistant(assistant_msg(
            "openai-completions",
            "sference",
            "moonshotai/Kimi-K3",
            StopReason::Error,
            vec![ContentBlock::text("partial error")],
        )),
        Message::Assistant(assistant_msg(
            "openai-completions",
            "sference",
            "moonshotai/Kimi-K3",
            StopReason::Aborted,
            vec![ContentBlock::text("partial abort")],
        )),
        Message::User(UserMessage::text("retry", 4)),
    ];

    let result = transform_messages(&messages, &model, None);
    let roles: Vec<&str> = result.iter().map(|m| m.role()).collect();
    assert_eq!(roles, vec!["user", "assistant", "toolResult", "system", "user"]);
}

#[test]
fn normalizes_long_pipe_separated_tool_call_ids_for_openai_and_anthropic() {
    let openai_model = Model {
        id: "gpt-4o".to_string(),
        api: "openai-completions".to_string(),
        provider: "openai".to_string(),
        ..Default::default()
    };
    let source = assistant_msg(
        "openai-responses",
        "openai",
        "gpt-5",
        StopReason::ToolUse,
        Vec::new(),
    );

    let long_id = format!("call_abc123|fc_{}", "x".repeat(450));
    let oai_norm = normalize_openai_tool_call_id(&long_id, &openai_model, &source);
    assert!(oai_norm.len() <= 40, "openai id too long: {}", oai_norm.len());
    assert!(oai_norm
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'));

    let anth_model = copilot_claude_model();
    let anth_norm = normalize_anthropic_tool_call_id(&long_id, &anth_model, &source);
    assert!(anth_norm.len() <= 64);
    assert!(anth_norm
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'));
}

#[test]
fn lax_message_content_and_image_downgrade_and_error_tool_image_split() {
    // Deserialize null/missing content safely
    let raw = json!([
        { "role": "user", "content": null, "timestamp": 1 },
        {
            "role": "assistant",
            "content": null,
            "api": "openai-completions",
            "provider": "openai",
            "model": "test-model",
            "usage": {
                "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 0,
                "cost": { "input": 0.0, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0, "total": 0.0 }
            },
            "stopReason": "stop",
            "timestamp": 2
        },
        {
            "role": "toolResult",
            "toolCallId": "call_1",
            "toolName": "web_search",
            "isError": false,
            "timestamp": 3
        }
    ]);
    let messages: Vec<Message> = serde_json::from_value(raw).unwrap();
    let text_only_model = Model {
        id: "test-model".to_string(),
        api: "openai-completions".to_string(),
        provider: "openai".to_string(),
        input: vec![ModelInputModality::Text],
        ..Default::default()
    };
    let result = transform_messages(&messages, &text_only_model, None);
    assert_eq!(result.len(), 3);

    // Non-vision model downgrades images and collapses consecutive placeholders
    let vision_msgs = vec![Message::User(UserMessage {
        content: UserContent::Blocks(vec![
            UserContentBlock::image("a", "image/png"),
            UserContentBlock::image("b", "image/png"),
            UserContentBlock::text("caption"),
        ]),
        timestamp: 1,
    })];
    let downgraded = transform_messages(&vision_msgs, &text_only_model, None);
    match &downgraded[0] {
        Message::User(u) => match &u.content {
            UserContent::Blocks(blocks) => {
                assert_eq!(
                    blocks,
                    &vec![
                        UserContentBlock::text("(image omitted: model does not support images)"),
                        UserContentBlock::text("caption"),
                    ]
                );
            }
            other => panic!("expected blocks: {other:?}"),
        },
        other => panic!("expected user: {other:?}"),
    }

    // split_error_tool_result_images
    let err_tr = ToolResultMessage {
        tool_call_id: "call_9".to_string(),
        tool_name: "screenshot".to_string(),
        content: vec![
            UserContentBlock::text("failed"),
            UserContentBlock::image("imgdata", "image/png"),
        ],
        details: None,
        usage: None,
        is_error: true,
        timestamp: 1,
        duration_ms: None,
    };
    let split = split_error_tool_result_images(&err_tr).unwrap();
    assert_eq!(
        split.content,
        vec![
            TextContent::new("failed"),
            TextContent::new("(image attached after the tool results)")
        ]
    );
    assert_eq!(
        split.caption,
        "Images from the error result of tool call call_9 (screenshot):"
    );
    assert_eq!(split.images.len(), 1);
}
