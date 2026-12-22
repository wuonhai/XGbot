//! TDD regression & hardening tests covering:
//! - P0-1: Pre-effect deterministic errors (`edit`, `shell`) stay model-visible without `needs_review`
//! - P0-2: Safe-by-default CORS (blocks cross-origin by default, allows same-origin & explicit opt-in)
//! - P1-4: Bounded transient retry in `child_stream` (respects `maxChildModelCalls` & non-retryable errors)
//! - P2-5: Clean session deletion (releases `.runs` lock handle before unlink on Windows)
use super::budget::{run, start};
use super::recovery::{batch, call, create, get};
use super::*;
use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
    routing, Json, Router,
};

struct FailingWriteTool;
#[async_trait]
impl AgentTool for FailingWriteTool {
    fn name(&self) -> &str {
        "flaky_write"
    }
    fn label(&self) -> &str {
        "FlakyWrite"
    }
    fn description(&self) -> &str {
        "Simulates a non-idempotent tool that fails with an unknown side effect"
    }
    fn parameters(&self) -> JsonValue {
        json!({"type": "object", "properties": {}})
    }
    async fn execute(
        &self,
        _tool_call_id: String,
        _params: JsonValue,
        _signal: Option<AbortSignal>,
        _on_update: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String> {
        Err("remote ledger connection reset after submit".into())
    }
}

#[tokio::test]
async fn edit_pre_write_mismatch_and_missing_file_do_not_trigger_needs_review() {
    let dir = tempdir().unwrap();
    let target = dir.path().join("note.txt");
    fs::write(&target, "alpha\nbeta\n").unwrap();

    let faux = register_faux_provider(Default::default());
    let mut cfg = base_config(
        dir.path().into(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    cfg.tools_mode = ToolsMode::All;
    faux.set_responses(vec![
        // Step 1: wrong oldText (never touches disk)
        batch(vec![call(
            "edit",
            "edit-miss",
            json!({"path": "note.txt", "oldText": "NON_EXISTENT", "newText": "gamma"}),
        )]),
        // Step 2: missing file (never touches disk)
        batch(vec![call(
            "edit",
            "edit-ghost",
            json!({"path": "ghost.txt", "oldText": "a", "newText": "b"}),
        )]),
        // Step 3: model self-corrects with exact oldText
        batch(vec![call(
            "edit",
            "edit-ok",
            json!({"path": "note.txt", "oldText": "beta", "newText": "gamma"}),
        )]),
        faux_assistant_text("updated").into(),
    ]);

    let s = spawn_test_server(cfg).await;
    let path = start(&s).await;
    let done = run(&s, &path, "prompt", json!({"message": "fix note.txt"})).await;
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(done["needsReview"], json!([]), "{done}");
    assert_eq!(fs::read_to_string(&target).unwrap(), "alpha\ngamma\n");
    assert_eq!(faux.state().call_count, 4);
    faux.unregister();
}

#[tokio::test]
async fn subagent_edit_mismatch_recovers_without_tainting_parent_needs_review() {
    let dir = tempdir().unwrap();
    let target = dir.path().join("report.txt");
    fs::write(&target, "line1\nline2\n").unwrap();

    let faux = register_faux_provider(Default::default());
    let mut cfg = base_config(
        dir.path().into(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    cfg.tools_mode = ToolsMode::All;
    faux.set_responses(vec![
        // Parent step 1 delegates to subagent
        batch(vec![call(
            "subagent",
            "outer-doc",
            json!({"preset": "document", "task": "edit report.txt"}),
        )]),
        // Child step 1: edit mismatch (pre-write deterministic error)
        batch(vec![call(
            "edit",
            "child-miss",
            json!({"path": "report.txt", "oldText": "WRONG", "newText": "line2-fixed"}),
        )]),
        // Child step 2: self-corrects edit
        batch(vec![call(
            "edit",
            "child-ok",
            json!({"path": "report.txt", "oldText": "line2", "newText": "line2-fixed"}),
        )]),
        // Child step 3: handoff
        faux_assistant_text("child done").into(),
        // Parent step 2: final reply
        faux_assistant_text("parent done").into(),
    ]);

    let s = spawn_test_server(cfg).await;
    let path = start(&s).await;
    let done = run(&s, &path, "prompt", json!({"message": "delegate edit"})).await;
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(done["needsReview"], json!([]), "{done}");
    assert_eq!(fs::read_to_string(&target).unwrap(), "line1\nline2-fixed\n");
    faux.unregister();
}

#[tokio::test]
async fn shell_guard_stays_model_visible_while_custom_uncertain_tool_still_needs_review() {
    let dir = tempdir().unwrap();
    let faux = register_faux_provider(Default::default());
    let mut cfg = base_config(
        dir.path().into(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    cfg.tools_mode = ToolsMode::All;
    cfg.extra_tools.push(Arc::new(FailingWriteTool));

    let shell_name = pi_tools::default_shell_tool_name();
    faux.set_responses(vec![
        // Step 1: shell_guard blocks catastrophic command before spawn
        batch(vec![call(
            shell_name,
            "guarded-cmd",
            json!({"command": "rm -rf /"}),
        )]),
        // Step 2: custom non-safe tool returns Err -> MUST stay fail-closed needs_review
        batch(vec![call("flaky_write", "boom", json!({}))]),
        faux_assistant_text("unreachable").into(),
    ]);

    let s = spawn_test_server(cfg).await;
    let path = start(&s).await;
    let cursor = run(&s, &path, "prompt", json!({"message": "check errors"})).await;
    assert_eq!(cursor["status"], "failed", "{cursor}");
    assert_eq!(cursor["endReason"], "needs_review", "{cursor}");
    assert_eq!(cursor["needsReview"], json!(["boom"]), "{cursor}");
    assert_eq!(cursor["step"], 2);
    faux.unregister();
}

#[tokio::test]
async fn default_cors_blocks_cross_origin_requests_and_allows_same_origin() {
    let dir = tempdir().unwrap();
    let faux = register_faux_provider(Default::default());
    let mut cfg = base_config(
        dir.path().into(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    cfg.tools_mode = ToolsMode::All;
    let s = spawn_test_server(cfg).await;

    // Plain non-browser GET has no wildcard ACAO
    let health = s
        .client
        .get(format!("{}/health", s.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(health.status(), 200);
    assert!(
        health.headers().get("access-control-allow-origin").is_none(),
        "default server must not emit wildcard ACAO"
    );

    // Cross-origin preflight OPTIONS is blocked
    let preflight = s
        .client
        .request(reqwest::Method::OPTIONS, format!("{}/sessions", s.base_url))
        .header("Origin", "https://evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(preflight.status(), 403);
    assert!(preflight.headers().get("access-control-allow-origin").is_none());

    // Cross-origin POST /sessions is blocked and creates zero sessions
    let evil_post = s
        .client
        .post(format!("{}/sessions", s.base_url))
        .header("Origin", "https://evil.example")
        .json(&json!({"confirm_tools": []}))
        .send()
        .await
        .unwrap();
    assert_eq!(evil_post.status(), 403);
    assert!(evil_post.headers().get("access-control-allow-origin").is_none());
    assert_eq!(get(&s, "/sessions").await.as_array().unwrap().len(), 0);

    // Same-origin POST /sessions (matching embedded Web UI) succeeds without wildcard ACAO
    let same_origin_post = s
        .client
        .post(format!("{}/sessions", s.base_url))
        .header("Origin", &s.base_url)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(same_origin_post.status(), 201);
    assert!(same_origin_post
        .headers()
        .get("access-control-allow-origin")
        .is_none());

    // Opt-in CORS origin list allows only listed origins and blocks unlisted ones
    let mut opt_cfg = base_config(
        dir.path().into(),
        dir.path().join("sessions_opt"),
        faux.get_model(),
    );
    opt_cfg.cors_origins = vec!["https://trusted.example".into()];
    let opt_s = spawn_test_server(opt_cfg).await;
    let ok_cross = opt_s
        .client
        .post(format!("{}/sessions", opt_s.base_url))
        .header("Origin", "https://trusted.example")
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(ok_cross.status(), 201);
    assert_eq!(
        ok_cross
            .headers()
            .get("access-control-allow-origin")
            .and_then(|v| v.to_str().ok()),
        Some("https://trusted.example")
    );
    let blocked_cross = opt_s
        .client
        .post(format!("{}/sessions", opt_s.base_url))
        .header("Origin", "https://evil.example")
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(blocked_cross.status(), 403);

    // Explicit wildcard opt-in emits `*`
    let mut wild_cfg = base_config(
        dir.path().into(),
        dir.path().join("sessions_wild"),
        faux.get_model(),
    );
    wild_cfg.cors_origins = vec!["*".into()];
    let wild_s = spawn_test_server(wild_cfg).await;
    let wild_resp = wild_s
        .client
        .get(format!("{}/health", wild_s.base_url))
        .header("Origin", "https://any.example")
        .send()
        .await
        .unwrap();
    assert_eq!(wild_resp.status(), 200);
    assert_eq!(
        wild_resp
            .headers()
            .get("access-control-allow-origin")
            .and_then(|v| v.to_str().ok()),
        Some("*")
    );

    // CLI and env parsing for `--cors-origin` and `PI_CORS_ORIGINS`
    let env_map: HashMap<String, String> = [(
        "PI_CORS_ORIGINS".into(),
        "https://env-a.example, https://env-b.example".into(),
    )]
    .into_iter()
    .collect();
    let parsed = parse_cli_args_with_env(["--cors-origin", "https://cli.example"], &env_map)
        .unwrap()
        .unwrap();
    assert_eq!(
        parsed.config.cors_origins,
        vec![
            "https://env-a.example",
            "https://env-b.example",
            "https://cli.example"
        ]
    );
    faux.unregister();
}

enum ChildMockReply {
    ToolCall(&'static str, &'static str, Value),
    Error(u16, &'static str, &'static str),
    Text(&'static str),
}

async fn spawn_child_mock_provider(
    replies: Vec<ChildMockReply>,
) -> (ServerConfig, Arc<AtomicUsize>, tokio::task::JoinHandle<()>, tempfile::TempDir) {
    let replies = Arc::new(Mutex::new(std::collections::VecDeque::from(replies)));
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let app = Router::new().route(
        "/v1/{*path}",
        routing::post(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            let reply = replies.lock().unwrap().pop_front();
            async move {
                match reply {
                    Some(ChildMockReply::Error(code, wait, msg)) => {
                        let mut resp: Response = (
                            StatusCode::from_u16(code).unwrap(),
                            Json(json!({"error": {"message": msg}})),
                        )
                            .into_response();
                        if !wait.is_empty() {
                            resp.headers_mut()
                                .insert("retry-after-ms", wait.parse().unwrap());
                        }
                        resp
                    }
                    Some(ChildMockReply::ToolCall(name, id, args)) => {
                        let args_str = serde_json::to_string(&args).unwrap();
                        let c1 = json!({
                            "id": "mock",
                            "object": "chat.completion.chunk",
                            "choices": [{
                                "index": 0,
                                "delta": {
                                    "role": "assistant",
                                    "tool_calls": [{
                                        "index": 0,
                                        "id": id,
                                        "type": "function",
                                        "function": {"name": name, "arguments": args_str}
                                    }]
                                },
                                "finish_reason": null
                            }]
                        });
                        let c2 = json!({
                            "id": "mock",
                            "object": "chat.completion.chunk",
                            "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]
                        });
                        (
                            [("content-type", "text/event-stream")],
                            format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n"),
                        )
                            .into_response()
                    }
                    Some(ChildMockReply::Text(text)) => {
                        let c1 = json!({
                            "id": "mock",
                            "object": "chat.completion.chunk",
                            "choices": [{
                                "index": 0,
                                "delta": {"role": "assistant", "content": text},
                                "finish_reason": "stop"
                            }]
                        });
                        (
                            [("content-type", "text/event-stream")],
                            format!("data: {c1}\n\ndata: [DONE]\n\n"),
                        )
                            .into_response()
                    }
                    None => StatusCode::BAD_REQUEST.into_response(),
                }
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut model = pi_server::default_deepseek_anthropic_model();
    model.api = "openai-completions".into();
    model.provider = "openai".into();
    model.id = "mock-child-retry".into();
    model.base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    model.compat = None;
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let root = tempdir().unwrap();
    let cfg = base_config(root.path().into(), root.path().join("sessions"), model);
    (cfg, calls, handle, root)
}

#[tokio::test]
async fn child_stream_retries_transient_503_within_budget() {
    let (cfg, calls, handle, _root) = spawn_child_mock_provider(vec![
        // Parent step 1: invoke subagent
        ChildMockReply::ToolCall(
            "subagent",
            "sub-1",
            json!({"preset": "document", "task": "summarize"}),
        ),
        // Child attempt 1: transient 503 with 10ms Retry-After
        ChildMockReply::Error(503, "10", "temporarily unavailable"),
        // Child attempt 2 (auto-retry): succeeds
        ChildMockReply::Text("CHILD_RECOVERED_OK"),
        // Parent step 2: finishes
        ChildMockReply::Text("PARENT_DONE"),
    ])
    .await;

    let s = spawn_test_server(cfg).await;
    let path = start(&s).await;
    let done = run(
        &s,
        &path,
        "prompt",
        json!({"message": "run child", "budget": {"maxChildModelCalls": 3}}),
    )
    .await;
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(done["childUsage"]["modelCalls"], 2, "{done}");
    let session = get(&s, &path).await;
    assert_eq!(session["subagentRuns"][0]["isError"], false, "{session}");
    assert!(
        session["messages"].to_string().contains("CHILD_RECOVERED_OK"),
        "{session}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 4);
    handle.abort();
}

#[tokio::test]
async fn child_stream_respects_max_child_budget_and_never_retries_401_or_402() {
    // Case 1: maxChildModelCalls = 1 -> 503 must NOT retry past budget
    let (cfg, calls, handle, _root) = spawn_child_mock_provider(vec![
        ChildMockReply::ToolCall(
            "subagent",
            "sub-cap",
            json!({"preset": "document", "task": "check"}),
        ),
        ChildMockReply::Error(503, "5", "temporarily unavailable"),
        ChildMockReply::Text("PARENT_AFTER_CHILD_FAIL"),
    ])
    .await;
    let s = spawn_test_server(cfg).await;
    let path = start(&s).await;
    let done = run(
        &s,
        &path,
        "prompt",
        json!({"message": "run child", "budget": {"maxChildModelCalls": 1}}),
    )
    .await;
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(done["childUsage"]["modelCalls"], 1, "{done}");
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    handle.abort();

    // Case 2: 402 Insufficient Balance must NOT retry even with spare budget
    let (cfg, calls, handle, _root) = spawn_child_mock_provider(vec![
        ChildMockReply::ToolCall(
            "subagent",
            "sub-402",
            json!({"preset": "document", "task": "check"}),
        ),
        ChildMockReply::Error(402, "5", "Insufficient Balance"),
        ChildMockReply::Text("PARENT_AFTER_402"),
    ])
    .await;
    let s = spawn_test_server(cfg).await;
    let path = start(&s).await;
    let done = run(
        &s,
        &path,
        "prompt",
        json!({"message": "run child", "budget": {"maxChildModelCalls": 5}}),
    )
    .await;
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(done["childUsage"]["modelCalls"], 1, "{done}");
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    handle.abort();
}

#[tokio::test]
async fn delete_session_releases_journal_handle_before_unlinking_on_windows() {
    let dir = tempdir().unwrap();
    let faux = register_faux_provider(Default::default());
    let mut cfg = base_config(
        dir.path().into(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    cfg.tools_mode = ToolsMode::All;

    // Case 1: delete an open in-memory session
    let s = spawn_test_server(cfg.clone()).await;
    let created = create(&s).await;
    let sid1 = created["id"].as_str().unwrap().to_string();
    let jsonl1 = PathBuf::from(created["session_file"].as_str().unwrap());
    let runs1 = jsonl1.with_extension("runs");
    assert!(jsonl1.exists() && runs1.exists());
    let resp = s
        .client
        .delete(format!("{}/sessions/{sid1}", s.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert!(!jsonl1.exists(), "jsonl should be deleted");
    assert!(!runs1.exists(), "runs journal should be deleted");
    // On Windows, a lingering open handle leaves the path in STATUS_DELETE_PENDING
    // so recreating the exact same path immediately would fail with PermissionDenied.
    fs::write(&runs1, b"recreate-check").expect("runs path must not be delete-pending");
    fs::remove_file(&runs1).unwrap();

    // Case 2: delete an unloaded session after server restart
    let created2 = create(&s).await;
    let sid2 = created2["id"].as_str().unwrap().to_string();
    let jsonl2 = PathBuf::from(created2["session_file"].as_str().unwrap());
    let runs2 = jsonl2.with_extension("runs");
    drop(s);
    tokio::task::yield_now().await;
    let s = spawn_test_server(cfg).await;
    let resp = s
        .client
        .delete(format!("{}/sessions/{sid2}", s.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert!(!jsonl2.exists() && !runs2.exists());
    fs::write(&runs2, b"recreate-check").expect("unloaded runs path must not be delete-pending");
    fs::remove_file(&runs2).unwrap();
    faux.unregister();
}
