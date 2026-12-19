use pi_ai::{
    cleanup_session_resources, collapse_system_messages, get_current_system_prompt,
    get_current_tools, get_tool_state_changes, has_exceeded_strict_tool_limits,
    mark_strict_tool_limits_exceeded, normalize_context, resolve_transcript_tools, Context,
    Message, SystemContent, SystemMessage, Tool, ToolReference, TranscriptToolSupport,
    UserMessage,
};
use serde_json::json;

#[test]
fn strict_tool_limits_remembers_marked_sessions_and_evicts_beyond_10000() {
    cleanup_session_resources(None);

    mark_strict_tool_limits_exceeded(Some("a"));
    mark_strict_tool_limits_exceeded(Some("b"));
    mark_strict_tool_limits_exceeded(None);
    assert!(has_exceeded_strict_tool_limits(Some("a")));
    assert!(!has_exceeded_strict_tool_limits(Some("c")));
    assert!(!has_exceeded_strict_tool_limits(None));

    cleanup_session_resources(Some("a"));
    assert!(!has_exceeded_strict_tool_limits(Some("a")));
    assert!(has_exceeded_strict_tool_limits(Some("b")));

    cleanup_session_resources(None);
    assert!(!has_exceeded_strict_tool_limits(Some("b")));

    for index in 0..=10_000 {
        mark_strict_tool_limits_exceeded(Some(&format!("session-{index}")));
    }
    assert!(!has_exceeded_strict_tool_limits(Some("session-0")));
    assert!(has_exceeded_strict_tool_limits(Some("session-1")));
    assert!(has_exceeded_strict_tool_limits(Some("session-10000")));

    cleanup_session_resources(None);
}

#[test]
fn transcript_tool_changes_and_system_message_replay() {
    let tool_a = Tool::new("a", "Tool A", json!({ "type": "object" }));
    let tool_b = Tool::new("b", "Tool B", json!({ "type": "object" }));
    let tool_a_v2 = Tool::new("a", "Tool A v2", json!({ "type": "object" }));

    let changes = get_tool_state_changes(
        std::slice::from_ref(&tool_a),
        &[tool_a_v2.clone(), tool_b.clone()],
    );
    assert_eq!(changes.tools_added.len(), 2);
    assert_eq!(
        changes.tools_removed,
        vec![ToolReference {
            name: "a".to_string()
        }]
    );

    let mut ctx = normalize_context(&Context {
        system_prompt: Some("Base prompt".to_string()),
        messages: vec![Message::User(UserMessage::text("hi", 1))],
        tools: Some(vec![tool_a.clone()]),
    });
    ctx.messages.push(Message::System(SystemMessage {
        content: SystemContent::Text("Extra rule".to_string()),
        sections: None,
        tools_added: Some(vec![tool_b.clone()]),
        tools_removed: Some(vec![ToolReference {
            name: "a".to_string(),
        }]),
        timestamp: 2,
    }));

    assert_eq!(
        get_current_system_prompt(&ctx.messages),
        "Base prompt\n\nExtra rule"
    );
    let current_tools = get_current_tools(&ctx.messages);
    assert_eq!(current_tools.len(), 1);
    assert_eq!(current_tools[0].name, "b");

    let resolved_none = resolve_transcript_tools(&ctx.messages, TranscriptToolSupport::None);
    assert_eq!(resolved_none.request_tools.len(), 1);
    assert_eq!(resolved_none.folded_system_messages, 2);

    let resolved_additions =
        resolve_transcript_tools(&ctx.messages, TranscriptToolSupport::Additions);
    assert_eq!(resolved_additions.folded_system_messages, 2);
    assert_eq!(resolved_additions.request_tools.len(), 1);

    let resolved_changes = resolve_transcript_tools(&ctx.messages, TranscriptToolSupport::Changes);
    assert!(resolved_changes.request_tools.is_empty());
    assert_eq!(resolved_changes.folded_system_messages, 0);

    let collapsed = collapse_system_messages(&ctx);
    assert_eq!(collapsed.messages.len(), 2);
    assert_eq!(collapsed.messages[0].role(), "system");
    assert_eq!(collapsed.messages[1].role(), "user");
}
