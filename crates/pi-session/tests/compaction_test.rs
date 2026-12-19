use pi_agent::AgentMessage;
use pi_ai::{
    faux_assistant_text, get_current_system_prompt, get_current_tools, register_faux_provider,
    AssistantMessage, CacheRetention, ContentBlock, FauxResponseStep, JsonObject, Message,
    RegisterFauxProviderOptions, StopReason, TextContent, ThinkingContent, Tool, ToolCall,
    ToolResultMessage, Usage, UsageCost, UserContent, UserContentBlock, UserMessage,
};
use pi_session::{
    compact, compact_with_warm_prefix, estimate_agent_message_tokens,
    estimate_framed_compaction_tokens, find_cut_point, prepare_compaction,
    prepare_compaction_with_keep_recent, prune_oversized_tool_results, serialize_conversation,
    should_compact, should_compact_for_budget, tool_pairing_balanced_before, CompactionSettings,
    SessionEntry, WarmPrefixContext, DEFAULT_HEADROOM_TOKENS, DEFAULT_KEEP_RECENT_TOKENS,
    DEFAULT_PRUNE_HEAD_CHARS, DEFAULT_PRUNE_TAIL_CHARS, DEFAULT_PRUNE_THRESHOLD_CHARS,
    DEFAULT_RESERVE_TOKENS, DEFAULT_RETAIN_RATIO, DEFAULT_THRESHOLD_RATIO,
    TOOL_RESULT_PRUNE_MARKER, WARM_PREFIX_COMPACTION_INSTRUCTION,
};
use serde_json::json;

fn make_usage(input: u64, output: u64, cache_read: u64, cache_write: u64) -> Usage {
    Usage {
        input,
        output,
        cache_read,
        cache_write,
        cache_write_1h: None,
        reasoning: None,
        image_output: None,
        total_tokens: input + output + cache_read + cache_write,
        cost: UsageCost::default(),
    }
}

fn user_msg(text: &str) -> AgentMessage {
    AgentMessage::Llm(Message::User(UserMessage {
        content: UserContent::Text(text.to_string()),
        timestamp: 1_000,
    }))
}

fn assistant_msg(text: &str, usage: Usage) -> AgentMessage {
    AgentMessage::Llm(Message::Assistant(AssistantMessage {
        content: vec![ContentBlock::Text(TextContent::new(text))],
        api: "anthropic-messages".to_string(),
        provider: "anthropic".to_string(),
        model: "claude-sonnet-4-5".to_string(),
        response_model: None,
        response_id: None,
        provider_thinking_level: None,
        thinking_level: None,
        diagnostics: None,
        usage,
        stop_reason: StopReason::Stop,
        deferred: None,
        error_message: None,
        raw_stop_reason: None,
        end_turn: None,
        timestamp: 2_000,
        duration_ms: None,
    }))
}

fn assistant_tool_call_msg(call_id: &str, tool_name: &str, path: &str) -> AgentMessage {
    let mut args = JsonObject::new();
    args.insert("path".to_string(), json!(path));
    AgentMessage::Llm(Message::Assistant(AssistantMessage {
        content: vec![ContentBlock::ToolCall(ToolCall::new(
            call_id, tool_name, args,
        ))],
        api: "anthropic-messages".to_string(),
        provider: "anthropic".to_string(),
        model: "claude-sonnet-4-5".to_string(),
        response_model: None,
        response_id: None,
        provider_thinking_level: None,
        thinking_level: None,
        diagnostics: None,
        usage: make_usage(100, 50, 0, 0),
        stop_reason: StopReason::ToolUse,
        deferred: None,
        error_message: None,
        raw_stop_reason: None,
        end_turn: None,
        timestamp: 2_000,
        duration_ms: None,
    }))
}

fn tool_result_msg(call_id: &str, tool_name: &str, text: &str) -> AgentMessage {
    AgentMessage::Llm(Message::ToolResult(ToolResultMessage {
        tool_call_id: call_id.to_string(),
        tool_name: tool_name.to_string(),
        content: vec![UserContentBlock::Text(TextContent::new(text))],
        details: None,
        usage: None,
        is_error: false,
        timestamp: 3_000,
        duration_ms: None,
    }))
}

fn msg_entry(id: &str, parent: Option<&str>, message: AgentMessage) -> SessionEntry {
    SessionEntry::Message {
        id: id.to_string(),
        parent_id: parent.map(ToString::to_string),
        timestamp: "2026-01-01T00:00:00Z".to_string(),
        message,
    }
}

#[test]
fn should_compact_respects_defaults_and_thresholds() {
    let defaults = CompactionSettings::default();
    assert!(defaults.enabled);
    assert_eq!(defaults.reserve_tokens, DEFAULT_RESERVE_TOKENS);
    assert_eq!(defaults.keep_recent_tokens, DEFAULT_KEEP_RECENT_TOKENS);

    let settings = CompactionSettings {
        enabled: true,
        reserve_tokens: 10_000,
        keep_recent_tokens: 20_000,
        ..Default::default()
    };
    assert!(should_compact(95_000, 100_000, &settings));
    assert!(!should_compact(90_000, 100_000, &settings));
    assert!(!should_compact(89_000, 100_000, &settings));

    let disabled = CompactionSettings {
        enabled: false,
        ..settings
    };
    assert!(!should_compact(95_000, 100_000, &disabled));
}

#[test]
fn estimate_agent_message_tokens_handles_text_tool_calls_and_images() {
    let u = user_msg(&"a".repeat(400));
    assert_eq!(estimate_agent_message_tokens(&u), 100);

    let img_user = AgentMessage::Llm(Message::User(UserMessage {
        content: UserContent::Blocks(vec![UserContentBlock::image("AAAA", "image/png")]),
        timestamp: 1,
    }));
    assert_eq!(estimate_agent_message_tokens(&img_user), 1200);

    let tc = assistant_tool_call_msg("c1", "read", "src/lib.rs");
    assert!(estimate_agent_message_tokens(&tc) > 0);
}

#[test]
fn find_cut_point_never_splits_tool_call_from_tool_result() {
    // Turn 1: old user + assistant
    // Turn 2: user + assistant(toolCall) + huge toolResult + final assistant
    let entries = vec![
        msg_entry("e0", None, user_msg(&"old user ".repeat(50))),
        msg_entry(
            "e1",
            Some("e0"),
            assistant_msg(&"old reply ".repeat(50), make_usage(100, 50, 0, 0)),
        ),
        msg_entry("e2", Some("e1"), user_msg("read the huge file")),
        msg_entry("e3", Some("e2"), assistant_tool_call_msg("tc1", "read", "big.txt")),
        msg_entry("e4", Some("e3"), tool_result_msg("tc1", "read", &"x".repeat(8000))),
        msg_entry(
            "e5",
            Some("e4"),
            assistant_msg("done reading", make_usage(5000, 100, 0, 0)),
        ),
    ];

    // Budget is 1000 tokens, exceeded inside huge toolResult (e4 = 2000 tokens).
    // Walking backward from e4 to the nearest tool-pairing-balanced boundary lands at e3 (Assistant toolCall),
    // keeping e3 (toolCall) + e4 (toolResult) + e5 intact so tool calls and results are NEVER split!
    let cut = find_cut_point(&entries, 0, entries.len(), 1000);
    assert_eq!(cut.first_kept_entry_index, 3);
    assert!(cut.is_split_turn);
    assert_eq!(cut.turn_start_index, Some(2));

    // Also test cutting cleanly between Turn 1 (with tool call + result) and Turn 2
    let entries2 = vec![
        msg_entry("e0", None, user_msg("turn 1")),
        msg_entry("e1", Some("e0"), assistant_tool_call_msg("tc1", "read", "a.rs")),
        msg_entry("e2", Some("e1"), tool_result_msg("tc1", "read", &"z".repeat(4000))),
        msg_entry("e3", Some("e2"), assistant_msg("t1 done", make_usage(2000, 50, 0, 0))),
        msg_entry("e4", Some("e3"), user_msg(&"turn 2 ".repeat(80))),
        msg_entry(
            "e5",
            Some("e4"),
            assistant_msg(&"t2 reply ".repeat(80), make_usage(3000, 50, 0, 0)),
        ),
    ];
    let cut2 = find_cut_point(&entries2, 0, entries2.len(), 200);
    // Turn 2 is ~320 tokens > 200, so cut right at Turn 2's User message (index 4).
    assert_eq!(cut2.first_kept_entry_index, 4);

    // Also allow BranchSummary as a valid cut boundary
    let entries3 = vec![
        msg_entry("e0", None, user_msg(&"old ".repeat(100))),
        SessionEntry::BranchSummary {
            id: "e1".to_string(),
            parent_id: Some("e0".to_string()),
            timestamp: "2026-01-01T00:00:01Z".to_string(),
            from_id: "x".to_string(),
            summary: "branched summary ".repeat(40),
            details: None,
        },
        msg_entry(
            "e2",
            Some("e1"),
            assistant_msg(&"after branch ".repeat(40), make_usage(1000, 50, 0, 0)),
        ),
    ];
    let cut3 = find_cut_point(&entries3, 0, entries3.len(), 200);
    assert_eq!(cut3.first_kept_entry_index, 1);
}

#[test]
fn serialize_conversation_formats_all_sections_and_truncates_long_tool_results() {
    let long_tool_output = "x".repeat(5000);
    let short_tool_output = "y".repeat(1500);

    let mut args = JsonObject::new();
    args.insert("path".to_string(), json!("a.ts"));

    let messages = vec![
        user_msg("Please inspect a.ts"),
        AgentMessage::Llm(Message::Assistant(AssistantMessage {
            content: vec![
                ContentBlock::Thinking(ThinkingContent::new("internal chain of thought")),
                ContentBlock::Text(TextContent::new("visible reply")),
                ContentBlock::ToolCall(ToolCall::new("tc1", "read", args)),
            ],
            api: "anthropic-messages".to_string(),
            provider: "anthropic".to_string(),
            model: "test".to_string(),
            response_model: None,
            response_id: None,
            provider_thinking_level: None,
            thinking_level: None,
            diagnostics: None,
            usage: Usage::default(),
            stop_reason: StopReason::ToolUse,
            deferred: None,
            error_message: None,
            raw_stop_reason: None,
            end_turn: None,
            timestamp: 2,
            duration_ms: None,
        })),
        tool_result_msg("tc1", "read", &long_tool_output),
        tool_result_msg("tc2", "read", &short_tool_output),
    ];

    let serialized = serialize_conversation(&messages);
    assert!(serialized.contains("[User]: Please inspect a.ts"));
    assert!(serialized.contains("[Assistant thinking]: internal chain of thought"));
    assert!(serialized.contains("[Assistant]: visible reply"));
    assert!(serialized.contains("[Assistant tool calls]: read(path=\"a.ts\")"));
    assert!(serialized.contains("[Tool result]: "));
    assert!(serialized.contains(&"x".repeat(2000)));
    assert!(!serialized.contains(&"x".repeat(3000)));
    assert!(serialized.contains("[... 3000 more characters truncated]"));
    assert!(serialized.contains(&format!("[Tool result]: {short_tool_output}")));
}

#[test]
fn prepare_compaction_handles_previous_compaction_and_file_ops() {
    let u1 = msg_entry("u1", None, user_msg(&"turn 1 ".repeat(30)));
    let a1 = msg_entry("a1", Some("u1"), assistant_tool_call_msg("t1", "read", "src/a.rs"));
    let r1 = msg_entry("r1", Some("a1"), tool_result_msg("t1", "read", "fn a() {}"));
    let u2 = msg_entry("u2", Some("r1"), user_msg(&"turn 2 kept ".repeat(40)));
    let a2 = msg_entry("a2", Some("u2"), assistant_tool_call_msg("t2", "edit", "src/b.rs"));
    let r2 = msg_entry("r2", Some("a2"), tool_result_msg("t2", "edit", "edited"));
    let comp1 = SessionEntry::Compaction {
        id: "c1".to_string(),
        parent_id: Some("r2".to_string()),
        timestamp: "2026-01-01T00:00:05Z".to_string(),
        summary: "First summary".to_string(),
        first_kept_entry_id: "u2".to_string(),
        tokens_before: 5000,
        details: Some(json!({
            "readFiles": ["src/a.rs"],
            "modifiedFiles": []
        })),
    };
    let u3 = msg_entry("u3", Some("c1"), user_msg(&"turn 3 new ".repeat(50)));
    let a3 = msg_entry(
        "a3",
        Some("u3"),
        assistant_msg(&"reply 3 ".repeat(50), make_usage(8000, 200, 0, 0)),
    );

    let path = vec![u1, a1, r1, u2, a2, r2, comp1, u3, a3];

    // If budget is huge, nothing to compact -> None
    assert!(prepare_compaction(&path, &CompactionSettings::default()).is_none());

    // With small keep_recent_tokens, u2..r2 get summarized while u3..a3 are kept
    let settings = CompactionSettings {
        enabled: true,
        reserve_tokens: 1000,
        keep_recent_tokens: 150,
        ..Default::default()
    };
    let prep = prepare_compaction(&path, &settings).expect("should prepare compaction");
    assert_eq!(prep.first_kept_entry_id, "u3");
    assert_eq!(prep.previous_summary.as_deref(), Some("First summary"));
    assert_eq!(prep.messages_to_summarize.len(), 3); // u2, a2, r2
    assert!(prep.read_files.contains(&"src/a.rs".to_string()));
    assert!(prep.modified_files.contains(&"src/b.rs".to_string()));
    assert!(prep.tokens_before > 0);
}

#[tokio::test]
async fn compact_end_to_end_with_faux_provider() {
    let faux = register_faux_provider(RegisterFauxProviderOptions::default());
    let model = faux.get_model();

    // Capture the prompt sent to the faux model
    faux.set_responses(vec![FauxResponseStep::from_sync(|ctx, _opts, _state, _m| {
        let user_text = ctx
            .messages
            .iter()
            .filter_map(|m| match m {
                Message::User(u) => match &u.content {
                    UserContent::Text(s) => Some(s.clone()),
                    UserContent::Blocks(b) => Some(
                        b.iter()
                            .filter_map(|blk| match blk {
                                UserContentBlock::Text(t) => Some(t.text.as_str()),
                                _ => None,
                            })
                            .collect::<Vec<_>>()
                            .join("\n"),
                    ),
                },
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(user_text.contains("<conversation>"));
        assert!(user_text.contains("Focus on billing"));
        Ok(faux_assistant_text(
            "## Goal\nSummarize billing.\n\n## Progress\n### Done\n- [x] Read config",
        ))
    })]);

    let entries = vec![
        msg_entry("u1", None, user_msg(&"Inspect billing module ".repeat(40))),
        msg_entry("a1", Some("u1"), assistant_tool_call_msg("c1", "read", "billing.rs")),
        msg_entry("r1", Some("a1"), tool_result_msg("c1", "read", "pub fn bill() {}")),
        msg_entry("u2", Some("r1"), user_msg(&"Now add tax ".repeat(40))),
        msg_entry(
            "a2",
            Some("u2"),
            assistant_msg(&"Tax added ".repeat(40), make_usage(5000, 100, 0, 0)),
        ),
    ];

    let prep = prepare_compaction(
        &entries,
        &CompactionSettings {
            enabled: true,
            reserve_tokens: 1000,
            keep_recent_tokens: 150,
            ..Default::default()
        },
    )
    .expect("prep");

    let result = compact(&prep, &model, None, Some("Focus on billing"))
        .await
        .expect("compaction succeeds");

    assert_eq!(result.first_kept_entry_id, "u2");
    assert!(result.summary.contains("## Goal"));
    assert!(result.summary.contains("<read-files>\nbilling.rs\n</read-files>"));
    assert_eq!(result.tokens_before, prep.tokens_before);

    // Length-truncated or error responses must fail compaction instead of persisting partial checkpoints
    faux.set_responses(vec![FauxResponseStep::from(
        pi_ai::faux_assistant_message(
            vec![pi_ai::faux_text("partial")],
            pi_ai::FauxAssistantMessageOptions {
                stop_reason: Some(StopReason::Length),
                ..Default::default()
            },
        ),
    )]);
    assert!(compact(&prep, &model, None, None).await.is_err());

    faux.unregister();
}

#[test]
fn prepare_compaction_returns_none_if_last_entry_is_compaction() {
    let u1 = msg_entry("u1", None, user_msg("hello"));
    let comp = SessionEntry::Compaction {
        id: "c1".to_string(),
        parent_id: Some("u1".to_string()),
        timestamp: "2026-01-01T00:00:01Z".to_string(),
        summary: "done".to_string(),
        first_kept_entry_id: "u1".to_string(),
        tokens_before: 100,
        details: None,
    };
    assert!(prepare_compaction(&[u1, comp], &CompactionSettings::default()).is_none());
}

// =========================================================================
// Wave 2A RED -> GREEN TDD Tests (DeepSeek Harness Compression & KV Cache)
// =========================================================================

#[test]
fn single_prompt_100_turn_tool_loop_finds_balanced_cut_point() {
    // Regression test for P0 bug: single user prompt followed by 100 assistant/toolResult rounds.
    // Previously find_cut_point only cut at User/BranchSummary -> cut_index stayed 0 -> prepare_compaction returned None!
    let mut entries = vec![msg_entry(
        "u0",
        None,
        user_msg("Analyze all 100 financial filings and produce a report."),
    )];
    let mut prev = "u0".to_string();
    for step in 0..100 {
        let aid = format!("a{step}");
        let tid = format!("t{step}");
        let call_id = format!("tc-{step}");
        entries.push(msg_entry(
            &aid,
            Some(&prev),
            assistant_tool_call_msg(&call_id, "read", &format!("filing_{step}.csv")),
        ));
        entries.push(msg_entry(
            &tid,
            Some(&aid),
            tool_result_msg(
                &call_id,
                "read",
                &format!("row_{step}: {}", "revenue=123456 ".repeat(20)),
            ),
        ));
        prev = tid;
    }

    // Verify tool_pairing_balanced_before: balanced before any Assistant, UNBALANCED before any ToolResult
    assert!(tool_pairing_balanced_before(&entries, 0));
    assert!(tool_pairing_balanced_before(&entries, 1)); // before a0
    assert!(!tool_pairing_balanced_before(&entries, 2)); // before t0 (tc-0 in progress!)
    assert!(tool_pairing_balanced_before(&entries, 3)); // before a1 (tc-0 answered!)

    let cut = find_cut_point(&entries, 0, entries.len(), 500);
    assert!(
        cut.first_kept_entry_index > 1,
        "expected mid-loop balanced cut point > 1, got {}",
        cut.first_kept_entry_index
    );
    assert!(tool_pairing_balanced_before(
        &entries,
        cut.first_kept_entry_index
    ));
    assert!(cut.is_split_turn);
    assert_eq!(cut.turn_start_index, Some(0));
    // Must NEVER cut at a ToolResult
    if let SessionEntry::Message { message, .. } = &entries[cut.first_kept_entry_index] {
        assert_ne!(message.role(), "toolResult");
    }

    let prep = prepare_compaction_with_keep_recent(
        &entries,
        &CompactionSettings::default(),
        500,
    )
    .expect("single-prompt 100-turn run MUST produce a CompactionPreparation");
    assert!(prep.messages_to_summarize.len() > 100);
    assert_eq!(
        prep.first_kept_entry_id,
        entries[cut.first_kept_entry_index].id()
    );
}

#[test]
fn capacity_scaled_effective_budget_matches_deepseek_harness_and_small_window_fallback() {
    let settings = CompactionSettings::default();
    assert!((settings.threshold_ratio - DEFAULT_THRESHOLD_RATIO).abs() < 1e-9);
    assert!((settings.retain_ratio - DEFAULT_RETAIN_RATIO).abs() < 1e-9);
    assert_eq!(settings.headroom_tokens, DEFAULT_HEADROOM_TOKENS);

    // DeepSeek 400K / 128K: W=400_000, O=128_000, B=65_536
    // threshold = floor(min(400_000 * 0.80, 400_000 - 128_000 - 65_536)) = min(320_000, 206_464) = 206_464
    // retain = floor((400_000 - 128_000) * 0.16) = 43_520
    let b400 = settings.effective_budget(400_000, 128_000);
    assert_eq!(b400.threshold_tokens, 206_464);
    assert_eq!(b400.retain_tokens, 43_520);
    assert_eq!(b400.headroom_tokens, 65_536);

    // DeepSeek 1M / 256K: W=1_048_576, O=256_000, B=65_536
    // threshold = min(838_860, 727_040) = 727_040, retain = floor(792_576 * 0.16) = 126_812
    let b1m = settings.effective_budget(1_048_576, 256_000);
    assert_eq!(b1m.threshold_tokens, 727_040);
    assert_eq!(b1m.retain_tokens, 126_812);

    assert!(should_compact_for_budget(206_464, 400_000, 128_000, &settings));
    assert!(!should_compact_for_budget(206_463, 400_000, 128_000, &settings));

    // Safe fallback for small test window (W=500 <= O=256 + B=65_536)
    let small_settings = CompactionSettings {
        enabled: true,
        reserve_tokens: 300,
        keep_recent_tokens: 120,
        ..Default::default()
    };
    let b_small = small_settings.effective_budget(500, 256);
    assert_eq!(b_small.threshold_tokens, 200);
    assert_eq!(b_small.retain_tokens, 120);
    assert!(!should_compact_for_budget(190, 500, 256, &small_settings));
    assert!(should_compact_for_budget(201, 500, 256, &small_settings));
}

#[test]
fn l2_prune_oversized_tool_results_is_utf8_safe_and_preserves_non_oversized_messages() {
    let small_tr = tool_result_msg("tc-small", "read", "small output");
    // Multi-byte UTF-8 (Chinese + emoji) > 8192 chars
    let big_utf8 = format!(
        "{}{}{}",
        "财".repeat(5000),
        "📊".repeat(2000),
        "报".repeat(3000)
    );
    let big_tr = tool_result_msg("tc-big", "shell", &big_utf8);
    let big_user = user_msg(&"u".repeat(12_000)); // User messages must NOT be pruned!

    let msgs = vec![big_user.clone(), small_tr.clone(), big_tr];
    let out = prune_oversized_tool_results(
        &msgs,
        DEFAULT_PRUNE_THRESHOLD_CHARS,
        DEFAULT_PRUNE_HEAD_CHARS,
        DEFAULT_PRUNE_TAIL_CHARS,
    );

    assert_eq!(out.stats.pruned_count, 1);
    assert!(out.stats.chars_after < out.stats.chars_before);
    assert!(out.stats.tokens_saved_estimate > 0);
    assert_eq!(out.messages[0], big_user);
    assert_eq!(out.messages[1], small_tr);

    let pruned_text = match &out.messages[2] {
        AgentMessage::Llm(Message::ToolResult(tr)) => match &tr.content[0] {
            UserContentBlock::Text(t) => t.text.clone(),
            _ => panic!("expected text"),
        },
        _ => panic!("expected tool result"),
    };
    assert!(pruned_text.contains(TOOL_RESULT_PRUNE_MARKER));
    assert!(pruned_text.starts_with(&"财".repeat(DEFAULT_PRUNE_HEAD_CHARS)));
    assert!(pruned_text.ends_with(&"报".repeat(DEFAULT_PRUNE_TAIL_CHARS)));
    assert_eq!(
        pruned_text.chars().count(),
        DEFAULT_PRUNE_HEAD_CHARS
            + TOOL_RESULT_PRUNE_MARKER.chars().count()
            + DEFAULT_PRUNE_TAIL_CHARS
    );
}

#[tokio::test]
async fn l3_compact_with_warm_prefix_reuses_prefix_sorts_tools_and_enforces_shrink_gate() {
    let faux = register_faux_provider(RegisterFauxProviderOptions::default());
    let model = faux.get_model();

    let entries = vec![
        msg_entry("u1", None, user_msg(&"Analyze quarterly earnings ".repeat(40))),
        msg_entry("a1", Some("u1"), assistant_tool_call_msg("c1", "read", "q1.csv")),
        msg_entry("r1", Some("a1"), tool_result_msg("c1", "read", &"revenue=999 ".repeat(80))),
        msg_entry("u2", Some("r1"), user_msg(&"Summarize Q2 next ".repeat(40))),
        msg_entry(
            "a2",
            Some("u2"),
            assistant_msg(&"Q2 looks strong ".repeat(40), make_usage(5000, 100, 0, 0)),
        ),
    ];

    let prep = prepare_compaction_with_keep_recent(&entries, &CompactionSettings::default(), 100)
        .expect("prep");

    // Deliberately pass unsorted tools to verify lexicographic sorting for byte-stable prefix
    let warm_prefix = WarmPrefixContext {
        system_prompt: Some("Static system prompt.".to_string()),
        tools: vec![
            Tool::new("write", "Write file", json!({"type": "object"})),
            Tool::new("bash", "Run bash", json!({"type": "object"})),
            Tool::new("read", "Read file", json!({"type": "object"})),
        ],
        session_id: Some("sess-warm-123".to_string()),
    };

    faux.set_responses(vec![FauxResponseStep::from_sync(|ctx, opts, _state, _m| {
        // 1. Exact warm system prompt preserved
        assert_eq!(get_current_system_prompt(&ctx.messages), "Static system prompt.");
        // 2. Tools preserved AND sorted lexicographically
        let tool_names: Vec<String> = get_current_tools(&ctx.messages)
            .into_iter()
            .map(|t| t.name)
            .collect();
        assert_eq!(tool_names, vec!["bash", "read", "write"]);
        // 3. CacheRetention::Short and session_id preserved (NOT CacheRetention::None!)
        let o = opts.expect("options");
        assert_eq!(o.base.cache_retention, Some(CacheRetention::Short));
        assert_eq!(o.base.session_id.as_deref(), Some("sess-warm-123"));
        // 4. Structured messages replayed verbatim + trailing UserMessage containing WARM_PREFIX_COMPACTION_INSTRUCTION
        assert!(ctx.messages.iter().any(|m| matches!(m, Message::ToolResult(_))));
        let last_user_text = match ctx.messages.last() {
            Some(Message::User(u)) => match &u.content {
                UserContent::Text(s) => s.clone(),
                UserContent::Blocks(b) => b
                    .iter()
                    .filter_map(|blk| match blk {
                        UserContentBlock::Text(t) => Some(t.text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join(""),
            },
            other => panic!("expected trailing user instruction, got {other:?}"),
        };
        assert!(last_user_text.contains(WARM_PREFIX_COMPACTION_INSTRUCTION));
        assert!(last_user_text.contains("Keep exact numbers"));

        Ok(faux_assistant_text("## Progress\n- Read q1.csv (revenue=999)."))
    })]);

    let ok_res = compact_with_warm_prefix(
        &prep,
        &warm_prefix,
        &model,
        None,
        Some("Keep exact numbers"),
    )
    .await
    .expect("warm prefix compaction should succeed");
    assert!(ok_res.summary.contains("q1.csv"));
    assert!(estimate_framed_compaction_tokens(&ok_res.summary) > 0);

    // Shrink Gate: bloated summary >= shadowed tokens MUST be rejected!
    let bloated = "This summary is far too verbose and bloated. ".repeat(200);
    faux.set_responses(vec![FauxResponseStep::from(faux_assistant_text(bloated))]);
    let err = compact_with_warm_prefix(&prep, &warm_prefix, &model, None, None)
        .await
        .expect_err("shrink gate must reject non-shrinking summary");
    assert!(
        err.to_string().to_lowercase().contains("shrink"),
        "expected shrink gate error, got: {err}"
    );

    faux.unregister();
}
