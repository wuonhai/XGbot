use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use pi_agent::{
    AfterToolCallHook, AfterToolCallResult, AgentEvent, AgentMessage, AgentTool, AgentToolResult,
    AgentToolUpdateCallback, ThinkingLevel,
};
use pi_ai::{
    faux_assistant_message, faux_assistant_text, faux_tool_call, get_current_system_prompt,
    register_faux_provider, AbortSignal, FauxAssistantMessageOptions, FauxModelDefinition,
    FauxResponseStep, JsonObject, JsonValue, Message, RegisterFauxProviderOptions, StopReason,
    TextContent, UserContent, UserContentBlock,
};
use pi_session::{
    canonical_json_string, format_cwd_reminder, format_skills_reminder, load_skills_from_dir,
    AgentSession, AgentSessionConfig, CompactionSettings, RepeatToolReminder, SessionEntry,
    SessionManager, TOOL_RESULT_PRUNE_MARKER,
};
use serde_json::json;
use tempfile::tempdir;

fn make_session_config(
    model: pi_ai::Model,
    session_manager: SessionManager,
    compaction: CompactionSettings,
    skills: Vec<pi_session::Skill>,
) -> AgentSessionConfig {
    AgentSessionConfig {
        model,
        system_prompt: "You are a helpful assistant.".to_string(),
        thinking_level: ThinkingLevel::Off,
        tools: Vec::new(),
        session_manager,
        compaction,
        skills,
        stream_fn: None,
        api_key: None,
        simple_options: None,
        after_tool_call: None,
    }
}

#[tokio::test]
async fn agent_session_persists_multi_turn_conversation_and_reloads_from_disk() {
    let dir = tempdir().unwrap();
    let faux = register_faux_provider(RegisterFauxProviderOptions::default());
    let model = faux.get_model();

    faux.set_responses(vec![
        FauxResponseStep::from(faux_assistant_text("Hello! How can I help?")),
        FauxResponseStep::from(faux_assistant_text("The answer is 42.")),
    ]);

    let sm = SessionManager::create("/workspace", dir.path()).unwrap();
    let session_file = sm.session_file().unwrap().to_path_buf();

    let session = AgentSession::new(make_session_config(
        model.clone(),
        sm,
        CompactionSettings {
            enabled: false,
            ..Default::default()
        },
        Vec::new(),
    ))
    .unwrap();

    let seen_events = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_clone = Arc::clone(&seen_events);
    let _sub = session.subscribe_sync(move |ev, _| {
        seen_clone.lock().unwrap().push(ev.event_type().to_string());
    });

    session.prompt("Hi there").await.unwrap();
    session.prompt("What is 6 * 7?").await.unwrap();

    assert!(seen_events.lock().unwrap().iter().any(|e| e == "agent_end"));
    assert_eq!(session.get_entries().len(), 4); // u1, a1, u2, a2

    // Reload from disk into a fresh AgentSession
    let reopened_sm = SessionManager::open(&session_file).unwrap();
    let reopened = AgentSession::new(make_session_config(
        model.clone(),
        reopened_sm,
        CompactionSettings {
            enabled: false,
            ..Default::default()
        },
        Vec::new(),
    ))
    .unwrap();

    // Agent messages include initial system prompt + 4 persisted messages
    let msgs = reopened.messages();
    assert_eq!(msgs.len(), 5);
    assert_eq!(msgs[0].role(), "system");
    assert_eq!(msgs[1].role(), "user");
    assert_eq!(msgs[2].role(), "assistant");
    assert_eq!(msgs[3].role(), "user");
    assert_eq!(msgs[4].role(), "assistant");

    // Continue chatting on the reopened session
    faux.set_responses(vec![FauxResponseStep::from_sync(|ctx, _, _, _| {
        // Provider should receive all prior turns + new prompt!
        assert!(ctx.messages.len() >= 6);
        Ok(faux_assistant_text("Continued from disk!"))
    })]);
    reopened.prompt("And what next?").await.unwrap();
    assert_eq!(reopened.get_entries().len(), 6);

    faux.unregister();
}

#[tokio::test]
async fn agent_session_branching_rewinds_context_and_diverges_cleanly() {
    let faux = register_faux_provider(RegisterFauxProviderOptions::default());
    let model = faux.get_model();

    faux.set_responses(vec![
        FauxResponseStep::from(faux_assistant_text("Reply 1")),
        FauxResponseStep::from(faux_assistant_text("Reply 2 (main)")),
        FauxResponseStep::from_sync(|ctx, _, _, _| {
            // After branching back to Reply 1, "Prompt 2 (main)" MUST NOT be in context!
            let joined = ctx
                .messages
                .iter()
                .filter_map(|m| match m {
                    Message::User(u) => match &u.content {
                        UserContent::Text(s) => Some(s.clone()),
                        UserContent::Blocks(b) => Some(
                            b.iter()
                                .filter_map(|x| match x {
                                    UserContentBlock::Text(t) => Some(t.text.as_str()),
                                    _ => None,
                                })
                                .collect::<Vec<_>>()
                                .join(" "),
                        ),
                    },
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            assert!(joined.contains("Prompt 1"));
            assert!(!joined.contains("Prompt 2 (main)"));
            assert!(joined.contains("Prompt 2 (alt branch)"));
            Ok(faux_assistant_text("Reply 2 (alt branch)"))
        }),
    ]);

    let sm = SessionManager::in_memory("/workspace");
    let session = AgentSession::new(make_session_config(
        model,
        sm,
        CompactionSettings {
            enabled: false,
            ..Default::default()
        },
        Vec::new(),
    ))
    .unwrap();

    session.prompt("Prompt 1").await.unwrap();
    let reply1_id = session.leaf_id().expect("leaf after turn 1");

    session.prompt("Prompt 2 (main)").await.unwrap();
    assert_eq!(session.get_entries().len(), 4);

    // Branch back to reply1_id
    session.branch(&reply1_id).unwrap();
    assert_eq!(session.leaf_id().as_deref(), Some(reply1_id.as_str()));
    // Agent messages synced back to [system, u1, a1]
    assert_eq!(session.messages().len(), 3);

    // Diverge on alt branch
    session.prompt("Prompt 2 (alt branch)").await.unwrap();
    assert_eq!(session.get_entries().len(), 6); // tree holds both branches
    assert_eq!(session.messages().len(), 5); // active context has [system, u1, a1, u2_alt, a2_alt]

    let tree = session.get_tree();
    assert_eq!(tree.len(), 1);
    let reply1_node = &tree[0].children[0];
    assert_eq!(reply1_node.entry.id(), reply1_id);
    assert_eq!(reply1_node.children.len(), 2);

    faux.unregister();
}

#[tokio::test]
async fn agent_session_manual_and_auto_compaction_persists_entry_and_shrinks_context() {
    let faux = register_faux_provider(RegisterFauxProviderOptions {
        models: Some(vec![FauxModelDefinition {
            id: "small-ctx".to_string(),
            context_window: Some(500),
            max_tokens: Some(256),
            ..Default::default()
        }]),
        ..Default::default()
    });
    let model = faux.get_model();

    // Auto-compaction threshold: context_window(500) - reserve_tokens(300) = 200 tokens.
    // Turn 1 (u1 + a1 = ~175t) fits; when Turn 2's u2 arrives (~250t > 200), pre-step auto-compaction fires BEFORE Turn 2 LLM call!
    faux.set_responses(vec![
        // Turn 1 reply:
        FauxResponseStep::from(faux_assistant_text("A".repeat(400))),
        // Pre-step L3 warm-prefix compaction fired before Turn 2:
        FauxResponseStep::from(faux_assistant_text("## Goal\nCompacted summary of Turn 1.")),
        // Turn 2 reply (receives compacted context + u2):
        FauxResponseStep::from(faux_assistant_text("B".repeat(400))),
    ]);

    let sm = SessionManager::in_memory("/workspace");
    let session = AgentSession::new(make_session_config(
        model,
        sm,
        CompactionSettings {
            enabled: true,
            reserve_tokens: 300,
            keep_recent_tokens: 70,
            ..Default::default()
        },
        Vec::new(),
    ))
    .unwrap();

    session.prompt("U1 ".repeat(100)).await.unwrap();
    session.prompt("U2 ".repeat(100)).await.unwrap();

    // Auto-compaction should have appended a Compaction entry and shrunk active messages!
    let entries = session.get_entries();
    assert!(
        entries
            .iter()
            .any(|e| matches!(e, SessionEntry::Compaction { .. })),
        "expected auto-compaction entry in {:?}",
        entries
    );

    let active_msgs = session.messages();
    // Turn 1 dropped from live context; compactionSummary sits right after system prompt
    assert!(active_msgs.len() <= 4);
    assert_eq!(active_msgs[1].role(), "compactionSummary");

    // Turn 3 triggers a second pre-step compaction before replying
    faux.set_responses(vec![
        FauxResponseStep::from(faux_assistant_text("## Goal\nUpdated summary.")),
        FauxResponseStep::from(faux_assistant_text("C".repeat(400))),
    ]);
    session.prompt("U3 ".repeat(100)).await.unwrap();
    // Verify at least 1 compaction entry exists
    let compaction_count = session
        .get_entries()
        .iter()
        .filter(|e| matches!(e, SessionEntry::Compaction { .. }))
        .count();
    assert!(compaction_count >= 1);

    // Explicit manual compact_now test with auto-compaction disabled
    let sm2 = SessionManager::in_memory("/workspace");
    let model2 = faux.get_model();
    faux.set_responses(vec![
        FauxResponseStep::from(faux_assistant_text("Reply one ".repeat(60))),
        FauxResponseStep::from(faux_assistant_text("Reply two ".repeat(60))),
        FauxResponseStep::from(faux_assistant_text("## Goal\nManual summary.")),
    ]);
    let session2 = AgentSession::new(make_session_config(
        model2,
        sm2,
        CompactionSettings {
            enabled: false,
            reserve_tokens: 100,
            keep_recent_tokens: 180,
            ..Default::default()
        },
        Vec::new(),
    ))
    .unwrap();
    session2.prompt("Turn one ".repeat(60)).await.unwrap();
    session2.prompt("Turn two ".repeat(60)).await.unwrap();
    assert_eq!(session2.messages().len(), 5); // sys + 4

    let manual_res = session2
        .compact_now(Some("Keep key facts"))
        .await
        .unwrap()
        .expect("manual compaction produced result");
    assert!(manual_res.summary.contains("Manual summary."));
    assert!(session2.messages().len() < 5);
    assert_eq!(session2.messages()[1].role(), "compactionSummary");

    faux.unregister();
}

#[tokio::test]
async fn agent_session_delivers_skills_as_diff_gated_tail_system_reminder_keeping_system_prompt_static() {
    let dir = tempdir().unwrap();
    fs::create_dir_all(dir.path().join("sql-helper")).unwrap();
    fs::write(
        dir.path().join("sql-helper/SKILL.md"),
        "---\nname: sql-helper\ndescription: Helps write SQL queries.\n---\nAlways use parameterized queries.\n",
    )
    .unwrap();
    fs::create_dir_all(dir.path().join("hidden-skill")).unwrap();
    fs::write(
        dir.path().join("hidden-skill/SKILL.md"),
        "---\nname: hidden-skill\ndescription: Hidden.\ndisable-model-invocation: true\n---\nHidden body.\n",
    )
    .unwrap();

    let loaded = load_skills_from_dir(dir.path(), "project");
    let faux = register_faux_provider(RegisterFauxProviderOptions::default());
    let model = faux.get_model();

    let captured_turns = Arc::new(Mutex::new(Vec::<(String, Vec<String>)>::new()));
    let cap1 = Arc::clone(&captured_turns);
    let cap2 = Arc::clone(&captured_turns);
    let cap3 = Arc::clone(&captured_turns);

    let extract_user_texts = |msgs: &[Message]| -> Vec<String> {
        msgs.iter()
            .filter_map(|m| match m {
                Message::User(u) => Some(match &u.content {
                    UserContent::Text(s) => s.clone(),
                    UserContent::Blocks(b) => b
                        .iter()
                        .filter_map(|x| match x {
                            UserContentBlock::Text(t) => Some(t.text.as_str()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n"),
                }),
                _ => None,
            })
            .collect()
    };

    faux.set_responses(vec![
        FauxResponseStep::from_sync(move |ctx, _, _, _| {
            cap1.lock().unwrap().push((
                get_current_system_prompt(&ctx.messages),
                extract_user_texts(&ctx.messages),
            ));
            Ok(faux_assistant_text("Got it"))
        }),
        FauxResponseStep::from_sync(move |ctx, _, _, _| {
            cap2.lock().unwrap().push((
                get_current_system_prompt(&ctx.messages),
                extract_user_texts(&ctx.messages),
            ));
            Ok(faux_assistant_text("Second reply"))
        }),
        FauxResponseStep::from_sync(move |ctx, _, _, _| {
            cap3.lock().unwrap().push((
                get_current_system_prompt(&ctx.messages),
                extract_user_texts(&ctx.messages),
            ));
            Ok(faux_assistant_text("Third reply"))
        }),
    ]);

    let sm = SessionManager::in_memory("/workspace");
    let session = AgentSession::new(make_session_config(
        model,
        sm,
        CompactionSettings {
            enabled: false,
            ..Default::default()
        },
        loaded.skills.clone(),
    ))
    .unwrap();

    assert!(session.find_skill("sql-helper").is_some());
    assert!(session.find_skill("hidden-skill").is_some());
    // Leading system prompt stays strictly static (no <available_skills> churn in system prompt!)
    assert_eq!(session.effective_system_prompt(), "You are a helpful assistant.");
    assert!(format_skills_reminder(&loaded.skills).contains("<system-reminder>"));

    // Turn 1: delivers <available_skills> inside a tail <system-reminder>
    session.prompt("Write a query").await.unwrap();
    // Turn 2: skills unchanged -> diff-gated (no duplicate <available_skills> emitted!)
    session.prompt("Optimize the query").await.unwrap();

    // Update skills mid-session -> Turn 3 emits new tail <system-reminder> while system prompt stays byte-static!
    fs::create_dir_all(dir.path().join("rust-helper")).unwrap();
    fs::write(
        dir.path().join("rust-helper/SKILL.md"),
        "---\nname: rust-helper\ndescription: Helps with Rust.\n---\nUse iterators.\n",
    )
    .unwrap();
    let reloaded = load_skills_from_dir(dir.path(), "project");
    session.update_skills(reloaded.skills);
    session.prompt("Now write Rust").await.unwrap();

    {
        let turns = captured_turns.lock().unwrap();
        assert_eq!(turns.len(), 3);
        // Byte-static system prompt across all 3 turns
        assert_eq!(turns[0].0, "You are a helpful assistant.");
        assert_eq!(turns[1].0, "You are a helpful assistant.");
        assert_eq!(turns[2].0, "You are a helpful assistant.");

        // Turn 1 user message carries <system-reminder> with sql-helper (and NOT hidden-skill)
        assert!(turns[0].1[0].contains("<system-reminder>"));
        assert!(turns[0].1[0].contains("<name>sql-helper</name>"));
        assert!(!turns[0].1[0].contains("hidden-skill"));

        // Turn 2 new user message has ZERO <available_skills> (diff-gated!)
        assert!(!turns[1].1[1].contains("<available_skills>"));

        // Turn 3 new user message carries updated <system-reminder> with rust-helper
        assert!(turns[2].1[2].contains("<system-reminder>"));
        assert!(turns[2].1[2].contains("<name>rust-helper</name>"));
    }

    // Also verify steer/follow_up/set_thinking_level helpers
    session.set_thinking_level(ThinkingLevel::Medium).unwrap();
    session.follow_up(AgentMessage::user_text("extra follow up"));
    faux.set_responses(vec![FauxResponseStep::from(faux_assistant_text("Followup reply"))]);
    session.continue_run().await.unwrap();
    assert!(session.get_entries().iter().any(|e| matches!(
        e,
        SessionEntry::ThinkingLevelChange {
            thinking_level: ThinkingLevel::Medium,
            ..
        }
    )));

    let _unused: Option<AgentEvent> = None;
    faux.unregister();
}

#[tokio::test]
async fn agent_session_branch_with_summary_and_set_model_persist_correctly() {
    let faux = register_faux_provider(RegisterFauxProviderOptions::default());
    let model = faux.get_model();

    faux.set_responses(vec![
        FauxResponseStep::from(faux_assistant_text("First answer")),
        FauxResponseStep::from(faux_assistant_text("Dead end answer")),
        FauxResponseStep::from_sync(|ctx, _, _, _| {
            let joined = ctx
                .messages
                .iter()
                .filter_map(|m| match m {
                    Message::User(u) => match &u.content {
                        UserContent::Text(s) => Some(s.clone()),
                        UserContent::Blocks(b) => Some(
                            b.iter()
                                .filter_map(|x| match x {
                                    UserContentBlock::Text(t) => Some(t.text.as_str()),
                                    _ => None,
                                })
                                .collect::<Vec<_>>()
                                .join(" "),
                        ),
                    },
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            assert!(joined.contains("Dead end findings summary"));
            Ok(faux_assistant_text("New branch answer"))
        }),
    ]);

    let sm = SessionManager::in_memory("/workspace");
    let session = AgentSession::new(make_session_config(
        model.clone(),
        sm,
        CompactionSettings {
            enabled: false,
            ..Default::default()
        },
        Vec::new(),
    ))
    .unwrap();

    session.prompt("Start").await.unwrap();
    let pivot_id = session.leaf_id().unwrap();
    session.prompt("Dead end").await.unwrap();

    session
        .branch_with_summary(&pivot_id, "Dead end findings summary", None)
        .unwrap();
    assert!(session
        .messages()
        .iter()
        .any(|m| m.role() == "branchSummary"));

    let mut alt_model = model.clone();
    alt_model.id = "faux-alt".to_string();
    session.set_model(alt_model).unwrap();
    assert!(session
        .get_entries()
        .iter()
        .any(|e| matches!(e, SessionEntry::ModelChange { model_id, .. } if model_id == "faux-alt")));

    // Restore original faux model id before prompting
    session.set_model(model).unwrap();
    session.prompt("Continue with summary").await.unwrap();

    faux.unregister();
}

// =========================================================================
// Wave 2A RED -> GREEN TDD Tests (Mid-Loop L2/L3, Overflow, RepeatToolReminder)
// =========================================================================

struct EchoSizeTool {
    name: String,
    payload: String,
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl AgentTool for EchoSizeTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn label(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        "Test tool returning configurable text"
    }

    fn parameters(&self) -> JsonValue {
        json!({
            "type": "object",
            "properties": {
                "a": { "type": "integer" },
                "b": { "type": "integer" },
                "step": { "type": "string" }
            }
        })
    }

    async fn execute(
        &self,
        _tool_call_id: String,
        _params: JsonValue,
        _signal: Option<AbortSignal>,
        _on_update: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(AgentToolResult::text(self.payload.clone()))
    }
}

fn json_obj(pairs: &[(&str, JsonValue)]) -> JsonObject {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_string(), v.clone()))
        .collect()
}

#[tokio::test]
async fn mid_loop_l2_prune_fires_only_at_pressure_and_skips_l3_when_below_threshold() {
    // Window = 6_000, reserve = 3_000 => fallback threshold = 3_000 tokens.
    // Tool returns 12_000 chars (~3_000 tokens):
    // - Step 1 returns a tool call -> tool produces 12_000 chars (~3_000 tokens) -> exceeds threshold!
    // - Before Step 2 LLM request (mid-loop!), L2 batch pruner trims 12_000 chars -> 5_159 chars (~1_290 tokens < 3_000)!
    // - Because L2 brought context below 3_000 tokens, L3 LLM summarization MUST BE SKIPPED!
    let faux = register_faux_provider(RegisterFauxProviderOptions {
        models: Some(vec![FauxModelDefinition {
            id: "midloop-l2".to_string(),
            context_window: Some(6_000),
            max_tokens: Some(1_024),
            ..Default::default()
        }]),
        ..Default::default()
    });
    let model = faux.get_model();

    let tool_calls = Arc::new(AtomicUsize::new(0));
    let big_tool: Arc<dyn AgentTool> = Arc::new(EchoSizeTool {
        name: "dump_table".to_string(),
        payload: "X".repeat(12_000),
        calls: Arc::clone(&tool_calls),
    });

    let saw_pruned_marker = Arc::new(Mutex::new(false));
    let saw_pruned_clone = Arc::clone(&saw_pruned_marker);

    faux.set_responses(vec![
        // Step 1: call dump_table
        FauxResponseStep::from(faux_assistant_message(
            vec![faux_tool_call(
                "dump_table",
                json_obj(&[("step", json!("1"))]),
                Some("tc-1".to_string()),
            )],
            FauxAssistantMessageOptions {
                stop_reason: Some(StopReason::ToolUse),
                ..Default::default()
            },
        )),
        // Step 2: should receive L2-pruned tool result (NO L3 summarizer call in between!)
        FauxResponseStep::from_sync(move |ctx, _opts, _state, _m| {
            let has_marker = ctx.messages.iter().any(|m| match m {
                Message::ToolResult(tr) => tr.content.iter().any(|b| match b {
                    UserContentBlock::Text(t) => t.text.contains(TOOL_RESULT_PRUNE_MARKER),
                    _ => false,
                }),
                _ => false,
            });
            *saw_pruned_clone.lock().unwrap() = has_marker;
            Ok(faux_assistant_text("Done after L2 prune"))
        }),
    ]);

    let sm = SessionManager::in_memory("/workspace");
    let mut cfg = make_session_config(
        model,
        sm,
        CompactionSettings {
            enabled: true,
            reserve_tokens: 3_000,
            keep_recent_tokens: 1_000,
            ..Default::default()
        },
        Vec::new(),
    );
    cfg.tools = vec![big_tool];

    let session = AgentSession::new(cfg).unwrap();
    session.prompt("Dump the large table").await.unwrap();

    assert_eq!(tool_calls.load(Ordering::SeqCst), 1);
    assert!(
        *saw_pruned_marker.lock().unwrap(),
        "Step 2 LLM request must see L2-pruned tool result"
    );

    let stats = session.compaction_stats();
    assert_eq!(stats.l2_prunes, 1);
    assert_eq!(stats.l3_skipped_after_l2, 1);
    assert_eq!(stats.l3_compactions, 0);
    // Only 2 LLM calls total (Step 1 + Step 2; zero L3 summarization calls!)
    assert_eq!(faux.state().call_count, 2);

    faux.unregister();
}

#[tokio::test]
async fn mid_loop_l3_warm_prefix_compaction_fires_between_tool_turns_and_persists_entry() {
    // Single prompt triggers 3 tool rounds in ONE prompt() call.
    // Window = 600, reserve = 350 => threshold = 250 tokens, keep_recent = 100.
    // Tool outputs are 600 chars each (< 8192 so L2 doesn't touch them!), so after 2 rounds (~350 tokens)
    // mid-loop L3 warm-prefix compaction MUST fire BEFORE Step 3, persist CompactionEntry, and shrink context!
    let faux = register_faux_provider(RegisterFauxProviderOptions {
        models: Some(vec![FauxModelDefinition {
            id: "midloop-l3".to_string(),
            context_window: Some(600),
            max_tokens: Some(200),
            ..Default::default()
        }]),
        ..Default::default()
    });
    let model = faux.get_model();

    let tool_calls = Arc::new(AtomicUsize::new(0));
    let step_tool: Arc<dyn AgentTool> = Arc::new(EchoSizeTool {
        name: "fetch_chunk".to_string(),
        payload: "chunk-data ".repeat(55), // ~605 chars = ~152 tokens
        calls: Arc::clone(&tool_calls),
    });

    let step3_saw_compaction = Arc::new(Mutex::new(false));
    let step3_clone = Arc::clone(&step3_saw_compaction);

    faux.set_responses(vec![
        // Step 1: tool call 1
        FauxResponseStep::from(faux_assistant_message(
            vec![faux_tool_call(
                "fetch_chunk",
                json_obj(&[("step", json!("1"))]),
                Some("tc-1".to_string()),
            )],
            FauxAssistantMessageOptions {
                stop_reason: Some(StopReason::ToolUse),
                ..Default::default()
            },
        )),
        // Step 2: tool call 2 (after round 1: ~165t <= 250 -> no compact yet)
        FauxResponseStep::from(faux_assistant_message(
            vec![faux_tool_call(
                "fetch_chunk",
                json_obj(&[("step", json!("2"))]),
                Some("tc-2".to_string()),
            )],
            FauxAssistantMessageOptions {
                stop_reason: Some(StopReason::ToolUse),
                ..Default::default()
            },
        )),
        // Mid-loop L3 warm-prefix summarization call fired before Step 3!
        FauxResponseStep::from(faux_assistant_text("## Progress\n- Fetched chunk 1.")),
        // Step 3: receives compacted context with compactionSummary and finishes!
        FauxResponseStep::from_sync(move |ctx, _opts, _state, _m| {
            let saw_summary = ctx.messages.iter().any(|m| match m {
                Message::User(u) => match &u.content {
                    UserContent::Text(s) => s.contains("Fetched chunk 1"),
                    UserContent::Blocks(b) => b.iter().any(|blk| match blk {
                        UserContentBlock::Text(t) => t.text.contains("Fetched chunk 1"),
                        _ => false,
                    }),
                },
                _ => false,
            });
            *step3_clone.lock().unwrap() = saw_summary;
            Ok(faux_assistant_text("Final answer after mid-loop compaction"))
        }),
    ]);

    let sm = SessionManager::in_memory("/workspace");
    let mut cfg = make_session_config(
        model,
        sm,
        CompactionSettings {
            enabled: true,
            reserve_tokens: 350,
            keep_recent_tokens: 100,
            ..Default::default()
        },
        Vec::new(),
    );
    cfg.tools = vec![step_tool];

    let session = AgentSession::new(cfg).unwrap();
    session.prompt("Process all chunks sequentially").await.unwrap();

    assert_eq!(tool_calls.load(Ordering::SeqCst), 2);
    assert!(
        *step3_saw_compaction.lock().unwrap(),
        "Step 3 must see mid-loop compacted summary!"
    );
    assert!(
        session
            .get_entries()
            .iter()
            .any(|e| matches!(e, SessionEntry::Compaction { .. })),
        "mid-loop L3 compaction must persist CompactionEntry to SessionManager"
    );
    let stats = session.compaction_stats();
    assert!(stats.l3_compactions >= 1);

    faux.unregister();
}

#[tokio::test]
async fn reactive_overflow_recovery_compacts_and_retries_once() {
    let faux = register_faux_provider(RegisterFauxProviderOptions::default());
    let model = faux.get_model();

    faux.set_responses(vec![
        // Turn 1 normal
        FauxResponseStep::from(faux_assistant_text("First turn long context ".repeat(30))),
        // Turn 2: provider returns context overflow error!
        FauxResponseStep::from(faux_assistant_message(
            vec![],
            FauxAssistantMessageOptions {
                stop_reason: Some(StopReason::Error),
                error_message: Some("context_length_exceeded: prompt is too long".to_string()),
                ..Default::default()
            },
        )),
        // Overflow recovery L3 compaction summary:
        FauxResponseStep::from(faux_assistant_text("## Progress\n- Turn 1 summarized.")),
        // Retry call succeeds!
        FauxResponseStep::from(faux_assistant_text("Recovered answer after overflow!")),
    ]);

    let sm = SessionManager::in_memory("/workspace");
    let session = AgentSession::new(make_session_config(
        model,
        sm,
        CompactionSettings {
            enabled: true,
            reserve_tokens: 16_384,
            keep_recent_tokens: 20_000,
            ..Default::default()
        },
        Vec::new(),
    ))
    .unwrap();

    session.prompt("Initial long turn ".repeat(30)).await.unwrap();
    session.prompt("Second prompt hitting provider overflow").await.unwrap();

    let stats = session.compaction_stats();
    assert_eq!(stats.overflow_recoveries, 1);
    assert!(stats.l3_compactions >= 1);

    let last_text = session
        .messages()
        .last()
        .and_then(|m| m.as_assistant())
        .map(|a| {
            a.content
                .iter()
                .filter_map(|b| match b {
                    pi_ai::ContentBlock::Text(t) => Some(t.text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("")
        })
        .unwrap_or_default();
    assert_eq!(last_text, "Recovered answer after overflow!");

    faux.unregister();
}

#[tokio::test]
async fn repeat_tool_reminder_thresholds_canonical_args_and_composes_after_external_hook() {
    // 1. Unit-level check of canonical JSON & thresholds [3, 5, 8] + reset
    assert_eq!(
        canonical_json_string(&json!({"b": 2, "a": {"y": 1, "x": 0}})),
        canonical_json_string(&json!({"a": {"x": 0, "y": 1}, "b": 2}))
    );

    let mut reminder = RepeatToolReminder::default();
    assert!(reminder.record("read", &json!({"b": 2, "a": 1})).is_none()); // 1
    assert!(reminder.record("read", &json!({"a": 1, "b": 2})).is_none()); // 2
    let r3 = reminder
        .record("read", &json!({"b": 2, "a": 1}))
        .expect("threshold 3 must trigger");
    assert!(r3.contains("<system-reminder>"));
    assert!(reminder.record("read", &json!({"a": 1, "b": 2})).is_none()); // 4
    let r5 = reminder
        .record("read", &json!({"a": 1, "b": 2}))
        .expect("threshold 5 must trigger");
    assert!(r5.contains("<system-reminder>"));
    assert_ne!(r3, r5);
    assert!(reminder.record("read", &json!({"a": 1, "b": 2})).is_none()); // 6
    assert!(reminder.record("read", &json!({"a": 1, "b": 2})).is_none()); // 7
    let r8 = reminder
        .record("read", &json!({"a": 1, "b": 2}))
        .expect("threshold 8 must trigger");
    assert!(r8.contains("<system-reminder>"));
    // Changing args resets counter!
    assert!(reminder.record("read", &json!({"a": 99, "b": 2})).is_none());
    assert_eq!(reminder.consecutive_count(), 1);

    // 2. E2E composition with external after_tool_call hook (external runs FIRST, RepeatToolReminder SECOND)
    let faux = register_faux_provider(RegisterFauxProviderOptions::default());
    let model = faux.get_model();

    let calls = Arc::new(AtomicUsize::new(0));
    let tool: Arc<dyn AgentTool> = Arc::new(EchoSizeTool {
        name: "probe".to_string(),
        payload: "raw-output".to_string(),
        calls: Arc::clone(&calls),
    });

    // External hook rewrites tool content (like SpillPolicy) BEFORE RepeatToolReminder appends its reminder
    let external_hook: AfterToolCallHook = Arc::new(|ctx, _sig| {
        Box::pin(async move {
            let mut blocks = ctx.result.content;
            blocks.push(UserContentBlock::Text(TextContent::new(" [external-hook]")));
            Ok(Some(AfterToolCallResult {
                content: Some(blocks),
                ..Default::default()
            }))
        })
    });

    // 3 identical tool calls (with different key ordering!) followed by final assistant answer
    faux.set_responses(vec![
        FauxResponseStep::from(faux_assistant_message(
            vec![faux_tool_call(
                "probe",
                json_obj(&[("a", json!(1)), ("b", json!(2))]),
                Some("c1".to_string()),
            )],
            FauxAssistantMessageOptions {
                stop_reason: Some(StopReason::ToolUse),
                ..Default::default()
            },
        )),
        FauxResponseStep::from(faux_assistant_message(
            vec![faux_tool_call(
                "probe",
                json_obj(&[("b", json!(2)), ("a", json!(1))]),
                Some("c2".to_string()),
            )],
            FauxAssistantMessageOptions {
                stop_reason: Some(StopReason::ToolUse),
                ..Default::default()
            },
        )),
        FauxResponseStep::from(faux_assistant_message(
            vec![faux_tool_call(
                "probe",
                json_obj(&[("a", json!(1)), ("b", json!(2))]),
                Some("c3".to_string()),
            )],
            FauxAssistantMessageOptions {
                stop_reason: Some(StopReason::ToolUse),
                ..Default::default()
            },
        )),
        FauxResponseStep::from(faux_assistant_text("Stopped repeating")),
    ]);

    let sm = SessionManager::in_memory("/workspace");
    let mut cfg = make_session_config(
        model,
        sm,
        CompactionSettings {
            enabled: false,
            ..Default::default()
        },
        Vec::new(),
    );
    cfg.tools = vec![tool];
    cfg.after_tool_call = Some(external_hook);

    let session = AgentSession::new(cfg).unwrap();
    session.prompt("Run probe repeatedly").await.unwrap();

    let tool_results: Vec<String> = session
        .messages()
        .iter()
        .filter_map(|m| m.as_tool_result())
        .map(|tr| {
            tr.content
                .iter()
                .filter_map(|b| match b {
                    UserContentBlock::Text(t) => Some(t.text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("")
        })
        .collect();
    assert_eq!(tool_results.len(), 3);
    // All 3 ran through external_hook
    assert!(tool_results[0].contains("[external-hook]"));
    assert!(!tool_results[0].contains("<system-reminder>"));
    assert!(tool_results[1].contains("[external-hook]"));
    assert!(!tool_results[1].contains("<system-reminder>"));
    // 3rd call has BOTH external_hook output AND RepeatToolReminder <system-reminder> AFTER it!
    let ext_pos = tool_results[2].find("[external-hook]").expect("external hook present");
    let rem_pos = tool_results[2].find("<system-reminder>").expect("repeat reminder present");
    assert!(rem_pos > ext_pos, "RepeatToolReminder must run after external hook");

    faux.unregister();
}

#[tokio::test]
async fn agent_session_delivers_diff_gated_cwd_reminder_and_keeps_system_prompt_static() {
    // 1. Unit check of JSON-escaped cwd formatting
    assert_eq!(
        format_cwd_reminder(r"C:\Users\demo\work"),
        r#"Current working directory: "C:\\Users\\demo\\work"."#
    );
    assert_eq!(
        format_cwd_reminder(r#"/workspace/my "dir""#),
        r#"Current working directory: "/workspace/my \"dir\""."#
    );

    let dir = tempdir().unwrap();
    let faux = register_faux_provider(RegisterFauxProviderOptions::default());
    let model = faux.get_model();

    let captured_turns = Arc::new(Mutex::new(Vec::<(String, Vec<String>)>::new()));
    let cap1 = Arc::clone(&captured_turns);
    let cap2 = Arc::clone(&captured_turns);
    let cap3 = Arc::clone(&captured_turns);

    let extract_user_texts = |msgs: &[Message]| -> Vec<String> {
        msgs.iter()
            .filter_map(|m| match m {
                Message::User(u) => Some(match &u.content {
                    UserContent::Text(s) => s.clone(),
                    UserContent::Blocks(b) => b
                        .iter()
                        .filter_map(|x| match x {
                            UserContentBlock::Text(t) => Some(t.text.as_str()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n"),
                }),
                _ => None,
            })
            .collect()
    };

    faux.set_responses(vec![
        FauxResponseStep::from_sync(move |ctx, _, _, _| {
            cap1.lock().unwrap().push((
                get_current_system_prompt(&ctx.messages),
                extract_user_texts(&ctx.messages),
            ));
            Ok(faux_assistant_text("Reply 1"))
        }),
        FauxResponseStep::from_sync(move |ctx, _, _, _| {
            cap2.lock().unwrap().push((
                get_current_system_prompt(&ctx.messages),
                extract_user_texts(&ctx.messages),
            ));
            Ok(faux_assistant_text("Reply 2"))
        }),
        FauxResponseStep::from_sync(move |ctx, _, _, _| {
            cap3.lock().unwrap().push((
                get_current_system_prompt(&ctx.messages),
                extract_user_texts(&ctx.messages),
            ));
            Ok(faux_assistant_text("Reply 3"))
        }),
    ]);

    let initial_cwd = r"C:\Users\demo\work";
    let sm = SessionManager::create(initial_cwd, dir.path()).unwrap();
    let session_file = sm.session_file().unwrap().to_path_buf();

    let session = AgentSession::new(make_session_config(
        model.clone(),
        sm,
        CompactionSettings {
            enabled: false,
            ..Default::default()
        },
        Vec::new(),
    ))
    .unwrap();

    assert_eq!(session.cwd(), initial_cwd);
    assert_eq!(session.effective_system_prompt(), "You are a helpful assistant.");

    // Turn 1: emits cwd inside <system-reminder>
    session.prompt("First question").await.unwrap();
    // Turn 2: cwd unchanged -> diff-gated (ZERO cwd reminder emitted!)
    session.prompt("Second question").await.unwrap();
    // Change cwd -> Turn 3 emits new cwd reminder while system prompt stays byte-static!
    let updated_cwd = r"D:\projects\alpha";
    session.set_cwd(updated_cwd);
    assert_eq!(session.cwd(), updated_cwd);
    session.prompt("Third question").await.unwrap();

    {
        let turns = captured_turns.lock().unwrap();
        assert_eq!(turns.len(), 3);
        for (idx, (sys_prompt, _)) in turns.iter().enumerate() {
            assert_eq!(
                sys_prompt, "You are a helpful assistant.",
                "system prompt must stay byte-static on turn {idx}"
            );
            assert!(!sys_prompt.contains(initial_cwd));
            assert!(!sys_prompt.contains(updated_cwd));
        }

        // Turn 1 user message carries JSON-escaped initial cwd inside <system-reminder>
        assert!(turns[0].1[0].contains("<system-reminder>"));
        assert!(turns[0].1[0].contains(&format_cwd_reminder(initial_cwd)));

        // Turn 2 new user message has NO cwd reminder (diff-gated!)
        assert!(!turns[1].1[1].contains("Current working directory:"));
        assert!(!turns[1].1[1].contains("<system-reminder>"));

        // Turn 3 new user message carries JSON-escaped updated cwd inside <system-reminder>
        assert!(turns[2].1[2].contains("<system-reminder>"));
        assert!(turns[2].1[2].contains(&format_cwd_reminder(updated_cwd)));
    }

    // Reopening the persisted session remembers the last reported cwd and does NOT re-emit
    // when cwd hasn't changed, but DOES emit if cwd differs.
    let reopened_sm = SessionManager::open(&session_file).unwrap();
    let reopened = AgentSession::new(make_session_config(
        model,
        reopened_sm,
        CompactionSettings {
            enabled: false,
            ..Default::default()
        },
        Vec::new(),
    ))
    .unwrap();
    // Persisted session header still has `initial_cwd`, while Turn 3 reported `updated_cwd`.
    // Setting cwd to `updated_cwd` matches last reported cwd -> NO reminder on Turn 4.
    reopened.set_cwd(updated_cwd);
    let reopened_turn = Arc::new(Mutex::new(Vec::<String>::new()));
    let rt_clone = Arc::clone(&reopened_turn);
    faux.set_responses(vec![FauxResponseStep::from_sync(move |ctx, _, _, _| {
        *rt_clone.lock().unwrap() = extract_user_texts(&ctx.messages);
        Ok(faux_assistant_text("Reply 4"))
    })]);
    reopened.prompt("Fourth question after reopen").await.unwrap();
    {
        let u = reopened_turn.lock().unwrap();
        let last_user = u.last().expect("user message");
        assert!(
            !last_user.contains("Current working directory:"),
            "reopened session should not re-emit unchanged cwd, got: {last_user}"
        );
    }

    faux.unregister();
}
