use super::recovery::{batch, call, create, get, post};
use super::*;

pub(super) async fn submit(
    s: &TestServer,
    session: &str,
    kind: &str,
    key: &str,
    message: &str,
) -> reqwest::Response {
    s.client
        .post(format!("{}{session}/{kind}", s.base_url))
        .header("Idempotency-Key", key)
        .json(&json!({"message":message,"turn":1}))
        .send()
        .await
        .unwrap()
}

async fn queue_pair(s: &TestServer, path: &str) {
    let first: Value = submit(s, path, "steer", "a", "CHANGE-42")
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let duplicate: Value = submit(s, path, "steer", "a", "CHANGE-42")
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(first, duplicate);
    assert!(first["id"].is_u64());
    assert_eq!(
        submit(s, path, "steer", "a", "different").await.status(),
        409
    );
    assert_eq!(
        submit(s, path, "follow-up", "a", "CHANGE-42")
            .await
            .status(),
        409
    );
    submit(s, path, "follow-up", "b", "NEXT-42")
        .await
        .error_for_status()
        .unwrap();
    assert_eq!(get(s, path).await["inbox"].as_array().unwrap().len(), 2);
}

async fn verify_delivery(s: &TestServer, path: &str) {
    let session = get(s, path).await;
    assert_eq!(session["run"]["status"], "completed");
    assert_eq!(session["run"]["step"], 3);
    assert_eq!(session["inbox"], json!([]));
    let history = get(s, &format!("{path}/inbox")).await;
    assert_eq!(history.as_array().unwrap().len(), 2);
    for (index, tag) in ["CHANGE-42", "NEXT-42"].iter().enumerate() {
        assert_eq!(history[index]["message"], *tag);
        assert_eq!(history[index]["consumed"], json!({"turn":1,"step":index+2}));
        assert_eq!(session["messages"].to_string().matches(tag).count(), 1);
        for step in 1..=3 {
            let snapshot = get(s, &format!("{path}/turns/1/steps/{step}")).await;
            let input = snapshot["messages"].to_string();
            assert_eq!(
                input.matches(tag).count(),
                usize::from(step >= index + 2),
                "{input}"
            );
            if step == index + 2 {
                assert_eq!(snapshot["inboxId"], history[index]["id"]);
            }
        }
    }
    let retry: Value = submit(s, path, "steer", "a", "CHANGE-42")
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(retry["consumed"], history[0]["consumed"]);
    assert_eq!(submit(s, path, "steer", "new", "late").await.status(), 409);
    assert_eq!(get(s, &format!("{path}/inbox")).await, history);
}

#[tokio::test]
async fn failed_attempts_remain_separate_and_aborted_fragments_never_enter_new_prompts() {
    let dir = tempdir().unwrap();
    let faux = register_faux_provider(Default::default());
    let cfg = base_config(
        dir.path().into(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    let s = spawn_test_server(cfg.clone()).await;
    let path = format!("/sessions/{}", create(&s).await["id"].as_str().unwrap());
    let partial = |text: &str, reason| {
        faux_assistant_message(
            vec![ContentBlock::text(text)],
            FauxAssistantMessageOptions {
                stop_reason: Some(reason),
                ..Default::default()
            },
        )
        .into()
    };
    faux.set_responses(vec![
        partial("abandoned-A", StopReason::Error),
        partial("abandoned-B", StopReason::Aborted),
        faux_assistant_text("finished").into(),
    ]);
    collect_sse_events(post(&s, &format!("{path}/prompt"), json!({"message":"first"})).await).await;
    let state = get(&s, &path).await;
    assert_eq!(state["outputs"][0]["blocks"], json!(["abandoned-A"]));
    collect_sse_events(post(&s, &format!("{path}/resume"), state["run"].clone()).await).await;
    drop(s);
    tokio::task::yield_now().await;
    let s = spawn_test_server(cfg).await;
    let state = get(&s, &path).await;
    assert_eq!(state["outputs"].as_array().unwrap().len(), 2);
    for (i, (status, text)) in [("failed", "abandoned-A"), ("aborted", "abandoned-B")]
        .into_iter()
        .enumerate()
    {
        assert_eq!(state["outputs"][i]["status"], status);
        assert_eq!(state["outputs"][i]["blocks"], json!([text]));
        assert_eq!(state["outputs"][i]["attempt"], i + 1);
    }
    collect_sse_events(
        post(
            &s,
            &format!("{path}/prompt"),
            json!({"message":"fresh prompt"}),
        )
        .await,
    )
    .await;
    let fresh = get(&s, &format!("{path}/turns/2/steps/1")).await;
    assert!(!fresh["messages"].to_string().contains("abandoned-"));
    assert_eq!(fresh["answer"]["content"][0]["text"], "finished");
    assert_eq!(fresh["outputs"], json!([]));
    faux.unregister();
}

// The child exits after receiving real SSE text but before the provider ends.
#[tokio::test]
async fn process_exit_preserves_visible_text_and_pending_inbox() {
    let parent = tempdir().unwrap();
    let child = std::env::var_os("XGBOT_DELIVERY_FIXTURE").map(PathBuf::from);
    let dir = child.as_deref().unwrap_or(parent.path());
    let faux = register_faux_provider(RegisterFauxProviderOptions {
        api: Some("delivery-crash-fixture".into()),
        tokens_per_second: child.as_ref().map(|_| 20.0),
        token_size: Some(pi_ai::FauxTokenSize {
            min: Some(100),
            max: Some(100),
        }),
        ..Default::default()
    });
    let cfg = base_config(dir.to_owned(), dir.join("sessions"), faux.get_model());
    if child.is_some() {
        faux.set_responses(vec![batch(vec![
            ContentBlock::text("第一段。"),
            ContentBlock::thinking("hidden reasoning"),
            ContentBlock::text("第二段\n🧩"),
            call(
                "read",
                "not-dispatched",
                json!({"path":"private-argument".repeat(100)}),
            ),
        ])]);
        let s = spawn_test_server(cfg).await;
        let path = format!("/sessions/{}", create(&s).await["id"].as_str().unwrap());
        let mut resp = post(&s, &format!("{path}/prompt"), json!({"message":"START-42"})).await;
        let mut decoder = SseDecoder::new();
        while let Some(chunk) = resp.chunk().await.unwrap() {
            for event in decoder.push(&chunk) {
                if event.event.as_deref() == Some("message_update") && event.data.contains("🧩") {
                    let live = get(&s, &path).await;
                    assert_eq!(live["outputs"][0]["status"], "streaming");
                    assert_eq!(
                        live["outputs"][0]["blocks"],
                        json!(["第一段。", "第二段\n🧩"])
                    );
                    queue_pair(&s, &path).await;
                    std::process::exit(79);
                }
            }
        }
        panic!("stream did not emit expected text");
    }
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "delivery::process_exit_preserves_visible_text_and_pending_inbox",
        ])
        .env("XGBOT_DELIVERY_FIXTURE", dir)
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(79));
    let item = pi_session::SessionManager::list_sessions(&cfg.sessions_dir)
        .unwrap()
        .pop()
        .unwrap();
    let log = fs::read_to_string(item.path.with_extension("runs")).unwrap();
    assert!(!log.contains("hidden reasoning") && !log.contains("private-argument"));
    let path = format!("/sessions/{}", item.id);
    let s = spawn_test_server(cfg.clone()).await;
    let state = get(&s, &path).await;
    assert_eq!(state["run"]["status"], "interrupted");
    assert_eq!(state["inbox"].as_array().unwrap().len(), 2);
    assert_eq!(state["outputs"][0]["status"], "interrupted");
    assert_eq!(
        state["outputs"][0]["blocks"],
        json!(["第一段。", "第二段\n🧩"])
    );
    let step = get(&s, &format!("{path}/turns/1/steps/1")).await;
    assert_eq!(state["outputs"], step["outputs"]);
    let expected = step["messages"].clone();
    faux.set_responses(vec![
        FauxResponseStep::from_sync(move |ctx, _, _, _| {
            assert_eq!(json!(ctx.messages), expected);
            Ok(faux_assistant_text("fresh answer"))
        }),
        faux_assistant_text("changed").into(),
        faux_assistant_text("next").into(),
    ]);
    collect_sse_events(post(&s, &format!("{path}/resume"), state["run"].clone()).await).await;
    verify_delivery(&s, &path).await;
    drop(s);
    tokio::task::yield_now().await;
    let s = spawn_test_server(cfg).await;
    let after = get(&s, &path).await;
    assert_eq!(after["outputs"], state["outputs"]);
    assert_eq!(after["outputs"][0]["attempt"], 1);
    assert!(after["messages"].to_string().contains("fresh answer"));
    assert!(!after["messages"].to_string().contains("第一段"));
    assert_eq!(faux.state().call_count, 3);
    verify_delivery(&s, &path).await;
    faux.unregister();
}

#[tokio::test]
async fn before_and_after_prepared_reopen_delivers_once_without_replaying_tools() {
    for after in [false, true] {
        let dir = tempdir().unwrap();
        let faux = register_faux_provider(Default::default());
        let mut cfg = base_config(
            dir.path().into(),
            dir.path().join("sessions"),
            faux.get_model(),
        );
        let (tool, _, count) = RecordingTool::new("gate");
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        cfg.extra_tools
            .push(Arc::new(tool.with_gate(started.clone(), release.clone())));
        faux.set_responses(vec![
            batch(vec![call("gate", "once", json!({"target":"a"}))]),
            faux_assistant_text("steered").into(),
            faux_assistant_text("next").into(),
        ]);
        let s = spawn_test_server(cfg.clone()).await;
        let path = format!("/sessions/{}", create(&s).await["id"].as_str().unwrap());
        let response = post(&s, &format!("{path}/prompt"), json!({"message":"go"})).await;
        tokio::time::timeout(Duration::from_secs(3), started.notified())
            .await
            .unwrap();
        queue_pair(&s, &path).await;
        release.notify_one();
        collect_sse_events(response).await;
        verify_delivery(&s, &path).await;
        drop(s);
        tokio::task::yield_now().await;
        // The abandoned session tree deliberately has more entries than the durable prefix.
        let log = pi_session::SessionManager::list_sessions(&cfg.sessions_dir)
            .unwrap()
            .pop()
            .unwrap()
            .path
            .with_extension("runs");
        let full = fs::read_to_string(&log).unwrap();
        let mut prefix = String::new();
        for line in full.split_inclusive('\n') {
            let record: Value = serde_json::from_str(line).unwrap();
            if record["event"] == "prepared" && record["inbox_id"].is_u64() {
                if after {
                    prefix.push_str(line);
                }
                break;
            }
            prefix.push_str(line);
        }
        assert!(prefix.len() < full.len());
        fs::write(log, prefix).unwrap();
        faux.set_responses(vec![
            faux_assistant_text("steered again").into(),
            faux_assistant_text("next again").into(),
        ]);
        let s = spawn_test_server(cfg).await;
        let state = get(&s, &path).await;
        assert!(!state["messages"].to_string().contains("NEXT-42"));
        assert_eq!(
            state["messages"].to_string().matches("CHANGE-42").count(),
            usize::from(after)
        );
        assert_eq!(
            state["inbox"].as_array().unwrap().len(),
            if after { 1 } else { 2 }
        );
        collect_sse_events(post(&s, &format!("{path}/resume"), state["run"].clone()).await).await;
        verify_delivery(&s, &path).await;
        assert_eq!(count.load(Ordering::SeqCst), 1);
        faux.unregister();
    }
}
