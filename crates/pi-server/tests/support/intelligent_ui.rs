//! TDD integration tests for Intelligent UI backend support:
//! - Sidecar `.ui.json` persistence across restarts & clean deletion
//! - Stable `(turn, step, attempt)` answer scopes exposed on `GET /sessions/{id}`
//! - Attempt-scoped UI state isolation & zero `.jsonl` transcript pollution
//! - Input validation (scopeKey format, prototype keys, payload size cap)
//! - Opt-in `enableUi` session capability without breaking default/legacy sessions
use super::budget::{run, start};
use super::recovery::{create, get};
use super::*;

#[tokio::test]
async fn ui_state_persists_across_restart_isolates_attempts_and_cleans_up_on_delete() {
    let dir = tempdir().unwrap();
    let faux = register_faux_provider(Default::default());
    let cfg = base_config(
        dir.path().into(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    faux.set_responses(vec![faux_assistant_text(
        "计划如下：\n```xg-ui\n{\"version\":1,\"id\":\"report-plan\",\"children\":[{\"type\":\"slider\",\"id\":\"batchSize\",\"min\":4,\"max\":16,\"value\":8}]}\n```\n请核对。",
    )
    .into()]);

    let s = spawn_test_server(cfg.clone()).await;
    let created: Value = s
        .client
        .post(format!("{}/sessions", s.base_url))
        .json(&json!({"enableUi": true}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sid = created["id"].as_str().unwrap().to_string();
    let session_file = PathBuf::from(created["session_file"].as_str().unwrap());
    let ui_file = session_file.with_extension("ui.json");
    let path = format!("/sessions/{sid}");

    let done = run(&s, &path, "prompt", json!({"message": "生成批处理计划"})).await;
    assert_eq!(done["status"], "completed");

    let snap = get(&s, &path).await;
    assert_eq!(snap["enableUi"], true);
    assert_eq!(snap["uiState"], json!({}));
    let scopes = snap["answerScopes"].as_array().expect("answerScopes array");
    assert_eq!(scopes.len(), 1, "{scopes:?}");
    assert_eq!(scopes[0]["turn"], 1);
    assert_eq!(scopes[0]["step"], 1);
    assert_eq!(scopes[0]["attempt"], 1);
    assert!(scopes[0]["timestamp"].as_u64().is_some());

    // Persist user slider adjustment for attempt 1
    let put1 = s
        .client
        .put(format!("{}{path}/ui-state", s.base_url))
        .json(&json!({
            "scopeKey": "1:1:1:report-plan",
            "state": { "batchSize": 13 }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(put1.status(), 200);
    assert!(ui_file.exists(), "ui.json sidecar should be written");

    // Persist an independent value for attempt 2 (regenerated attempt isolation)
    let put2 = s
        .client
        .put(format!("{}{path}/ui-state", s.base_url))
        .json(&json!({
            "scopeKey": "1:1:2:report-plan",
            "state": { "batchSize": 6 }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(put2.status(), 200);

    // Restart server and verify durable recovery + attempt isolation + zero transcript pollution
    drop(s);
    tokio::task::yield_now().await;
    let s = spawn_test_server(cfg).await;

    let restored = get(&s, &path).await;
    assert_eq!(restored["enableUi"], true);
    assert_eq!(restored["uiState"]["1:1:1:report-plan"]["batchSize"], 13);
    assert_eq!(restored["uiState"]["1:1:2:report-plan"]["batchSize"], 6);
    assert_eq!(restored["answerScopes"][0]["attempt"], 1);
    let via_endpoint = get(&s, &format!("{path}/ui-state")).await;
    assert_eq!(via_endpoint, restored["uiState"]);

    // UI state must NEVER pollute `.jsonl` conversation transcript
    let jsonl = fs::read_to_string(&session_file).unwrap();
    assert!(!jsonl.contains("\"batchSize\":13"));

    // Clearing a single scope works
    let clear = s
        .client
        .put(format!("{}{path}/ui-state", s.base_url))
        .json(&json!({
            "scopeKey": "1:1:2:report-plan",
            "state": null
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(clear.status(), 200);
    let after_clear = get(&s, &format!("{path}/ui-state")).await;
    assert!(after_clear.get("1:1:2:report-plan").is_none());
    assert_eq!(after_clear["1:1:1:report-plan"]["batchSize"], 13);

    // DELETE /sessions/{id} removes `.ui.json` sidecar too
    let del = s
        .client
        .delete(format!("{}{path}", s.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(del.status(), 200);
    assert!(!ui_file.exists(), "ui.json sidecar should be deleted");
    faux.unregister();
}

#[tokio::test]
async fn ui_state_validates_scope_keys_blocks_proto_keys_and_enforces_size_limit() {
    let dir = tempdir().unwrap();
    let faux = register_faux_provider(Default::default());
    let cfg = base_config(
        dir.path().into(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    let s = spawn_test_server(cfg).await;
    let enabled: Value = s
        .client
        .post(format!("{}/sessions", s.base_url))
        .json(&json!({"enableUi": true}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let path = format!("/sessions/{}", enabled["id"].as_str().unwrap());

    for bad in [
        json!({"scopeKey": "", "state": {"a": 1}}),
        json!({"scopeKey": "../escape", "state": {"a": 1}}),
        json!({"scopeKey": "not-four-parts", "state": {"a": 1}}),
        json!({"scopeKey": "1:1:1:__proto__", "state": {"a": 1}}),
        json!({"scopeKey": "1:1:1:ok", "state": {"__proto__": {"polluted": true}}}),
        json!({"scopeKey": "1:1:1:ok", "state": "not-an-object"}),
    ] {
        let resp = s
            .client
            .put(format!("{}{path}/ui-state", s.base_url))
            .json(&bad)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400, "payload should fail validation: {bad}");
    }

    // Oversized payload (> 128 KiB) must be rejected
    let huge = "x".repeat(140 * 1024);
    let resp = s
        .client
        .put(format!("{}{path}/ui-state", s.base_url))
        .json(&json!({"scopeKey": "1:1:1:big", "state": {"blob": huge}}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
    faux.unregister();
}

#[tokio::test]
async fn enable_ui_opt_in_injects_protocol_without_affecting_default_or_legacy_sessions() {
    let dir = tempdir().unwrap();
    let faux = register_faux_provider(Default::default());
    let cfg = base_config(
        dir.path().into(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    let captured = Arc::new(Mutex::new(Vec::<String>::new()));
    let cap1 = captured.clone();
    let cap2 = captured.clone();
    faux.set_responses(vec![
        FauxResponseStep::from_sync(move |ctx, _, _, _| {
            cap1.lock().unwrap().push(json!(ctx.messages).to_string());
            Ok(faux_assistant_text("plain"))
        }),
        FauxResponseStep::from_sync(move |ctx, _, _, _| {
            cap2.lock().unwrap().push(json!(ctx.messages).to_string());
            Ok(faux_assistant_text("interactive"))
        }),
    ]);

    let s = spawn_test_server(cfg.clone()).await;

    // Session A: default (enableUi omitted -> false)
    let sid_a = create(&s).await["id"].as_str().unwrap().to_string();
    let path_a = format!("/sessions/{sid_a}");
    assert_eq!(get(&s, &path_a).await["enableUi"], false);
    run(&s, &path_a, "prompt", json!({"message": "hello"})).await;

    // Session B: opt-in enableUi: true
    let created_b: Value = s
        .client
        .post(format!("{}/sessions", s.base_url))
        .json(&json!({"enableUi": true}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sid_b = created_b["id"].as_str().unwrap().to_string();
    let path_b = format!("/sessions/{sid_b}");
    assert_eq!(get(&s, &path_b).await["enableUi"], true);
    run(&s, &path_b, "prompt", json!({"message": "plan"})).await;

    let prompts = captured.lock().unwrap().clone();
    assert_eq!(prompts.len(), 2);
    assert!(
        !prompts[0].contains("<intelligent_ui>"),
        "default session must stay untouched"
    );
    assert!(
        prompts[1].contains("<intelligent_ui>") && prompts[1].contains("xg-ui"),
        "enableUi session must receive declarative UI capability instructions"
    );

    // Both sessions reopen cleanly after restart with zero 409 conflicts
    drop(s);
    tokio::task::yield_now().await;
    let s = spawn_test_server(cfg).await;
    assert_eq!(get(&s, &path_a).await["enableUi"], false);
    assert_eq!(get(&s, &path_b).await["enableUi"], true);
    faux.unregister();
}

#[tokio::test]
async fn disabled_ui_rejects_writes_and_bad_preferences_do_not_block_history() {
    let dir = tempdir().unwrap();
    let faux = register_faux_provider(Default::default());
    let cfg = base_config(
        dir.path().into(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    let s = spawn_test_server(cfg.clone()).await;
    let off = start(&s).await;
    let write = json!({"scopeKey":"1:1:1:card","state":{"a":1}});
    let response = s
        .client
        .put(format!("{}{off}/ui-state", s.base_url))
        .json(&write)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    let created: Value = s
        .client
        .post(format!("{}/sessions", s.base_url))
        .json(&json!({"enableUi":true}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let path = format!("/sessions/{}", created["id"].as_str().unwrap());
    let file = PathBuf::from(created["session_file"].as_str().unwrap()).with_extension("ui.json");
    faux.set_responses(vec![faux_assistant_text("saved answer").into()]);
    run(&s, &path, "prompt", json!({"message":"read"})).await;
    drop(s);
    fs::write(&file, "{").unwrap();
    let s = spawn_test_server(cfg).await;
    let snap = get(&s, &path).await;
    assert!(snap["messages"].to_string().contains("saved answer"));
    assert_eq!(snap["uiState"], json!({}));
    assert_eq!(snap["uiStateUnavailable"], true);
    let response = s
        .client
        .put(format!("{}{path}/ui-state", s.base_url))
        .json(&write)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 409);
    assert_eq!(fs::read_to_string(&file).unwrap(), "{");

    let url = format!("{}{path}/ui-state", s.base_url);
    assert_eq!(s.client.delete(&url).send().await.unwrap().status(), 200);
    assert_eq!(get(&s, &path).await["uiStateUnavailable"], false);
    assert!(fs::read_dir(file.parent().unwrap())
        .unwrap()
        .flatten()
        .any(|f| {
            f.file_name().to_string_lossy().ends_with(".bak")
                && fs::read_to_string(f.path()).unwrap() == "{"
        }));
    assert_eq!(
        s.client
            .put(&url)
            .json(&write)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    // A second page with a stale warning must never clear a healthy store.
    assert_eq!(s.client.delete(&url).send().await.unwrap().status(), 409);
    assert_eq!(get(&s, &path).await["uiState"]["1:1:1:card"]["a"], 1);
    faux.unregister();
}

#[tokio::test]
async fn continuation_keeps_original_answer_scope_across_journal_replay() {
    let dir = tempdir().unwrap();
    let faux = register_faux_provider(Default::default());
    let cfg = base_config(
        dir.path().into(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    let s = spawn_test_server(cfg.clone()).await;
    let path = start(&s).await;
    faux.set_responses(vec![
        faux_assistant_message(
            vec![ContentBlock::text("plan")],
            FauxAssistantMessageOptions {
                stop_reason: Some(StopReason::Length),
                ..Default::default()
            },
        )
        .into(),
        faux_assistant_text("done").into(),
    ]);
    run(&s, &path, "prompt", json!({"message":"test"})).await;
    let initial = get(&s, &path).await["answerScopes"][0].clone();
    assert_eq!(initial["attempt"], 1);
    run(
        &s,
        &path,
        "resume",
        json!({"turn":1,"step":1,"attempt":1,"action":"continue"}),
    )
    .await;
    drop(s);
    let s = spawn_test_server(cfg).await;
    let after = get(&s, &path).await;
    assert_eq!(after["answerScopes"][0], initial);
    assert_eq!(after["answerScopes"][1]["step"], 2);
    faux.unregister();
}

#[tokio::test]
async fn disjoint_ui_edits_merge_but_same_field_conflicts_and_replays_are_safe() {
    let dir = tempdir().unwrap();
    let faux = register_faux_provider(Default::default());
    let s = spawn_test_server(base_config(
        dir.path().into(),
        dir.path().join("sessions"),
        faux.get_model(),
    ))
    .await;
    let session: Value = s
        .client
        .post(format!("{}/sessions", s.base_url))
        .json(&json!({"enableUi":true}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let url = format!(
        "{}/sessions/{}/ui-state",
        s.base_url,
        session["id"].as_str().unwrap()
    );
    let put = |state: Value, expected: Value| {
        s.client
            .put(&url)
            .json(&json!({"scopeKey":"1:1:1:p","state":state,"expected":expected}))
            .send()
    };
    assert_eq!(
        put(json!({"size":9}), json!({})).await.unwrap().status(),
        200
    );
    let result: Value = put(json!({"note":"ok"}), json!({}))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(result["1:1:1:p"], json!({"size":9,"note":"ok"}));
    assert_eq!(
        put(json!({"size":9}), json!({})).await.unwrap().status(),
        200
    );
    assert_eq!(
        put(json!({"size":3}), json!({})).await.unwrap().status(),
        409
    );
    let result: Value = put(json!({}), json!({"note":"ok"}))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(result["1:1:1:p"], json!({"size":9}));
    faux.unregister();
}

#[tokio::test]
async fn cas_distinguishes_null_from_absent_rolls_back_partial_conflicts_and_replays_deletes() {
    let dir = tempdir().unwrap();
    let faux = register_faux_provider(Default::default());
    let s = spawn_test_server(base_config(
        dir.path().into(),
        dir.path().join("sessions"),
        faux.get_model(),
    ))
    .await;
    let session: Value = s
        .client
        .post(format!("{}/sessions", s.base_url))
        .json(&json!({"enableUi": true}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let url = format!(
        "{}/sessions/{}/ui-state",
        s.base_url,
        session["id"].as_str().unwrap()
    );
    let sidecar = PathBuf::from(session["session_file"].as_str().unwrap()).with_extension("ui.json");

    // 1. Explicit null is persisted distinctly from field absence
    let r = s
        .client
        .put(&url)
        .json(&json!({"scopeKey":"1:1:1:tbl","expected":{},"state":{"selected":null,"size":8}}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    // Stale client expecting absent ({}) must conflict against explicit null
    let r = s
        .client
        .put(&url)
        .json(&json!({"scopeKey":"1:1:1:tbl","expected":{},"state":{"selected":"row-1"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 409);
    // Client expecting explicit null succeeds
    let r = s
        .client
        .put(&url)
        .json(&json!({"scopeKey":"1:1:1:tbl","expected":{"selected":null},"state":{"selected":"row-1"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);

    // 2. Partial conflict atomicity: matching field ('size') must NOT mutate when sibling ('selected') conflicts
    let r = s
        .client
        .put(&url)
        .json(&json!({
            "scopeKey":"1:1:1:tbl",
            "expected":{"size":8,"selected":"stale"},
            "state":{"size":99,"selected":"row-2"}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 409);
    let snap: Value = s.client.get(&url).send().await.unwrap().json().await.unwrap();
    assert_eq!(snap["1:1:1:tbl"], json!({"selected":"row-1","size":8}));

    // 3. Replaying a CAS field deletion is idempotent and removes empty sidecar
    let del = json!({"scopeKey":"1:1:1:tbl","expected":{"selected":"row-1","size":8},"state":{}});
    assert_eq!(s.client.put(&url).json(&del).send().await.unwrap().status(), 200);
    assert_eq!(s.client.put(&url).json(&del).send().await.unwrap().status(), 200);
    assert!(!sidecar.exists());
    faux.unregister();
}

#[tokio::test]
async fn concurrent_disjoint_cas_merges_preserve_all_fields_and_enforce_scope_key_cap() {
    let dir = tempdir().unwrap();
    let faux = register_faux_provider(Default::default());
    let cfg = base_config(
        dir.path().into(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    let s = spawn_test_server(cfg.clone()).await;
    let session: Value = s
        .client
        .post(format!("{}/sessions", s.base_url))
        .json(&json!({"enableUi": true}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sid = session["id"].as_str().unwrap().to_string();
    let url = format!("{}/sessions/{sid}/ui-state", s.base_url);

    // 16 concurrent disjoint field writes must all merge with zero lost updates
    let futs = (0..16).map(|i| {
        let client = s.client.clone();
        let url = url.clone();
        async move {
            client
                .put(&url)
                .json(&json!({"scopeKey":"1:1:1:par","expected":{},"state":{format!("f{i}"): i}}))
                .send()
                .await
                .unwrap()
                .status()
        }
    });
    for status in futures_util::future::join_all(futs).await {
        assert_eq!(status, 200);
    }

    // Disjoint merge pushing a scope past 64 keys must fail atomically (400) keeping existing 40 keys
    let batch1: serde_json::Map<String, Value> = (0..40).map(|i| (format!("k{i}"), json!(i))).collect();
    let batch2: serde_json::Map<String, Value> = (0..30).map(|i| (format!("m{i}"), json!(i))).collect();
    assert_eq!(
        s.client
            .put(&url)
            .json(&json!({"scopeKey":"1:1:1:cap","expected":{},"state":batch1}))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        s.client
            .put(&url)
            .json(&json!({"scopeKey":"1:1:1:cap","expected":{},"state":batch2}))
            .send()
            .await
            .unwrap()
            .status(),
        400
    );

    // Restart and verify all 16 concurrent writes + 40 intact keys survived durably
    drop(s);
    tokio::task::yield_now().await;
    let s = spawn_test_server(cfg).await;
    let restored = get(&s, &format!("/sessions/{sid}/ui-state")).await;
    for i in 0..16 {
        assert_eq!(restored["1:1:1:par"][format!("f{i}")], i);
    }
    assert_eq!(restored["1:1:1:cap"].as_object().unwrap().len(), 40);
    faux.unregister();
}

#[tokio::test]
async fn poisoned_or_oversized_sidecar_degrades_safely_without_blocking_session_read() {
    let dir = tempdir().unwrap();
    let faux = register_faux_provider(Default::default());
    let cfg = base_config(
        dir.path().into(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    let s = spawn_test_server(cfg.clone()).await;
    let created: Value = s
        .client
        .post(format!("{}/sessions", s.base_url))
        .json(&json!({"enableUi": true}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sid = created["id"].as_str().unwrap().to_string();
    let sidecar = PathBuf::from(created["session_file"].as_str().unwrap()).with_extension("ui.json");
    drop(s);

    // Case 1: __proto__ key planted on disk
    let evil = r#"{"1:1:1:p":{"__proto__":{"polluted":true}}}"#;
    fs::write(&sidecar, evil).unwrap();
    let s = spawn_test_server(cfg.clone()).await;
    let snap = get(&s, &format!("/sessions/{sid}")).await;
    assert_eq!(snap["uiStateUnavailable"], true);
    assert_eq!(snap["uiState"], json!({}));
    let url = format!("{}/sessions/{sid}/ui-state", s.base_url);
    assert_eq!(
        s.client
            .put(&url)
            .json(&json!({"scopeKey":"1:1:1:p","state":{"a":1}}))
            .send()
            .await
            .unwrap()
            .status(),
        409
    );
    assert_eq!(fs::read_to_string(&sidecar).unwrap(), evil);
    assert_eq!(s.client.delete(&url).send().await.unwrap().status(), 200);
    drop(s);

    // Case 2: Oversized > 128 KiB sidecar on disk
    fs::write(
        &sidecar,
        format!(r#"{{"1:1:1:p":{{"blob":"{}"}}}}"#, "x".repeat(135 * 1024)),
    )
    .unwrap();
    let s = spawn_test_server(cfg).await;
    let snap = get(&s, &format!("/sessions/{sid}")).await;
    assert_eq!(snap["uiStateUnavailable"], true);
    faux.unregister();
}
