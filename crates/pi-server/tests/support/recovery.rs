use super::*;
use std::io::Write;

pub(super) fn call(name: &str, id: &str, params: Value) -> ContentBlock {
    faux_tool_call(name, params.as_object().unwrap().clone(), Some(id.into()))
}
pub(super) fn batch(blocks: Vec<ContentBlock>) -> FauxResponseStep {
    faux_assistant_message(
        blocks,
        FauxAssistantMessageOptions {
            stop_reason: Some(StopReason::ToolUse),
            ..Default::default()
        },
    )
    .into()
}
pub(super) async fn create(server: &TestServer) -> Value {
    server
        .client
        .post(format!("{}/sessions", server.base_url))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap()
}
pub(super) async fn get(server: &TestServer, path: &str) -> Value {
    let response = server
        .client
        .get(format!("{}{}", server.base_url, path))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let data = response.json().await.unwrap();
    assert!(status.is_success(), "{status}: {data:?}");
    data
}
pub(super) async fn post(server: &TestServer, path: &str, body: Value) -> reqwest::Response {
    server
        .client
        .post(format!("{}{}", server.base_url, path))
        .json(&body)
        .timeout(Duration::from_secs(8))
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn approval_holds_back_following_read_until_write_is_settled() {
    let dir = tempdir().unwrap();
    let faux = register_faux_provider(Default::default());
    let mut cfg = base_config(
        dir.path().into(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    cfg.tools_mode = ToolsMode::All;
    cfg.confirm_tools = vec!["write".into()];
    let server = spawn_test_server(cfg).await;
    for (decision, expected) in [("approve", "NEW"), ("reject", "OLD")] {
        fs::write(dir.path().join("one.txt"), "OLD").unwrap();
        faux.set_responses(vec![
            batch(vec![
                call("write", "z", json!({"path":"one.txt","content":"NEW"})),
                call("read", "a", json!({"path":"one.txt"})),
            ]),
            faux_assistant_text("done").into(),
        ]);
        let path = format!(
            "/sessions/{}",
            create(&server).await["id"].as_str().unwrap()
        );
        let mut response = post(
            &server,
            &format!("{path}/prompt"),
            json!({"message":"write then read"}),
        )
        .await;
        let mut decoder = SseDecoder::new();
        let mut order = vec![];
        while let Some(chunk) = response.chunk().await.unwrap() {
            for event in decoder.push(&chunk) {
                let data: Value = serde_json::from_str(&event.data).unwrap();
                match event.event.as_deref() {
                    Some("approval_required") => {
                        let st = get(&server, &format!("{path}/turns/1/steps/1")).await;
                        assert_eq!(st["calls"]["a"]["started"], false);
                        assert!(st["calls"]["a"]["result"].is_null());
                        assert_eq!(
                            post(
                                &server,
                                &format!("{path}/confirm"),
                                json!({"tool_call_id":"z","approval_id":data["approval_id"],"decision":decision})
                            )
                            .await
                            .status(),
                            200
                        );
                    }
                    Some("tool_execution_start") => {
                        order.push(format!("start {}", data["toolCallId"].as_str().unwrap()))
                    }
                    Some("tool_execution_end") => {
                        order.push(format!("end {}", data["toolCallId"].as_str().unwrap()))
                    }
                    _ => {}
                }
            }
        }
        assert_eq!(order, ["start z", "end z", "start a", "end a"]);
        let trace = get(&server, &format!("{path}/turns")).await;
        assert_eq!(trace[0]["steps"][0]["calls"][0]["id"], "z");
        let st = get(&server, &format!("{path}/turns/1/steps/2")).await;
        let results: Vec<_> = st["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "toolResult")
            .collect();
        assert_eq!(results[0]["toolCallId"], "z");
        assert_eq!(results[1]["content"][0]["text"], expected);
    }
    faux.unregister();
}

fn truncated(blocks: Vec<ContentBlock>) -> FauxResponseStep {
    faux_assistant_message(
        blocks,
        FauxAssistantMessageOptions {
            stop_reason: Some(StopReason::Length),
            ..Default::default()
        },
    )
    .into()
}

#[tokio::test]
async fn output_limit_defers_memory_and_continues_once_after_restart() {
    let dir = tempdir().unwrap();
    let faux = register_faux_provider(Default::default());
    let cfg = base_config(
        dir.path().into(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    let server = spawn_state(AppState::with_memory(cfg.clone(), []).unwrap()).await;
    let path = format!(
        "/sessions/{}",
        create(&server).await["id"].as_str().unwrap()
    );
    faux.set_responses(vec![
        truncated(vec![ContentBlock::text("partial answer")]),
        faux_assistant_text("the rest").into(),
    ]);
    let events = collect_sse_events(
        post(
            &server,
            &format!("{path}/prompt"),
            json!({"message":"I prefer brief replies"}),
        )
        .await,
    )
    .await;
    let end = &events.iter().find(|e| e.event == "run_end").unwrap().data;
    assert_eq!(end["status"], "incomplete");
    assert_eq!(end["endReason"], "output_limit");
    assert_eq!(end["stepStatus"], "truncated");
    assert_eq!(end["stopReason"], "length");
    assert!(end["memory"].is_null());
    assert_eq!(get(&server, "/memories").await, json!([]));
    drop(server);
    tokio::task::yield_now().await;
    let server = spawn_state(AppState::with_memory(cfg, []).unwrap()).await;
    assert_eq!(get(&server, &path).await["run"]["status"], "incomplete");
    let mut cursor = json!({"turn":1,"step":1,"attempt":1});
    assert_eq!(
        post(
            &server,
            &format!("{path}/prompt"),
            json!({"message":"overwrite"})
        )
        .await
        .status(),
        409
    );
    assert_eq!(
        post(&server, &format!("{path}/resume"), cursor.clone())
            .await
            .status(),
        409
    );
    cursor["action"] = json!("continue");
    let events =
        collect_sse_events(post(&server, &format!("{path}/resume"), cursor.clone()).await).await;
    assert!(
        events.iter().any(|e| e.event == "run_end"
            && e.data["status"] == "completed"
            && e.data["step"] == 2
            && e.data["memory"] == "stored"),
        "{events:?}"
    );
    let st = get(&server, &format!("{path}/turns/1/steps/2")).await;
    let input = st["messages"].to_string();
    assert_eq!(input.matches("partial answer").count(), 1);
    assert_eq!(input.matches("Continue from the output limit").count(), 1);
    assert_eq!(
        post(&server, &format!("{path}/resume"), cursor)
            .await
            .status(),
        409
    );
    assert_eq!(get(&server, "/memories").await.as_array().unwrap().len(), 1);
    assert_eq!(faux.state().call_count, 2);
    faux.unregister();
}

#[tokio::test]
async fn interrupted_after_output_limit_choice_keeps_decision_and_skipped_receipts() {
    for action in ["continue", "regenerate"] {
        let dir = tempdir().unwrap();
        let faux = register_faux_provider(Default::default());
        let mut cfg = base_config(
            dir.path().into(),
            dir.path().join("sessions"),
            faux.get_model(),
        );
        let (tool, _, count) = RecordingTool::new("record");
        cfg.extra_tools.push(Arc::new(tool));
        let server = spawn_test_server(cfg.clone()).await;
        let path = format!(
            "/sessions/{}",
            create(&server).await["id"].as_str().unwrap()
        );
        faux.set_responses(vec![
            truncated(vec![call("record", "unsafe", json!({"target":"partial"}))]),
            faux_assistant_text("first").into(),
            faux_assistant_text("recovered").into(),
        ]);
        collect_sse_events(post(&server, &format!("{path}/prompt"), json!({"message":"go"})).await)
            .await;
        let decision = json!({"turn":1,"step":1,"attempt":1,"action":action});
        let events =
            collect_sse_events(post(&server, &format!("{path}/resume"), decision.clone()).await)
                .await;
        assert!(!events.iter().any(|e| e.event == "tool_execution_start"));
        let final_step = if action == "continue" { 2 } else { 1 };
        let snapshot = format!("{path}/turns/1/steps/{final_step}");
        let original = get(&server, &snapshot).await;
        drop(server);
        tokio::task::yield_now().await;

        // Reopen the exact durable prefix at the crash boundary, even with
        // extra session tree entries left behind by the abandoned branch.
        let log = pi_session::SessionManager::list_sessions(&cfg.sessions_dir)
            .unwrap()
            .pop()
            .unwrap()
            .path
            .with_extension("runs");
        let data = fs::read_to_string(&log).unwrap();
        let mut prefix = String::new();
        for line in data.split_inclusive('\n') {
            prefix.push_str(line);
            if serde_json::from_str::<Value>(line).unwrap()["event"] == action {
                break;
            }
        }
        assert!(prefix.len() < data.len());
        fs::write(log, prefix).unwrap();
        let server = spawn_test_server(cfg).await;
        let cursor = get(&server, &path).await["run"].clone();
        assert_eq!(cursor["status"], "interrupted");
        assert_eq!(cursor["attempt"], 2);
        assert_eq!(
            post(&server, &format!("{path}/resume"), decision)
                .await
                .status(),
            409
        );
        let events =
            collect_sse_events(post(&server, &format!("{path}/resume"), cursor).await).await;
        assert!(!events.iter().any(|e| e.event == "tool_execution_start"));
        let replayed = get(&server, &snapshot).await;
        assert_eq!(original["messages"], replayed["messages"]);
        assert_eq!(replayed["answer"]["content"][0]["text"], "recovered");
        assert_eq!(count.load(Ordering::SeqCst), 0);
        faux.unregister();
    }
}

#[tokio::test]
async fn regenerate_reuses_frozen_input_skipping_incomplete_args_and_previous_effects() {
    let dir = tempdir().unwrap();
    let faux = register_faux_provider(Default::default());
    let mut cfg = base_config(
        dir.path().into(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    let (tool, _, count) = RecordingTool::new("record");
    cfg.extra_tools.push(Arc::new(tool));
    let server = spawn_test_server(cfg.clone()).await;
    let path = format!(
        "/sessions/{}",
        create(&server).await["id"].as_str().unwrap()
    );
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (first, second) = (seen.clone(), seen.clone());
    faux.set_responses(vec![
        batch(vec![call("record", "done", json!({"target":"first"}))]),
        FauxResponseStep::from_sync(move |ctx, _, _, _| {
            first.lock().unwrap().push(ctx.clone());
            Ok(faux_assistant_message(
                vec![call("record", "unsafe", json!({"target":"half"}))],
                FauxAssistantMessageOptions {
                    stop_reason: Some(StopReason::Length),
                    ..Default::default()
                },
            ))
        }),
        FauxResponseStep::from_sync(move |ctx, _, _, _| {
            second.lock().unwrap().push(ctx.clone());
            Ok(faux_assistant_text("clean answer"))
        }),
    ]);
    collect_sse_events(
        post(
            &server,
            &format!("{path}/prompt"),
            json!({"message":"record"}),
        )
        .await,
    )
    .await;
    assert_eq!(faux.state().call_count, 2);
    let step = get(&server, &format!("{path}/turns/1/steps/2")).await;
    assert_eq!(step["status"], "truncated");
    assert_eq!(step["calls"]["unsafe"]["started"], false);
    assert_eq!(step["calls"]["unsafe"]["result"]["isError"], true);
    assert_eq!(
        step["calls"]["unsafe"]["result"]["details"]["skipped"],
        "output_limit"
    );
    let trace = get(&server, &format!("{path}/turns")).await;
    assert_eq!(trace[0]["steps"][1]["calls"][0]["state"], "skipped");
    drop(server);
    tokio::task::yield_now().await;
    let server = spawn_test_server(cfg).await;
    let cursor = json!({"turn":1,"step":2,"attempt":1,"action":"regenerate"});
    collect_sse_events(post(&server, &format!("{path}/resume"), cursor).await).await;
    let step = get(&server, &format!("{path}/turns/1/steps/2")).await;
    assert_eq!(step["status"], "completed");
    assert_eq!(step["attempt"], 2);
    assert_eq!(step["calls"], json!({}));
    assert_eq!(
        step["truncatedAttempts"][0]["calls"]["unsafe"]["started"],
        false
    );
    assert_eq!(step["answer"]["content"][0]["text"], "clean answer");
    assert_eq!(count.load(Ordering::SeqCst), 1);
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0], seen[1]);
    faux.unregister();
}

#[tokio::test]
async fn reopen_preserves_settings_and_never_serializes_credentials() {
    let dir = tempdir().unwrap();
    let mut cfg = ServerConfig {
        cwd: dir.path().to_owned(),
        sessions_dir: dir.path().join("sessions"),
        api_key: Some("dummy-private-key".into()),
        ..Default::default()
    };
    cfg.default_model.headers = Some(
        [(
            "Authorization".to_owned(),
            "dummy-private-header".to_owned(),
        )]
        .into_iter()
        .collect(),
    );
    let state = AppState::new(cfg.clone());
    let run = state
        .create_session(pi_server::CreateSessionRequest {
            name: Some("sample".into()),
            system_prompt: Some("frozen-prompt".into()),
            confirm_tools: Some(vec!["write".into()]),
            thinking_level: Some(ThinkingLevel::Off),
            context_window: Some(90000),
            max_tokens: Some(2048),
            ..Default::default()
        })
        .await
        .unwrap();
    let id = run.session.session_id();
    let path = run.session.session_file().unwrap().with_extension("runs");
    drop(run);
    drop(state);
    let log = fs::read_to_string(&path).unwrap();
    assert!(!log.contains("dummy-private"));
    cfg.confirm_tools = vec!["edit".into()];
    let state = AppState::new(cfg);
    let run = state.get_or_open_session(&id).await.unwrap();
    assert_eq!(run.confirm_tools, ["edit", "write"]);
    assert_eq!(run.session.state().thinking_level, ThinkingLevel::Off);
    assert_eq!(run.session.state().model.context_window, 90000);
    assert_eq!(run.session.state().model.max_tokens, 2048);
    assert!(run
        .session
        .effective_system_prompt()
        .contains("frozen-prompt"));
}

#[tokio::test]
async fn model_retry_uses_exact_request_and_never_reissues_a_completed_call() {
    let dir = tempdir().unwrap();
    let faux = register_faux_provider(Default::default());
    let mut cfg = base_config(
        dir.path().to_path_buf(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    let (tool, _, count) = RecordingTool::new("record");
    cfg.extra_tools.push(Arc::new(tool));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let first = seen.clone();
    let second = seen.clone();
    faux.set_responses(vec![
        batch(vec![call("record", "effect", json!({"target":"a"}))]),
        FauxResponseStep::from_sync(move |ctx, _, _, _| {
            first.lock().unwrap().push(ctx.clone());
            Err("network interrupted".into())
        }),
        FauxResponseStep::from_sync(move |ctx, _, _, _| {
            second.lock().unwrap().push(ctx.clone());
            Ok(faux_assistant_text("continued"))
        }),
    ]);
    let server = spawn_test_server(cfg.clone()).await;
    let created = create(&server).await;
    let path = format!("/sessions/{}", created["id"].as_str().unwrap());
    let events = collect_sse_events(
        post(
            &server,
            &format!("{path}/prompt"),
            json!({"message":"record once"}),
        )
        .await,
    )
    .await;
    let steps: Vec<_> = events
        .iter()
        .filter(|e| e.event == "step_start")
        .map(|e| e.data["step"].clone())
        .collect();
    assert_eq!(steps, vec![json!(1), json!(2)]);
    assert_eq!(events.iter().filter(|e| e.event == "run_start").count(), 1);
    assert_eq!(
        get(&server, &format!("{path}/turns")).await[0]["status"],
        "failed"
    );
    drop(server);
    tokio::task::yield_now().await;
    let server = spawn_test_server(cfg).await;
    let cursor = json!({"turn":1,"step":2,"attempt":1});
    let resp = post(&server, &format!("{path}/resume"), cursor.clone()).await;
    assert_eq!(resp.status(), 200);
    let events = collect_sse_events(resp).await;
    assert!(
        events
            .iter()
            .any(|e| e.event == "run_end" && e.data["status"] == "completed"),
        "{events:?}"
    );
    assert_eq!(count.load(Ordering::SeqCst), 1);
    let snapshots = seen.lock().unwrap().clone();
    assert_eq!(snapshots.len(), 2);
    assert_eq!(snapshots[0], snapshots[1]);
    let step = get(&server, &format!("{path}/turns/1/steps/2")).await;
    assert_eq!(step["messages"], json!(snapshots[0].messages));
    assert_eq!(step["attempt"], 2);
    assert_eq!(step["failedAttempts"].as_array().unwrap().len(), 1);
    assert_eq!(
        post(&server, &format!("{path}/resume"), cursor)
            .await
            .status(),
        409
    );
    faux.unregister();
}

// The child process exits between the side effect and returning its receipt.
// The caller sees no Rust destructors, cleanup handlers or end events.
struct CrashTool(PathBuf);
#[async_trait]
impl AgentTool for CrashTool {
    fn name(&self) -> &str {
        "commit"
    }
    fn label(&self) -> &str {
        "commit"
    }
    fn execution_mode(&self) -> Option<pi_agent::ToolExecutionMode> {
        Some(pi_agent::ToolExecutionMode::Sequential)
    }
    fn description(&self) -> &str {
        "record an effect"
    }
    fn parameters(&self) -> Value {
        json!({"type":"object"})
    }
    async fn execute(
        &self,
        id: String,
        _: Value,
        _: Option<AbortSignal>,
        _: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String> {
        let mut f = fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(self.0.join("effects"))
            .unwrap();
        writeln!(f, "{id}").unwrap();
        f.sync_all().unwrap();
        if id == "b" && std::env::var_os("XGBOT_CRASH_FIXTURE").is_some() {
            std::process::exit(77)
        }
        Ok(AgentToolResult::text(format!("receipt-{id}")))
    }
}

#[tokio::test]
async fn crash_between_commit_and_receipt() {
    let parent = tempdir().unwrap();
    let child = std::env::var_os("XGBOT_CRASH_FIXTURE").map(PathBuf::from);
    let dir = child.as_deref().unwrap_or(parent.path());
    let faux = register_faux_provider(RegisterFauxProviderOptions {
        api: Some("checkpoint-fixture".into()),
        ..Default::default()
    });
    let mut cfg = base_config(dir.to_owned(), dir.join("sessions"), faux.get_model());
    cfg.extra_tools.push(Arc::new(CrashTool(dir.to_owned())));
    if child.is_some() {
        faux.set_responses(vec![batch(vec![
            call("commit", "a", json!({})),
            call("commit", "b", json!({})),
            call("commit", "c", json!({})),
        ])]);
        let server = spawn_test_server(cfg).await;
        let id = create(&server).await["id"].as_str().unwrap().to_string();
        let _ = collect_sse_events(
            post(
                &server,
                &format!("/sessions/{id}/prompt"),
                json!({"message":"three effects","budget":{"maxSteps":2,"maxModelCalls":2,"maxToolCalls":3}}),
            )
            .await,
        )
        .await;
        panic!("expected abrupt termination");
    }
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "recovery::crash_between_commit_and_receipt"])
        .env("XGBOT_CRASH_FIXTURE", dir)
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(77));
    let summary = pi_session::SessionManager::list_sessions(&cfg.sessions_dir)
        .unwrap()
        .pop()
        .unwrap();
    let path = format!("/sessions/{}", summary.id);
    let log = summary.path.with_extension("runs");
    fs::OpenOptions::new()
        .append(true)
        .open(&log)
        .unwrap()
        .write_all(b"{\"seq\":")
        .unwrap();
    let server = spawn_test_server(cfg).await;
    let status = get(&server, &format!("{path}/turns")).await;
    assert_eq!(status[0]["needsReview"], json!(["b"]));
    assert_eq!(
        status[0]["usage"],
        json!({"steps":1,"modelCalls":1,"toolCalls":2})
    );
    assert_eq!(status[0]["status"], "interrupted");
    let mut req = json!({"turn":1,"step":1,"attempt":1});
    assert_eq!(
        post(&server, &format!("{path}/resume"), req.clone())
            .await
            .status(),
        409
    );
    assert_eq!(
        post(
            &server,
            &format!("{path}/prompt"),
            json!({"message":"retry"})
        )
        .await
        .status(),
        409
    );
    assert_eq!(
        fs::read_to_string(dir.join("effects"))
            .unwrap()
            .lines()
            .collect::<Vec<_>>(),
        ["a", "b"]
    );
    req["resolutions"] = json!([{"toolCallId":"b","outcome":"completed","result":"receipt-b"}]);
    let seen = Arc::new(Mutex::new(vec![]));
    let capture = seen.clone();
    faux.set_responses(vec![FauxResponseStep::from_sync(move |ctx, _, _, _| {
        for m in &ctx.messages {
            if let Message::ToolResult(t) = m {
                capture
                    .lock()
                    .unwrap()
                    .push((t.tool_call_id.clone(), t.content.clone()))
            }
        }
        Ok(faux_assistant_text("ok"))
    })]);
    let resp = post(&server, &format!("{path}/resume"), req).await;
    assert_eq!(resp.status(), 200);
    let events = collect_sse_events(resp).await;
    assert!(
        events
            .iter()
            .any(|e| e.event == "run_end" && e.data["status"] == "completed"),
        "{events:?}"
    );
    assert_eq!(faux.state().call_count, 1);
    let done = get(&server, &path).await;
    assert_eq!(
        done["run"]["usage"],
        json!({"steps":2,"modelCalls":2,"toolCalls":3})
    );
    assert_eq!(done["run"]["budget"]["maxToolCalls"], 3);
    assert_eq!(
        seen.lock().unwrap().clone(),
        ["a", "b", "c"].map(|id| (
            id.to_owned(),
            vec![UserContentBlock::text(format!("receipt-{id}"))]
        ))
    );
    assert_eq!(
        fs::read_to_string(dir.join("effects"))
            .unwrap()
            .lines()
            .collect::<Vec<_>>(),
        ["a", "b", "c"]
    );
    faux.unregister();
}

struct Ambiguous(Arc<AtomicUsize>, Arc<Mutex<Vec<String>>>, bool);
#[async_trait]
impl AgentTool for Ambiguous {
    fn execution_mode(&self) -> Option<pi_agent::ToolExecutionMode> {
        self.2.then_some(pi_agent::ToolExecutionMode::Parallel)
    }
    fn name(&self) -> &str {
        "unreliable"
    }
    fn label(&self) -> &str {
        "unreliable"
    }
    fn description(&self) -> &str {
        "external mock"
    }
    fn parameters(&self) -> Value {
        json!({"type":"object"})
    }
    async fn execute_effect(
        &self,
        key: &str,
        id: String,
        params: Value,
        signal: Option<AbortSignal>,
        on_update: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String> {
        self.1.lock().unwrap().push(key.into());
        self.execute(id, params, signal, on_update).await
    }
    async fn execute(
        &self,
        _: String,
        _: Value,
        _: Option<AbortSignal>,
        _: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String> {
        if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
            Err("connection dropped".into())
        } else {
            Ok(AgentToolResult::text("confirmed"))
        }
    }
}

#[tokio::test]
async fn uncertain_exclusive_call_holds_later_calls_until_explicit_retry() {
    let dir = tempdir().unwrap();
    let faux = register_faux_provider(Default::default());
    let mut cfg = base_config(
        dir.path().to_owned(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    let (ok, _, count) = RecordingTool::new("record");
    let tries = Arc::new(AtomicUsize::new(0));
    let keys = Arc::new(Mutex::new(vec![]));
    cfg.extra_tools = vec![
        Arc::new(ok),
        Arc::new(Ambiguous(tries.clone(), keys.clone(), false)),
    ];
    faux.set_responses(vec![
        batch(vec![
            call("unreliable", "lost", json!({})),
            call("record", "ok", json!({"target":"once"})),
        ]),
        faux_assistant_text("finally done").into(),
    ]);
    let server = spawn_test_server(cfg).await;
    let path = format!(
        "/sessions/{}",
        create(&server).await["id"].as_str().unwrap()
    );
    let ev = collect_sse_events(
        post(
            &server,
            &format!("{path}/prompt"),
            json!({"message":"parallel"}),
        )
        .await,
    )
    .await;
    assert!(ev
        .iter()
        .any(|e| e.event == "run_end" && e.data["needsReview"] == json!(["lost"])));
    assert_eq!(faux.state().call_count, 1);
    assert_eq!(
        count.load(Ordering::SeqCst),
        0,
        "must stop at the uncertain effect"
    );
    assert_eq!(
        get(&server, &path).await["run"]["endReason"],
        "needs_review"
    );
    let mut req = json!({"turn":1,"step":1,"attempt":1,"resolutions":[{"toolCallId":"ok","outcome":"not_executed"}]});
    assert_eq!(
        post(&server, &format!("{path}/resume"), req.clone())
            .await
            .status(),
        400
    );
    req["resolutions"][0]["toolCallId"] = json!("lost");
    let ev = collect_sse_events(post(&server, &format!("{path}/resume"), req).await).await;
    assert!(ev
        .iter()
        .any(|e| e.event == "run_end" && e.data["status"] == "completed"));
    assert_eq!(count.load(Ordering::SeqCst), 1);
    assert_eq!(tries.load(Ordering::SeqCst), 2);
    let keys = keys.lock().unwrap().clone();
    assert_eq!(keys.len(), 2);
    assert_eq!(keys[0], keys[1]);
    assert!(keys[0].ends_with("/1/1/lost"));
    assert_eq!(faux.state().call_count, 2);
    let step = get(&server, &format!("{path}/turns/1/steps/2")).await;
    let inputs = step["messages"].as_array().unwrap();
    assert_eq!(
        inputs.iter().filter(|m| m["role"] == "assistant").count(),
        1
    );
    assert_eq!(
        inputs
            .iter()
            .filter_map(|m| m["toolCallId"].as_str())
            .collect::<Vec<_>>(),
        ["lost", "ok"]
    );
    faux.unregister();
}

#[tokio::test]
async fn replay_rejects_changed_scheduling_and_reuses_parallel_receipts() {
    let dir = tempdir().unwrap();
    let faux = register_faux_provider(Default::default());
    let mut cfg = base_config(
        dir.path().into(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    let tries = Arc::new(AtomicUsize::new(0));
    let keys = Arc::new(Mutex::new(vec![]));
    cfg.extra_tools = vec![Arc::new(Ambiguous(tries.clone(), keys.clone(), true))];
    faux.set_responses(vec![
        batch(vec![
            call("unreliable", "lost", json!({})),
            call("unreliable", "done", json!({})),
        ]),
        faux_assistant_text("done").into(),
    ]);
    let server = spawn_test_server(cfg.clone()).await;
    let path = format!(
        "/sessions/{}",
        create(&server).await["id"].as_str().unwrap()
    );
    collect_sse_events(
        post(
            &server,
            &format!("{path}/prompt"),
            json!({"message":"parallel"}),
        )
        .await,
    )
    .await;
    assert_eq!(tries.load(Ordering::SeqCst), 2);
    drop(server);
    let cursor = json!({"turn":1,"step":1,"attempt":1,"resolutions":[{"toolCallId":"lost","outcome":"not_executed"}]});
    let mut changed = cfg.clone();
    changed.extra_tools = vec![Arc::new(Ambiguous(tries.clone(), keys.clone(), false))];
    let server = spawn_test_server(changed).await;
    let rejected = post(&server, &format!("{path}/resume"), cursor.clone()).await;
    assert_eq!(rejected.status(), 409);
    assert!(rejected.text().await.unwrap().contains("execution modes"));
    assert_eq!(get(&server, &path).await["run"]["attempt"], 1);
    drop(server);
    let server = spawn_test_server(cfg).await;
    let events = collect_sse_events(post(&server, &format!("{path}/resume"), cursor).await).await;
    assert!(events
        .iter()
        .any(|e| e.event == "run_end" && e.data["status"] == "completed"));
    assert_eq!(tries.load(Ordering::SeqCst), 3);
    assert_eq!(get(&server, &path).await["run"]["usage"]["toolCalls"], 3);
    let keys = keys.lock().unwrap();
    assert_eq!(keys[2], keys[0]);
    assert_ne!(keys[0], keys[1]);
    faux.unregister();
}

#[tokio::test]
async fn child_and_hub_cannot_drop_host_approval() {
    for (child, approve) in [(false, false), (true, false), (false, true), (true, true)] {
        let dir = tempdir().unwrap();
        let faux = register_faux_provider(Default::default());
        let mut cfg = base_config(
            dir.path().to_owned(),
            dir.path().join("sessions"),
            faux.get_model(),
        );
        let (tool, calls, count) = RecordingTool::new("guarded");
        cfg.confirm_tools.push("guarded".into());
        let mut replies = Vec::new();
        if child {
            cfg.extra_tools.push(Arc::new(tool));
            replies.push(batch(vec![call(
                "subagent",
                "parent",
                json!({"preset":"document","task":"run guarded"}),
            )]));
            replies.push(batch(vec![call("guarded", "child", json!({"target":"x"}))]));
            replies.push(faux_assistant_text("child done").into());
        } else {
            cfg.discoverable_tools.register(Arc::new(tool));
            replies.push(batch(vec![call(
                "tool_hub",
                "hub",
                json!({"action":"run","name":"guarded","arguments":{"target":"x"}}),
            )]));
        }
        replies.push(faux_assistant_text("done").into());
        faux.set_responses(replies);
        let server = spawn_test_server(cfg).await;
        let created: Value = post(&server, "/sessions", json!({"confirm_tools":[]}))
            .await
            .json()
            .await
            .unwrap();
        let path = format!("/sessions/{}", created["id"].as_str().unwrap());
        let prompt = post(
            &server,
            &format!("{path}/prompt"),
            json!({"message":"check approval"}),
        )
        .await;
        let pending = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let info = get(&server, &path).await;
                if let Some(first) = info["pending_approvals"].get(0) {
                    break first.clone();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("missing approval");
        assert_eq!(pending["tool_name"], "guarded");
        assert_eq!(
            post(
                &server,
                &format!("{path}/prompt"),
                json!({"message":"concurrent"})
            )
            .await
            .status(),
            409
        );
        assert_eq!(
            post(
                &server,
                &format!("{path}/confirm"),
                json!({"decision": if approve {"approve"} else {"reject"},
                    "updated_args":{"target":"approved"},"tool_call_id":pending["tool_call_id"],"approval_id":pending["approval_id"]})
            )
            .await
            .status(),
            200
        );
        let events = collect_sse_events(prompt).await;
        assert!(events.iter().any(|e| e.event == "agent_end"));
        assert_eq!(count.load(Ordering::SeqCst), usize::from(approve));
        if approve {
            assert_eq!(calls.lock().unwrap()[0]["target"], "approved");
            let st = get(&server, &format!("{path}/turns/1/steps/1")).await;
            let outer = if child { "parent" } else { "hub" };
            let nested = &st["calls"][outer]["nested"];
            assert_eq!(nested[0]["args"]["target"], "approved");
            assert_eq!(nested[1]["event"], "settled");
        }
        faux.unregister();
    }
}
#[tokio::test]
async fn idempotent_submit_and_missing_log_fails_closed() {
    let dir = tempdir().unwrap();
    let faux = register_faux_provider(Default::default());
    let cfg = base_config(
        dir.path().to_owned(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    faux.set_responses(vec![faux_assistant_text("accepted").into()]);
    let server = spawn_test_server(cfg.clone()).await;
    let created = create(&server).await;
    let path = format!("/sessions/{}", created["id"].as_str().unwrap());
    let log = PathBuf::from(created["session_file"].as_str().unwrap()).with_extension("runs");
    let submit = |s: &TestServer| {
        s.client
            .post(format!("{}{path}/prompt", s.base_url))
            .header("Idempotency-Key", "submit-1")
            .json(&json!({"message":"once"}))
    };
    collect_sse_events(submit(&server).send().await.unwrap()).await;
    drop(server);
    tokio::task::yield_now().await;
    let server = spawn_test_server(cfg.clone()).await;
    assert_eq!(submit(&server).send().await.unwrap().status(), 409);
    assert_eq!(faux.state().call_count, 1);
    drop(server);
    tokio::task::yield_now().await;
    fs::rename(&log, dir.path().join("old.runs")).unwrap();
    let state = AppState::new(cfg);
    assert!(matches!(
        state
            .get_or_open_session(created["id"].as_str().unwrap())
            .await,
        Err(pi_server::ServerError::Conflict(_))
    ));
    faux.unregister();
}

#[tokio::test]
async fn explicitly_safe_call_can_retry_after_process_exit() {
    let temp = tempdir().unwrap();
    let child = std::env::var_os("XGBOT_READ_FIXTURE").map(PathBuf::from);
    let dir = child.as_deref().unwrap_or(temp.path());
    let faux = register_faux_provider(RegisterFauxProviderOptions {
        api: Some("checkpoint-read-fixture".into()),
        ..Default::default()
    });
    let mut cfg = base_config(dir.to_owned(), dir.join("sessions"), faux.get_model());
    cfg.extra_tools.push(Arc::new(SafeRead));
    if child.is_some() {
        faux.set_responses(vec![batch(vec![call("safe_read", "r", json!({}))])]);
        let server = spawn_test_server(cfg).await;
        let id = create(&server).await["id"].as_str().unwrap().to_string();
        collect_sse_events(
            post(
                &server,
                &format!("/sessions/{id}/prompt"),
                json!({"message":"read"}),
            )
            .await,
        )
        .await;
        panic!("expected abrupt termination");
    }
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "recovery::explicitly_safe_call_can_retry_after_process_exit",
        ])
        .env("XGBOT_READ_FIXTURE", dir)
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(78));
    let summary = pi_session::SessionManager::list_sessions(&cfg.sessions_dir)
        .unwrap()
        .pop()
        .unwrap();
    let path = format!("/sessions/{}", summary.id);
    let server = spawn_test_server(cfg).await;
    let turn = get(&server, &format!("{path}/turns")).await;
    assert_eq!(turn[0]["steps"][0]["calls"][0]["state"], "retryable");
    faux.set_responses(vec![faux_assistant_text("read ok").into()]);
    let ev = collect_sse_events(
        post(
            &server,
            &format!("{path}/resume"),
            json!({"turn":1,"step":1,"attempt":1}),
        )
        .await,
    )
    .await;
    assert!(ev
        .iter()
        .any(|e| e.event == "run_end" && e.data["status"] == "completed"));
    assert_eq!(faux.state().call_count, 1);
    let step = get(&server, &format!("{path}/turns/1/steps/1")).await;
    assert_eq!(
        step["calls"]["r"]["result"]["content"][0]["text"],
        "read ok"
    );
    faux.unregister();
}

struct SafeRead;
#[async_trait]
impl AgentTool for SafeRead {
    fn name(&self) -> &str {
        "safe_read"
    }
    fn label(&self) -> &str {
        "safe_read"
    }
    fn description(&self) -> &str {
        "safe read"
    }
    fn parameters(&self) -> Value {
        json!({"type":"object"})
    }
    fn replay(&self) -> Option<pi_agent::ToolReplayPolicy> {
        Some(pi_agent::ToolReplayPolicy::Safe)
    }
    async fn execute(
        &self,
        _: String,
        _: Value,
        _: Option<AbortSignal>,
        _: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String> {
        if std::env::var_os("XGBOT_READ_FIXTURE").is_some() {
            std::process::exit(78)
        }
        Ok(AgentToolResult::text("read ok"))
    }
}
