use super::recovery::{batch, call, create, get, post};
use super::*;
use pi_server::{workspace_memory, ContextNote, Extension, SessionHooks, StepContext};

async fn submit(server: &TestServer, path: &str, text: &str) -> Vec<ParsedSse> {
    let resp = post(server, &format!("{path}/prompt"), json!({"message":text})).await;
    assert_eq!(resp.status(), 200);
    collect_sse_events(resp).await
}

fn note(name: &str, priority: i32, text: String) -> Extension {
    #[derive(Clone)]
    struct Note(i32, String);
    impl SessionHooks for Note {
        fn context(&self, ctx: &StepContext<'_>) -> Option<ContextNote> {
            Some(ContextNote {
                priority: self.0,
                text: format!("{} turn {} step {}", self.1, ctx.turn, ctx.step),
            })
        }
    }
    Extension::new(name, "1").on_session(move |_| Note(priority, text.clone()))
}

#[tokio::test]
async fn bounded_notes_have_stable_priority_and_do_not_pollute_history() {
    let dir = tempdir().unwrap();
    let faux = register_faux_provider(Default::default());
    let mut cfg = base_config(
        dir.path().into(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    let (tool, _, count) = RecordingTool::new("record");
    cfg.extra_tools.push(Arc::new(tool));
    let exts = [
        note("large", 1, "too-big".repeat(2000)),
        note("low", 2, "low-priority".into()),
        note("high", 4, "important".into()),
        note("equal", 4, "same-priority".into()),
    ];
    faux.set_responses(vec![
        batch(vec![call("record", "x", json!({"target":"do-it"}))]),
        faux_assistant_text("done").into(),
    ]);
    let server = spawn_state(AppState::with_extensions(cfg, exts).unwrap()).await;
    let id = create(&server).await["id"].as_str().unwrap().to_string();
    let path = format!("/sessions/{id}");
    let before = get(&server, &format!("{path}/context")).await;
    assert!(before["lastStep"].is_null());
    submit(&server, &path, "run once").await;
    let step = get(&server, &format!("{path}/turns/1/steps/2")).await;
    let messages = step["messages"].to_string();
    let context = &step["context"];
    assert_eq!(context["notes"][0]["source"], "high");
    assert_eq!(context["notes"][1]["source"], "equal");
    assert_eq!(context["notes"][2]["source"], "low");
    assert_eq!(context["notes"][3]["included"], false);
    assert_eq!(context["budget"]["noteLimit"], 2048);
    assert!(
        context["estimatedTokens"].as_u64().unwrap()
            <= context["budget"]["thresholdTokens"].as_u64().unwrap()
    );
    assert!(messages.contains("important turn 1 step 2"));
    assert!(!messages.contains("too-big") && !messages.contains("turn 1 step 1"));
    assert!(messages.contains("executed:do-it"));
    assert_eq!(count.load(Ordering::SeqCst), 1);
    assert!(!get(&server, &path).await["messages"]
        .to_string()
        .contains("important"));
    let report = get(&server, &format!("{path}/context")).await;
    assert_eq!(report["lastStep"]["context"], *context);
    assert!(!report.to_string().contains("run once"));
    faux.unregister();
}

#[tokio::test]
async fn automatic_compaction_then_restart_uses_exact_rendered_input() {
    let dir = tempdir().unwrap();
    let faux = register_faux_provider(Default::default());
    let mut cfg = base_config(
        dir.path().into(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    cfg.default_model.context_window = 12_000;
    cfg.default_model.max_tokens = 6000;
    cfg.compaction = CompactionSettings {
        enabled: true,
        reserve_tokens: 7000,
        keep_recent_tokens: 3,
        ..Default::default()
    };
    let input = Arc::new(Mutex::new(Vec::new()));
    let fail = input.clone();
    let retry = input.clone();
    // FauxProvider computes real request estimates, including the preceding answer.
    let previous = faux_assistant_text("old reply ".repeat(2000));
    faux.set_responses(vec![
        previous.into(),
        faux_assistant_text("unique generated summary").into(),
        FauxResponseStep::from_sync(move |ctx, _, _, _| {
            fail.lock().unwrap().push(ctx.clone());
            Err("lost connection after compaction".into())
        }),
        FauxResponseStep::from_sync(move |ctx, _, _, _| {
            retry.lock().unwrap().push(ctx.clone());
            Ok(faux_assistant_text("continued"))
        }),
        faux_assistant_text("new turn").into(),
    ]);
    let server = spawn_state(
        AppState::with_extensions(cfg.clone(), [workspace_memory("note at failure")]).unwrap(),
    )
    .await;
    let id = create(&server).await["id"].as_str().unwrap().to_string();
    let path = format!("/sessions/{id}");
    submit(&server, &path, &"old material ".repeat(200)).await;
    let orig = get(&server, &format!("{path}/turns/1/steps/1")).await;
    let events = submit(&server, &path, "current objective").await;
    assert!(events
        .iter()
        .any(|e| e.event == "run_end" && e.data["status"] == "failed"));
    let snapshot = get(&server, &format!("{path}/turns/2/steps/1")).await;
    let text = snapshot["messages"].to_string();
    assert!(text.contains("unique generated summary") && text.contains("current objective"));
    assert!(text.contains("note at failure") && !text.contains("old material"));
    assert!(text.contains("Current working directory:"));
    assert!(snapshot["context"]["compactionId"].is_string());
    assert_eq!(
        snapshot["messages"],
        json!(input.lock().unwrap()[0].messages)
    );
    assert_eq!(
        get(&server, &path).await["compactionStats"]["l3Compactions"],
        1
    );
    drop(server);
    tokio::task::yield_now().await;
    // Both memory and the policy now differ. Neither may re-render the failed request.
    cfg.default_system_prompt = "replacement".into();
    cfg.compaction.reserve_tokens = 1;
    let server = spawn_state(
        AppState::with_extensions(cfg, [workspace_memory("note after restart")]).unwrap(),
    )
    .await;
    assert_eq!(get(&server, &format!("{path}/turns/1/steps/1")).await, orig);
    let response = post(
        &server,
        &format!("{path}/resume"),
        json!({"turn":2,"step":1,"attempt":1}),
    )
    .await;
    assert_eq!(response.status(), 200);
    let events = collect_sse_events(response).await;
    assert!(events
        .iter()
        .any(|e| e.event == "run_end" && e.data["status"] == "completed"));
    let seen = input.lock().unwrap().clone();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0], seen[1]);
    let retried = get(&server, &format!("{path}/turns/2/steps/1")).await;
    assert_eq!(snapshot["context"], retried["context"]);
    assert_eq!(retried["messages"], snapshot["messages"]);
    assert_eq!(retried["attempt"], 2);
    submit(&server, &path, "next").await;
    let next = get(&server, &format!("{path}/turns/3/steps/1")).await;
    assert!(next["messages"].to_string().contains("note after restart"));
    assert!(!next["messages"].to_string().contains("note at failure"));
    faux.unregister();
}

#[tokio::test]
async fn l2_pruning_survives_restart_without_redispatching_the_tool() {
    let dir = tempdir().unwrap();
    let faux = register_faux_provider(Default::default());
    let mut cfg = base_config(
        dir.path().into(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    cfg.default_model.context_window = 12000;
    cfg.default_model.max_tokens = 1000;
    cfg.compaction = CompactionSettings {
        enabled: true,
        reserve_tokens: 7000,
        ..Default::default()
    };
    let (tool, _, count) = RecordingTool::new("record");
    cfg.extra_tools.push(Arc::new(tool));
    let oversized = "a".repeat(14400);
    let visible = Arc::new(Mutex::new(Vec::new()));
    let a = visible.clone();
    let b = visible.clone();
    faux.set_responses(vec![
        batch(vec![call("record", "write", json!({"target":"x"}))]),
        FauxResponseStep::from_sync(move |ctx, _, _, _| {
            a.lock().unwrap().push(ctx.clone());
            Err("failed after prune".into())
        }),
        FauxResponseStep::from_sync(move |ctx, _, _, _| {
            b.lock().unwrap().push(ctx.clone());
            Ok(faux_assistant_text("done"))
        }),
    ]);
    struct Expand(String);
    impl SessionHooks for Expand {
        fn tool_result(
            &self,
            _: &pi_server::Invocation<'_>,
            _: &AgentToolResult,
        ) -> Option<Vec<UserContentBlock>> {
            Some(AgentToolResult::text(&self.0).content)
        }
    }
    let ext = || {
        Extension::new("expand", "1").on_session({
            let t = oversized.clone();
            move |_| Expand(t.clone())
        })
    };
    let server = spawn_state(AppState::with_extensions(cfg.clone(), [ext()]).unwrap()).await;
    let id = create(&server).await["id"].as_str().unwrap().to_string();
    let path = format!("/sessions/{id}");
    submit(&server, &path, "test tool").await;
    let snap = get(&server, &format!("{path}/turns/1/steps/2")).await;
    assert_eq!(snap["context"]["prunedToolResults"], 1);
    assert!(snap["messages"]
        .to_string()
        .contains("tool result middle pruned"));
    assert!(!snap["messages"].to_string().contains(&oversized));
    assert!(
        get(&server, &format!("{path}/turns/1/steps/1")).await["calls"]["write"]
            .to_string()
            .contains(&oversized)
    );
    drop(server);
    tokio::task::yield_now().await;
    let server = spawn_state(AppState::with_extensions(cfg, [ext()]).unwrap()).await;
    let resp = post(
        &server,
        &format!("{path}/resume"),
        json!({"turn":1,"step":2,"attempt":1}),
    )
    .await;
    assert_eq!(resp.status(), 200);
    collect_sse_events(resp).await;
    let calls = visible.lock().unwrap().clone();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0], calls[1]);
    assert_eq!(count.load(Ordering::SeqCst), 1);
    faux.unregister();
}

#[tokio::test]
async fn damaged_projection_blocks_inspection_and_retry_without_advancing_the_cursor() {
    let dir = tempdir().unwrap();
    let faux = register_faux_provider(Default::default());
    let cfg = base_config(
        dir.path().into(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    faux.set_responses(vec![FauxResponseStep::from_sync(|_, _, _, _| {
        Err("offline".into())
    })]);
    let host =
        || AppState::with_extensions(cfg.clone(), [workspace_memory("pinned data")]).unwrap();
    let server = spawn_state(host()).await;
    let created = create(&server).await;
    let path = format!("/sessions/{}", created["id"].as_str().unwrap());
    let log = PathBuf::from(created["session_file"].as_str().unwrap()).with_extension("runs");
    submit(&server, &path, "task").await;
    drop(server);
    tokio::task::yield_now().await;
    let original = fs::read_to_string(&log).unwrap();
    assert!(original.contains("pinned data"));
    fs::write(&log, original.replace("pinned data", "wrong data")).unwrap();
    let server = spawn_state(host()).await;
    let resp = server
        .client
        .get(format!("{}{path}/turns/1/steps/1", server.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 409);
    let resp = post(
        &server,
        &format!("{path}/resume"),
        json!({"turn":1,"step":1,"attempt":1}),
    )
    .await;
    assert_eq!(resp.status(), 409);
    assert!(resp.text().await.unwrap().contains("checksum mismatch"));
    assert_eq!(
        get(&server, &format!("{path}/turns")).await[0]["attempt"],
        1
    );
    assert_eq!(faux.state().call_count, 1);
    faux.unregister();
}

#[tokio::test]
async fn older_request_without_frozen_input_remains_readable() {
    let dir = tempdir().unwrap();
    let faux = register_faux_provider(Default::default());
    let cfg = base_config(
        dir.path().into(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    faux.set_responses(vec![
        FauxResponseStep::from_sync(|_, _, _, _| Err("offline".into())),
        faux_assistant_text("ok").into(),
    ]);
    let server = spawn_test_server(cfg.clone()).await;
    let created = create(&server).await;
    let path = format!("/sessions/{}", created["id"].as_str().unwrap());
    let log = PathBuf::from(created["session_file"].as_str().unwrap()).with_extension("runs");
    submit(&server, &path, "legacy request").await;
    let step = get(&server, &format!("{path}/turns/1/steps/1")).await;
    drop(server);
    tokio::task::yield_now().await;
    let mut legacy = String::new();
    for line in fs::read_to_string(&log).unwrap().lines() {
        let mut value: Value = serde_json::from_str(line).unwrap();
        if value["event"] == "prepared" {
            value["event"] = json!("request");
            value.as_object_mut().unwrap().remove("input");
        }
        legacy.push_str(&format!("{value}\n"));
    }
    fs::write(&log, legacy).unwrap();
    let server = spawn_test_server(cfg).await;
    let old = get(&server, &format!("{path}/turns/1/steps/1")).await;
    assert_eq!(step["messages"], old["messages"]);
    assert!(old["context"].is_null());
    let resp = post(
        &server,
        &format!("{path}/resume"),
        json!({"turn":1,"step":1,"attempt":1}),
    )
    .await;
    assert_eq!(resp.status(), 200);
    assert!(collect_sse_events(resp)
        .await
        .iter()
        .any(|e| e.event == "run_end" && e.data["status"] == "completed"));
    faux.unregister();
}

#[tokio::test]
async fn workspace_file_is_explicit_relative_to_cwd_and_budgeted() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("NOTES.md");
    fs::write(&file, "remember the region").unwrap();
    let args = [
        "--memory-file",
        "NOTES.md",
        "--cwd",
        dir.path().to_str().unwrap(),
    ];
    let faux = register_faux_provider(Default::default());
    let mut cli = parse_cli_args_with_env(args, &HashMap::new())
        .unwrap()
        .unwrap();
    cli.config.default_model = faux.get_model();
    cli.config.default_model.context_window = 512;
    cli.config.compaction.enabled = false;
    let server = spawn_state(cli.into_state([]).unwrap()).await;
    faux.set_responses(vec![faux_assistant_text("ok").into()]);
    let created = create(&server).await;
    let path = format!("/sessions/{}", created["id"].as_str().unwrap());
    submit(&server, &path, "a full context").await;
    let step = get(&server, &format!("{path}/turns/1/steps/1")).await;
    assert_eq!(step["context"]["budget"]["noteLimit"], 0);
    assert_eq!(step["context"]["notes"][0]["source"], "workspace-memory");
    assert_eq!(step["context"]["notes"][0]["included"], false);
    assert!(!step["messages"].to_string().contains("remember the region"));
    fs::write(&file, "x".repeat(65_537)).unwrap();
    assert!(parse_cli_args_with_env(args, &HashMap::new())
        .unwrap()
        .unwrap()
        .into_state([])
        .is_err());
    faux.unregister();
}

#[test]
fn retained_usage_from_before_compaction_cannot_trigger_another_summary() {
    use pi_session::{create_compaction_summary_message, estimate_session_context_tokens};
    let mut old = faux_assistant_text("short retained message");
    old.timestamp = 200;
    old.usage.input = 58000;
    old.usage.total_tokens = 58000;
    let mut current = vec![
        create_compaction_summary_message("summary", 60000, 300),
        old.into(),
    ];
    assert!(estimate_session_context_tokens(&current) < 500);
    let mut new = faux_assistant_text("reply after summary");
    new.timestamp = 400;
    new.usage.input = 1200;
    new.usage.total_tokens = 1200;
    current.push(new.into());
    assert_eq!(estimate_session_context_tokens(&current), 1200);
}
