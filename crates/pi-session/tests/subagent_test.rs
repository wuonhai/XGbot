use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use pi_agent::{
    AgentTool, AgentToolResult, AgentToolUpdateCallback, ThinkingLevel,
};
use pi_ai::{
    deepseek_anthropic_model, faux_assistant_message, faux_assistant_text, faux_tool_call,
    get_current_system_prompt, get_current_tools, known_api, known_provider,
    register_faux_provider, AbortSignal, FauxAssistantMessageOptions, FauxModelDefinition,
    FauxResponseStep, JsonObject, JsonValue, Message, Model, RegisterFauxProviderOptions,
    StopReason, UserContent, UserContentBlock, DEEPSEEK_ANTHROPIC_BASE_URL,
    DEEPSEEK_ANTHROPIC_CONTEXT_WINDOW, DEEPSEEK_ANTHROPIC_MAX_TOKENS,
};
use pi_session::{
    append_subagent_delegation_guidance, default_document_preset, default_subagent_model_resolver,
    filter_parent_skills, format_cwd_reminder, load_skills_from_dir, resolve_child_thinking_level,
    AgentSession, AgentSessionConfig, CompactionSettings, SessionManager, SubagentMode,
    SubagentModelResolver, SubagentRegistry, SubagentRunReport, SubagentTool, SubagentToolConfig,
    DEFAULT_SUBAGENT_MAX_DEPTH, DOCUMENT_OFFICE_SKILL_NAME, DOCUMENT_PRESET_NAME,
    SUBAGENT_TOOL_NAME,
};
use serde_json::json;
use tempfile::tempdir;

struct DummyTool {
    name: String,
    output: String,
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl AgentTool for DummyTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn label(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        "Dummy test tool"
    }

    fn parameters(&self) -> JsonValue {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" }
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
        Ok(AgentToolResult::text(self.output.clone()))
    }
}

fn json_obj(pairs: &[(&str, JsonValue)]) -> JsonObject {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_string(), v.clone()))
        .collect()
}

fn extract_all_user_text(messages: &[Message]) -> String {
    messages
        .iter()
        .filter_map(|m| match m {
            Message::User(u) => Some(match &u.content {
                UserContent::Text(s) => s.clone(),
                UserContent::Blocks(b) => b
                    .iter()
                    .filter_map(|blk| match blk {
                        UserContentBlock::Text(t) => Some(t.text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
            }),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn base_subagent_config(parent_model: Model) -> SubagentToolConfig {
    SubagentToolConfig {
        cwd: "/workspace".to_string(),
        parent_model,
        parent_thinking_level: ThinkingLevel::High,
        registry: SubagentRegistry::with_default_document_preset(),
        base_tools: Vec::new(),
        skill_pool: Vec::new(),
        compaction: CompactionSettings {
            enabled: false,
            ..Default::default()
        },
        after_tool_call: None,
        stream_fn: None,
        api_key: None,
        simple_options: None,
        model_resolver: None,
        reports: None,
        current_depth: 0,
        max_depth: DEFAULT_SUBAGENT_MAX_DEPTH,
    }
}

#[test]
fn deepseek_resolver_maps_deep_to_reasoner_and_fast_to_chat_anthropic_400k() {
    let parent_ds = deepseek_anthropic_model("deepseek-chat");

    let deep = default_subagent_model_resolver(SubagentMode::Deep, &parent_ds);
    assert_eq!(deep.provider, known_provider::DEEPSEEK);
    assert_eq!(deep.id, "deepseek-reasoner");
    assert_eq!(deep.api, known_api::ANTHROPIC_MESSAGES);
    assert_eq!(deep.base_url, DEEPSEEK_ANTHROPIC_BASE_URL);
    assert_eq!(deep.context_window, DEEPSEEK_ANTHROPIC_CONTEXT_WINDOW);
    assert_eq!(deep.max_tokens, DEEPSEEK_ANTHROPIC_MAX_TOKENS);
    assert!(deep.reasoning);

    let fast = default_subagent_model_resolver(SubagentMode::Fast, &parent_ds);
    assert_eq!(fast.provider, known_provider::DEEPSEEK);
    assert_eq!(fast.id, "deepseek-chat");
    assert_eq!(fast.api, known_api::ANTHROPIC_MESSAGES);
    assert_eq!(fast.base_url, DEEPSEEK_ANTHROPIC_BASE_URL);
    assert_eq!(fast.context_window, DEEPSEEK_ANTHROPIC_CONTEXT_WINDOW);
    assert_eq!(fast.max_tokens, DEEPSEEK_ANTHROPIC_MAX_TOKENS);
    assert!(!fast.reasoning);

    // Custom proxy base_url is preserved for DeepSeek parents
    let mut custom_ds = parent_ds.clone();
    custom_ds.base_url = "https://proxy.internal.example/anthropic".to_string();
    let deep_custom = default_subagent_model_resolver(SubagentMode::Deep, &custom_ds);
    assert_eq!(
        deep_custom.base_url,
        "https://proxy.internal.example/anthropic"
    );

    // Non-DeepSeek parent model is cloned unchanged
    let other = Model {
        provider: "faux".to_string(),
        id: "faux-1".to_string(),
        api: "faux".to_string(),
        ..Default::default()
    };
    let cloned = default_subagent_model_resolver(SubagentMode::Deep, &other);
    assert_eq!(cloned.id, "faux-1");
    assert_eq!(cloned.provider, "faux");
}

#[tokio::test]
async fn document_preset_defaults_to_deep_and_explicit_fast_routes_to_fast() {
    let faux = register_faux_provider(RegisterFauxProviderOptions {
        models: Some(vec![
            FauxModelDefinition {
                id: "model-deep".to_string(),
                reasoning: Some(true),
                ..Default::default()
            },
            FauxModelDefinition {
                id: "model-fast".to_string(),
                reasoning: Some(false),
                ..Default::default()
            },
        ]),
        ..Default::default()
    });
    let deep_model = faux.models[0].clone();
    let fast_model = faux.models[1].clone();

    let routed_modes = Arc::new(Mutex::new(Vec::<(SubagentMode, String)>::new()));
    let routed_clone = Arc::clone(&routed_modes);
    let dm = deep_model.clone();
    let fm = fast_model.clone();
    let resolver: SubagentModelResolver = Arc::new(move |mode, _parent| {
        let chosen = match mode {
            SubagentMode::Deep => dm.clone(),
            SubagentMode::Fast => fm.clone(),
        };
        routed_clone
            .lock()
            .unwrap()
            .push((mode, chosen.id.clone()));
        chosen
    });

    let reports = Arc::new(Mutex::new(Vec::<SubagentRunReport>::new()));
    let mut cfg = base_subagent_config(fast_model.clone());
    cfg.model_resolver = Some(resolver);
    cfg.reports = Some(Arc::clone(&reports));

    let tool = SubagentTool::new(cfg);
    assert_eq!(tool.name(), SUBAGENT_TOOL_NAME);
    assert!(tool.description().contains("document"));
    assert!(tool.description().contains("deep"));
    assert!(tool.description().contains("fast"));

    faux.set_responses(vec![
        FauxResponseStep::from(faux_assistant_text("Deep workbook created at out.xlsx")),
        FauxResponseStep::from(faux_assistant_text("Fast export completed at export.xlsx")),
    ]);

    // 1. Omitting `mode` defaults to Deep
    let res_deep = tool
        .execute(
            "call-1".to_string(),
            json!({
                "preset": DOCUMENT_PRESET_NAME,
                "task": "Build 3-statement model in out.xlsx"
            }),
            None,
            None,
        )
        .await
        .expect("default deep run succeeds");
    assert!(matches!(
        &res_deep.content[0],
        UserContentBlock::Text(t) if t.text.contains("Deep workbook created at out.xlsx")
    ));

    // 2. Explicit `mode: "fast"` routes to Fast
    let res_fast = tool
        .execute(
            "call-2".to_string(),
            json!({
                "preset": DOCUMENT_PRESET_NAME,
                "task": "Export CSV table as export.xlsx",
                "mode": "fast"
            }),
            None,
            None,
        )
        .await
        .expect("explicit fast run succeeds");
    assert!(matches!(
        &res_fast.content[0],
        UserContentBlock::Text(t) if t.text.contains("Fast export completed at export.xlsx")
    ));

    let routed = routed_modes.lock().unwrap().clone();
    assert_eq!(
        routed,
        vec![
            (SubagentMode::Deep, "model-deep".to_string()),
            (SubagentMode::Fast, "model-fast".to_string()),
        ]
    );

    let collected = reports.lock().unwrap().clone();
    assert_eq!(collected.len(), 2);
    assert_eq!(collected[0].mode, SubagentMode::Deep);
    assert_eq!(collected[0].model_id, "model-deep");
    assert_eq!(collected[1].mode, SubagentMode::Fast);
    assert_eq!(collected[1].model_id, "model-fast");

    faux.unregister();
}

#[tokio::test]
async fn context_isolation_hides_parent_history_and_keeps_child_intermediate_tool_outputs_out_of_parent() {
    let faux = register_faux_provider(RegisterFauxProviderOptions::default());
    let model = faux.get_model();

    let dummy_calls = Arc::new(AtomicUsize::new(0));
    let secret_tool_blob = "CHILD_ONLY_RAW_INTERMEDIATE_BLOB_987654321 ".repeat(30);
    let dummy_tool: Arc<dyn AgentTool> = Arc::new(DummyTool {
        name: "inspect_csv".to_string(),
        output: secret_tool_blob,
        calls: Arc::clone(&dummy_calls),
    });

    let child_saw_parent_secret = Arc::new(Mutex::new(false));
    let child_secret_flag = Arc::clone(&child_saw_parent_secret);

    // Execution sequence:
    // 1. Parent Turn 1: parent answers normal question containing PARENT_SECRET_HISTORY_XYZ
    // 2. Parent Turn 2: parent invokes `subagent` tool
    // 3. Child Turn 1: child receives ONLY its delegated task (MUST NOT see PARENT_SECRET_HISTORY_XYZ!) -> calls `inspect_csv`
    // 4. Child Turn 2: child finishes with compact summary ("Deliverable ready: model.xlsx")
    // 5. Parent Turn 3: parent sees ONLY compact summary (MUST NOT see CHILD_ONLY_RAW_INTERMEDIATE_BLOB_987654321!)
    faux.set_responses(vec![
        // 1. Parent Turn 1 reply
        FauxResponseStep::from(faux_assistant_text(
            "Acknowledged secret PARENT_SECRET_HISTORY_XYZ.",
        )),
        // 2. Parent Turn 2 invokes subagent
        FauxResponseStep::from(faux_assistant_message(
            vec![faux_tool_call(
                SUBAGENT_TOOL_NAME,
                json_obj(&[
                    ("preset", json!(DOCUMENT_PRESET_NAME)),
                    ("task", json!("Create model.xlsx from data.csv")),
                    ("files", json!(["data.csv"])),
                ]),
                Some("sub-1".to_string()),
            )],
            FauxAssistantMessageOptions {
                stop_reason: Some(StopReason::ToolUse),
                ..Default::default()
            },
        )),
        // 3. Child Turn 1: assert parent history is NOT visible, then call inspect_csv
        FauxResponseStep::from_sync(move |ctx, _opts, _state, _m| {
            let all_text = serde_json::to_string(&ctx.messages).unwrap_or_default();
            if all_text.contains("PARENT_SECRET_HISTORY_XYZ") {
                *child_secret_flag.lock().unwrap() = true;
            }
            assert!(all_text.contains("data.csv"));
            Ok(faux_assistant_message(
                vec![faux_tool_call(
                    "inspect_csv",
                    json_obj(&[("path", json!("data.csv"))]),
                    Some("child-tc-1".to_string()),
                )],
                FauxAssistantMessageOptions {
                    stop_reason: Some(StopReason::ToolUse),
                    ..Default::default()
                },
            ))
        }),
        // 4. Child Turn 2: final compact summary
        FauxResponseStep::from(faux_assistant_text(
            "Deliverable ready: model.xlsx (0 formula errors).",
        )),
        // 5. Parent Turn 3: assert compact subagent result without child raw tool blob
        FauxResponseStep::from_sync(|ctx, _opts, _state, _m| {
            let all_text = serde_json::to_string(&ctx.messages).unwrap_or_default();
            assert!(all_text.contains("Deliverable ready: model.xlsx"));
            assert!(!all_text.contains("CHILD_ONLY_RAW_INTERMEDIATE_BLOB_987654321"));
            Ok(faux_assistant_text("All done!"))
        }),
    ]);

    let reports = Arc::new(Mutex::new(Vec::<SubagentRunReport>::new()));
    let mut sub_cfg = base_subagent_config(model.clone());
    sub_cfg.base_tools = vec![Arc::clone(&dummy_tool)];
    sub_cfg.reports = Some(Arc::clone(&reports));
    let subagent_tool: Arc<dyn AgentTool> = Arc::new(SubagentTool::new(sub_cfg));

    let parent_session = AgentSession::new(AgentSessionConfig {
        model,
        system_prompt: "Parent orchestrator.".to_string(),
        thinking_level: ThinkingLevel::Off,
        tools: vec![dummy_tool, subagent_tool],
        session_manager: SessionManager::in_memory("/workspace"),
        compaction: CompactionSettings {
            enabled: false,
            ..Default::default()
        },
        skills: Vec::new(),
        stream_fn: None,
        api_key: None,
        simple_options: None,
        after_tool_call: None,
    })
    .unwrap();

    parent_session
        .prompt("Remember PARENT_SECRET_HISTORY_XYZ for later.")
        .await
        .unwrap();
    parent_session
        .prompt("Delegate model creation to document subagent.")
        .await
        .unwrap();

    assert_eq!(dummy_calls.load(Ordering::SeqCst), 1);
    assert!(
        !*child_saw_parent_secret.lock().unwrap(),
        "child session MUST NOT see parent conversation history"
    );

    let collected = reports.lock().unwrap();
    assert_eq!(collected.len(), 1);
    assert_eq!(collected[0].turns, 2);
    assert_eq!(collected[0].tool_calls, 1);
    assert!(!collected[0].is_error);

    faux.unregister();
}

#[tokio::test]
async fn skill_isolation_delivers_document_office_only_to_document_child_and_not_parent() {
    let dir = tempdir().unwrap();
    fs::create_dir_all(dir.path().join("document-office")).unwrap();
    fs::write(
        dir.path().join("document-office/SKILL.md"),
        "---\nname: document-office\ndescription: Office Excel/Word/PDF specialist instructions.\n---\nUse formualizer.\n",
    )
    .unwrap();
    fs::create_dir_all(dir.path().join("general-helper")).unwrap();
    fs::write(
        dir.path().join("general-helper/SKILL.md"),
        "---\nname: general-helper\ndescription: General workspace skill.\n---\nGeneral tip.\n",
    )
    .unwrap();

    let loaded = load_skills_from_dir(dir.path(), "project");
    let registry = SubagentRegistry::with_default_document_preset();

    // Parent skill filter excludes subagent-reserved `document-office`
    let parent_skills = filter_parent_skills(&loaded.skills, &registry);
    assert_eq!(parent_skills.len(), 1);
    assert_eq!(parent_skills[0].name, "general-helper");

    let faux = register_faux_provider(RegisterFauxProviderOptions::default());
    let model = faux.get_model();

    let parent_seen = Arc::new(Mutex::new(String::new()));
    let child_seen = Arc::new(Mutex::new(String::new()));
    let p_clone = Arc::clone(&parent_seen);
    let c_clone = Arc::clone(&child_seen);

    faux.set_responses(vec![
        // Parent Turn 1: check parent skills
        FauxResponseStep::from_sync(move |ctx, _, _, _| {
            *p_clone.lock().unwrap() = extract_all_user_text(&ctx.messages);
            Ok(faux_assistant_message(
                vec![faux_tool_call(
                    SUBAGENT_TOOL_NAME,
                    json_obj(&[
                        ("preset", json!(DOCUMENT_PRESET_NAME)),
                        ("task", json!("Audit workbook")),
                    ]),
                    Some("sub-skill-1".to_string()),
                )],
                FauxAssistantMessageOptions {
                    stop_reason: Some(StopReason::ToolUse),
                    ..Default::default()
                },
            ))
        }),
        // Child Turn 1: check child skills
        FauxResponseStep::from_sync(move |ctx, _, _, _| {
            *c_clone.lock().unwrap() = extract_all_user_text(&ctx.messages);
            Ok(faux_assistant_text("Audit complete."))
        }),
        // Parent Turn 2
        FauxResponseStep::from(faux_assistant_text("Finished.")),
    ]);

    let mut sub_cfg = base_subagent_config(model.clone());
    sub_cfg.registry = registry;
    sub_cfg.skill_pool = loaded.skills;
    let subagent_tool: Arc<dyn AgentTool> = Arc::new(SubagentTool::new(sub_cfg));

    let parent_session = AgentSession::new(AgentSessionConfig {
        model,
        system_prompt: "Parent.".to_string(),
        thinking_level: ThinkingLevel::Off,
        tools: vec![subagent_tool],
        session_manager: SessionManager::in_memory("/workspace"),
        compaction: CompactionSettings {
            enabled: false,
            ..Default::default()
        },
        skills: parent_skills,
        stream_fn: None,
        api_key: None,
        simple_options: None,
        after_tool_call: None,
    })
    .unwrap();

    parent_session
        .prompt("Audit the Excel report")
        .await
        .unwrap();

    let p_txt = parent_seen.lock().unwrap().clone();
    let c_txt = child_seen.lock().unwrap().clone();
    assert!(p_txt.contains("<name>general-helper</name>"));
    assert!(
        !p_txt.contains(DOCUMENT_OFFICE_SKILL_NAME),
        "parent must NOT receive subagent-only document-office skill"
    );
    assert!(
        c_txt.contains("<name>document-office</name>"),
        "document child MUST receive document-office skill"
    );
    assert!(
        !c_txt.contains("general-helper"),
        "document child must ONLY receive its preset's skills"
    );

    faux.unregister();
}

#[tokio::test]
async fn max_depth_blocks_recursion_and_strips_subagent_from_child_tools() {
    let faux = register_faux_provider(RegisterFauxProviderOptions::default());
    let model = faux.get_model();

    let dummy: Arc<dyn AgentTool> = Arc::new(DummyTool {
        name: "read".to_string(),
        output: "ok".to_string(),
        calls: Arc::new(AtomicUsize::new(0)),
    });

    // 1. Direct execution at current_depth == max_depth MUST be rejected
    let mut blocked_cfg = base_subagent_config(model.clone());
    blocked_cfg.current_depth = 1;
    blocked_cfg.max_depth = 1;
    let blocked_tool = SubagentTool::new(blocked_cfg);
    let err = blocked_tool
        .execute(
            "rec-1".to_string(),
            json!({
                "preset": DOCUMENT_PRESET_NAME,
                "task": "Should be blocked"
            }),
            None,
            None,
        )
        .await
        .expect_err("depth >= max_depth must fail");
    assert!(
        err.to_lowercase().contains("depth") || err.to_lowercase().contains("recursion"),
        "expected depth guard error, got: {err}"
    );

    // 2. Depth-0 execution passes `base_tools` containing BOTH `read` and `subagent` ->
    //    child at depth 1 MUST have `subagent` stripped and ONLY keep `read`!
    let child_tool_names = Arc::new(Mutex::new(Vec::<String>::new()));
    let ctn_clone = Arc::clone(&child_tool_names);
    faux.set_responses(vec![FauxResponseStep::from_sync(move |ctx, _, _, _| {
        let names: Vec<String> = get_current_tools(&ctx.messages)
            .into_iter()
            .map(|t| t.name)
            .collect();
        *ctn_clone.lock().unwrap() = names;
        Ok(faux_assistant_text("Checked tools."))
    })]);

    let nested_subagent_stub: Arc<dyn AgentTool> =
        Arc::new(SubagentTool::new(base_subagent_config(model.clone())));
    let mut cfg = base_subagent_config(model);
    cfg.base_tools = vec![dummy, nested_subagent_stub];
    cfg.current_depth = 0;
    cfg.max_depth = 1;
    let tool = SubagentTool::new(cfg);

    tool.execute(
        "d0-1".to_string(),
        json!({
            "preset": DOCUMENT_PRESET_NAME,
            "task": "Inspect tools"
        }),
        None,
        None,
    )
    .await
    .expect("depth 0 succeeds");

    let names = child_tool_names.lock().unwrap().clone();
    assert!(names.contains(&"read".to_string()));
    assert!(
        !names.contains(&SUBAGENT_TOOL_NAME.to_string()),
        "depth-1 child must have `subagent` tool stripped, got: {names:?}"
    );

    faux.unregister();
}

#[tokio::test]
async fn unknown_preset_and_invalid_mode_return_clean_errors() {
    let model = Model::default();
    let tool = SubagentTool::new(base_subagent_config(model));

    let err_preset = tool
        .execute(
            "bad-1".to_string(),
            json!({ "preset": "nonexistent", "task": "hello" }),
            None,
            None,
        )
        .await
        .expect_err("unknown preset must error");
    assert!(err_preset.contains("nonexistent"));

    let err_mode = tool
        .execute(
            "bad-2".to_string(),
            json!({ "preset": DOCUMENT_PRESET_NAME, "task": "hello", "mode": "turbo" }),
            None,
            None,
        )
        .await
        .expect_err("invalid mode must error");
    assert!(err_mode.contains("turbo"));

    let err_empty_task = tool
        .execute(
            "bad-3".to_string(),
            json!({ "preset": DOCUMENT_PRESET_NAME, "task": "   " }),
            None,
            None,
        )
        .await
        .expect_err("empty task must error");
    assert!(err_empty_task.to_lowercase().contains("task"));
}

#[tokio::test]
async fn subagent_run_report_records_tokens_cache_hits_turns_and_compaction_stats() {
    let faux = register_faux_provider(RegisterFauxProviderOptions {
        models: Some(vec![FauxModelDefinition {
            id: "telemetry-model".to_string(),
            context_window: Some(1_200),
            max_tokens: Some(200),
            ..Default::default()
        }]),
        ..Default::default()
    });
    let model = faux.get_model();

    let tool_calls = Arc::new(AtomicUsize::new(0));
    let chunk_tool: Arc<dyn AgentTool> = Arc::new(DummyTool {
        name: "read_chunk".to_string(),
        output: "financial-row ".repeat(45), // ~630 chars
        calls: Arc::clone(&tool_calls),
    });

    faux.set_responses(vec![
        // Child Turn 1: call read_chunk
        FauxResponseStep::from(faux_assistant_message(
            vec![faux_tool_call(
                "read_chunk",
                json_obj(&[("path", json!("f1.csv"))]),
                Some("t1".to_string()),
            )],
            FauxAssistantMessageOptions {
                stop_reason: Some(StopReason::ToolUse),
                ..Default::default()
            },
        )),
        // Child Turn 2: call read_chunk again
        FauxResponseStep::from(faux_assistant_message(
            vec![faux_tool_call(
                "read_chunk",
                json_obj(&[("path", json!("f2.csv"))]),
                Some("t2".to_string()),
            )],
            FauxAssistantMessageOptions {
                stop_reason: Some(StopReason::ToolUse),
                ..Default::default()
            },
        )),
        // Mid-loop L3 compaction summary inside child!
        FauxResponseStep::from(faux_assistant_text("## Progress\n- Read f1.csv.")),
        // Child Turn 3: final answer
        FauxResponseStep::from_sync(|ctx, _, _, _| {
            assert!(get_current_system_prompt(&ctx.messages).contains("document"));
            Ok(faux_assistant_text("Report verified: summary.docx"))
        }),
    ]);

    let reports = Arc::new(Mutex::new(Vec::<SubagentRunReport>::new()));
    let mut cfg = base_subagent_config(model);
    cfg.base_tools = vec![chunk_tool];
    cfg.compaction = CompactionSettings {
        enabled: true,
        reserve_tokens: 550,
        keep_recent_tokens: 100,
        ..Default::default()
    };
    cfg.reports = Some(Arc::clone(&reports));

    let preset = default_document_preset();
    assert_eq!(preset.name, DOCUMENT_PRESET_NAME);
    assert_eq!(preset.default_mode, SubagentMode::Deep);
    assert_eq!(preset.skill_names, vec![DOCUMENT_OFFICE_SKILL_NAME]);

    let tool = SubagentTool::new(cfg);
    let res = tool
        .execute(
            "tel-1".to_string(),
            json!({
                "preset": DOCUMENT_PRESET_NAME,
                "task": "Read f1.csv and f2.csv and write summary.docx"
            }),
            None,
            None,
        )
        .await
        .expect("telemetry run succeeds");

    // Verify 1-line telemetry footer in text and full SubagentRunReport in details
    let text = match &res.content[0] {
        UserContentBlock::Text(t) => t.text.clone(),
        _ => panic!("expected text content"),
    };
    assert!(text.contains("Report verified: summary.docx"));
    assert!(text.contains("[subagent telemetry:"));

    let report_from_details: SubagentRunReport =
        serde_json::from_value(res.details).expect("details deserializes to SubagentRunReport");
    let collected = reports.lock().unwrap();
    assert_eq!(collected.len(), 1);
    assert_eq!(collected[0], report_from_details);
    assert_eq!(report_from_details.preset, DOCUMENT_PRESET_NAME);
    assert_eq!(report_from_details.mode, SubagentMode::Deep);
    assert_eq!(report_from_details.model_id, "telemetry-model");
    assert_eq!(report_from_details.turns, 3);
    assert_eq!(report_from_details.tool_calls, 2);
    assert!(
        report_from_details.input_tokens
            + report_from_details.cache_read_tokens
            + report_from_details.cache_write_tokens
            > 0
    );
    assert!(report_from_details.output_tokens > 0);
    assert!(report_from_details.cache_read_tokens > 0, "expected KV cache hits across child turns");
    assert!(
        report_from_details.compaction_stats.l3_compactions >= 1,
        "expected child mid-loop L3 compaction telemetry"
    );
    assert!(!report_from_details.is_error);

    faux.unregister();
}

#[test]
fn format_delegation_guidance_empty_vs_default_document_registry() {
    let empty = SubagentRegistry::new();
    assert_eq!(empty.format_delegation_guidance(), None);

    let reg = SubagentRegistry::with_default_document_preset();
    let guidance = reg
        .format_delegation_guidance()
        .expect("non-empty registry must produce guidance");
    assert!(guidance.contains("<subagent_delegation>"));
    assert!(guidance.contains("</subagent_delegation>"));
    assert!(guidance.contains("document"));
    assert!(guidance.contains("deep"));
    assert!(guidance.contains("MANDATORY"));
    assert!(guidance.contains(".xlsx"));
    assert!(guidance.contains(".docx"));
    assert!(guidance.contains(".pdf"));
    assert!(guidance.contains("verbatim"));

    // Byte-static across repeated calls
    assert_eq!(reg.format_delegation_guidance().as_deref(), Some(guidance.as_str()));
}

#[test]
fn append_subagent_delegation_guidance_is_clean_and_idempotent() {
    let empty = SubagentRegistry::new();
    let base = "You are Pi, a rigorous coding assistant.";
    assert_eq!(append_subagent_delegation_guidance(base, &empty), base);

    let reg = SubagentRegistry::with_default_document_preset();
    let once = append_subagent_delegation_guidance(base, &reg);
    assert!(once.starts_with(base));
    assert!(once.contains("<subagent_delegation>"));
    assert!(once.contains("subagent(preset=\"document\")"));

    // Idempotent: calling twice produces byte-identical string without duplication
    let twice = append_subagent_delegation_guidance(&once, &reg);
    assert_eq!(twice, once);
    assert_eq!(twice.matches("<subagent_delegation>").count(), 1);
}

#[tokio::test]
async fn child_delivers_working_directory_via_diff_gated_system_reminder_not_static_system_prompt() {
    let faux = register_faux_provider(RegisterFauxProviderOptions::default());
    let model = faux.get_model();

    let parent_sys = Arc::new(Mutex::new(String::new()));
    let child_sys = Arc::new(Mutex::new(String::new()));
    let child_user = Arc::new(Mutex::new(String::new()));
    let p_clone = Arc::clone(&parent_sys);
    let c_sys_clone = Arc::clone(&child_sys);
    let c_user_clone = Arc::clone(&child_user);

    faux.set_responses(vec![
        // Parent turn 1: capture parent system prompt and delegate to subagent
        FauxResponseStep::from_sync(move |ctx, _, _, _| {
            *p_clone.lock().unwrap() = get_current_system_prompt(&ctx.messages);
            Ok(faux_assistant_message(
                vec![faux_tool_call(
                    SUBAGENT_TOOL_NAME,
                    json_obj(&[
                        ("preset", json!(DOCUMENT_PRESET_NAME)),
                        ("task", json!("Create analysis.xlsx")),
                    ]),
                    Some("cwd-sub-1".to_string()),
                )],
                FauxAssistantMessageOptions {
                    stop_reason: Some(StopReason::ToolUse),
                    ..Default::default()
                },
            ))
        }),
        // Child turn 1: capture child system prompt and user message
        FauxResponseStep::from_sync(move |ctx, _, _, _| {
            *c_sys_clone.lock().unwrap() = get_current_system_prompt(&ctx.messages);
            *c_user_clone.lock().unwrap() = extract_all_user_text(&ctx.messages);
            Ok(faux_assistant_text("Created analysis.xlsx"))
        }),
        // Parent turn 2
        FauxResponseStep::from(faux_assistant_text("Done.")),
    ]);

    let child_cwd = r"C:\evals\fle-runs\samsonite-work";
    let mut sub_cfg = base_subagent_config(model.clone());
    sub_cfg.cwd = child_cwd.to_string();
    let subagent_tool: Arc<dyn AgentTool> = Arc::new(SubagentTool::new(sub_cfg));

    let parent_session = AgentSession::new(AgentSessionConfig {
        model,
        system_prompt: "Static parent prompt.".to_string(),
        thinking_level: ThinkingLevel::Off,
        tools: vec![subagent_tool],
        session_manager: SessionManager::in_memory(child_cwd),
        compaction: CompactionSettings {
            enabled: false,
            ..Default::default()
        },
        skills: Vec::new(),
        stream_fn: None,
        api_key: None,
        simple_options: None,
        after_tool_call: None,
    })
    .unwrap();

    parent_session.prompt("Run document task").await.unwrap();

    let p_prompt = parent_sys.lock().unwrap().clone();
    let c_prompt = child_sys.lock().unwrap().clone();
    let c_user = child_user.lock().unwrap().clone();

    assert_eq!(p_prompt, "Static parent prompt.");
    assert!(!p_prompt.contains("Working directory (cwd):"));
    assert!(!p_prompt.contains(child_cwd));
    // Child static system prompt must ALSO stay free of cwd (prefix KV cache hygiene!)
    assert!(
        !c_prompt.contains("Working directory (cwd):"),
        "child static system prompt must NOT embed cwd, got: {c_prompt}"
    );
    assert!(
        !c_prompt.contains(child_cwd),
        "child static system prompt must NOT embed cwd path, got: {c_prompt}"
    );
    // Instead, child's first user message delivers JSON-escaped cwd via <system-reminder>
    assert!(
        c_user.contains("<system-reminder>") && c_user.contains(&format_cwd_reminder(child_cwd)),
        "expected child user message to deliver cwd reminder, got: {c_user}"
    );

    faux.unregister();
}

#[test]
fn resolve_child_thinking_level_matrix() {
    // Omitted mode -> inherit parent; upgrade Off -> High ONLY when preset default is Deep
    assert_eq!(
        resolve_child_thinking_level(SubagentMode::Deep, None, ThinkingLevel::High),
        ThinkingLevel::High
    );
    assert_eq!(
        resolve_child_thinking_level(SubagentMode::Deep, None, ThinkingLevel::Low),
        ThinkingLevel::Low
    );
    assert_eq!(
        resolve_child_thinking_level(SubagentMode::Deep, None, ThinkingLevel::Medium),
        ThinkingLevel::Medium
    );
    assert_eq!(
        resolve_child_thinking_level(SubagentMode::Deep, None, ThinkingLevel::Xhigh),
        ThinkingLevel::Xhigh
    );
    assert_eq!(
        resolve_child_thinking_level(SubagentMode::Deep, None, ThinkingLevel::Max),
        ThinkingLevel::Max
    );
    assert_eq!(
        resolve_child_thinking_level(SubagentMode::Deep, None, ThinkingLevel::Off),
        ThinkingLevel::High
    );
    assert_eq!(
        resolve_child_thinking_level(SubagentMode::Fast, None, ThinkingLevel::Off),
        ThinkingLevel::Off
    );
    assert_eq!(
        resolve_child_thinking_level(SubagentMode::Fast, None, ThinkingLevel::High),
        ThinkingLevel::High
    );

    // Explicit Deep -> at least High (preserve Xhigh / Max)
    assert_eq!(
        resolve_child_thinking_level(SubagentMode::Deep, Some(SubagentMode::Deep), ThinkingLevel::Off),
        ThinkingLevel::High
    );
    assert_eq!(
        resolve_child_thinking_level(SubagentMode::Deep, Some(SubagentMode::Deep), ThinkingLevel::Low),
        ThinkingLevel::High
    );
    assert_eq!(
        resolve_child_thinking_level(SubagentMode::Deep, Some(SubagentMode::Deep), ThinkingLevel::Medium),
        ThinkingLevel::High
    );
    assert_eq!(
        resolve_child_thinking_level(SubagentMode::Deep, Some(SubagentMode::Deep), ThinkingLevel::High),
        ThinkingLevel::High
    );
    assert_eq!(
        resolve_child_thinking_level(SubagentMode::Deep, Some(SubagentMode::Deep), ThinkingLevel::Xhigh),
        ThinkingLevel::Xhigh
    );
    assert_eq!(
        resolve_child_thinking_level(SubagentMode::Deep, Some(SubagentMode::Deep), ThinkingLevel::Max),
        ThinkingLevel::Max
    );

    // Explicit Fast -> Low if thinking enabled, Off if parent Off
    assert_eq!(
        resolve_child_thinking_level(SubagentMode::Deep, Some(SubagentMode::Fast), ThinkingLevel::High),
        ThinkingLevel::Low
    );
    assert_eq!(
        resolve_child_thinking_level(SubagentMode::Deep, Some(SubagentMode::Fast), ThinkingLevel::Max),
        ThinkingLevel::Low
    );
    assert_eq!(
        resolve_child_thinking_level(SubagentMode::Deep, Some(SubagentMode::Fast), ThinkingLevel::Low),
        ThinkingLevel::Low
    );
    assert_eq!(
        resolve_child_thinking_level(SubagentMode::Deep, Some(SubagentMode::Fast), ThinkingLevel::Off),
        ThinkingLevel::Off
    );
}

#[test]
fn deepseek_resolver_preserves_unified_deepseek_flash_for_both_modes() {
    let flash = Model {
        id: "deepseek-flash".to_string(),
        name: "DeepSeek Flash".to_string(),
        api: known_api::ANTHROPIC_MESSAGES.to_string(),
        provider: known_provider::DEEPSEEK.to_string(),
        base_url: "https://proxy.example/anthropic".to_string(),
        reasoning: true,
        context_window: DEEPSEEK_ANTHROPIC_CONTEXT_WINDOW,
        max_tokens: DEEPSEEK_ANTHROPIC_MAX_TOKENS,
        ..Default::default()
    };

    let deep = default_subagent_model_resolver(SubagentMode::Deep, &flash);
    assert_eq!(deep.id, "deepseek-flash");
    assert!(deep.reasoning);
    assert_eq!(deep.base_url, "https://proxy.example/anthropic");

    let fast = default_subagent_model_resolver(SubagentMode::Fast, &flash);
    assert_eq!(fast.id, "deepseek-flash");
    assert!(fast.reasoning);
    assert_eq!(fast.base_url, "https://proxy.example/anthropic");

    // Any unified reasoning DeepSeek model (reasoning=true && !id.contains("reasoner")) stays unified
    let unified = Model {
        id: "deepseek-v4".to_string(),
        api: known_api::ANTHROPIC_MESSAGES.to_string(),
        provider: known_provider::DEEPSEEK.to_string(),
        reasoning: true,
        ..Default::default()
    };
    assert_eq!(
        default_subagent_model_resolver(SubagentMode::Fast, &unified).id,
        "deepseek-v4"
    );
    assert_eq!(
        default_subagent_model_resolver(SubagentMode::Deep, &unified).id,
        "deepseek-v4"
    );
}

#[tokio::test]
async fn subagent_inherits_parent_thinking_level_and_applies_mode_override() {
    let faux = register_faux_provider(RegisterFauxProviderOptions::default());
    let model = faux.get_model();

    let seen_reasonings = Arc::new(Mutex::new(Vec::<Option<pi_ai::ThinkingLevel>>::new()));
    let r1 = Arc::clone(&seen_reasonings);
    let r2 = Arc::clone(&seen_reasonings);
    let r3 = Arc::clone(&seen_reasonings);
    let r4 = Arc::clone(&seen_reasonings);

    faux.set_responses(vec![
        FauxResponseStep::from_sync(move |_ctx, opts, _state, _m| {
            r1.lock().unwrap().push(opts.and_then(|o| o.reasoning));
            Ok(faux_assistant_text("Run 1 ok"))
        }),
        FauxResponseStep::from_sync(move |_ctx, opts, _state, _m| {
            r2.lock().unwrap().push(opts.and_then(|o| o.reasoning));
            Ok(faux_assistant_text("Run 2 ok"))
        }),
        FauxResponseStep::from_sync(move |_ctx, opts, _state, _m| {
            r3.lock().unwrap().push(opts.and_then(|o| o.reasoning));
            Ok(faux_assistant_text("Run 3 ok"))
        }),
        FauxResponseStep::from_sync(move |_ctx, opts, _state, _m| {
            r4.lock().unwrap().push(opts.and_then(|o| o.reasoning));
            Ok(faux_assistant_text("Run 4 ok"))
        }),
    ]);

    // 1. Parent = Max, omitted mode (document default Deep) -> child inherits Max
    let reports1 = Arc::new(Mutex::new(Vec::<SubagentRunReport>::new()));
    let mut cfg1 = base_subagent_config(model.clone());
    cfg1.parent_thinking_level = ThinkingLevel::Max;
    cfg1.reports = Some(Arc::clone(&reports1));
    let res1 = SubagentTool::new(cfg1)
        .execute(
            "t-1".to_string(),
            json!({ "preset": DOCUMENT_PRESET_NAME, "task": "Deep analysis" }),
            None,
            None,
        )
        .await
        .expect("run 1 succeeds");
    assert_eq!(res1.details["thinkingLevel"], json!("max"));
    assert_eq!(reports1.lock().unwrap()[0].thinking_level, ThinkingLevel::Max);

    // 2. Parent = High, explicit mode = "fast" -> child downgrades to Low
    let reports2 = Arc::new(Mutex::new(Vec::<SubagentRunReport>::new()));
    let mut cfg2 = base_subagent_config(model.clone());
    cfg2.parent_thinking_level = ThinkingLevel::High;
    cfg2.reports = Some(Arc::clone(&reports2));
    let res2 = SubagentTool::new(cfg2)
        .execute(
            "t-2".to_string(),
            json!({ "preset": DOCUMENT_PRESET_NAME, "task": "Quick export", "mode": "fast" }),
            None,
            None,
        )
        .await
        .expect("run 2 succeeds");
    assert_eq!(res2.details["thinkingLevel"], json!("low"));
    assert_eq!(reports2.lock().unwrap()[0].thinking_level, ThinkingLevel::Low);

    // 3. Parent = Off, omitted mode (document default Deep) -> child upgrades to High
    let reports3 = Arc::new(Mutex::new(Vec::<SubagentRunReport>::new()));
    let mut cfg3 = base_subagent_config(model.clone());
    cfg3.parent_thinking_level = ThinkingLevel::Off;
    cfg3.reports = Some(Arc::clone(&reports3));
    let res3 = SubagentTool::new(cfg3)
        .execute(
            "t-3".to_string(),
            json!({ "preset": DOCUMENT_PRESET_NAME, "task": "Deep model from off parent" }),
            None,
            None,
        )
        .await
        .expect("run 3 succeeds");
    assert_eq!(res3.details["thinkingLevel"], json!("high"));
    assert_eq!(reports3.lock().unwrap()[0].thinking_level, ThinkingLevel::High);

    // 4. Parent = Off, explicit mode = "fast" -> child stays Off
    let reports4 = Arc::new(Mutex::new(Vec::<SubagentRunReport>::new()));
    let mut cfg4 = base_subagent_config(model);
    cfg4.parent_thinking_level = ThinkingLevel::Off;
    cfg4.reports = Some(Arc::clone(&reports4));
    let res4 = SubagentTool::new(cfg4)
        .execute(
            "t-4".to_string(),
            json!({ "preset": DOCUMENT_PRESET_NAME, "task": "Fast export from off parent", "mode": "fast" }),
            None,
            None,
        )
        .await
        .expect("run 4 succeeds");
    assert_eq!(res4.details["thinkingLevel"], json!("off"));
    assert_eq!(reports4.lock().unwrap()[0].thinking_level, ThinkingLevel::Off);

    let captured = seen_reasonings.lock().unwrap().clone();
    assert_eq!(
        captured,
        vec![
            Some(pi_ai::ThinkingLevel::Max),
            Some(pi_ai::ThinkingLevel::Low),
            Some(pi_ai::ThinkingLevel::High),
            None,
        ]
    );

    faux.unregister();
}
