use std::fs::{self, OpenOptions};
use std::io::Write;

use pi_agent::{AgentMessage, ThinkingLevel};
use pi_ai::{
    AssistantMessage, ContentBlock, Message, StopReason, TextContent, Usage, UsageCost,
    UserContent, UserMessage,
};
use pi_session::{
    build_context_entries, build_session_context, session_convert_to_llm, SessionEntry,
    SessionManager, BRANCH_SUMMARY_PREFIX, COMPACTION_SUMMARY_PREFIX, CURRENT_SESSION_VERSION,
};
use serde_json::json;
use tempfile::tempdir;

fn user_msg(text: &str) -> AgentMessage {
    AgentMessage::Llm(Message::User(UserMessage {
        content: UserContent::Text(text.to_string()),
        timestamp: 1_000,
    }))
}

fn assistant_msg(text: &str) -> AgentMessage {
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
        usage: Usage {
            input: 10,
            output: 20,
            cache_read: 0,
            cache_write: 0,
            cache_write_1h: None,
            reasoning: None,
            image_output: None,
            total_tokens: 30,
            cost: UsageCost::default(),
        },
        stop_reason: StopReason::Stop,
        deferred: None,
        error_message: None,
        raw_stop_reason: None,
        end_turn: None,
        timestamp: 2_000,
        duration_ms: None,
    }))
}

fn message_text(msg: &AgentMessage) -> String {
    match msg {
        AgentMessage::Llm(Message::User(u)) => match &u.content {
            UserContent::Text(s) => s.clone(),
            UserContent::Blocks(blocks) => blocks
                .iter()
                .filter_map(|b| match b {
                    pi_ai::UserContentBlock::Text(t) => Some(t.text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join(" "),
        },
        AgentMessage::Llm(Message::Assistant(a)) => a
            .content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::Text(t) => Some(t.text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join(" "),
        AgentMessage::Custom(v) => v
            .get("summary")
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_string(),
        _ => String::new(),
    }
}

#[test]
fn in_memory_append_chains_parent_ids_and_advances_leaf() {
    let mut sm = SessionManager::in_memory("/workspace");
    assert_eq!(sm.header().version, CURRENT_SESSION_VERSION);
    assert_eq!(sm.header().entry_type, "session");
    assert!(!sm.is_persisted());
    assert!(sm.get_leaf_id().is_none());

    let id1 = sm.append_message(user_msg("first")).unwrap();
    assert_eq!(sm.get_leaf_id(), Some(id1.as_str()));

    let id2 = sm.append_message(assistant_msg("second")).unwrap();
    let id3 = sm
        .append_thinking_level_change(ThinkingLevel::High)
        .unwrap();
    let id4 = sm.append_model_change("openai", "gpt-5").unwrap();

    let entries = sm.get_entries();
    assert_eq!(entries.len(), 4);
    assert_eq!(entries[0].id(), id1);
    assert_eq!(entries[0].parent_id(), None);
    assert_eq!(entries[1].id(), id2);
    assert_eq!(entries[1].parent_id(), Some(id1.as_str()));
    assert_eq!(entries[2].id(), id3);
    assert_eq!(entries[2].parent_id(), Some(id2.as_str()));
    assert_eq!(entries[3].id(), id4);
    assert_eq!(entries[3].parent_id(), Some(id3.as_str()));
    assert_eq!(sm.get_leaf_id(), Some(id4.as_str()));
}

#[test]
fn get_branch_and_get_tree_handle_multi_branch_forks() {
    let mut sm = SessionManager::in_memory("/workspace");
    assert!(sm.get_branch(None).is_empty());
    assert!(sm.get_tree().is_empty());

    // Build 1 -> 2 -> 3
    let id1 = sm.append_message(user_msg("root")).unwrap();
    let id2 = sm.append_message(assistant_msg("reply")).unwrap();
    let id3 = sm.append_message(user_msg("branch-A")).unwrap();

    // Fork from id2 -> id4 -> id5
    sm.branch(&id2).unwrap();
    assert_eq!(sm.get_leaf_id(), Some(id2.as_str()));
    let id4 = sm.append_message(user_msg("branch-B")).unwrap();
    let id5 = sm.append_message(assistant_msg("reply-B")).unwrap();

    // Fork from id2 again -> id6
    sm.branch(&id2).unwrap();
    let id6 = sm.append_message(user_msg("branch-C")).unwrap();

    // Verify branches
    let branch_a: Vec<String> = sm
        .get_branch(Some(&id3))
        .into_iter()
        .map(|e| e.id().to_string())
        .collect();
    assert_eq!(branch_a, vec![id1.clone(), id2.clone(), id3.clone()]);

    let branch_b: Vec<String> = sm
        .get_branch(Some(&id5))
        .into_iter()
        .map(|e| e.id().to_string())
        .collect();
    assert_eq!(
        branch_b,
        vec![id1.clone(), id2.clone(), id4.clone(), id5.clone()]
    );

    // Current leaf is id6
    let branch_c: Vec<String> = sm
        .get_branch(None)
        .into_iter()
        .map(|e| e.id().to_string())
        .collect();
    assert_eq!(branch_c, vec![id1.clone(), id2.clone(), id6.clone()]);

    // Verify tree structure
    let tree = sm.get_tree();
    assert_eq!(tree.len(), 1);
    assert_eq!(tree[0].entry.id(), id1);
    assert_eq!(tree[0].children.len(), 1);
    let node2 = &tree[0].children[0];
    assert_eq!(node2.entry.id(), id2);
    assert_eq!(node2.children.len(), 3);
    let mut child_ids: Vec<&str> = node2.children.iter().map(|n| n.entry.id()).collect();
    child_ids.sort();
    let mut expected = vec![id3.as_str(), id4.as_str(), id6.as_str()];
    expected.sort();
    assert_eq!(child_ids, expected);
}

#[test]
fn branch_errors_on_unknown_id_and_reset_leaf_creates_new_root() {
    let mut sm = SessionManager::in_memory("/workspace");
    let id1 = sm.append_message(user_msg("root-1")).unwrap();
    assert!(sm.branch("nonexistent").is_err());

    sm.reset_leaf();
    assert_eq!(sm.get_leaf_id(), None);
    let id2 = sm.append_message(user_msg("root-2")).unwrap();

    let tree = sm.get_tree();
    assert_eq!(tree.len(), 2);
    assert_eq!(sm.get_entry(&id1).unwrap().parent_id(), None);
    assert_eq!(sm.get_entry(&id2).unwrap().parent_id(), None);
}

#[test]
fn build_session_context_handles_compaction_and_branch_summary() {
    let mut sm = SessionManager::in_memory("/workspace");
    let u1 = sm.append_message(user_msg("first")).unwrap();
    let _a1 = sm.append_message(assistant_msg("r1")).unwrap();
    let u2 = sm.append_message(user_msg("second")).unwrap();
    let _a2 = sm.append_message(assistant_msg("r2")).unwrap();
    let _tl = sm
        .append_thinking_level_change(ThinkingLevel::High)
        .unwrap();
    let _comp = sm
        .append_compaction("Summary of first turns", &u2, 5000, Some(json!({"k": 1})))
        .unwrap();
    let _u3 = sm.append_message(user_msg("third")).unwrap();
    let a3 = sm.append_message(assistant_msg("r3")).unwrap();

    // Context should have: compactionSummary + kept (u2, a2) + after (u3, a3) = 5 messages
    let ctx = sm.build_session_context();
    assert_eq!(ctx.thinking_level, ThinkingLevel::High);
    assert_eq!(
        ctx.model,
        Some(("anthropic".to_string(), "claude-sonnet-4-5".to_string()))
    );
    assert_eq!(ctx.messages.len(), 5);
    assert_eq!(ctx.messages[0].role(), "compactionSummary");
    assert!(message_text(&ctx.messages[0]).contains("Summary of first turns"));
    assert_eq!(message_text(&ctx.messages[1]), "second");
    assert_eq!(message_text(&ctx.messages[2]), "r2");
    assert_eq!(message_text(&ctx.messages[3]), "third");
    assert_eq!(message_text(&ctx.messages[4]), "r3");

    // Verify convert_to_llm wraps compaction summary in <summary> user message
    let llm_msgs = session_convert_to_llm(&ctx.messages);
    assert_eq!(llm_msgs.len(), 5);
    assert_eq!(llm_msgs[0].role(), "user");
    let first_llm = match &llm_msgs[0] {
        Message::User(u) => match &u.content {
            UserContent::Blocks(b) => match &b[0] {
                pi_ai::UserContentBlock::Text(t) => t.text.clone(),
                _ => String::new(),
            },
            UserContent::Text(s) => s.clone(),
        },
        _ => String::new(),
    };
    assert!(first_llm.starts_with(COMPACTION_SUMMARY_PREFIX));
    assert!(first_llm.contains("Summary of first turns"));

    // Now branch from u1 with a branch summary of the abandoned leaf a3
    sm.branch(&u1).unwrap();
    let _bs = sm
        .append_branch_summary(&a3, "Abandoned main path summary", None)
        .unwrap();
    let _u4 = sm.append_message(user_msg("new direction")).unwrap();

    let branch_ctx = sm.build_session_context();
    assert_eq!(branch_ctx.messages.len(), 3);
    assert_eq!(message_text(&branch_ctx.messages[0]), "first");
    assert_eq!(branch_ctx.messages[1].role(), "branchSummary");
    assert!(message_text(&branch_ctx.messages[1]).contains("Abandoned main path summary"));
    assert_eq!(message_text(&branch_ctx.messages[2]), "new direction");

    let branch_llm = session_convert_to_llm(&branch_ctx.messages);
    assert_eq!(branch_llm[1].role(), "user");
    let bs_text = match &branch_llm[1] {
        Message::User(u) => match &u.content {
            UserContent::Blocks(b) => match &b[0] {
                pi_ai::UserContentBlock::Text(t) => t.text.clone(),
                _ => String::new(),
            },
            UserContent::Text(s) => s.clone(),
        },
        _ => String::new(),
    };
    assert!(bs_text.starts_with(BRANCH_SUMMARY_PREFIX));

    // Also test standalone build_context_entries & build_session_context
    let entries = sm.get_entries();
    let main_ctx_entries = build_context_entries(entries, Some(&a3));
    assert!(matches!(
        main_ctx_entries[0],
        SessionEntry::Compaction { .. }
    ));
    let main_ctx_direct = build_session_context(entries, Some(&a3));
    assert_eq!(main_ctx_direct.messages.len(), 5);
}

#[test]
fn multiple_compactions_use_latest_only() {
    let mut sm = SessionManager::in_memory("/workspace");
    let u1 = sm.append_message(user_msg("a")).unwrap();
    let _a1 = sm.append_message(assistant_msg("b")).unwrap();
    let _c1 = sm.append_compaction("First summary", &u1, 1000, None).unwrap();
    let u2 = sm.append_message(user_msg("c")).unwrap();
    let _a2 = sm.append_message(assistant_msg("d")).unwrap();
    let _c2 = sm
        .append_compaction("Second summary", &u2, 2000, None)
        .unwrap();
    let _u3 = sm.append_message(user_msg("e")).unwrap();

    let ctx = sm.build_session_context();
    // Second summary + kept (u2, a2) + after (u3) = 4
    assert_eq!(ctx.messages.len(), 4);
    assert_eq!(ctx.messages[0].role(), "compactionSummary");
    assert!(message_text(&ctx.messages[0]).contains("Second summary"));
    assert_eq!(message_text(&ctx.messages[1]), "c");
}

#[test]
fn labels_set_update_clear_and_appear_in_tree() {
    let mut sm = SessionManager::in_memory("/workspace");
    let u1 = sm.append_message(user_msg("hello")).unwrap();
    let a1 = sm.append_message(assistant_msg("hi")).unwrap();

    assert_eq!(sm.get_label(&u1), None);
    assert!(sm.append_label("missing-id", Some("x".into())).is_err());

    sm.append_label(&u1, Some("checkpoint-1".to_string()))
        .unwrap();
    assert_eq!(sm.get_label(&u1), Some("checkpoint-1"));

    sm.append_label(&u1, Some("checkpoint-2".to_string()))
        .unwrap();
    assert_eq!(sm.get_label(&u1), Some("checkpoint-2"));

    sm.append_label(&a1, Some("reply-mark".to_string()))
        .unwrap();

    let tree = sm.get_tree();
    assert_eq!(tree[0].label.as_deref(), Some("checkpoint-2"));
    assert_eq!(tree[0].children[0].label.as_deref(), Some("reply-mark"));

    // Clear label
    sm.append_label(&u1, None).unwrap();
    assert_eq!(sm.get_label(&u1), None);
    assert_eq!(sm.get_tree()[0].label, None);

    // Labels do not appear in build_session_context messages
    let ctx = sm.build_session_context();
    assert_eq!(ctx.messages.len(), 2);
}

#[test]
fn jsonl_round_trip_corrupt_trailing_line_and_session_info() {
    let dir = tempdir().unwrap();
    let mut sm = SessionManager::create("/my/project", dir.path()).unwrap();
    let file_path = sm.session_file().unwrap().to_path_buf();
    assert!(file_path.exists());

    let u1 = sm.append_message(user_msg("hello disk")).unwrap();
    let _a1 = sm.append_message(assistant_msg("saved reply")).unwrap();
    sm.append_label(&u1, Some("bookmark".to_string())).unwrap();
    sm.append_session_info(Some("Finance Review".to_string()))
        .unwrap();
    assert_eq!(sm.session_name(), Some("Finance Review"));

    // Simulate crash: append blank lines + half-written corrupt JSON line at EOF
    {
        let mut f = OpenOptions::new().append(true).open(&file_path).unwrap();
        writeln!(f).unwrap();
        write!(f, "{{\"type\":\"message\",\"id\":\"broken-trunc").unwrap();
    }

    // Reopen gracefully skips corrupt trailing line
    let reopened = SessionManager::open(&file_path).unwrap();
    assert_eq!(reopened.session_id(), sm.session_id());
    assert_eq!(reopened.cwd(), "/my/project");
    assert_eq!(reopened.get_entries().len(), 4);
    assert_eq!(reopened.get_label(&u1), Some("bookmark"));
    assert_eq!(reopened.session_name(), Some("Finance Review"));

    let ctx = reopened.build_session_context();
    assert_eq!(ctx.messages.len(), 2);
    assert_eq!(message_text(&ctx.messages[0]), "hello disk");
    assert_eq!(message_text(&ctx.messages[1]), "saved reply");
}

#[test]
fn create_branched_session_writes_new_jsonl_with_parent_session_and_labels() {
    let dir = tempdir().unwrap();
    let target_dir = tempdir().unwrap();

    let mut sm = SessionManager::create("/my/project", dir.path()).unwrap();
    let orig_file = sm.session_file().unwrap().to_path_buf();
    let u1 = sm.append_message(user_msg("turn 1")).unwrap();
    let a1 = sm.append_message(assistant_msg("resp 1")).unwrap();
    sm.append_label(&u1, Some("important".to_string())).unwrap();
    let _u2 = sm.append_message(user_msg("turn 2")).unwrap();

    let branched_path = sm.create_branched_session(&a1, target_dir.path()).unwrap();
    assert!(branched_path.exists());

    let branched = SessionManager::open(&branched_path).unwrap();
    assert_ne!(branched.session_id(), sm.session_id());
    assert_eq!(
        branched.header().parent_session.as_deref(),
        Some(orig_file.to_string_lossy().as_ref())
    );
    assert_eq!(branched.get_label(&u1), Some("important"));
    let ctx = branched.build_session_context();
    assert_eq!(ctx.messages.len(), 2);
    assert_eq!(message_text(&ctx.messages[0]), "turn 1");
    assert_eq!(message_text(&ctx.messages[1]), "resp 1");
}

#[test]
fn continue_recent_list_sessions_and_delete_session() {
    let dir = tempdir().unwrap();

    // First continue_recent creates a new session
    let mut s1 = SessionManager::continue_recent("/proj", dir.path()).unwrap();
    let s1_id = s1.session_id().to_string();
    let s1_path = s1.session_file().unwrap().to_path_buf();
    s1.append_message(user_msg("first session prompt")).unwrap();

    // Create a second session
    std::thread::sleep(std::time::Duration::from_millis(25));
    let mut s2 = SessionManager::create("/proj", dir.path()).unwrap();
    let s2_id = s2.session_id().to_string();
    let s2_path = s2.session_file().unwrap().to_path_buf();
    s2.append_message(user_msg("second session prompt"))
        .unwrap();
    s2.append_session_info(Some("Latest Session".to_string()))
        .unwrap();

    // Non-session junk file should be ignored by list_sessions
    fs::write(dir.path().join("not-a-session.jsonl"), "garbage\n").unwrap();

    let summaries = SessionManager::list_sessions(dir.path()).unwrap();
    assert_eq!(summaries.len(), 2);
    assert_eq!(summaries[0].id, s2_id);
    assert_eq!(summaries[0].name.as_deref(), Some("Latest Session"));
    assert_eq!(summaries[0].first_message, "second session prompt");
    assert_eq!(summaries[0].message_count, 1);

    // continue_recent picks s2
    let resumed = SessionManager::continue_recent("/proj", dir.path()).unwrap();
    assert_eq!(resumed.session_id(), s2_id);

    // Delete s2 -> only s1 remains
    SessionManager::delete_session(&s2_path).unwrap();
    assert!(!s2_path.exists());
    let remaining = SessionManager::list_sessions(dir.path()).unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].id, s1_id);
    assert_eq!(remaining[0].path, s1_path);
}

#[test]
fn open_rejects_non_session_file_and_session_info_clears_name_and_fork_rewires_labels() {
    let dir = tempdir().unwrap();
    let bad_file = dir.path().join("bad.jsonl");
    fs::write(&bad_file, "{\"not\":\"a session\"}\n").unwrap();
    assert!(SessionManager::open(&bad_file).is_err());

    let mut sm = SessionManager::create("/proj", dir.path()).unwrap();
    let u1 = sm.append_message(user_msg("hello")).unwrap();
    sm.append_label(&u1, Some("checkpoint".to_string())).unwrap();
    let mc = sm.append_model_change("deepseek", "deepseek-chat").unwrap();
    let u2 = sm.append_message(user_msg("followup")).unwrap();

    sm.append_session_info(Some("Named".to_string())).unwrap();
    assert_eq!(sm.session_name(), Some("Named"));
    sm.append_session_info(Some("   ".to_string())).unwrap();
    assert_eq!(sm.session_name(), None);

    let forked_path = sm.create_branched_session(&u2, dir.path()).unwrap();
    let forked = SessionManager::open(&forked_path).unwrap();
    // ModelChange originally had the label entry as parent; after label removal it must rewire to u1!
    assert_eq!(forked.get_entry(&mc).unwrap().parent_id(), Some(u1.as_str()));
    assert_eq!(forked.get_label(&u1), Some("checkpoint"));
}
