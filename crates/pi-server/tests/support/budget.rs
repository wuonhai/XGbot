use super::recovery::{batch, call, create, get, post};
use super::*;
use pi_server::{Extension, PreStep, SessionHooks};

pub(super) async fn start(s: &TestServer) -> String {
    format!("/sessions/{}", create(s).await["id"].as_str().unwrap())
}

pub(super) async fn run(s: &TestServer, path: &str, endpoint: &str, body: Value) -> Value {
    let response = post(s, &format!("{path}/{endpoint}"), body).await;
    assert_eq!(response.status(), 200);
    let events = collect_sse_events(response).await;
    let end = events.iter().find(|e| e.event == "run_end").unwrap();
    let cursor = get(s, path).await["run"].clone();
    assert_eq!(cursor["usage"], end.data["usage"]);
    assert_eq!(cursor["status"], end.data["status"]);
    cursor
}

#[tokio::test]
async fn parallel_window_and_replayed_receipts_share_the_original_budget() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("one.txt"), "first").unwrap();
    let faux = register_faux_provider(Default::default());
    let cfg = base_config(
        dir.path().into(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    faux.set_responses(vec![
        batch(
            ["a", "b", "c"]
                .iter()
                .map(|id| call("read", id, json!({"path":"one.txt"})))
                .collect(),
        ),
        faux_assistant_text("done").into(),
    ]);
    let s = spawn_test_server(cfg.clone()).await;
    let path = start(&s).await;
    let mut first = run(
        &s,
        &path,
        "prompt",
        json!({"message":"read","budget":{"maxSteps":1,"maxToolCalls":2}}),
    )
    .await;
    assert_eq!(first["status"], "paused", "{first}");
    assert_eq!(first["endReason"], "budget_exhausted");
    assert_eq!(first["pause"]["reason"], "max_tool_calls");
    assert_eq!(
        first["usage"],
        json!({"steps":1,"modelCalls":1,"toolCalls":2})
    );
    assert!(first["memory"].is_null());
    let step = format!("{path}/turns/1/steps/1");
    let calls = &get(&s, &step).await["calls"];
    assert!(calls["a"]["result"].is_object() && calls["b"]["result"].is_object());
    assert!(calls["c"]["result"].is_null());
    let resume = format!("{path}/resume");
    assert_eq!(post(&s, &resume, first.clone()).await.status(), 409);
    first["extendBudget"] = json!({"maxToolCalls":2});
    assert_eq!(post(&s, &resume, first.clone()).await.status(), 409);
    assert_eq!(
        post(&s, &format!("{path}/prompt"), json!({"message":"skip"}))
            .await
            .status(),
        409
    );
    drop(s);
    tokio::task::yield_now().await;
    fs::write(dir.path().join("one.txt"), "second").unwrap();
    let s = spawn_test_server(cfg.clone()).await;
    first["extendBudget"] = json!({"maxToolCalls":3});
    let mut second = run(&s, &path, "resume", first.clone()).await;
    assert_eq!(second["pause"]["reason"], "max_steps", "{second}");
    assert_eq!(
        second["usage"],
        json!({"steps":1,"modelCalls":1,"toolCalls":3})
    );
    assert_eq!(second["budget"]["maxToolCalls"], 3);
    let calls = &get(&s, &step).await["calls"];
    assert_eq!(calls["a"]["result"]["content"][0]["text"], "first");
    assert_eq!(calls["c"]["result"]["content"][0]["text"], "second");
    first["extendBudget"] = json!({"maxSteps":99});
    assert_eq!(post(&s, &resume, first).await.status(), 409);
    drop(s);
    tokio::task::yield_now().await;
    let s = spawn_test_server(cfg).await;
    assert_eq!(get(&s, &path).await["run"], second);
    second["extendBudget"] = json!({"maxSteps":2});
    let done = run(&s, &path, "resume", second).await;
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(
        done["usage"],
        json!({"steps":2,"modelCalls":2,"toolCalls":3})
    );
    assert_eq!(faux.state().call_count, 2);
    faux.unregister();
}

#[tokio::test]
async fn crash_after_dispatch_keeps_the_grant_and_the_charge_before_the_first_token() {
    let dir = tempdir().unwrap();
    let faux = register_faux_provider(Default::default());
    let cfg = base_config(
        dir.path().into(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    faux.set_responses(vec![
        faux_assistant_text("discarded").into(),
        faux_assistant_text("recovered").into(),
    ]);
    let s = spawn_test_server(cfg.clone()).await;
    let path = start(&s).await;
    let mut cursor = run(
        &s,
        &path,
        "prompt",
        json!({"message":"test","budget":{"maxModelCalls":0}}),
    )
    .await;
    cursor["extendBudget"] = json!({"maxModelCalls":1});
    let done = run(&s, &path, "resume", cursor.clone()).await;
    assert_eq!(done["status"], "completed");
    drop(s);
    tokio::task::yield_now().await;

    // Reopen only the synced prefix through ModelDispatch, before Output or Answer.
    let log = pi_session::SessionManager::list_sessions(&cfg.sessions_dir)
        .unwrap()
        .pop()
        .unwrap()
        .path
        .with_extension("runs");
    let data = fs::read_to_string(&log).unwrap();
    let dispatch = data.find("\"event\":\"model_dispatch\"").unwrap();
    let cut = dispatch + data[dispatch..].find('\n').unwrap() + 1;
    fs::write(&log, &data[..cut]).unwrap();
    let s = spawn_test_server(cfg).await;
    let interrupted = get(&s, &path).await["run"].clone();
    assert_eq!(interrupted["status"], "interrupted");
    assert_eq!(interrupted["budget"]["maxModelCalls"], 1);
    assert_eq!(interrupted["usage"], done["usage"]);
    assert_eq!(
        post(&s, &format!("{path}/resume"), cursor).await.status(),
        409
    );
    let mut exhausted = run(&s, &path, "resume", interrupted).await;
    assert_eq!(exhausted["pause"]["reason"], "max_model_calls");
    assert_eq!(faux.state().call_count, 1);
    exhausted["extendBudget"] = json!({"maxModelCalls":2});
    let done = run(&s, &path, "resume", exhausted).await;
    assert_eq!(done["status"], "completed");
    assert_eq!(
        done["usage"],
        json!({"steps":1,"modelCalls":2,"toolCalls":0})
    );
    faux.unregister();
}

#[tokio::test]
async fn deadline_withdraws_an_unanswered_approval_and_preserves_steering() {
    let dir = tempdir().unwrap();
    let faux = register_faux_provider(Default::default());
    let mut cfg = base_config(
        dir.path().into(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    cfg.confirm_tools = vec!["read".to_string()];
    fs::write(dir.path().join("one"), "first").unwrap();
    faux.set_responses(vec![
        batch(vec![call("read", "one", json!({"path":"one"}))]),
        faux_assistant_text("ok").into(),
    ]);
    let s = spawn_test_server(cfg).await;
    let path = start(&s).await;
    let mut resp = post(
        &s,
        &format!("{path}/prompt"),
        json!({"message":"read","budget":{"deadlineMs":pi_ai::now_millis()+1800,"maxSteps":1}}),
    )
    .await;
    wait_approval(&mut resp).await;
    post(
        &s,
        &format!("{path}/steer"),
        json!({"message":"include date","turn":1}),
    )
    .await
    .error_for_status()
    .unwrap();
    collect_sse_events(resp).await;
    let mut expired = get(&s, &path).await["run"].clone();
    assert_eq!(expired["pause"]["reason"], "deadline");
    assert_eq!(expired["usage"]["toolCalls"], 0);
    expired["extendBudget"] = json!({"deadlineMs":pi_ai::now_millis()+60_000});
    let mut resp = post(&s, &format!("{path}/resume"), expired).await;
    let approval = wait_approval(&mut resp).await;
    post(
        &s,
        &format!("{path}/confirm"),
        json!({"approval_id":approval["approval_id"],"tool_call_id":approval["tool_call_id"],"decision":"approve"}),
    )
    .await
    .error_for_status()
    .unwrap();
    collect_sse_events(resp).await;
    let mut limit = get(&s, &path).await["run"].clone();
    assert_eq!(limit["pause"]["reason"], "max_steps");
    let inbox = format!("{path}/inbox");
    assert!(get(&s, &inbox).await[0]["consumed"].is_null());
    limit["extendBudget"] = json!({"maxSteps":2});
    let done = run(&s, &path, "resume", limit).await;
    assert_eq!(
        done["usage"],
        json!({"steps":2,"modelCalls":2,"toolCalls":1})
    );
    assert_eq!(
        get(&s, &inbox).await[0]["consumed"],
        json!({"turn":1,"step":2})
    );
    assert_eq!(
        get(&s, &path).await["messages"]
            .to_string()
            .matches("include date")
            .count(),
        1
    );
    faux.unregister();
}

struct PauseFirst;
impl SessionHooks for PauseFirst {
    fn pre_step(&self, pos: &PreStep) -> Option<String> {
        if pos.step == 1 && pos.attempt == 1 && pos.usage.steps == 0 && !pos.retry {
            Some("inspect".to_string())
        } else {
            None
        }
    }
}

#[tokio::test]
async fn pre_step_pauses_before_input_and_is_rechecked_on_restart() {
    let dir = tempdir().unwrap();
    let faux = register_faux_provider(Default::default());
    let cfg = base_config(
        dir.path().into(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    let state = || {
        AppState::with_extensions(
            cfg.clone(),
            [Extension::new("policy", "1").on_session(|_| PauseFirst)],
        )
        .unwrap()
    };
    faux.set_responses(vec![faux_assistant_text("allowed").into()]);
    let s = spawn_state(state()).await;
    let path = start(&s).await;
    let cursor = run(&s, &path, "prompt", json!({"message":"start"})).await;
    assert_eq!(
        cursor["pause"],
        json!({"reason":"pre_step","detail":"policy: inspect"}),
        "{cursor}"
    );
    assert_eq!(cursor["status"], "paused");
    assert_eq!(cursor["step"], 0);
    assert_eq!(faux.state().call_count, 0);
    drop(s);
    tokio::task::yield_now().await;
    let s = spawn_state(state()).await;
    let done = run(&s, &path, "resume", cursor).await;
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(
        done["usage"],
        json!({"steps":1,"modelCalls":1,"toolCalls":0})
    );
    faux.unregister();
}

#[tokio::test]
async fn expired_deadline_is_absolute_and_needs_explicit_extension() {
    let dir = tempdir().unwrap();
    let faux = register_faux_provider(Default::default());
    let cfg = base_config(
        dir.path().into(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    faux.set_responses(vec![faux_assistant_text("ok").into()]);
    let s = spawn_test_server(cfg.clone()).await;
    let path = start(&s).await;
    let mut cursor = run(
        &s,
        &path,
        "prompt",
        json!({"message":"do","budget":{"deadlineMs":1}}),
    )
    .await;
    assert_eq!(cursor["pause"]["reason"], "deadline", "{cursor}");
    assert_eq!(
        cursor["usage"],
        json!({"steps":0,"modelCalls":0,"toolCalls":0})
    );
    drop(s);
    tokio::task::yield_now().await;
    let s = spawn_test_server(cfg).await;
    assert_eq!(
        post(&s, &format!("{path}/resume"), cursor.clone())
            .await
            .status(),
        409
    );
    cursor["extendBudget"] = json!({"deadlineMs":pi_ai::now_millis()+60_000});
    let done = run(&s, &path, "resume", cursor).await;
    assert_eq!(done["status"], "completed");
    assert_eq!(faux.state().call_count, 1);
    faux.unregister();
}

pub(super) async fn wait_approval(resp: &mut reqwest::Response) -> Value {
    let mut decoder = SseDecoder::new();
    while let Some(chunk) = resp.chunk().await.unwrap() {
        for e in decoder.push(&chunk) {
            if e.event.as_deref() == Some("approval_required") {
                return serde_json::from_str(&e.data).unwrap();
            }
        }
    }
    panic!("missing approval")
}

#[tokio::test]
async fn pause_while_awaiting_approval_withdraws_and_reasks_without_charging() {
    let dir = tempdir().unwrap();
    let faux = register_faux_provider(Default::default());
    let mut cfg = base_config(
        dir.path().into(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    let (tool, _, count) = RecordingTool::new("record");
    cfg.extra_tools.push(Arc::new(tool));
    cfg.confirm_tools = vec!["record".to_string()];
    faux.set_responses(vec![
        batch(vec![call("record", "one", json!({"target":"1"}))]),
        faux_assistant_text("ok").into(),
    ]);
    let s = spawn_test_server(cfg.clone()).await;
    let path = start(&s).await;
    let mut resp = post(
        &s,
        &format!("{path}/prompt"),
        json!({"message":"do","budget":{"maxToolCalls":1}}),
    )
    .await;
    let old = wait_approval(&mut resp).await;
    assert!(post(&s, &format!("{path}/pause"), json!({"turn":1}))
        .await
        .status()
        .is_success());
    collect_sse_events(resp).await;
    let session = get(&s, &path).await;
    let cursor = &session["run"];
    assert_eq!(cursor["status"], "paused", "{cursor}");
    assert_eq!(session["pending_approvals"], json!([]));
    assert_eq!(cursor["usage"]["toolCalls"], 0);
    assert_eq!(count.load(Ordering::SeqCst), 0);
    drop(s);
    tokio::task::yield_now().await;
    let s = spawn_test_server(cfg).await;
    let mut resp = post(&s, &format!("{path}/resume"), cursor.clone()).await;
    let approval = wait_approval(&mut resp).await;
    assert_eq!(old["tool_call_id"], approval["tool_call_id"]);
    assert_ne!(old["approval_id"], approval["approval_id"]);
    let url = format!("{path}/confirm");
    for (bad, status) in [
        (json!({"tool_call_id":"one","decision":"approve"}), 400),
        (
            json!({"tool_call_id":"one","approval_id":old["approval_id"],"decision":"approve"}),
            409,
        ),
        (
            json!({"tool_call_id":"other","approval_id":approval["approval_id"],"decision":"reject"}),
            409,
        ),
    ] {
        assert_eq!(post(&s, &url, bad).await.status(), status);
        assert_eq!(
            get(&s, &path).await["pending_approvals"][0]["approval_id"],
            approval["approval_id"]
        );
        assert_eq!(count.load(Ordering::SeqCst), 0);
    }
    let confirm = post(
        &s,
        &format!("{path}/confirm"),
        json!({"approval_id":approval["approval_id"],"tool_call_id":approval["tool_call_id"],"decision":"approve"}),
    )
    .await;
    assert!(confirm.status().is_success());
    assert_eq!(
        post(
            &s,
            &url,
            json!({"tool_call_id":"one","approval_id":approval["approval_id"],"decision":"approve"})
        )
        .await
        .status(),
        409
    );
    let events = collect_sse_events(resp).await;
    assert!(events
        .iter()
        .any(|ev| ev.event == "approval_resolved"
            && ev.data["approval_id"] == approval["approval_id"]));
    let done = get(&s, &path).await;
    assert_eq!(done["run"]["status"], "completed", "{done}");
    assert_eq!(done["run"]["usage"]["toolCalls"], 1);
    assert_eq!(count.load(Ordering::SeqCst), 1);
    faux.unregister();
}

#[tokio::test]
async fn pause_drains_started_effect_before_replaying_only_the_rest() {
    let dir = tempdir().unwrap();
    let faux = register_faux_provider(Default::default());
    let mut cfg = base_config(
        dir.path().into(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    let (mut slow, _, first) = RecordingTool::new("slow");
    let (mut peer, _, parallel) = RecordingTool::new("peer");
    slow.parallel = true;
    peer.parallel = true;
    let peer_started = Arc::new(Notify::new());
    let peer_release = Arc::new(Notify::new());
    let (other, _, second) = RecordingTool::new("other");
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    cfg.extra_tools
        .push(Arc::new(slow.with_gate(started.clone(), release.clone())));
    cfg.extra_tools.push(Arc::new(
        peer.with_gate(peer_started.clone(), peer_release.clone()),
    ));
    cfg.extra_tools.push(Arc::new(other));
    faux.set_responses(vec![
        batch(vec![
            call("slow", "one", json!({"target":"1"})),
            call("peer", "parallel", json!({"target":"P"})),
            call("other", "two", json!({"target":"2"})),
        ]),
        faux_assistant_text("finished").into(),
    ]);
    let s = spawn_test_server(cfg.clone()).await;
    let path = start(&s).await;
    let resp = post(
        &s,
        &format!("{path}/prompt"),
        json!({"message":"effects","budget":{"maxToolCalls":3}}),
    )
    .await;
    tokio::time::timeout(Duration::from_secs(3), started.notified())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), peer_started.notified())
        .await
        .unwrap();
    let pause = format!("{path}/pause");
    assert_eq!(post(&s, &pause, json!({"turn":2})).await.status(), 409);
    for _ in 0..2 {
        let draining = post(&s, &pause, json!({"turn":1}))
            .await
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(draining["status"], "running", "{draining}");
        assert_eq!(draining["pauseRequested"], true);
        assert_eq!(draining["usage"]["toolCalls"], 2);
    }
    peer_release.notify_one();
    release.notify_one();
    let events = collect_sse_events(resp).await;
    assert_eq!(
        events
            .iter()
            .filter(|e| e.event == "pause_requested")
            .count(),
        1
    );
    let cursor = get(&s, &path).await["run"].clone();
    assert_eq!(cursor["status"], "paused", "{cursor}");
    assert_eq!(cursor["endReason"], "user_pause");
    assert_eq!(second.load(Ordering::SeqCst), 0);
    let st = get(&s, &format!("{path}/turns/1/steps/1")).await;
    assert_eq!(st["calls"]["parallel"]["result"]["isError"], false);
    assert_eq!(st["calls"]["one"]["result"]["isError"], false, "{st}");
    drop(s);
    tokio::task::yield_now().await;

    // Two possible crash points during the same pause. Before either receipt,
    // the durable pause must not hide the unknown effects from the operator.
    let log = pi_session::SessionManager::list_sessions(&cfg.sessions_dir)
        .unwrap()
        .pop()
        .unwrap()
        .path
        .with_extension("runs");
    let data = fs::read_to_string(&log).unwrap();
    let mut prefix = String::new();
    for line in data.split_inclusive('\n') {
        let entry: Value = serde_json::from_str(line).unwrap();
        if entry["event"] == "end" {
            break;
        }
        prefix.push_str(line);
        if entry["event"] == "pause" {
            fs::write(&log, &prefix).unwrap();
            let s = spawn_test_server(cfg.clone()).await;
            let unresolved = get(&s, &path).await["run"].clone();
            assert_eq!(unresolved["status"], "interrupted");
            assert_eq!(unresolved["needsReview"], json!(["one", "parallel"]));
            assert_eq!(unresolved["usage"], cursor["usage"]);
            assert_eq!(
                post(&s, &format!("{path}/resume"), unresolved)
                    .await
                    .status(),
                409
            );
            drop(s);
            tokio::task::yield_now().await;
        }
    }
    // Both receipts synced, but no End. The pause and charges still stand.
    fs::write(&log, prefix).unwrap();
    let s = spawn_test_server(cfg).await;
    assert_eq!(get(&s, &path).await["run"], cursor);
    let done = run(&s, &path, "resume", cursor).await;
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(
        done["usage"],
        json!({"steps":2,"modelCalls":2,"toolCalls":3})
    );
    assert_eq!(parallel.load(Ordering::SeqCst), 1);
    assert_eq!(first.load(Ordering::SeqCst), 1);
    assert_eq!(second.load(Ordering::SeqCst), 1);
    faux.unregister();
}

#[tokio::test]
async fn model_retry_charges_dispatch_but_never_a_second_logical_step() {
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
    let s = spawn_test_server(cfg.clone()).await;
    let path = start(&s).await;
    let failed = run(
        &s,
        &path,
        "prompt",
        json!({"message":"try","budget":{"maxSteps":1,"maxModelCalls":1}}),
    )
    .await;
    assert_eq!(failed["status"], "failed");
    assert_eq!(
        failed["usage"],
        json!({"steps":1,"modelCalls":1,"toolCalls":0})
    );
    let mut paused = run(&s, &path, "resume", failed.clone()).await;
    assert_eq!(paused["pause"]["reason"], "max_model_calls", "{paused}");
    assert_eq!(paused["usage"], failed["usage"]);
    assert_eq!(faux.state().call_count, 1);
    drop(s);
    tokio::task::yield_now().await;
    let s = spawn_test_server(cfg).await;
    paused["extendBudget"] = json!({"maxModelCalls":2});
    let done = run(&s, &path, "resume", paused).await;
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(
        done["usage"],
        json!({"steps":1,"modelCalls":2,"toolCalls":0})
    );
    assert_eq!(faux.state().call_count, 2);
    faux.unregister();
}
