//! Real HTTP adapter against a local provider. A faux agent response alone
//! cannot catch retries hidden underneath the provider's stream.
use super::recovery::{create, get, post};
use super::*;
use axum::{
    body::Body,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing, Json, Router,
};
use pi_server::{Extension, PreStep, RequestError, SessionHooks};

enum Reply {
    Error(u16, &'static str),
    DropAfterText(Arc<Notify>),
    Empty,
    Ok,
}
struct Provider {
    requests: Arc<Mutex<Vec<Value>>>,
    cfg: ServerConfig,
    task: tokio::task::JoinHandle<()>,
    _root: tempfile::TempDir,
}

impl Drop for Provider {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn chunk(text: &str, finish: Option<&str>) -> String {
    let data = json!({"id":"local","object":"chat.completion.chunk","choices":[
        {"index":0,"delta":{"role":"assistant","content":text},"finish_reason":finish}
    ]});
    format!("data: {data}\n\n")
}

async fn provider(replies: Vec<Reply>) -> Provider {
    let replies = Arc::new(Mutex::new(std::collections::VecDeque::from(replies)));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let inputs = requests.clone();
    let app = Router::new().route(
        "/v1/{*path}",
        routing::post(move |Json(req): Json<Value>| {
            inputs.lock().unwrap().push(req["messages"].clone());
            let reply = replies.lock().unwrap().pop_front();
            async move {
                match reply {
                    Some(Reply::Error(code, wait)) => (
                        StatusCode::from_u16(code).unwrap(),
                        [("retry-after-ms", wait)],
                        Json(json!({"error":{"message":"server busy"}})),
                    )
                        .into_response(),
                    Some(Reply::DropAfterText(release)) => {
                        let stream = futures_util::stream::once(async {
                            Ok::<_, std::io::Error>(chunk("OLD_FRAGMENT", None))
                        })
                        .chain(futures_util::stream::once(async move {
                            release.notified().await;
                            Err(std::io::Error::other("disconnected"))
                        }));
                        Response::builder()
                            .header("content-type", "text/event-stream")
                            .body(Body::from_stream(stream))
                            .unwrap()
                    }
                    Some(Reply::Empty) => (
                        [("content-type", "text/event-stream")],
                        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
                    ).into_response(),
                    Some(Reply::Ok) => (
                        [("content-type", "text/event-stream")],
                        chunk("FINAL_TEXT", Some("stop")) + "data: [DONE]\n\n",
                    )
                        .into_response(),
                    None => StatusCode::BAD_REQUEST.into_response(),
                }
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut model = pi_server::default_deepseek_anthropic_model();
    model.api = "openai-completions".into();
    model.provider = "openai".into();
    model.id = "mock-local".into();
    model.base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    model.compat = None;
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let root = tempdir().unwrap();
    let cfg = base_config(root.path().into(), root.path().join("sessions"), model);
    Provider {
        cfg,
        requests,
        task,
        _root: root,
    }
}

async fn begin(s: &TestServer, cap: u64) -> (String, reqwest::Response) {
    let path = format!("/sessions/{}", create(s).await["id"].as_str().unwrap());
    let resp = post(
        s,
        &format!("{path}/prompt"),
        json!({"message":"test","budget":{"maxSteps":1,"maxModelCalls":cap}}),
    )
    .await;
    assert_eq!(resp.status(), 200);
    (path, resp)
}

async fn wait_for(resp: &mut reqwest::Response, name: &str, contains: &str) {
    let mut decoder = SseDecoder::new();
    let mut seen = Vec::new();
    while let Some(chunk) = resp.chunk().await.unwrap() {
        for event in decoder.push(&chunk) {
            if event.event.as_deref() == Some(name) && event.data.contains(contains) {
                return;
            }
            seen.push(event.event);
        }
    }
    panic!("missing {name}: {seen:?}");
}

struct Observe(Arc<Mutex<Vec<(usize, u32, bool)>>>);
impl SessionHooks for Observe {
    fn pre_step(&self, p: &PreStep) -> Option<String> {
        self.0.lock().unwrap().push((p.step, p.attempt, p.retry));
        None
    }
}

#[tokio::test]
async fn http_retries_are_admitted_individually_and_use_one_frozen_step() {
    let mock = provider(vec![
        Reply::Error(429, "12"),
        Reply::Error(503, "16"),
        Reply::Ok,
    ])
    .await;
    let seen = Arc::new(Mutex::new(vec![]));
    let observations = seen.clone();
    let ext = Extension::new("observe", "1").on_session(move |_| Observe(observations.clone()));
    let s = spawn_state(AppState::with_extensions(mock.cfg.clone(), [ext]).unwrap()).await;
    let (path, resp) = begin(&s, 3).await;
    let events = collect_sse_events(resp).await;
    let state = get(&s, &path).await;
    let cursor = &state["run"];
    assert_eq!(cursor["status"], "completed", "{cursor}");
    assert_eq!(
        cursor["usage"],
        json!({"steps":1,"modelCalls":3,"toolCalls":0})
    );
    assert_eq!(cursor["attempt"], 3);
    assert_eq!(
        *seen.lock().unwrap(),
        [(1, 1, false), (1, 2, true), (1, 3, true)]
    );
    assert_eq!(events.iter().filter(|e| e.event == "step_start").count(), 1);
    assert_eq!(
        events.iter().filter(|e| e.event == "attempt_start").count(),
        2
    );
    let step = get(&s, &format!("{path}/turns/1/steps/1")).await;
    assert_eq!(
        step["autoRetries"],
        json!([{"attempt":1,"status":429,"delayMs":12},{"attempt":2,"status":503,"delayMs":16}])
    );
    assert_eq!(step["failedAttempts"].as_array().unwrap().len(), 2);
    assert_eq!(step["failedAttempts"][0]["attempt"], 1);
    assert_eq!(step["failedAttempts"][1]["attempt"], 2);
    assert_eq!(step["failedAttempts"][1]["stopReason"], "error");
    let requests = mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert!(requests.windows(2).all(|p| p[0] == p[1]));
    assert!(!state["messages"].to_string().contains("server busy"));
}

#[tokio::test]
async fn transport_cannot_retry_past_budget_or_on_auth_failure() {
    for (code, expected) in [(429, "paused"), (401, "failed"), (400, "failed")] {
        let mock = provider(vec![Reply::Error(code, "1"), Reply::Ok]).await;
        let s = spawn_test_server(mock.cfg.clone()).await;
        let (path, resp) = begin(&s, 1).await;
        collect_sse_events(resp).await;
        let cursor = get(&s, &path).await["run"].clone();
        assert_eq!(cursor["status"], expected, "{cursor}");
        assert_eq!(mock.requests.lock().unwrap().len(), 1);
        assert_eq!(cursor["attempt"], 1);
        if code == 429 {
            assert_eq!(cursor["pause"]["reason"], "max_model_calls");
        }
    }
}

#[tokio::test]
async fn pause_after_text_and_disconnect_never_reissues_in_background() {
    let release = Arc::new(Notify::new());
    let mock = provider(vec![Reply::DropAfterText(release.clone()), Reply::Ok]).await;
    let s = spawn_test_server(mock.cfg.clone()).await;
    let (path, mut resp) = begin(&s, 1).await;
    wait_for(&mut resp, "message_update", "OLD_FRAGMENT").await;
    post(&s, &format!("{path}/pause"), json!({"turn":1}))
        .await
        .error_for_status()
        .unwrap();
    release.notify_one();
    collect_sse_events(resp).await;
    let state = get(&s, &path).await;
    assert_eq!(mock.requests.lock().unwrap().len(), 1);
    assert_eq!(state["run"]["status"], "paused", "{}", state["run"]);
    assert_eq!(state["outputs"][0]["blocks"], json!(["OLD_FRAGMENT"]));
    drop(s);
    tokio::task::yield_now().await;
    let s = spawn_test_server(mock.cfg.clone()).await;
    let mut cursor = get(&s, &path).await["run"].clone();
    cursor["extendBudget"] = json!({"maxModelCalls":2});
    collect_sse_events(post(&s, &format!("{path}/resume"), cursor).await).await;
    let done = get(&s, &path).await;
    assert_eq!(done["run"]["status"], "completed");
    assert_eq!(done["run"]["usage"]["modelCalls"], 2);
    assert_eq!(done["outputs"], state["outputs"]);
    assert!(done["messages"].to_string().contains("FINAL_TEXT"));
    assert!(!done["messages"].to_string().contains("OLD_FRAGMENT"));
    let requests = mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0], requests[1]);
}

#[tokio::test]
async fn backoff_is_interruptible_by_pause_and_abort() {
    for (action, expected) in [("pause", "paused"), ("abort", "aborted")] {
        let mock = provider(vec![Reply::Error(503, "30000"), Reply::Ok]).await;
        let s = spawn_test_server(mock.cfg.clone()).await;
        let (path, mut resp) = begin(&s, 3).await;
        wait_for(&mut resp, "retry_wait", "30000").await;
        post(&s, &format!("{path}/{action}"), json!({"turn":1}))
            .await
            .error_for_status()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), collect_sse_events(resp))
            .await
            .unwrap();
        let cursor = get(&s, &path).await["run"].clone();
        assert_eq!(cursor["status"], expected, "{cursor}");
        assert_eq!(mock.requests.lock().unwrap().len(), 1);
        assert_eq!(cursor["usage"]["modelCalls"], 1);
    }
}

struct StopRetry;
impl SessionHooks for StopRetry {
    fn request_error(&self, e: &RequestError) -> Option<String> {
        (e.status == Some(503) && e.transient && !e.partial).then(|| "inspect provider".into())
    }
}
#[tokio::test]
async fn extension_can_pause_before_backoff() {
    let mock = provider(vec![Reply::Error(503, "1"), Reply::Ok]).await;
    let ext = Extension::new("policy", "1").on_session(|_| StopRetry);
    let s = spawn_state(AppState::with_extensions(mock.cfg.clone(), [ext]).unwrap()).await;
    let (path, resp) = begin(&s, 2).await;
    collect_sse_events(resp).await;
    let cursor = get(&s, &path).await["run"].clone();
    assert_eq!(
        cursor["pause"],
        json!({"reason":"request_error","detail":"policy: inspect provider"})
    );
    assert_eq!(mock.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn auto_retry_limit_is_logical_step_scoped_across_restart() {
    let mock = provider(vec![
        Reply::Error(503, "1"),
        Reply::Error(503, "1"),
        Reply::Error(503, "1"),
        Reply::Error(503, "1"),
        Reply::Ok,
    ])
    .await;
    let s = spawn_test_server(mock.cfg.clone()).await;
    let (path, resp) = begin(&s, 9).await;
    collect_sse_events(resp).await;
    let failed = get(&s, &path).await["run"].clone();
    assert_eq!(failed["status"], "failed");
    assert_eq!(failed["usage"]["modelCalls"], 3);
    drop(s);
    tokio::task::yield_now().await;
    let s = spawn_test_server(mock.cfg.clone()).await;
    let events = collect_sse_events(post(&s, &format!("{path}/resume"), failed).await).await;
    assert!(!events.iter().any(|e| e.event == "retry_wait"));
    let failed = get(&s, &path).await["run"].clone();
    assert_eq!(failed["status"], "failed");
    assert_eq!(failed["usage"]["modelCalls"], 4);
    assert_eq!(mock.requests.lock().unwrap().len(), 4);
    collect_sse_events(post(&s, &format!("{path}/resume"), failed).await).await;
    let done = get(&s, &path).await["run"].clone();
    assert_eq!(done["status"], "completed");
    assert_eq!(
        done["usage"],
        json!({"steps":1,"modelCalls":5,"toolCalls":0})
    );
}

#[tokio::test]
async fn partial_text_blocks_automatic_regeneration_even_with_spare_budget() {
    let release = Arc::new(Notify::new());
    let mock = provider(vec![Reply::DropAfterText(release.clone()), Reply::Ok]).await;
    let s = spawn_test_server(mock.cfg.clone()).await;
    let (path, mut resp) = begin(&s, 4).await;
    wait_for(&mut resp, "message_update", "OLD_FRAGMENT").await;
    release.notify_one();
    let events = collect_sse_events(resp).await;
    assert!(!events.iter().any(|ev| ev.event == "retry_wait"));
    let state = get(&s, &path).await;
    assert_eq!(state["run"]["status"], "failed");
    assert_eq!(mock.requests.lock().unwrap().len(), 1);
    assert_eq!(state["outputs"][0]["blocks"], json!(["OLD_FRAGMENT"]));
}

#[tokio::test]
async fn auto_retry_does_not_replay_a_completed_effect_or_claim_new_steering() {
    let dir = tempdir().unwrap();
    let faux = register_faux_provider(Default::default());
    let mut cfg = base_config(
        dir.path().into(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    let (tool, _, calls) = RecordingTool::new("record");
    cfg.extra_tools.push(Arc::new(tool));
    let inputs = Arc::new(Mutex::new(Vec::new()));
    let capture = inputs.clone();
    let replay = inputs.clone();
    faux.set_responses(vec![
        super::recovery::batch(vec![super::recovery::call(
            "record",
            "one",
            json!({"target":"ok"}),
        )]),
        FauxResponseStep::from_sync(move |ctx, _, _, _| {
            capture.lock().unwrap().push(ctx.clone());
            Err("stream read error".into())
        }),
        FauxResponseStep::from_sync(move |ctx, _, _, _| {
            replay.lock().unwrap().push(ctx.clone());
            Ok(faux_assistant_text("second"))
        }),
        faux_assistant_text("third").into(),
    ]);
    let s = spawn_test_server(cfg).await;
    let path = format!("/sessions/{}", create(&s).await["id"].as_str().unwrap());
    let mut resp = post(&s, &format!("{path}/prompt"), json!({"message":"effect"})).await;
    wait_for(&mut resp, "retry_wait", "delayMs").await;
    post(
        &s,
        &format!("{path}/steer"),
        json!({"message":"new direction","turn":1}),
    )
    .await
    .error_for_status()
    .unwrap();
    collect_sse_events(resp).await;
    let done = get(&s, &path).await;
    assert_eq!(done["run"]["status"], "completed");
    assert_eq!(
        done["run"]["usage"],
        json!({"steps":3,"modelCalls":4,"toolCalls":1})
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        get(&s, &format!("{path}/inbox")).await[0]["consumed"],
        json!({"turn":1,"step":3})
    );
    let contexts = inputs.lock().unwrap();
    assert_eq!(contexts.len(), 2);
    assert_eq!(contexts[0], contexts[1]);
    faux.unregister();
}

#[tokio::test]
async fn all_builtin_adapters_obey_the_last_dispatch_limit() {
    for (api, provider_name) in [
        ("openai-completions", "openai"),
        ("openai-responses", "openai"),
        ("anthropic-messages", "deepseek"),
    ] {
        let mut mock = provider(vec![Reply::Error(503, "1"), Reply::Ok]).await;
        mock.cfg.default_model.provider = provider_name.into();
        mock.cfg.default_model.api = api.into();
        let s = spawn_test_server(mock.cfg.clone()).await;
        let (path, resp) = begin(&s, 1).await;
        collect_sse_events(resp).await;
        let cursor = get(&s, &path).await["run"].clone();
        assert_eq!(mock.requests.lock().unwrap().len(), 1, "{api} {cursor}");
        assert_eq!(
            cursor["pause"]["reason"], "max_model_calls",
            "{api} {cursor}"
        );
    }
}

#[tokio::test]
async fn empty_stop_is_a_failed_attempt_not_a_successful_turn() {
    let mock = provider(vec![Reply::Empty, Reply::Ok]).await;
    let s = spawn_test_server(mock.cfg.clone()).await;
    let (path, resp) = begin(&s, 2).await;
    collect_sse_events(resp).await;
    let cursor = get(&s, &path).await["run"].clone();
    assert_eq!(cursor["status"], "completed", "{cursor}");
    assert_eq!(cursor["attempt"], 2);
    assert_eq!(cursor["usage"]["modelCalls"], 2);
    let step = get(&s, &format!("{path}/turns/1/steps/1")).await;
    assert_eq!(step["failedAttempts"].as_array().unwrap().len(), 1);
}
