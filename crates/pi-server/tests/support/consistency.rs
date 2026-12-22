use super::budget::{run, start, wait_approval};
use super::delivery::submit;
use super::recovery::{batch, call, get, post};
use super::*;

fn runs(cfg: &ServerConfig) -> PathBuf {
    pi_session::SessionManager::list_sessions(&cfg.sessions_dir)
        .unwrap()
        .pop()
        .unwrap()
        .path
        .with_extension("runs")
}

#[tokio::test]
async fn abort_during_approval_keeps_inbox_and_prevents_dispatch_even_at_budget_limit() {
    for cap in [5, 1] {
        let dir = tempdir().unwrap();
        let faux = register_faux_provider(Default::default());
        let mut cfg = base_config(
            dir.path().into(),
            dir.path().join("sessions"),
            faux.get_model(),
        );
        cfg.confirm_tools = vec!["read".into()];
        faux.set_responses(vec![
            batch(vec![call("read", "r", json!({"path":"one"}))]),
            faux_assistant_text("resumed").into(),
        ]);
        let s = spawn_test_server(cfg.clone()).await;
        let path = start(&s).await;
        let mut stream = post(
            &s,
            &format!("{path}/prompt"),
            json!({"message":"start","budget":{"maxModelCalls":cap}}),
        )
        .await;
        wait_approval(&mut stream).await;
        submit(&s, &path, "steer", "key", "QUEUED")
            .await
            .error_for_status()
            .unwrap();
        post(&s, &format!("{path}/abort"), json!({"turn":1}))
            .await
            .error_for_status()
            .unwrap();
        collect_sse_events(stream).await;
        let state = get(&s, &path).await;
        let mut cursor = state["run"].clone();
        assert_eq!(cursor["endReason"], "aborted", "{cursor}");
        assert_eq!(
            cursor["usage"],
            json!({"steps":1,"modelCalls":1,"toolCalls":0})
        );
        assert_eq!(state["inbox"][0]["message"], "QUEUED");
        assert!(state["inbox"][0]["consumed"].is_null());
        assert_eq!(state["pending_approvals"], json!([]));
        drop(s);
        tokio::task::yield_now().await;
        let log = runs(&cfg);
        let data = fs::read_to_string(&log).unwrap();
        let last = data.rfind("\"event\":\"end\"").unwrap();
        fs::write(&log, &data[..data[..last].rfind('\n').unwrap() + 1]).unwrap();
        let s = spawn_test_server(cfg).await;
        assert_eq!(get(&s, &path).await["run"], cursor);
        if cap == 1 {
            cursor["extendBudget"] = json!({"maxModelCalls":2});
        }
        let done = run(&s, &path, "resume", cursor).await;
        assert_eq!(done["status"], "completed", "{done}");
        assert_eq!(done["usage"]["modelCalls"], 2);
        assert_eq!(
            get(&s, &format!("{path}/inbox")).await[0]["consumed"],
            json!({"turn":1,"step":2})
        );
        faux.unregister();
    }
}

#[tokio::test]
async fn memory_intervention_only_revises_the_pending_key_and_replays_once() {
    for (instruction, expected, value) in [
        ("忘记项目代号", "forgotten", None),
        ("请更正：项目代号=新值", "corrected", Some("新值")),
        ("取消本次保存", "cancelled", Some("旧值")),
        ("请不要保存项目代号", "cancelled", Some("旧值")),
        ("不要保存别的字段", "corrected", Some("草稿")),
        ("更正：其他字段=新值", "corrected", Some("草稿")),
        ("我叫小明", "corrected", Some("草稿")),
    ] {
        let dir = tempdir().unwrap();
        let faux = register_faux_provider(Default::default());
        let mut cfg = base_config(
            dir.path().into(),
            dir.path().join("sessions"),
            faux.get_model(),
        );
        cfg.confirm_tools = vec!["read".into()];
        faux.set_responses(vec![
            faux_assistant_text("ok").into(),
            batch(vec![call("read", "r", json!({"path":"one"}))]),
            batch(vec![call("ls", "l", json!({}))]),
            faux_assistant_text("ok").into(),
        ]);
        let s = spawn_state(AppState::with_memory(cfg.clone(), []).unwrap()).await;
        let path = start(&s).await;
        run(
            &s,
            &path,
            "prompt",
            json!({"message":"记住：项目代号=旧值"}),
        )
        .await;
        let mut resp = post(
            &s,
            &format!("{path}/prompt"),
            json!({"message":"记住：项目代号=草稿","budget":{"maxSteps":2}}),
        )
        .await;
        wait_approval(&mut resp).await;
        post(
            &s,
            &format!("{path}/interrupt"),
            json!({"turn":2,"message":instruction}),
        )
        .await
        .error_for_status()
        .unwrap();
        collect_sse_events(resp).await;
        let mut cursor = get(&s, &path).await["run"].clone();
        assert_eq!(cursor["status"], "paused");
        assert_eq!(get(&s, "/memories").await[0]["value"], "旧值");
        drop(s);
        tokio::task::yield_now().await;
        let s = spawn_state(AppState::with_memory(cfg, []).unwrap()).await;
        cursor["extendBudget"] = json!({"maxSteps":3});
        let done = run(&s, &path, "resume", cursor).await;
        assert_eq!(done["memory"], expected, "{instruction}");
        let entries = get(&s, "/memories").await;
        assert_eq!(
            entries.as_array().unwrap().len(),
            usize::from(value.is_some())
        );
        assert_eq!(entries[0]["value"].as_str(), value);
        assert_eq!(
            get(&s, &format!("{path}/inbox")).await[0]["consumed"],
            json!({"turn":2,"step":2})
        );
        faux.unregister();
    }
}

#[tokio::test]
async fn memory_retrieval_follows_delivered_user_input() {
    let dir = tempdir().unwrap();
    let faux = register_faux_provider(Default::default());
    let mut cfg = base_config(
        dir.path().into(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    cfg.confirm_tools = vec!["read".into()];
    faux.set_responses(vec![
        faux_assistant_text("ok").into(),
        batch(vec![call("read", "r", json!({"path":"one"}))]),
        faux_assistant_text("done").into(),
    ]);
    struct CheckOriginal;
    impl pi_server::SessionHooks for CheckOriginal {
        fn context(&self, step: &pi_server::StepContext<'_>) -> Option<pi_server::ContextNote> {
            (step.step == 2 && step.user_prompt == "start").then(|| pi_server::ContextNote {
                priority: 1,
                text: "original preserved".into(),
            })
        }
    }
    let ext = pi_server::Extension::new("original", "1").on_session(|_| CheckOriginal);
    let s = spawn_state(AppState::with_memory(cfg, [ext]).unwrap()).await;
    let seed = start(&s).await;
    run(
        &s,
        &seed,
        "prompt",
        json!({"message":"记住：项目代号=星河"}),
    )
    .await;
    let path = start(&s).await;
    let mut resp = post(&s, &format!("{path}/prompt"), json!({"message":"start"})).await;
    wait_approval(&mut resp).await;
    submit(&s, &path, "interrupt", "ask", "项目代号是什么？")
        .await
        .error_for_status()
        .unwrap();
    collect_sse_events(resp).await;
    let second = get(&s, &format!("{path}/turns/1/steps/2")).await;
    assert!(second["messages"].to_string().contains("星河"));
    assert!(second["messages"]
        .to_string()
        .contains("original preserved"));
    faux.unregister();
}

#[tokio::test]
async fn guard_recognizes_whole_batches_across_restart_without_counting_replays() {
    let dir = tempdir().unwrap();
    let faux = register_faux_provider(Default::default());
    let cfg = base_config(
        dir.path().into(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    for name in ["a", "b", "c"] {
        fs::write(dir.path().join(name), name).unwrap();
    }
    let mut replies: Vec<_> = (0..8)
        .map(|i| {
            batch(
                ["a", "b", "c"]
                    .iter()
                    .map(|name| call("read", &format!("{i}-{name}"), json!({"path":name})))
                    .collect(),
            )
        })
        .collect();
    replies.push(faux_assistant_text("stop").into());
    faux.set_responses(replies);
    let s = spawn_test_server(cfg.clone()).await;
    let path = start(&s).await;
    let mut first = run(
        &s,
        &path,
        "prompt",
        json!({"message":"repeat","budget":{"maxSteps":2}}),
    )
    .await;
    drop(s);
    tokio::task::yield_now().await;
    first["extendBudget"] = json!({"maxSteps":12});
    let s = spawn_test_server(cfg).await;
    let paused = run(&s, &path, "resume", first).await;
    assert_eq!(paused["endReason"], "loop_guard", "{paused}");
    assert_eq!(
        paused["loopGuard"],
        json!({"kind":"batch","period":3,"tool":"read","count":8})
    );
    assert_eq!(paused["usage"]["toolCalls"], 24);
    assert_eq!(
        run(&s, &path, "resume", paused).await["status"],
        "completed"
    );
    faux.unregister();
}

struct LargeOutput(AtomicUsize);
#[async_trait]
impl AgentTool for LargeOutput {
    fn name(&self) -> &str {
        "large"
    }
    fn label(&self) -> &str {
        "large"
    }
    fn description(&self) -> &str {
        "result with a changing middle"
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{}})
    }
    async fn execute(
        &self,
        _: String,
        _: Value,
        _: Option<AbortSignal>,
        _: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String> {
        let middle = if self.0.fetch_add(1, Ordering::SeqCst) < 2 {
            "A"
        } else {
            "B"
        };
        let edge = "x".repeat(30000);
        Ok(AgentToolResult::text(format!("{edge}{middle}{edge}")))
    }
}

#[tokio::test]
async fn guard_compares_previews_by_full_content_including_hidden_changes() {
    let dir = tempdir().unwrap();
    let faux = register_faux_provider(Default::default());
    let mut cfg = base_config(
        dir.path().into(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    cfg.extra_tools
        .push(Arc::new(LargeOutput(AtomicUsize::new(0))));
    let mut replies: Vec<_> = (0..10)
        .map(|i| batch(vec![call("large", &format!("r{i}"), json!({}))]))
        .collect();
    replies.push(faux_assistant_text("done").into());
    faux.set_responses(replies);
    let s = spawn_test_server(cfg.clone()).await;
    let path = start(&s).await;
    let mut first = run(
        &s,
        &path,
        "prompt",
        json!({"message":"loop","budget":{"maxSteps":2}}),
    )
    .await;
    let a = get(&s, &format!("{path}/turns/1/steps/1")).await;
    let b = get(&s, &format!("{path}/turns/1/steps/2")).await;
    let one = &a["calls"]["r0"]["result"];
    let two = &b["calls"]["r1"]["result"];
    assert_ne!(one["content"], two["content"]);
    drop(s);
    tokio::task::yield_now().await;
    let s = spawn_test_server(cfg).await;
    first["extendBudget"] = json!({"maxSteps":12});
    let paused = run(&s, &path, "resume", first).await;
    assert_eq!(paused["endReason"], "loop_guard", "{paused}");
    assert_eq!(paused["loopGuard"]["count"], 8);
    assert_eq!(paused["usage"]["toolCalls"], 10);
    assert!(one["details"]["spillSha256"].is_string());
    assert_eq!(one["details"]["spillSha256"], two["details"]["spillSha256"]);
    faux.unregister();
}

fn delegate() -> FauxResponseStep {
    batch(vec![call(
        "subagent",
        "outer",
        json!({"preset":"document","task":"verify"}),
    )])
}

#[tokio::test]
async fn child_dispatch_usage_survives_reopen_without_charging_parent_twice() {
    let dir = tempdir().unwrap();
    let faux = register_faux_provider(Default::default());
    let cfg = base_config(
        dir.path().into(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    faux.set_responses(vec![
        delegate(),
        faux_assistant_text("child").into(),
        faux_assistant_text("parent").into(),
    ]);
    let s = spawn_test_server(cfg.clone()).await;
    let path = start(&s).await;
    let mut first = run(
        &s,
        &path,
        "prompt",
        json!({"message":"test","budget":{"maxSteps":1}}),
    )
    .await;
    assert_eq!(first["childUsage"]["modelCalls"], 1);
    assert_eq!(
        first["usage"],
        json!({"steps":1,"modelCalls":1,"toolCalls":1})
    );
    drop(s);
    tokio::task::yield_now().await;
    let s = spawn_test_server(cfg).await;
    assert_eq!(get(&s, &path).await["run"], first);
    let snap = get(&s, &format!("{path}/turns/1/steps/1")).await;
    assert_eq!(snap["calls"]["outer"]["childModelCalls"], 1);
    first["extendBudget"] = json!({"maxSteps":2});
    let done = run(&s, &path, "resume", first).await;
    assert_eq!(done["childUsage"]["modelCalls"], 1);
    assert_eq!(done["usage"]["modelCalls"], 2);
    assert_eq!(faux.state().call_count, 3);
    faux.unregister();
}

#[tokio::test]
async fn child_last_request_is_for_handoff_and_cannot_dispatch_more_work() {
    let dir = tempdir().unwrap();
    let faux = register_faux_provider(Default::default());
    let mut cfg = base_config(
        dir.path().into(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    let (tool, _, count) = RecordingTool::new("record");
    cfg.extra_tools.push(Arc::new(tool));
    let last = Arc::new(Mutex::new(String::new()));
    let seen = last.clone();
    faux.set_responses(vec![
        delegate(),
        batch(vec![call("record", "a", json!({"target":"first"}))]),
        FauxResponseStep::from_sync(move |ctx, _, _, _| {
            *seen.lock().unwrap() = serde_json::to_string(&ctx.messages).unwrap();
            Ok(faux_assistant_message(
                vec![call("record", "b", json!({"target":"late"}))],
                FauxAssistantMessageOptions {
                    stop_reason: Some(StopReason::ToolUse),
                    ..Default::default()
                },
            ))
        }),
        faux_assistant_text("parent").into(),
    ]);
    let s = spawn_test_server(cfg).await;
    let path = start(&s).await;
    let done = run(
        &s,
        &path,
        "prompt",
        json!({"message":"test","budget":{"maxChildModelCalls":2}}),
    )
    .await;
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(done["childUsage"]["modelCalls"], 2);
    assert_eq!(done["usage"]["modelCalls"], 2);
    assert!(last.lock().unwrap().contains("final child request"));
    assert_eq!(count.load(Ordering::SeqCst), 1);
    assert_eq!(faux.state().call_count, 4);
    let snap = get(&s, &format!("{path}/turns/1/steps/1")).await;
    assert_eq!(
        snap["calls"]["outer"]["result"]["details"]["code"],
        "CHILD_BUDGET"
    );
    faux.unregister();
}

#[tokio::test]
async fn child_deadline_withdraws_nested_approval_before_parent_pauses() {
    let dir = tempdir().unwrap();
    let faux = register_faux_provider(Default::default());
    let mut cfg = base_config(
        dir.path().into(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    cfg.confirm_tools.push("read".into());
    faux.set_responses(vec![
        delegate(),
        batch(vec![call("read", "r", json!({"path":"one"}))]),
        faux_assistant_text("unused").into(),
    ]);
    let s = spawn_test_server(cfg).await;
    let path = start(&s).await;
    let mut resp = post(
        &s,
        &format!("{path}/prompt"),
        json!({"message":"test","budget":{"deadlineMs":pi_ai::now_millis()+1100}}),
    )
    .await;
    wait_approval(&mut resp).await;
    tokio::time::timeout(Duration::from_secs(3), collect_sse_events(resp))
        .await
        .expect("child approval outlived deadline");
    let state = get(&s, &path).await;
    assert_eq!(state["pending_approvals"], json!([]));
    assert_eq!(
        state["run"]["pause"]["reason"], "deadline",
        "{}",
        state["run"]
    );
    assert_eq!(faux.state().call_count, 2);
    faux.unregister();
}

struct CooperativeTool {
    safe: bool,
    cancelled: Arc<Notify>,
    release: Arc<Notify>,
}
#[async_trait]
impl AgentTool for CooperativeTool {
    fn name(&self) -> &str {
        "cooperative"
    }
    fn label(&self) -> &str {
        "cooperative"
    }
    fn description(&self) -> &str {
        "wait for signal and drain"
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{}})
    }
    fn replay(&self) -> Option<pi_agent::ToolReplayPolicy> {
        self.safe.then_some(pi_agent::ToolReplayPolicy::Safe)
    }
    async fn execute(
        &self,
        _: String,
        _: Value,
        signal: Option<AbortSignal>,
        _: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String> {
        signal.unwrap().cancelled().await;
        self.cancelled.notify_one();
        self.release.notified().await;
        Err("unknown commit".into())
    }
}

#[tokio::test]
async fn timeout_waits_for_quiescence_and_preserves_unknown_effects() {
    for safe in [true, false] {
        let dir = tempdir().unwrap();
        let faux = register_faux_provider(Default::default());
        let mut cfg = base_config(
            dir.path().into(),
            dir.path().join("sessions"),
            faux.get_model(),
        );
        let cancelled = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        cfg.extra_tools.push(Arc::new(CooperativeTool {
            safe,
            cancelled: cancelled.clone(),
            release: release.clone(),
        }));
        faux.set_responses(vec![
            batch(vec![call("cooperative", "c", json!({}))]),
            faux_assistant_text("parent").into(),
        ]);
        let s = spawn_test_server(cfg).await;
        let path = start(&s).await;
        let resp = post(
            &s,
            &format!("{path}/prompt"),
            json!({"message":"test","budget":{"toolTimeoutMs":50}}),
        )
        .await;
        assert_eq!(resp.status(), 200);
        tokio::time::timeout(Duration::from_secs(2), cancelled.notified())
            .await
            .unwrap();
        let state = get(&s, &path).await;
        assert_eq!(state["run"]["status"], "running");
        assert_eq!(faux.state().call_count, 1);
        release.notify_one();
        collect_sse_events(resp).await;
        let done = get(&s, &path).await;
        assert_eq!(
            done["run"]["endReason"],
            if safe { "stop" } else { "needs_review" }
        );
        let step = get(&s, &format!("{path}/turns/1/steps/1")).await;
        assert_eq!(
            step["calls"]["c"]["result"]["details"]["code"],
            "TOOL_TIMEOUT"
        );
        if !safe {
            assert_eq!(done["run"]["needsReview"], json!(["c"]));
        }
        faux.unregister();
    }
}

#[tokio::test]
async fn child_effect_ids_are_distinct_across_requests_and_dispatch_survives_a_crash() {
    let dir = tempdir().unwrap();
    let faux = register_faux_provider(Default::default());
    let mut cfg = base_config(
        dir.path().into(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    let (tool, _, count) = RecordingTool::new("record");
    cfg.extra_tools.push(Arc::new(tool));
    faux.set_responses(vec![
        delegate(),
        batch(vec![call("record", "same", json!({"target":"first"}))]),
        batch(vec![call("record", "same", json!({"target":"second"}))]),
        faux_assistant_text("child").into(),
        faux_assistant_text("parent").into(),
        faux_assistant_text("resumed").into(),
    ]);
    let s = spawn_test_server(cfg.clone()).await;
    let path = start(&s).await;
    let done = run(
        &s,
        &path,
        "prompt",
        json!({"message":"test","budget":{"maxChildModelCalls":3}}),
    )
    .await;
    assert_eq!(done["childUsage"]["modelCalls"], 3);
    let snapshot = get(&s, &format!("{path}/turns/1/steps/1")).await;
    let nested = &snapshot["calls"]["outer"]["nested"];
    assert_eq!(nested[0]["key"], nested[1]["key"]);
    assert_eq!(nested[2]["key"], nested[3]["key"]);
    assert_ne!(nested[0]["key"], nested[2]["key"]);
    drop(s);
    tokio::task::yield_now().await;
    let log = runs(&cfg);
    let data = fs::read_to_string(&log).unwrap();
    let cut = data.rfind("\"event\":\"child_dispatch\"").unwrap();
    fs::write(&log, &data[..cut + data[cut..].find('\n').unwrap() + 1]).unwrap();
    let s = spawn_test_server(cfg).await;
    let mut cursor = get(&s, &path).await["run"].clone();
    assert_eq!(cursor["childUsage"]["modelCalls"], 3);
    assert_eq!(cursor["needsReview"], json!(["outer"]));
    assert_eq!(
        post(&s, &format!("{path}/resume"), cursor.clone())
            .await
            .status(),
        409
    );
    cursor["resolutions"] =
        json!([{"toolCallId":"outer","outcome":"completed","result":"verified"}]);
    let done = run(&s, &path, "resume", cursor).await;
    assert_eq!(done["childUsage"]["modelCalls"], 3);
    assert_eq!(done["usage"]["toolCalls"], 1);
    assert_eq!(count.load(Ordering::SeqCst), 2);
    faux.unregister();
}

#[tokio::test]
async fn abort_rejects_a_stale_target() {
    let dir = tempdir().unwrap();
    let faux = register_faux_provider(Default::default());
    let cfg = base_config(
        dir.path().into(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    let s = spawn_test_server(cfg).await;
    let path = start(&s).await;
    assert_eq!(
        post(&s, &format!("{path}/abort"), json!({"turn":9}))
            .await
            .status(),
        409
    );
    faux.unregister();
}
