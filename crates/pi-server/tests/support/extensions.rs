use super::recovery::{batch, call, create, get, post};
use super::*;
use pi_server::{Decision, Extension, Invocation, ServerError, ServerEvent, SessionHooks};

fn tool(name: &str) -> Arc<dyn AgentTool> {
    Arc::new(RecordingTool::new(name).0)
}

#[test]
fn registration_rejects_ambiguous_names() {
    let plugin = || Extension::new("records", "1");
    for extensions in [
        vec![plugin(), plugin()],
        vec![Extension::new("", "1")],
        vec![Extension::new("records", "")],
        vec![plugin().tool(tool("read"))],
        vec![plugin().require_approval("unknown")],
        vec![plugin().tool(tool("tool_hub"))],
        vec![plugin().discoverable("demo", tool("web_search"))],
        vec![
            plugin().tool(tool("record")),
            Extension::new("other", "1").discoverable("demo", tool("record")),
        ],
    ] {
        assert!(matches!(
            AppState::with_extensions(ServerConfig::default(), extensions),
            Err(ServerError::BadRequest(_))
        ));
    }
}

#[tokio::test]
async fn resources_are_visible_through_the_existing_server() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("resources");
    let skill = root.join("record-lookup");
    fs::create_dir_all(&skill).unwrap();
    fs::write(
        skill.join("SKILL.md"),
        "---\nname: record-lookup\ndescription: Look up a record.\n---\n# Lookup\n",
    )
    .unwrap();
    let ext = Extension::new("records", "2")
        .skill_dir(root)
        .tool(tool("record"))
        .require_approval("record")
        .discoverable("demo", tool("lookup"));
    let cfg = ServerConfig {
        cwd: dir.path().into(),
        sessions_dir: dir.path().join("sessions"),
        ..Default::default()
    };
    let server = spawn_state(AppState::with_extensions(cfg, [ext]).unwrap()).await;
    assert_eq!(
        get(&server, "/extensions").await,
        json!([{
            "name":"records","version":"2","tools":["record"],"discoverable":["lookup"]
        }])
    );
    let tools = get(&server, "/tools").await;
    let tools = tools.as_array().unwrap();
    assert!(
        tools
            .iter()
            .any(|t| t["name"] == "record" && t["requires_confirmation"] == true),
        "{tools:?}"
    );
    assert!(tools.iter().any(|t| t["name"] == "tool_hub"));
    assert!(!tools.iter().any(|t| t["name"] == "lookup"));
    assert!(get(&server, "/skills").await["skills"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["name"] == "record-lookup"));
}

struct Policy;
impl SessionHooks for Policy {
    fn guard(&self, call: &Invocation<'_>) -> Decision {
        if call.name != "record" {
            return Decision::Allow;
        }
        if call.args["target"] == "blocked" {
            return Decision::Deny("forbidden target".into());
        }
        if call.nested {
            return Decision::Deny("nested access".into());
        }
        Decision::Confirm
    }
}

struct Permit;
impl SessionHooks for Permit {}

#[tokio::test]
async fn confirm_is_sticky_and_edits_are_guarded_again() {
    let dir = tempdir().unwrap();
    let faux = register_faux_provider(Default::default());
    let cfg = base_config(
        dir.path().into(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    let (tool, _, count) = RecordingTool::new("record");
    let extensions = [
        Extension::new("policy", "1")
            .tool(Arc::new(tool))
            .on_session(|_| Policy),
        Extension::new("second", "1").on_session(|_| Permit),
    ];
    let server = spawn_state(AppState::with_extensions(cfg, extensions).unwrap()).await;
    let created = create(&server).await;
    let path = format!("/sessions/{}", created["id"].as_str().unwrap());
    faux.set_responses(vec![
        batch(vec![call("record", "c", json!({"target":"initial"}))]),
        faux_assistant_text("done").into(),
    ]);
    let resp = post(&server, &format!("{path}/prompt"), json!({"message":"run"})).await;
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if get(&server, &path).await["pending_approvals"][0]["tool_call_id"] == "c" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("later Allow must not undo Confirm");
    assert_eq!(
        post(
            &server,
            &format!("{path}/confirm"),
            json!({
                "approval_id":get(&server, &path).await["pending_approvals"][0]["approval_id"],
                "decision":"approve","tool_call_id":"c","updated_args":{"target":"blocked"}
            })
        )
        .await
        .status(),
        200
    );
    let events = collect_sse_events(resp).await;
    assert!(events.iter().any(|e| e.event == "tool_execution_end"
        && e.data["isError"] == true
        && e.data.to_string().contains("forbidden target")));
    assert_eq!(count.load(Ordering::SeqCst), 0);
    assert!(get(&server, "/audit")
        .await
        .to_string()
        .contains("extension_denied"));
    faux.unregister();
}

#[tokio::test]
async fn delegate_and_hub_guard_the_actual_target() {
    for child in [true, false] {
        let dir = tempdir().unwrap();
        let faux = register_faux_provider(Default::default());
        let cfg = base_config(
            dir.path().into(),
            dir.path().join("sessions"),
            faux.get_model(),
        );
        let (tool, _, count) = RecordingTool::new("record");
        let ext = Extension::new("policy", "1").on_session(|_| Policy);
        let mut replies = Vec::new();
        let ext = if child {
            replies.push(batch(vec![call(
                "subagent",
                "outer",
                json!({"preset":"document","task":"run record"}),
            )]));
            replies.push(batch(vec![call("record", "inner", json!({"target":"x"}))]));
            replies.push(faux_assistant_text("child done").into());
            ext.tool(Arc::new(tool))
        } else {
            replies.push(batch(vec![call(
                "tool_hub",
                "outer",
                json!({"action":"run","name":"record","arguments":{"target":"x"}}),
            )]));
            ext.discoverable("demo", Arc::new(tool))
        };
        let inputs = Arc::new(Mutex::new(Vec::new()));
        let seen = inputs.clone();
        let index = if child { 2 } else { 1 };
        replies.insert(
            index,
            FauxResponseStep::from_sync(move |ctx, _, _, _| {
                seen.lock().unwrap().push(json!(ctx.messages));
                Ok(faux_assistant_text("done"))
            }),
        );
        faux.set_responses(replies);
        let server = spawn_state(AppState::with_extensions(cfg, [ext]).unwrap()).await;
        let created = create(&server).await;
        let path = format!("/sessions/{}/prompt", created["id"].as_str().unwrap());
        let events =
            collect_sse_events(post(&server, &path, json!({"message":"check"})).await).await;
        assert!(events.iter().any(|e| e.event == "agent_end"));
        assert!(inputs.lock().unwrap()[0]
            .to_string()
            .contains("nested access"));
        assert_eq!(count.load(Ordering::SeqCst), 0);
        faux.unregister();
    }
}

#[derive(Default)]
struct Trace {
    opens: Mutex<Vec<bool>>,
    configured: AtomicUsize,
    prompts: AtomicUsize,
    guards: AtomicUsize,
    results: AtomicUsize,
    events: Mutex<Vec<&'static str>>,
}
struct Observer(Arc<Trace>);
impl SessionHooks for Observer {
    fn configure(&self, prompt: &mut String, settings: &mut CompactionSettings) {
        self.0.configured.fetch_add(1, Ordering::SeqCst);
        prompt.push_str("\nFrozen instructions");
        settings.reserve_tokens = 1234;
    }
    fn prompt_context(&self, _: &str) -> Option<String> {
        self.0.prompts.fetch_add(1, Ordering::SeqCst);
        Some("snapshot note".into())
    }
    fn guard(&self, _: &Invocation<'_>) -> Decision {
        self.0.guards.fetch_add(1, Ordering::SeqCst);
        Decision::Allow
    }
    fn tool_result(
        &self,
        _: &Invocation<'_>,
        result: &AgentToolResult,
    ) -> Option<Vec<UserContentBlock>> {
        self.0.results.fetch_add(1, Ordering::SeqCst);
        if json!(result.content)
            .to_string()
            .contains("executed:original")
        {
            return Some(AgentToolResult::text("first filter").content);
        }
        None
    }
    fn on_event(&self, event: &ServerEvent) {
        self.0.events.lock().unwrap().push(event.event_type());
    }
}
struct LastFilter;
impl SessionHooks for LastFilter {
    fn tool_result(
        &self,
        _: &Invocation<'_>,
        result: &AgentToolResult,
    ) -> Option<Vec<UserContentBlock>> {
        json!(result.content)
            .to_string()
            .contains("first filter")
            .then(|| AgentToolResult::text("stored reply").content)
    }
}

#[tokio::test]
async fn reopen_reuses_filtered_observations_and_pins_extensions() {
    let dir = tempdir().unwrap();
    let faux = register_faux_provider(Default::default());
    let mut cfg = base_config(
        dir.path().into(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    let (record, _, count) = RecordingTool::new("record");
    let record = Arc::new(record);
    let trace = Arc::new(Trace::default());
    let extensions = |version: &str| {
        let trace = trace.clone();
        [
            Extension::new("observer", version)
                .tool(record.clone())
                .on_session(move |info| {
                    trace.opens.lock().unwrap().push(info.reopening);
                    Observer(trace.clone())
                }),
            Extension::new("last", "1").on_session(|_| LastFilter),
        ]
    };
    faux.set_responses(vec![
        batch(vec![call("record", "one", json!({"target":"original"}))]),
        FauxResponseStep::from_sync(|_, _, _, _| Err("network interrupted".into())),
        faux_assistant_text("continued").into(),
    ]);
    let state = AppState::with_extensions(cfg.clone(), extensions("1")).unwrap();
    let server = spawn_state(state).await;
    let created = create(&server).await;
    let id = created["id"].as_str().unwrap();
    let path = format!("/sessions/{id}");
    let events = collect_sse_events(
        post(&server, &format!("{path}/prompt"), json!({"message":"run"})).await,
    )
    .await;
    assert!(events
        .iter()
        .any(|e| e.event == "run_end" && e.data["status"] == "failed"));
    let snapshot = get(&server, &format!("{path}/turns/1/steps/2")).await["messages"].clone();
    assert_eq!(snapshot.to_string().matches("snapshot note").count(), 1);
    assert!(snapshot.to_string().contains("stored reply"));
    assert!(!snapshot.to_string().contains("executed:original"));
    drop(server);
    tokio::task::yield_now().await;
    let mut reversed = extensions("1");
    reversed.reverse();
    for wrong in [
        AppState::new(cfg.clone()),
        AppState::with_extensions(cfg.clone(), extensions("2")).unwrap(),
        AppState::with_extensions(cfg.clone(), reversed).unwrap(),
    ] {
        assert!(
            matches!(wrong.get_or_open_session(id).await,Err(ServerError::Conflict(reason)) if reason.contains("extension mismatch"))
        );
    }
    cfg.default_system_prompt = "changed prompt".into();
    cfg.compaction.reserve_tokens = 99;
    let state = AppState::with_extensions(cfg, extensions("1")).unwrap();
    let managed = state.get_or_open_session(id).await.unwrap();
    let prompt = managed.session.effective_system_prompt();
    assert!(prompt.contains("Frozen instructions") && !prompt.contains("changed prompt"));
    assert_eq!(managed.session.compaction_settings().reserve_tokens, 1234);
    let server = spawn_state(state).await;
    let resp = post(
        &server,
        &format!("{path}/resume"),
        json!({"turn":1,"step":2,"attempt":1}),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let events = collect_sse_events(resp).await;
    assert!(events
        .iter()
        .any(|e| e.event == "run_end" && e.data["status"] == "completed"));
    assert_eq!(
        get(&server, &format!("{path}/turns/1/steps/2")).await["messages"],
        snapshot
    );
    assert_eq!(*trace.opens.lock().unwrap(), vec![false, true]);
    for counter in [
        &count as &AtomicUsize,
        &trace.configured,
        &trace.prompts,
        &trace.guards,
        &trace.results,
    ] {
        assert_eq!(counter.load(Ordering::SeqCst), 1);
    }
    let seen = trace.events.lock().unwrap();
    let runs: Vec<_> = seen
        .iter()
        .copied()
        .filter(|e| e.starts_with("run_"))
        .collect();
    assert_eq!(runs, vec!["run_start", "run_end", "run_resume", "run_end"]);
    assert!(
        seen.contains(&"tool_execution_end")
            && seen.contains(&"step_start")
            && seen.contains(&"step_end")
    );
    faux.unregister();
}

#[tokio::test]
async fn prompt_context_is_per_session_and_only_runs_on_accepted_submissions() {
    struct Sequence(AtomicUsize);
    impl SessionHooks for Sequence {
        fn prompt_context(&self, _: &str) -> Option<String> {
            Some(format!(
                "session note {}",
                self.0.fetch_add(1, Ordering::SeqCst) + 1
            ))
        }
    }
    let dir = tempdir().unwrap();
    let faux = register_faux_provider(Default::default());
    let cfg = base_config(
        dir.path().into(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    let ext = Extension::new("sequence", "1").on_session(|_| Sequence(AtomicUsize::new(0)));
    let server = spawn_state(AppState::with_extensions(cfg, [ext]).unwrap()).await;
    faux.set_responses((0..3).map(|_| faux_assistant_text("ok").into()).collect());
    for turns in [2, 1] {
        let created = create(&server).await;
        let path = format!("/sessions/{}", created["id"].as_str().unwrap());
        for turn in 1..=turns {
            let submit = || {
                server
                    .client
                    .post(format!("{}{path}/prompt", server.base_url))
                    .header("Idempotency-Key", turn.to_string())
                    .json(&json!({"message":"hello"}))
                    .send()
            };
            let events = collect_sse_events(submit().await.unwrap()).await;
            assert!(events.iter().any(|e| e.event == "run_end"));
            assert_eq!(submit().await.unwrap().status(), 409);
            let step = get(&server, &format!("{path}/turns/{turn}/steps/1")).await;
            let last = step["messages"].as_array().unwrap().last().unwrap();
            assert!(last.to_string().contains(&format!("session note {turn}")));
        }
    }
    faux.unregister();
}

#[tokio::test]
async fn panic_in_guard_denies_but_bad_observer_does_not_lose_a_receipt() {
    struct Fault;
    impl SessionHooks for Fault {
        fn guard(&self, call: &Invocation<'_>) -> Decision {
            if call.id == "blocked" {
                panic!("guard failure")
            }
            Decision::Allow
        }
        fn on_event(&self, event: &ServerEvent) {
            if event.event_type() == "run_start" {
                panic!("subscriber failure")
            }
        }
        fn tool_result(
            &self,
            _: &Invocation<'_>,
            _: &AgentToolResult,
        ) -> Option<Vec<UserContentBlock>> {
            panic!("filter failure")
        }
    }
    let dir = tempdir().unwrap();
    let faux = register_faux_provider(Default::default());
    let cfg = base_config(
        dir.path().into(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    let (record, calls, _) = RecordingTool::new("record");
    let ext = Extension::new("fault", "1")
        .tool(Arc::new(record))
        .on_session(|_| Fault);
    let server = spawn_state(AppState::with_extensions(cfg, [ext]).unwrap()).await;
    faux.set_responses(vec![
        batch(vec![
            call("record", "blocked", json!({"target":"never"})),
            call("record", "live", json!({"target":"once"})),
        ]),
        faux_assistant_text("done").into(),
    ]);
    let created = create(&server).await;
    let path = format!("/sessions/{}", created["id"].as_str().unwrap());
    let events = collect_sse_events(
        post(
            &server,
            &format!("{path}/prompt"),
            json!({"message":"test"}),
        )
        .await,
    )
    .await;
    assert!(events
        .iter()
        .any(|e| e.event == "run_end" && e.data["status"] == "completed"));
    let snapshot = get(&server, &format!("{path}/turns/1/steps/2")).await["messages"].to_string();
    assert!(snapshot.contains("Extension fault failed") && snapshot.contains("executed:once"));
    assert_eq!(*calls.lock().unwrap(), vec![json!({"target":"once"})]);
    faux.unregister();
}

#[tokio::test]
async fn v1_journals_still_open_and_v2_requires_a_manifest() {
    for enabled in [false, true] {
        let dir = tempdir().unwrap();
        let cfg = ServerConfig {
            cwd: dir.path().into(),
            sessions_dir: dir.path().join("sessions"),
            ..Default::default()
        };
        let state = if enabled {
            AppState::with_extensions(
                cfg.clone(),
                [Extension::new("policy", "1").on_session(|_| Policy)],
            )
            .unwrap()
        } else {
            AppState::new(cfg.clone())
        };
        let run = state.create_session(Default::default()).await.unwrap();
        let id = run.session.session_id();
        let path = run.session.session_file().unwrap().with_extension("runs");
        drop(run);
        drop(state);
        let mut header: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(header["version"], if enabled { 2 } else { 1 });
        let config = header["config"].as_object_mut().unwrap();
        config.remove("extensions");
        config.remove("compaction");
        fs::write(path, format!("{header}\n")).unwrap();
        let reopened = AppState::new(cfg).get_or_open_session(&id).await;
        if enabled {
            assert!(
                matches!(reopened,Err(ServerError::Internal(msg)) if msg.contains("checkpoint header"))
            );
        } else {
            assert!(reopened.is_ok());
        }
    }
}

#[tokio::test]
async fn invalid_configuration_cannot_erase_host_instructions_or_leave_a_broken_session() {
    struct Replace;
    impl SessionHooks for Replace {
        fn configure(&self, prompt: &mut String, _: &mut CompactionSettings) {
            prompt.clear();
        }
    }
    let dir = tempdir().unwrap();
    let cfg = ServerConfig {
        cwd: dir.path().into(),
        sessions_dir: dir.path().join("sessions"),
        ..Default::default()
    };
    let ext = Extension::new("replace", "1").on_session(|_| Replace);
    let state = AppState::with_extensions(cfg, [ext]).unwrap();
    assert!(
        matches!(state.create_session(Default::default()).await,Err(ServerError::BadRequest(msg)) if msg.contains("removed existing instructions"))
    );
    assert!(state.list_sessions().unwrap().is_empty());
    assert!(!fs::read_dir(&state.config().sessions_dir)
        .unwrap()
        .flatten()
        .any(|entry| entry.path().extension().is_some_and(|ext| ext == "runs")));
}
