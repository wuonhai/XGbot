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

fn read(i: usize, path: &str) -> ContentBlock {
    call("read", &format!("c{i}"), json!({"path":path}))
}

#[tokio::test]
async fn guard_rebuilds_across_restart_and_freezes_reminders_without_polluting_receipts() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("same"), "unchanged").unwrap();
    let faux = register_faux_provider(Default::default());
    let cfg = base_config(
        dir.path().into(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    let mut replies: Vec<_> = (1..=9).map(|i| batch(vec![read(i, "same")])).collect();
    replies.push(batch(vec![read(10, "same")]));
    replies.push(faux_assistant_text("done").into());
    faux.set_responses(replies);
    let s = spawn_test_server(cfg.clone()).await;
    let path = start(&s).await;
    let mut cursor = run(
        &s,
        &path,
        "prompt",
        json!({"message":"test","budget":{"maxSteps":2}}),
    )
    .await;
    assert_eq!(cursor["pause"]["reason"], "max_steps");
    drop(s);
    tokio::task::yield_now().await;
    let s = spawn_test_server(cfg.clone()).await;
    cursor["extendBudget"] = json!({"maxSteps":15});
    let paused = run(&s, &path, "resume", cursor).await;
    assert_eq!(paused["endReason"], "loop_guard", "{paused}");
    assert_eq!(
        paused["pause"]["detail"],
        json!({"kind":"repeat","tool":"read","count":8,"period":1})
    );
    assert_eq!(
        paused["usage"],
        json!({"steps":8,"modelCalls":8,"toolCalls":8})
    );
    for i in [3, 5] {
        let snap = get(&s, &format!("{path}/turns/1/steps/{i}")).await;
        assert_eq!(snap["loopGuard"]["count"], i);
        assert_eq!(
            snap["calls"][format!("c{i}")]["result"]["content"][0]["text"],
            "unchanged"
        );
        let next = get(&s, &format!("{path}/turns/1/steps/{}", i + 1)).await;
        assert_eq!(next["context"]["notes"][0]["source"], "loop_guard");
        assert!(next["messages"]
            .to_string()
            .contains(&format!("Loop guard: {i} calls")));
    }
    drop(s);
    tokio::task::yield_now().await;
    let s = spawn_test_server(cfg).await;
    assert_eq!(get(&s, &path).await["run"], paused);
    // Acknowledgement advances one decision. Continuing unchanged triggers a
    // new pause, without replaying or forgetting the eight old observations.
    let again = run(&s, &path, "resume", paused).await;
    assert_eq!(again["pause"]["detail"]["count"], 9, "{again}");
    assert_eq!(again["usage"]["toolCalls"], 9);
    submit(&s, &path, "steer", "fix", "REPLAN")
        .await
        .error_for_status()
        .unwrap();
    let done = run(&s, &path, "resume", again).await;
    assert_eq!(done["status"], "completed");
    let corrected = get(&s, &format!("{path}/turns/1/steps/10")).await;
    assert!(corrected["loopGuard"].is_null());
    assert!(!corrected["messages"].to_string().contains("Loop guard:"));
    assert_eq!(
        corrected["messages"].to_string().matches("REPLAN").count(),
        1
    );
    assert_eq!(done["usage"]["toolCalls"], 10);
    faux.unregister();
}

#[tokio::test]
async fn interrupt_drains_the_parallel_group_then_skips_exclusive_work_even_at_the_budget_limit() {
    let dir = tempdir().unwrap();
    let faux = register_faux_provider(Default::default());
    let mut cfg = base_config(
        dir.path().into(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    let mut gates = vec![];
    for name in ["slow", "peer"] {
        let (mut tool, _, count) = RecordingTool::new(name);
        tool.parallel = true;
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        cfg.extra_tools
            .push(Arc::new(tool.with_gate(started.clone(), release.clone())));
        gates.push((started, release, count));
    }
    let (other, _, count) = RecordingTool::new("other");
    cfg.extra_tools.push(Arc::new(other));
    faux.set_responses(vec![
        batch(vec![
            call("slow", "one", json!({"target":"A"})),
            call("peer", "two", json!({"target":"B"})),
            call("other", "three", json!({"target":"C"})),
        ]),
        faux_assistant_text("adjusted").into(),
        faux_assistant_text("done").into(),
    ]);
    let s = spawn_test_server(cfg.clone()).await;
    let path = start(&s).await;
    let resp = post(
        &s,
        &format!("{path}/prompt"),
        json!({"message":"start","budget":{"maxToolCalls":2,"maxSteps":1}}),
    )
    .await;
    for (started, _, _) in &gates {
        tokio::time::timeout(Duration::from_secs(3), started.notified())
            .await
            .unwrap();
    }
    let url = format!("{path}/interrupt");
    assert_eq!(
        post(&s, &url, json!({"message":"stale","turn":2}))
            .await
            .status(),
        409
    );
    assert_eq!(
        post(&s, &url, json!({"message":"no cursor"}))
            .await
            .status(),
        400
    );
    submit(&s, &path, "steer", "later", "LATER-42")
        .await
        .error_for_status()
        .unwrap();
    let receipt = submit(&s, &path, "interrupt", "now", "CHANGE-42")
        .await
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(receipt["kind"], "interrupt");
    assert_eq!(
        s.client
            .post(format!("{}{}", s.base_url, url))
            .header("Idempotency-Key", "now")
            .json(&json!({"turn":2,"message":"CHANGE-42"}))
            .send()
            .await
            .unwrap()
            .status(),
        409
    );
    assert_eq!(
        submit(&s, &path, "interrupt", "now", "different")
            .await
            .status(),
        409
    );
    gates[1].1.notify_one();
    assert_eq!(get(&s, &path).await["run"]["status"], "running");
    gates[0].1.notify_one();
    collect_sse_events(resp).await;
    let mut cursor = get(&s, &path).await["run"].clone();
    assert_eq!(cursor["pause"]["reason"], "max_steps", "{cursor}");
    assert_eq!(cursor["usage"]["toolCalls"], 2);
    let step = get(&s, &format!("{path}/turns/1/steps/1")).await;
    let calls = &step["calls"];
    assert_eq!(calls["one"]["result"]["content"][0]["text"], "executed:A");
    assert_eq!(calls["two"]["result"]["content"][0]["text"], "executed:B");
    assert_eq!(calls["three"]["started"], false);
    let trace = get(&s, &format!("{path}/turns")).await;
    assert_eq!(trace[0]["steps"][0]["calls"][2]["state"], "skipped");
    assert_eq!(trace[0]["steps"][0]["calls"][2]["skipped"], "interrupt");
    assert_eq!(
        calls["three"]["result"]["details"],
        json!({"skipped":"interrupt","inboxId":receipt["id"]})
    );
    assert_eq!(count.load(Ordering::SeqCst), 0);
    drop(s);
    tokio::task::yield_now().await;
    // If the process dies while draining, a pending intervention must never
    // silently waive reconciliation of unknown non-idempotent effects.
    let log = runs(&cfg);
    let original = fs::read_to_string(&log).unwrap();
    let cut = original.rfind("\"event\":\"enqueued\"").unwrap();
    fs::write(
        &log,
        &original[..cut + original[cut..].find('\n').unwrap() + 1],
    )
    .unwrap();
    let s = spawn_test_server(cfg.clone()).await;
    let unresolved = get(&s, &path).await["run"].clone();
    assert_eq!(unresolved["needsReview"], json!(["one", "two"]));
    assert_eq!(
        post(&s, &format!("{path}/resume"), unresolved)
            .await
            .status(),
        409
    );
    drop(s);
    tokio::task::yield_now().await;
    fs::write(&log, original).unwrap();
    let s = spawn_test_server(cfg).await;
    cursor["extendBudget"] = json!({"maxSteps":3});
    let done = run(&s, &path, "resume", cursor).await;
    assert_eq!(done["status"], "completed", "{done}");
    let inbox = get(&s, &format!("{path}/inbox")).await;
    assert_eq!(inbox[1]["consumed"], json!({"turn":1,"step":2}));
    assert_eq!(inbox[0]["consumed"], json!({"turn":1,"step":3}));
    let duplicate = submit(&s, &path, "interrupt", "now", "CHANGE-42")
        .await
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(duplicate["id"], receipt["id"]);
    assert_eq!(duplicate["consumed"], inbox[1]["consumed"]);
    let step = get(&s, &format!("{path}/turns/1/steps/2")).await;
    let messages = step["messages"].to_string();
    assert_eq!(messages.matches("CHANGE-42").count(), 1);
    assert!(!messages.contains("LATER-42"));
    assert_eq!(messages.matches("Skipped before execution").count(), 1);
    for (_, _, count) in gates {
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }
    assert_eq!(count.load(Ordering::SeqCst), 0);
    assert_eq!(done["usage"]["toolCalls"], 2);
    faux.unregister();
}

#[tokio::test]
async fn interrupt_withdraws_approval_and_survives_crash_before_or_between_skip_receipts() {
    let dir = tempdir().unwrap();
    let faux = register_faux_provider(Default::default());
    let mut cfg = base_config(
        dir.path().into(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    let (tool, _, count) = RecordingTool::new("record");
    cfg.extra_tools.push(Arc::new(tool));
    cfg.confirm_tools = vec!["record".into()];
    faux.set_responses(vec![
        batch(vec![
            call("record", "one", json!({"target":"a"})),
            call("record", "two", json!({"target":"b"})),
        ]),
        faux_assistant_text("ok").into(),
        faux_assistant_text("ok").into(),
        faux_assistant_text("ok").into(),
    ]);
    let s = spawn_test_server(cfg.clone()).await;
    let path = start(&s).await;
    let mut resp = post(&s, &format!("{path}/prompt"), json!({"message":"start"})).await;
    let old = wait_approval(&mut resp).await;
    submit(&s, &path, "interrupt", "now", "NO-WRITE")
        .await
        .error_for_status()
        .unwrap();
    let events = collect_sse_events(resp).await;
    assert!(events
        .iter()
        .any(|e| e.event == "approval_resolved" && e.data["decision"] == "interrupted"));
    // wait_approval already consumed the first request.
    assert!(!events.iter().any(|e| e.event == "approval_required"));
    assert_eq!(
        post(
            &s,
            &format!("{path}/confirm"),
            json!({"tool_call_id":"one","approval_id":old["approval_id"],"decision":"approve"})
        )
        .await
        .status(),
        409
    );
    let state = get(&s, &path).await;
    assert_eq!(state["run"]["status"], "completed");
    assert_eq!(state["pending_approvals"], json!([]));
    assert_eq!(state["run"]["usage"]["toolCalls"], 0);
    drop(s);
    tokio::task::yield_now().await;
    let log = runs(&cfg);
    let data = fs::read_to_string(&log).unwrap();
    for event in ["enqueued", "result"] {
        let index = data.find(&format!("\"event\":\"{event}\"")).unwrap();
        let cut = index + data[index..].find('\n').unwrap() + 1;
        fs::write(&log, &data[..cut]).unwrap();
        let s = spawn_test_server(cfg.clone()).await;
        let cursor = get(&s, &path).await["run"].clone();
        let done = run(&s, &path, "resume", cursor).await;
        assert_eq!(done["status"], "completed", "{done}");
        assert_eq!(done["usage"]["toolCalls"], 0);
        let snapshot = get(&s, &format!("{path}/turns/1/steps/2")).await;
        assert_eq!(
            snapshot["messages"].to_string().matches("NO-WRITE").count(),
            1
        );
        let state = get(&s, &path).await;
        assert_eq!(state["inbox"], json!([]));
        assert_eq!(state["pending_approvals"], json!([]));
        assert_eq!(count.load(Ordering::SeqCst), 0);
        drop(s);
        tokio::task::yield_now().await;
        let logs = fs::read_to_string(&log).unwrap();
        assert_eq!(logs.matches("\"event\":\"result\"").count(), 2);
    }
    faux.unregister();
}

#[tokio::test]
async fn alternating_results_are_compared_in_declaration_order_and_only_after_settlement() {
    let dir = tempdir().unwrap();
    for file in ["a", "b"] {
        fs::write(dir.path().join(file), file).unwrap();
    }
    let faux = register_faux_provider(Default::default());
    let cfg = base_config(
        dir.path().into(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    // Lexical ID order would produce AAAABBBB.
    faux.set_responses(vec![
        batch(
            (0..4)
                .flat_map(|i| [read(i, "a"), read(i + 4, "b")])
                .collect(),
        ),
        faux_assistant_text("done").into(),
        batch((0..3).map(|i| read(i, "missing")).collect()),
        faux_assistant_text("handled").into(),
    ]);
    let s = spawn_test_server(cfg.clone()).await;
    let path = start(&s).await;
    let mut first = run(
        &s,
        &path,
        "prompt",
        json!({"message":"test","budget":{"maxToolCalls":5}}),
    )
    .await;
    assert!(first["loopGuard"].is_null());
    first["extendBudget"] = json!({"maxToolCalls":8});
    drop(s);
    tokio::task::yield_now().await;
    let s = spawn_test_server(cfg).await;
    let paused = run(&s, &path, "resume", first).await;
    assert_eq!(
        paused["loopGuard"],
        json!({"kind":"alternating","period":2,"tool":"read","count":8})
    );
    let done = run(&s, &path, "resume", paused).await;
    assert_eq!(done["status"], "completed");
    assert_eq!(done["usage"]["toolCalls"], 8);
    let next = run(&s, &path, "prompt", json!({"message":"try again"})).await;
    assert_eq!(next["status"], "completed");
    let errors = get(&s, &format!("{path}/turns/2/steps/1")).await;
    assert_eq!(errors["loopGuard"]["kind"], "error", "{errors}");
    faux.unregister();
}

#[tokio::test]
async fn polling_guard_and_exact_reminder_survive_a_crash_during_the_next_request() {
    let dir = tempdir().unwrap();
    let faux = register_faux_provider(Default::default());
    let mut cfg = base_config(
        dir.path().into(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    let (tool, _, _) = RecordingTool::new("job_output");
    cfg.extra_tools.push(Arc::new(tool));
    let polls = |n: usize| {
        batch(
            (0..n)
                .map(|i| call("job_output", &format!("p{i}"), json!({"target":"job"})))
                .collect(),
        )
    };
    faux.set_responses(vec![polls(3), faux_assistant_text("lost").into(), polls(5)]);
    let s = spawn_test_server(cfg.clone()).await;
    let path = start(&s).await;
    run(&s, &path, "prompt", json!({"message":"check job"})).await;
    let step = format!("{path}/turns/1/steps/2");
    let frozen = get(&s, &step).await;
    assert!(frozen["messages"]
        .to_string()
        .contains("Loop guard: 3 calls"));
    drop(s);
    tokio::task::yield_now().await;
    let log = runs(&cfg);
    let data = fs::read_to_string(&log).unwrap();
    let index = data.rfind("\"event\":\"model_dispatch\"").unwrap();
    let cut = index + data[index..].find('\n').unwrap() + 1;
    fs::write(&log, &data[..cut]).unwrap();
    let s = spawn_test_server(cfg).await;
    let cursor = get(&s, &path).await["run"].clone();
    let paused = run(&s, &path, "resume", cursor).await;
    let replay = get(&s, &step).await;
    assert_eq!(replay["messages"], frozen["messages"]);
    assert_eq!(replay["context"], frozen["context"]);
    assert_eq!(paused["loopGuard"]["kind"], "poll");
    assert_eq!(paused["loopGuard"]["count"], 8);
    assert_eq!(paused["endReason"], "loop_guard");
    assert_eq!(
        paused["usage"],
        json!({"steps":2,"modelCalls":3,"toolCalls":8})
    );
    faux.unregister();
}

#[tokio::test]
async fn changed_read_result_and_different_paths_are_progress() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("file"), "before").unwrap();
    let faux = register_faux_provider(Default::default());
    let cfg = base_config(
        dir.path().into(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    faux.set_responses(vec![
        batch(vec![read(1, "file"), read(2, "file")]),
        batch(vec![read(3, "file")]),
        batch(
            (0..10)
                .map(|i| {
                    let name = format!("part{i}");
                    fs::write(dir.path().join(&name), "after").unwrap();
                    read(i, &name)
                })
                .collect(),
        ),
        faux_assistant_text("done").into(),
    ]);
    let s = spawn_test_server(cfg).await;
    let path = start(&s).await;
    let mut first = run(
        &s,
        &path,
        "prompt",
        json!({"message":"test","budget":{"maxSteps":1}}),
    )
    .await;
    fs::write(dir.path().join("file"), "after").unwrap();
    first["extendBudget"] = json!({"maxSteps":4});
    let done = run(&s, &path, "resume", first).await;
    assert_eq!(done["status"], "completed");
    let turns = get(&s, &format!("{path}/turns")).await;
    assert!(!turns.to_string().contains("loop_guard"));
    assert!(get(&s, &format!("{path}/turns/1/steps/2")).await["loopGuard"].is_null());
    faux.unregister();
}
