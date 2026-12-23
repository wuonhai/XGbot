use std::collections::{HashMap, HashSet};
use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt;
use pi_agent::{AgentTool, AgentToolResult, AgentToolUpdateCallback, ThinkingLevel};
use pi_ai::{
    faux_assistant_message, faux_assistant_text, faux_tool_call, register_faux_provider,
    AbortController, AbortSignal, CacheRetention, ContentBlock, FauxAssistantMessageOptions,
    FauxResponseStep, JsonValue, Message, Model, RegisterFauxProviderOptions, SseDecoder,
    StopReason, UserContent, UserContentBlock,
};
use pi_server::{
    build_router, parse_cli_args_with_env, AppState, ApprovalDecision, ApprovalGate, ServerConfig,
    ToolsMode,
};
use pi_session::{CompactionSettings, SubagentMode, SubagentRegistry};
use serde_json::{json, Value};
use tempfile::tempdir;
use tokio::net::TcpListener;
use tokio::sync::{broadcast, Notify};

struct TestServer {
    base_url: String,
    client: reqwest::Client,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn spawn_test_server(config: ServerConfig) -> TestServer {
    spawn_state(AppState::new(config)).await
}

async fn spawn_state(state: AppState) -> TestServer {
    let app = build_router(state);
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port");
    let addr: SocketAddr = listener.local_addr().expect("local addr");
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    TestServer {
        base_url: format!("http://{addr}"),
        client: reqwest::Client::new(),
        handle,
    }
}

#[derive(Debug, Clone)]
struct ParsedSse {
    event: String,
    data: Value,
}

async fn collect_sse_events(resp: reqwest::Response) -> Vec<ParsedSse> {
    let mut decoder = SseDecoder::new();
    let mut events = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let bytes = chunk.expect("read SSE chunk");
        for ev in decoder.push(&bytes) {
            let data: Value = serde_json::from_str(&ev.data)
                .unwrap_or_else(|_| Value::String(ev.data.clone()));
            events.push(ParsedSse {
                event: ev.event.unwrap_or_else(|| "message".to_string()),
                data,
            });
        }
    }
    for ev in decoder.end() {
        let data: Value =
            serde_json::from_str(&ev.data).unwrap_or_else(|_| Value::String(ev.data.clone()));
        events.push(ParsedSse {
            event: ev.event.unwrap_or_else(|| "message".to_string()),
            data,
        });
    }
    events
}

fn make_args(pairs: &[(&str, Value)]) -> serde_json::Map<String, Value> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_string(), v.clone()))
        .collect()
}

fn base_config(cwd: PathBuf, sessions_dir: PathBuf, model: Model) -> ServerConfig {
    ServerConfig {
        cwd,
        sessions_dir,
        skill_dirs: Vec::new(),
        default_model: model,
        default_system_prompt: "You are a helpful test assistant.".to_string(),
        tools_mode: ToolsMode::ReadOnly,
        confirm_tools: Vec::new(),
        cors_origins: Vec::new(),
        api_key: Some("test-key".to_string()),
        cache_retention: Some(CacheRetention::Short),
        default_thinking_level: ThinkingLevel::Off,
        compaction: CompactionSettings {
            enabled: false,
            ..Default::default()
        },
        extra_tools: Vec::new(),
        subagent_registry: SubagentRegistry::with_default_document_preset(),
        subagent_model_resolver: None,
        enable_web_tools: false,
        web_tools_config: None,
        discoverable_tools: pi_tools::DiscoverableToolRegistry::new(),
        config_path: None,
        providers_file: Default::default(),
    }
}

struct RecordingTool {
    name: String,
    parallel: bool,
    calls: Arc<Mutex<Vec<Value>>>,
    count: Arc<AtomicUsize>,
    started: Option<Arc<Notify>>,
    release: Option<Arc<Notify>>,
}

impl RecordingTool {
    fn new(name: &str) -> (Self, Arc<Mutex<Vec<Value>>>, Arc<AtomicUsize>) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let count = Arc::new(AtomicUsize::new(0));
        (
            Self {
                name: name.to_string(),
                parallel: false,
                calls: Arc::clone(&calls),
                count: Arc::clone(&count),
                started: None,
                release: None,
            },
            calls,
            count,
        )
    }

    fn with_gate(mut self, started: Arc<Notify>, release: Arc<Notify>) -> Self {
        self.started = Some(started);
        self.release = Some(release);
        self
    }
}

#[async_trait]
impl AgentTool for RecordingTool {
    fn execution_mode(&self) -> Option<pi_agent::ToolExecutionMode> {
        self.parallel.then_some(pi_agent::ToolExecutionMode::Parallel)
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn label(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        "Recording test tool"
    }

    fn parameters(&self) -> JsonValue {
        json!({
            "type": "object",
            "properties": {
                "target": { "type": "string" }
            },
            "required": ["target"]
        })
    }

    async fn execute(
        &self,
        _tool_call_id: String,
        params: JsonValue,
        signal: Option<AbortSignal>,
        _on_update: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String> {
        self.count.fetch_add(1, Ordering::SeqCst);
        self.calls.lock().unwrap().push(params.clone());
        if let Some(started) = &self.started {
            started.notify_one();
        }
        if let Some(release) = &self.release {
            if let Some(sig) = signal {
                tokio::select! {
                    _ = release.notified() => {}
                    _ = sig.cancelled() => {
                        return Err("aborted during tool execution".to_string());
                    }
                }
            } else {
                release.notified().await;
            }
        }
        let target = params
            .get("target")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        Ok(AgentToolResult::text(format!("executed:{target}")))
    }
}

// =========================================================================
// Test 1: GET /health, GET /tools, GET /skills (real temp SKILL.md) + CORS
// =========================================================================
#[tokio::test]
async fn test_1_health_tools_skills_and_cors() {
    let dir = tempdir().unwrap();
    let sessions_dir = dir.path().join("sessions");
    let skills_root = dir.path().join("skills");
    let skill_dir = skills_root.join("finance-audit");
    fs::create_dir_all(&skill_dir).unwrap();
    fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: finance-audit\ndescription: Audit ledger transactions safely.\n---\n# Finance Audit\nFollow all audit rules.\n",
    )
    .unwrap();

    let faux = register_faux_provider(RegisterFauxProviderOptions::default());
    let model = faux.get_model();

    let mut cfg = base_config(dir.path().to_path_buf(), sessions_dir, model.clone());
    cfg.skill_dirs = vec![skills_root];
    cfg.tools_mode = ToolsMode::ReadOnly;
    cfg.confirm_tools = vec!["read".to_string()];
    cfg.cors_origins = vec!["https://trusted.example".to_string()];

    let server = spawn_test_server(cfg).await;

    // CORS preflight for opted-in origin
    let opt_resp = server
        .client
        .request(reqwest::Method::OPTIONS, format!("{}/health", server.base_url))
        .header("Origin", "https://trusted.example")
        .send()
        .await
        .unwrap();
    assert_eq!(opt_resp.status().as_u16(), 204);
    assert_eq!(
        opt_resp
            .headers()
            .get("access-control-allow-origin")
            .and_then(|v| v.to_str().ok()),
        Some("https://trusted.example")
    );

    // GET /health with opted-in origin echoes origin + Vary: Origin
    let health_resp = server
        .client
        .get(format!("{}/health", server.base_url))
        .header("Origin", "https://trusted.example")
        .send()
        .await
        .unwrap();
    assert_eq!(health_resp.status().as_u16(), 200);
    assert_eq!(
        health_resp
            .headers()
            .get("access-control-allow-origin")
            .and_then(|v| v.to_str().ok()),
        Some("https://trusted.example")
    );
    assert!(
        health_resp
            .headers()
            .get("vary")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.to_ascii_lowercase().contains("origin"))
    );
    let health: Value = health_resp.json().await.unwrap();
    assert_eq!(health["status"], "ok");
    assert_eq!(health["provider"], model.provider);
    assert_eq!(health["model"], model.id);
    assert_eq!(health["api"], model.api);
    assert_eq!(health["tools_count"], 6); // current_time, find, grep, ls, read, subagent
    assert_eq!(health["skills_count"], 1);

    // GET /tools
    let tools: Value = server
        .client
        .get(format!("{}/tools", server.base_url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let arr = tools.as_array().expect("tools array");
    assert_eq!(arr.len(), 6);
    let read_tool = arr.iter().find(|t| t["name"] == "read").expect("read tool");
    assert_eq!(read_tool["requires_confirmation"], true);
    let ls_tool = arr.iter().find(|t| t["name"] == "ls").expect("ls tool");
    assert_eq!(ls_tool["requires_confirmation"], false);

    // GET /skills
    let skills: Value = server
        .client
        .get(format!("{}/skills", server.base_url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let skill_list = skills["skills"].as_array().expect("skills array");
    assert_eq!(skill_list.len(), 1);
    assert_eq!(skill_list[0]["name"], "finance-audit");
    assert_eq!(
        skill_list[0]["description"],
        "Audit ledger transactions safely."
    );
    assert!(skills["diagnostics"].is_array());

    faux.unregister();
}

#[tokio::test]
async fn embedded_chat_assets_are_served_with_strict_content_types() {
    let dir = tempdir().unwrap();
    let faux = register_faux_provider(RegisterFauxProviderOptions::default());
    let config = base_config(
        dir.path().to_path_buf(),
        dir.path().join("sessions"),
        faux.get_model(),
    );
    let server = spawn_test_server(config).await;
    for (path, expected) in [
        ("/", "text/html"),
        ("/ui/app.mjs", "text/javascript"),
        ("/ui/demo.mjs", "text/javascript"),
        ("/ui/events.mjs", "text/javascript"),
        ("/ui/view.mjs", "text/javascript"),
        ("/ui/dom.mjs", "text/javascript"),
        ("/ui/tools.mjs", "text/javascript"),
        ("/ui/timeline.mjs", "text/javascript"),
        ("/ui/style.css", "text/css"),
        ("/ui/mark.svg", "image/svg+xml"),
        ("/ui/ui/parser.mjs", "text/javascript"),
        ("/ui/ui/eval.mjs", "text/javascript"),
        ("/ui/ui/state.mjs", "text/javascript"),
        ("/ui/ui/actions.mjs", "text/javascript"),
        ("/ui/ui/registry.mjs", "text/javascript"),
        ("/ui/ui/renderer.mjs", "text/javascript"),
        ("/ui/ui/components/layout.mjs", "text/javascript"),
        ("/ui/ui/components/display.mjs", "text/javascript"),
        ("/ui/ui/components/data.mjs", "text/javascript"),
        ("/ui/ui/components/inputs.mjs", "text/javascript"),
        ("/ui/ui/components/organize.mjs", "text/javascript"),
        ("/ui/ui/components/actions.mjs", "text/javascript"),
    ] {
        let response = server
            .client
            .get(format!("{}{path}", server.base_url))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "{path}");
        assert_eq!(
            response.headers()["content-type"],
            format!("{expected}; charset=utf-8")
        );
        assert_eq!(response.headers()["x-content-type-options"], "nosniff");
        let body = response.text().await.unwrap();
        assert!(!body.is_empty());
        if path == "/" {
            assert!(body.contains("/ui/app.mjs"));
            assert!(body.contains("/ui/style.css"));
        }
    }
}

// =========================================================================
// Test 2: POST /sessions -> SSE prompt -> restart AppState -> GET reloads JSONL
// =========================================================================
#[tokio::test]
async fn test_2_session_prompt_sse_and_restart_persistence() {
    let dir = tempdir().unwrap();
    let sessions_dir = dir.path().join("sessions");

    let faux = register_faux_provider(RegisterFauxProviderOptions::default());
    let model = faux.get_model();
    faux.set_responses(vec![
        FauxResponseStep::from(faux_assistant_text("Hello from Pi Server!")),
        FauxResponseStep::from(faux_assistant_text("Second persisted answer.")),
    ]);

    let cfg = base_config(dir.path().to_path_buf(), sessions_dir.clone(), model.clone());
    let server1 = spawn_test_server(cfg.clone()).await;

    // Create session
    let create_resp = server1
        .client
        .post(format!("{}/sessions", server1.base_url))
        .json(&json!({ "name": "Persistence Test" }))
        .send()
        .await
        .unwrap();
    assert_eq!(create_resp.status().as_u16(), 201);
    let created: Value = create_resp.json().await.unwrap();
    let session_id = created["id"].as_str().unwrap().to_string();
    assert_eq!(created["name"], "Persistence Test");

    // Prompt via SSE
    let sse_resp = server1
        .client
        .post(format!("{}/sessions/{}/prompt", server1.base_url, session_id))
        .json(&json!({ "message": "Say hello" }))
        .send()
        .await
        .unwrap();
    assert_eq!(sse_resp.status().as_u16(), 200);
    let events = collect_sse_events(sse_resp).await;
    assert!(
        events.iter().any(|e| e.event == "agent_start"),
        "expected agent_start in {events:?}"
    );
    assert!(
        events.iter().any(|e| e.event == "message_update"),
        "expected message_update in {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|e| e.event == "agent_end" && e.data["type"] == "agent_end"),
        "expected agent_end with JSON payload in {events:?}"
    );

    // List sessions
    let listed: Value = server1
        .client
        .get(format!("{}/sessions", server1.base_url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(listed.as_array().unwrap().len(), 1);
    assert_eq!(listed[0]["id"], session_id);

    // Drop server1 completely and boot fresh AppState on the same sessions_dir
    drop(server1);
    let server2 = spawn_test_server(cfg).await;

    let get_resp = server2
        .client
        .get(format!("{}/sessions/{}", server2.base_url, session_id))
        .send()
        .await
        .unwrap();
    assert_eq!(get_resp.status().as_u16(), 200);
    let state: Value = get_resp.json().await.unwrap();
    assert_eq!(state["id"], session_id);
    assert_eq!(state["name"], "Persistence Test");
    assert_eq!(state["is_streaming"], false);
    assert!(state["leaf_id"].is_string());
    assert!(state["pending_approvals"].as_array().unwrap().is_empty());

    let msgs = state["messages"].as_array().unwrap();
    // Should contain system + user + assistant persisted from JSONL
    assert!(msgs.len() >= 3, "expected >=3 messages, got {}", msgs.len());
    assert!(msgs.iter().any(|m| m["role"] == "user"));
    assert!(msgs.iter().any(|m| m["role"] == "assistant"));

    // Continue chatting on reopened session
    let sse2 = server2
        .client
        .post(format!("{}/sessions/{}/prompt", server2.base_url, session_id))
        .json(&json!({ "message": "Second turn" }))
        .send()
        .await
        .unwrap();
    let events2 = collect_sse_events(sse2).await;
    assert!(events2.iter().any(|e| e.event == "agent_end"));

    faux.unregister();
}

// =========================================================================
// Test 3: GET /sessions/{id}/tree & POST /sessions/{id}/branch
// =========================================================================
#[tokio::test]
async fn test_3_tree_and_branch_divergence() {
    let dir = tempdir().unwrap();
    let sessions_dir = dir.path().join("sessions");

    let faux = register_faux_provider(RegisterFauxProviderOptions::default());
    let model = faux.get_model();
    faux.set_responses(vec![
        FauxResponseStep::from(faux_assistant_text("Reply 1")),
        FauxResponseStep::from(faux_assistant_text("Reply 2 (main)")),
        FauxResponseStep::from_sync(|ctx, _, _, _| {
            let user_texts: Vec<String> = ctx
                .messages
                .iter()
                .filter_map(|m| match m {
                    Message::User(u) => match &u.content {
                        UserContent::Text(s) => Some(s.clone()),
                        UserContent::Blocks(bs) => Some(
                            bs.iter()
                                .filter_map(|b| match b {
                                    UserContentBlock::Text(t) => Some(t.text.as_str()),
                                    _ => None,
                                })
                                .collect::<Vec<_>>()
                                .join(""),
                        ),
                    },
                    _ => None,
                })
                .collect();
            assert!(
                !user_texts.iter().any(|t| t.contains("Main branch turn 2")),
                "branched prompt must not include abandoned main branch turn 2: {user_texts:?}"
            );
            Ok(faux_assistant_text("Reply 2 (forked)"))
        }),
    ]);

    let cfg = base_config(dir.path().to_path_buf(), sessions_dir, model);
    let server = spawn_test_server(cfg).await;

    let created: Value = server
        .client
        .post(format!("{}/sessions", server.base_url))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sid = created["id"].as_str().unwrap().to_string();

    // Turn 1
    let r1 = server
        .client
        .post(format!("{}/sessions/{}/prompt", server.base_url, sid))
        .json(&json!({ "message": "Turn 1" }))
        .send()
        .await
        .unwrap();
    let _ = collect_sse_events(r1).await;

    // Record leaf_id after Turn 1
    let after_t1: Value = server
        .client
        .get(format!("{}/sessions/{}", server.base_url, sid))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let turn1_leaf = after_t1["leaf_id"].as_str().unwrap().to_string();

    // Turn 2 on main branch
    let r2 = server
        .client
        .post(format!("{}/sessions/{}/prompt", server.base_url, sid))
        .json(&json!({ "message": "Main branch turn 2" }))
        .send()
        .await
        .unwrap();
    let _ = collect_sse_events(r2).await;

    // Branch back to Turn 1 leaf
    let branch_resp: Value = server
        .client
        .post(format!("{}/sessions/{}/branch", server.base_url, sid))
        .json(&json!({ "entry_id": turn1_leaf }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(branch_resp["ok"], true);
    assert_eq!(branch_resp["leaf_id"], turn1_leaf);
    assert!(branch_resp["message_count"].as_u64().unwrap() >= 2);

    // Prompt on diverged branch
    let r3 = server
        .client
        .post(format!("{}/sessions/{}/prompt", server.base_url, sid))
        .json(&json!({ "message": "Forked branch turn 2" }))
        .send()
        .await
        .unwrap();
    let ev3 = collect_sse_events(r3).await;
    assert!(ev3.iter().any(|e| e.event == "agent_end"));

    // Inspect tree: turn 1 assistant node should now have 2 children!
    let tree_resp: Value = server
        .client
        .get(format!("{}/sessions/{}/tree", server.base_url, sid))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(tree_resp["session_id"], sid);
    assert!(tree_resp["leaf_id"].is_string());

    fn find_node<'a>(nodes: &'a [Value], id: &str) -> Option<&'a Value> {
        for n in nodes {
            if n["entry"]["id"].as_str() == Some(id) {
                return Some(n);
            }
            if let Some(children) = n["children"].as_array() {
                if let Some(found) = find_node(children, id) {
                    return Some(found);
                }
            }
        }
        None
    }

    let roots = tree_resp["tree"].as_array().unwrap();
    let t1_node = find_node(roots, &turn1_leaf).expect("turn1 leaf in tree");
    assert_eq!(
        t1_node["children"].as_array().unwrap().len(),
        2,
        "turn 1 assistant node should have 2 forked child branches"
    );

    faux.unregister();
}

// =========================================================================
// Test 4: POST /sessions/{id}/compact via FauxProvider
// =========================================================================
#[tokio::test]
async fn test_4_manual_compaction_persists_and_shrinks_messages() {
    let dir = tempdir().unwrap();
    let sessions_dir = dir.path().join("sessions");

    let faux = register_faux_provider(RegisterFauxProviderOptions::default());
    let model = faux.get_model();
    faux.set_responses(vec![
        FauxResponseStep::from(faux_assistant_text(
            "Detailed explanation part one with lots of context about module alpha.",
        )),
        FauxResponseStep::from(faux_assistant_text(
            "Detailed explanation part two with lots of context about module beta.",
        )),
        FauxResponseStep::from(faux_assistant_text(
            "Detailed explanation part three with lots of context about module gamma.",
        )),
        // Compaction summary LLM response:
        FauxResponseStep::from(faux_assistant_text(
            "## Goal\nDiscuss modules alpha, beta, gamma.\n## Progress\n### Done\n- Covered alpha and beta",
        )),
    ]);

    let mut cfg = base_config(dir.path().to_path_buf(), sessions_dir, model);
    cfg.compaction = CompactionSettings {
        enabled: false, // disable auto-compact so manual POST /compact runs cleanly
        reserve_tokens: 1000,
        keep_recent_tokens: 20, // keep only the latest turn
        ..Default::default()
    };

    let server = spawn_test_server(cfg).await;

    let created: Value = server
        .client
        .post(format!("{}/sessions", server.base_url))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sid = created["id"].as_str().unwrap().to_string();

    for msg in [
        "Explain module alpha in detail please",
        "Explain module beta in detail please",
        "Explain module gamma in detail please",
    ] {
        let r = server
            .client
            .post(format!("{}/sessions/{}/prompt", server.base_url, sid))
            .json(&json!({ "message": msg }))
            .send()
            .await
            .unwrap();
        let _ = collect_sse_events(r).await;
    }

    let before: Value = server
        .client
        .get(format!("{}/sessions/{}", server.base_url, sid))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let before_count = before["messages"].as_array().unwrap().len();
    assert!(before_count >= 7); // system + 6 messages

    let compact_resp: Value = server
        .client
        .post(format!("{}/sessions/{}/compact", server.base_url, sid))
        .json(&json!({ "custom_instructions": "Focus on module names" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(compact_resp["ok"], true);
    assert!(compact_resp["entry_id"].is_string());
    assert!(compact_resp["summary"]
        .as_str()
        .unwrap()
        .contains("modules alpha, beta, gamma"));
    assert!(compact_resp["tokens_before"].as_u64().unwrap() > 0);
    assert!(compact_resp["first_kept_entry_id"].is_string());

    let after: Value = server
        .client
        .get(format!("{}/sessions/{}", server.base_url, sid))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let after_msgs = after["messages"].as_array().unwrap();
    assert!(
        after_msgs.len() < before_count,
        "expected compacted message count {} < before {}",
        after_msgs.len(),
        before_count
    );
    assert!(
        after_msgs
            .iter()
            .any(|m| m["role"] == "compactionSummary"),
        "expected compactionSummary message in active context"
    );

    faux.unregister();
}

// =========================================================================
// Test 5: Mid-run POST /sessions/{id}/steer, /follow-up, and /abort
// =========================================================================
#[tokio::test]
async fn test_5_mid_run_steer_follow_up_and_abort() {
    let dir = tempdir().unwrap();
    let sessions_dir = dir.path().join("sessions");

    let faux = register_faux_provider(RegisterFauxProviderOptions::default());
    let model = faux.get_model();

    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (slow_tool, _, _) = RecordingTool::new("slow_op");
    let slow_tool = slow_tool.with_gate(Arc::clone(&started), Arc::clone(&release));

    // Part A: Steer + Follow-up mid-run
    let saw_steered = Arc::new(Mutex::new(false));
    let saw_steered_clone = Arc::clone(&saw_steered);
    let saw_followup = Arc::new(Mutex::new(false));
    let saw_followup_clone = Arc::clone(&saw_followup);

    faux.set_responses(vec![
        FauxResponseStep::from(faux_assistant_message(
            vec![faux_tool_call(
                "slow_op",
                make_args(&[("target", json!("step1"))]),
                None,
            )],
            Default::default(),
        )),
        FauxResponseStep::from_sync(move |ctx, _, _, _| {
            let texts: String = format!("{:?}", ctx.messages);
            if texts.contains("STEER_NOW") {
                *saw_steered_clone.lock().unwrap() = true;
            }
            Ok(faux_assistant_text("Steered reply"))
        }),
        FauxResponseStep::from_sync(move |ctx, _, _, _| {
            let texts: String = format!("{:?}", ctx.messages);
            if texts.contains("FOLLOW_UP_NOW") {
                *saw_followup_clone.lock().unwrap() = true;
            }
            Ok(faux_assistant_text("Follow-up reply"))
        }),
    ]);

    let mut cfg = base_config(dir.path().to_path_buf(), sessions_dir.clone(), model.clone());
    cfg.tools_mode = ToolsMode::None;
    cfg.extra_tools = vec![Arc::new(slow_tool)];

    let server = spawn_test_server(cfg).await;

    let created: Value = server
        .client
        .post(format!("{}/sessions", server.base_url))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sid = created["id"].as_str().unwrap().to_string();

    let client_bg = server.client.clone();
    let prompt_url = format!("{}/sessions/{}/prompt", server.base_url, sid);
    let prompt_task = tokio::spawn(async move {
        let resp = client_bg
            .post(prompt_url)
            .json(&json!({ "message": "Run slow op" }))
            .send()
            .await
            .unwrap();
        collect_sse_events(resp).await
    });

    // Wait until slow_op is actively running
    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .expect("slow_op started");

    // Inject mid-run steer & follow-up
    let steer_resp = server
        .client
        .post(format!("{}/sessions/{}/steer", server.base_url, sid))
        .json(&json!({ "message": "STEER_NOW" }))
        .send()
        .await
        .unwrap();
    assert_eq!(steer_resp.status().as_u16(), 200);

    let follow_resp = server
        .client
        .post(format!("{}/sessions/{}/follow-up", server.base_url, sid))
        .json(&json!({ "message": "FOLLOW_UP_NOW" }))
        .send()
        .await
        .unwrap();
    assert_eq!(follow_resp.status().as_u16(), 200);

    release.notify_one();

    let events = tokio::time::timeout(Duration::from_secs(5), prompt_task)
        .await
        .expect("prompt finished")
        .unwrap();
    assert!(events.iter().any(|e| e.event == "agent_end"));
    assert!(*saw_steered.lock().unwrap(), "steer message was delivered");
    assert!(
        *saw_followup.lock().unwrap(),
        "follow-up message was delivered"
    );

    // Part B: Mid-run abort
    faux.set_responses(vec![
        FauxResponseStep::from(faux_assistant_message(
            vec![faux_tool_call(
                "slow_op",
                make_args(&[("target", json!("will_abort"))]),
                None,
            )],
            Default::default(),
        )),
        FauxResponseStep::from(faux_assistant_text("Should not reach after abort")),
    ]);

    let client_bg2 = server.client.clone();
    let prompt_url2 = format!("{}/sessions/{}/prompt", server.base_url, sid);
    let abort_task = tokio::spawn(async move {
        let resp = client_bg2
            .post(prompt_url2)
            .json(&json!({ "message": "Run slow op to abort" }))
            .send()
            .await
            .unwrap();
        collect_sse_events(resp).await
    });

    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .expect("second slow_op started");

    let abort_resp = server
        .client
        .post(format!("{}/sessions/{}/abort", server.base_url, sid))
        .send()
        .await
        .unwrap();
    assert_eq!(abort_resp.status().as_u16(), 200);

    let abort_events = tokio::time::timeout(Duration::from_secs(5), abort_task)
        .await
        .expect("aborted prompt settled")
        .unwrap();
    assert!(abort_events.iter().any(|e| e.event == "agent_end"));

    faux.unregister();
}

// =========================================================================
// Test 6: HITL confirm_tools approval gate (approve w/ updated_args, reject, abort)
// =========================================================================
#[tokio::test]
async fn test_6_hitl_approval_gate_approve_reject_and_abort() {
    let dir = tempdir().unwrap();
    let sessions_dir = dir.path().join("sessions");

    let faux = register_faux_provider(RegisterFauxProviderOptions::default());
    let model = faux.get_model();

    let (danger_tool, danger_calls, danger_count) = RecordingTool::new("wire_transfer");

    let mut cfg = base_config(dir.path().to_path_buf(), sessions_dir, model);
    cfg.tools_mode = ToolsMode::None;
    cfg.confirm_tools = vec!["wire_transfer".to_string()];
    cfg.extra_tools = vec![Arc::new(danger_tool)];

    let server = spawn_test_server(cfg).await;

    let created: Value = server
        .client
        .post(format!("{}/sessions", server.base_url))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sid = created["id"].as_str().unwrap().to_string();

    // --- Case A: APPROVE with updated_args ---
    faux.set_responses(vec![
        FauxResponseStep::from(faux_assistant_message(
            vec![faux_tool_call(
                "wire_transfer",
                make_args(&[("target", json!("original_acct"))]),
                None,
            )],
            Default::default(),
        )),
        FauxResponseStep::from(faux_assistant_text("Transfer completed.")),
    ]);

    let mut resp = server
        .client
        .post(format!("{}/sessions/{}/prompt", server.base_url, sid))
        .json(&json!({ "message": "Send transfer" }))
        .send()
        .await
        .unwrap();

    let mut decoder = SseDecoder::new();
    let mut approval_call_id: Option<String> = None;
    let mut all_events = Vec::new();

    while let Some(chunk) = resp.chunk().await.unwrap() {
        for ev in decoder.push(&chunk) {
            let event_name = ev.event.unwrap_or_else(|| "message".to_string());
            let data: Value =
                serde_json::from_str(&ev.data).unwrap_or_else(|_| Value::String(ev.data.clone()));
            if event_name == "approval_required" {
                let tc_id = data["tool_call_id"].as_str().unwrap().to_string();
                assert_eq!(data["session_id"], sid);
                assert_eq!(data["tool_name"], "wire_transfer");
                approval_call_id = Some(tc_id.clone());

                // Confirm via HTTP with updated_args override!
                let confirm_resp = server
                    .client
                    .post(format!("{}/sessions/{}/confirm", server.base_url, sid))
                    .json(&json!({
                        "approval_id": data["approval_id"],
                        "tool_call_id": tc_id,
                        "decision": "approve",
                        "updated_args": { "target": "safe_acct" }
                    }))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(confirm_resp.status().as_u16(), 200);
            }
            all_events.push((event_name, data));
        }
    }

    assert!(approval_call_id.is_some(), "expected approval_required SSE");
    assert!(all_events.iter().any(|(e, _)| e == "agent_end"));
    assert_eq!(danger_count.load(Ordering::SeqCst), 1);
    assert_eq!(
        danger_calls.lock().unwrap()[0],
        json!({ "target": "safe_acct" })
    );

    // --- Case B: REJECT blocks tool with ZERO side effects ---
    faux.set_responses(vec![
        FauxResponseStep::from(faux_assistant_message(
            vec![faux_tool_call(
                "wire_transfer",
                make_args(&[("target", json!("blocked_acct"))]),
                None,
            )],
            Default::default(),
        )),
        FauxResponseStep::from(faux_assistant_text("Understood, transfer cancelled.")),
    ]);

    let mut resp2 = server
        .client
        .post(format!("{}/sessions/{}/prompt", server.base_url, sid))
        .json(&json!({ "message": "Send suspicious transfer" }))
        .send()
        .await
        .unwrap();

    let mut decoder2 = SseDecoder::new();
    let mut rejected = false;
    let mut saw_error_result = false;
    while let Some(chunk) = resp2.chunk().await.unwrap() {
        for ev in decoder2.push(&chunk) {
            let event_name = ev.event.unwrap_or_else(|| "message".to_string());
            let data: Value =
                serde_json::from_str(&ev.data).unwrap_or_else(|_| Value::String(ev.data.clone()));
            if event_name == "approval_required" {
                let tc_id = data["tool_call_id"].as_str().unwrap().to_string();
                let confirm_resp = server
                    .client
                    .post(format!("{}/sessions/{}/confirm", server.base_url, sid))
                    .json(&json!({
                        "approval_id": data["approval_id"],
                        "tool_call_id": tc_id,
                        "decision": "reject",
                        "reason": "Too risky"
                    }))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(confirm_resp.status().as_u16(), 200);
                rejected = true;
            }
            if event_name == "tool_execution_end" && data["isError"] == true {
                saw_error_result = true;
            }
        }
    }

    assert!(rejected);
    assert!(saw_error_result);
    assert_eq!(
        danger_count.load(Ordering::SeqCst),
        1,
        "rejected tool MUST NOT execute"
    );

    // --- Case C: ABORT unblocks pending approval gate ---
    faux.set_responses(vec![FauxResponseStep::from(faux_assistant_message(
        vec![faux_tool_call(
            "wire_transfer",
            make_args(&[("target", json!("aborted_acct"))]),
            None,
        )],
        Default::default(),
    ))]);

    let mut resp3 = server
        .client
        .post(format!("{}/sessions/{}/prompt", server.base_url, sid))
        .json(&json!({ "message": "Send transfer then abort" }))
        .send()
        .await
        .unwrap();

    let mut decoder3 = SseDecoder::new();
    let mut saw_end = false;
    while let Some(chunk) = resp3.chunk().await.unwrap() {
        for ev in decoder3.push(&chunk) {
            let event_name = ev.event.unwrap_or_else(|| "message".to_string());
            if event_name == "approval_required" {
                let abort_resp = server
                    .client
                    .post(format!("{}/sessions/{}/abort", server.base_url, sid))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(abort_resp.status().as_u16(), 200);
            }
            if event_name == "agent_end" {
                saw_end = true;
            }
        }
    }
    assert!(saw_end);
    assert_eq!(
        danger_count.load(Ordering::SeqCst),
        1,
        "aborted pending tool MUST NOT execute"
    );

    faux.unregister();
}

// =========================================================================
// Test 7: DELETE /sessions/{id} deletes JSONL file and returns 404 after
// =========================================================================
#[tokio::test]
async fn test_7_delete_session_removes_jsonl_and_returns_404() {
    let dir = tempdir().unwrap();
    let sessions_dir = dir.path().join("sessions");

    let faux = register_faux_provider(RegisterFauxProviderOptions::default());
    let model = faux.get_model();

    let cfg = base_config(dir.path().to_path_buf(), sessions_dir.clone(), model);
    let server = spawn_test_server(cfg).await;

    let created: Value = server
        .client
        .post(format!("{}/sessions", server.base_url))
        .json(&json!({ "name": "Temp Session" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sid = created["id"].as_str().unwrap().to_string();
    let session_file = PathBuf::from(created["session_file"].as_str().unwrap());
    assert!(session_file.exists(), "JSONL file should exist on disk");

    let del_resp = server
        .client
        .delete(format!("{}/sessions/{}", server.base_url, sid))
        .send()
        .await
        .unwrap();
    assert_eq!(del_resp.status().as_u16(), 200);
    assert!(!session_file.exists(), "JSONL file should be deleted");

    let get_after = server
        .client
        .get(format!("{}/sessions/{}", server.base_url, sid))
        .send()
        .await
        .unwrap();
    assert_eq!(get_after.status().as_u16(), 404);

    let del_again = server
        .client
        .delete(format!("{}/sessions/{}", server.base_url, sid))
        .send()
        .await
        .unwrap();
    assert_eq!(del_again.status().as_u16(), 404);

    faux.unregister();
}

// =========================================================================
// Test 8: ApprovalGate::into_before_tool_call_hook direct contract test
// =========================================================================
#[tokio::test]
async fn test_8_approval_gate_before_tool_call_hook() {
    let (tx, mut rx) = broadcast::channel(32);
    let gate = ApprovalGate::new(tx);
    let mut confirm = HashSet::new();
    confirm.insert("shell".to_string());

    let hook = gate.into_before_tool_call_hook("sess-1".to_string(), confirm);

    let tc = pi_ai::ToolCall {
        id: "tc-1".to_string(),
        name: "shell".to_string(),
        arguments: make_args(&[("cmd", json!("rm -rf /tmp/x"))]),
        arguments_error: None,
        namespace: None,
        thought_signature: None,
    };
    let asst = faux_assistant_message(vec![ContentBlock::ToolCall(tc.clone())], Default::default());
    let ctx = pi_agent::BeforeToolCallContext {
        assistant_message: asst,
        tool_call: tc,
        args: json!({ "cmd": "rm -rf /tmp/x" }),
        context: pi_agent::AgentContext::default(),
    };

    let ac = AbortController::new();
    let gate_resolver = gate.clone();
    let hook_fut = hook(ctx, Some(ac.signal()));

    let resolve_task = tokio::spawn(async move {
        let ev = rx.recv().await.expect("receive approval_required");
        assert_eq!(ev.event_type(), "approval_required");
        assert!(gate_resolver.resolve(
            "tc-1",
            ev.to_json_value()["approval_id"].as_str().unwrap(),
            ApprovalDecision::Approve {
                updated_args: Some(json!({ "cmd": "echo safe" })),
            },
        ));
    });

    let res = hook_fut.await.unwrap().expect("BeforeToolCallResult");
    resolve_task.await.unwrap();
    assert!(!res.block);
    assert_eq!(res.args, Some(json!({ "cmd": "echo safe" })));
}

// =========================================================================
// Test 9: POST /complete with custom JSON Schema tools returns ToolCall
// =========================================================================
#[tokio::test]
async fn test_9_complete_with_custom_tools_returns_tool_call() {
    let dir = tempdir().unwrap();
    let sessions_dir = dir.path().join("sessions");

    let faux = register_faux_provider(RegisterFauxProviderOptions::default());
    let model = faux.get_model();

    let saw_tool_schema = Arc::new(Mutex::new(false));
    let saw_tool_schema_clone = Arc::clone(&saw_tool_schema);
    faux.set_responses(vec![FauxResponseStep::from_sync(move |ctx, opts, _, _| {
        assert_eq!(
            pi_ai::get_current_system_prompt(&ctx.messages),
            "You are a precise BFCL function caller."
        );
        let tools = pi_ai::get_current_tools(&ctx.messages);
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "calculate_triangle_area");
        assert_eq!(opts.as_ref().and_then(|o| o.base.temperature), Some(0.0));
        assert_eq!(opts.as_ref().and_then(|o| o.base.max_tokens), Some(256));
        *saw_tool_schema_clone.lock().unwrap() = true;
        Ok(faux_assistant_message(
            vec![faux_tool_call(
                "calculate_triangle_area",
                make_args(&[("base", json!(10)), ("height", json!(5))]),
                Some("call_tri_1".to_string()),
            )],
            FauxAssistantMessageOptions {
                stop_reason: Some(StopReason::ToolUse),
                ..Default::default()
            },
        ))
    })]);

    let cfg = base_config(dir.path().to_path_buf(), sessions_dir, model);
    let server = spawn_test_server(cfg).await;

    let resp = server
        .client
        .post(format!("{}/complete", server.base_url))
        .json(&json!({
            "system_prompt": "You are a precise BFCL function caller.",
            "messages": [
                {
                    "role": "user",
                    "content": "Compute the area of a triangle with base 10 and height 5.",
                    "timestamp": 1700000000000u64
                }
            ],
            "tools": [
                {
                    "name": "calculate_triangle_area",
                    "description": "Calculate area of a triangle.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "base": { "type": "number" },
                            "height": { "type": "number" }
                        },
                        "required": ["base", "height"]
                    }
                }
            ],
            "temperature": 0.0,
            "max_tokens": 256
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status().as_u16(), 200);
    let msg: Value = resp.json().await.unwrap();
    assert!(*saw_tool_schema.lock().unwrap());
    assert_eq!(msg["stopReason"], "toolUse");
    assert_eq!(msg["content"][0]["type"], "toolCall");
    assert_eq!(msg["content"][0]["id"], "call_tri_1");
    assert_eq!(msg["content"][0]["name"], "calculate_triangle_area");
    assert_eq!(msg["content"][0]["arguments"]["base"], 10);
    assert_eq!(msg["content"][0]["arguments"]["height"], 5);
    assert!(msg["usage"].is_object());

    faux.unregister();
}

// =========================================================================
// Test 10: POST /complete multi-turn toolResult follow-up (tau-bench flow)
// =========================================================================
#[tokio::test]
async fn test_10_complete_multi_turn_tool_result_follow_up() {
    let dir = tempdir().unwrap();
    let sessions_dir = dir.path().join("sessions");

    let faux = register_faux_provider(RegisterFauxProviderOptions::default());
    let model = faux.get_model();

    let saw_tool_result = Arc::new(Mutex::new(false));
    let saw_tool_result_clone = Arc::clone(&saw_tool_result);
    faux.set_responses(vec![
        FauxResponseStep::from(faux_assistant_message(
            vec![faux_tool_call(
                "get_order_status",
                make_args(&[("order_id", json!("#W12345"))]),
                Some("call_ord_1".to_string()),
            )],
            FauxAssistantMessageOptions {
                stop_reason: Some(StopReason::ToolUse),
                ..Default::default()
            },
        )),
        FauxResponseStep::from_sync(move |ctx, _, _, _| {
            assert_eq!(ctx.messages.len(), 4);
            assert!(matches!(ctx.messages[0], Message::System(_)));
            assert!(matches!(ctx.messages[1], Message::User(_)));
            assert!(matches!(ctx.messages[2], Message::Assistant(_)));
            match &ctx.messages[3] {
                Message::ToolResult(tr) => {
                    assert_eq!(tr.tool_call_id, "call_ord_1");
                    assert_eq!(tr.tool_name, "get_order_status");
                    assert!(!tr.is_error);
                    *saw_tool_result_clone.lock().unwrap() = true;
                }
                other => panic!("expected ToolResult message, got {other:?}"),
            }
            Ok(faux_assistant_text(
                "Order #W12345 is currently delivered.",
            ))
        }),
    ]);

    let cfg = base_config(dir.path().to_path_buf(), sessions_dir, model);
    let server = spawn_test_server(cfg).await;

    let custom_tools = json!([
        {
            "name": "get_order_status",
            "description": "Look up retail order status by ID.",
            "parameters": {
                "type": "object",
                "properties": {
                    "order_id": { "type": "string" }
                },
                "required": ["order_id"]
            }
        }
    ]);

    let user_msg = json!({
        "role": "user",
        "content": "What is the status of order #W12345?",
        "timestamp": 1700000001000u64
    });

    // Turn 1: model emits toolCall
    let resp1 = server
        .client
        .post(format!("{}/complete", server.base_url))
        .json(&json!({
            "system_prompt": "Retail support agent.",
            "messages": [user_msg.clone()],
            "tools": custom_tools.clone()
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp1.status().as_u16(), 200);
    let mut asst1: Value = resp1.json().await.unwrap();
    assert_eq!(asst1["stopReason"], "toolUse");
    asst1
        .as_object_mut()
        .unwrap()
        .insert("role".to_string(), json!("assistant"));

    // Turn 2: caller appends assistant + toolResult and calls POST /complete again
    let tool_result_msg = json!({
        "role": "toolResult",
        "toolCallId": "call_ord_1",
        "toolName": "get_order_status",
        "content": [{ "type": "text", "text": "{\"status\":\"delivered\"}" }],
        "isError": false,
        "timestamp": 1700000002000u64
    });

    let resp2 = server
        .client
        .post(format!("{}/complete", server.base_url))
        .json(&json!({
            "system_prompt": "Retail support agent.",
            "messages": [user_msg, asst1, tool_result_msg],
            "tools": custom_tools
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp2.status().as_u16(), 200);
    let asst2: Value = resp2.json().await.unwrap();
    assert!(*saw_tool_result.lock().unwrap());
    assert_eq!(asst2["stopReason"], "stop");
    assert_eq!(
        asst2["content"][0]["text"],
        "Order #W12345 is currently delivered."
    );

    faux.unregister();
}

// =========================================================================
// Test 11: Default DeepSeek config uses Anthropic Messages 400K / 128K + Short KV cache
// =========================================================================
#[test]
fn test_11_default_deepseek_config_uses_anthropic_400k_128k() {
    let cfg = ServerConfig::default();
    assert_eq!(cfg.default_model.provider, "deepseek");
    assert_eq!(cfg.default_model.id, "deepseek-flash");
    assert_eq!(cfg.default_model.api, "anthropic-messages");
    assert_eq!(
        cfg.default_model.base_url,
        "https://api.deepseek.com/anthropic"
    );
    assert_eq!(cfg.default_model.context_window, 400_000);
    assert_eq!(cfg.default_model.max_tokens, 128_000);
    assert_eq!(cfg.cache_retention, Some(CacheRetention::Short));
    assert_eq!(cfg.default_thinking_level, ThinkingLevel::High);
}

// =========================================================================
// Test 12: Explicit CLI & request overrides preserve api, base_url, context_window, max_tokens
// =========================================================================
#[tokio::test]
async fn test_12_cli_and_request_overrides_preserve_explicit_api_and_limits() {
    let empty_env = HashMap::new();

    // Explicit openai-responses + explicit base-url + limits
    let cli = parse_cli_args_with_env(
        [
            "--api",
            "openai-responses",
            "--base-url",
            "https://api.deepseek.com",
            "--context-window",
            "65536",
            "--max-tokens",
            "8192",
        ],
        &empty_env,
    )
    .expect("parse cli")
    .expect("cli args");
    assert_eq!(cli.config.default_model.api, "openai-responses");
    assert_eq!(cli.config.default_model.base_url, "https://api.deepseek.com");
    assert_eq!(cli.config.default_model.context_window, 65_536);
    assert_eq!(cli.config.default_model.max_tokens, 8_192);

    // Explicit openai-responses WITHOUT base-url should adjust DeepSeek's base_url off /anthropic
    let cli_auto_base =
        parse_cli_args_with_env(["--api", "openai-responses"], &empty_env)
            .expect("parse cli auto base")
            .expect("cli args");
    assert_eq!(cli_auto_base.config.default_model.api, "openai-responses");
    assert_eq!(
        cli_auto_base.config.default_model.base_url,
        "https://api.deepseek.com"
    );

    // Selecting deepseek-reasoner retains Anthropic 400K/128K preset with reasoning=true
    let cli_reasoner =
        parse_cli_args_with_env(["--model", "deepseek-reasoner"], &empty_env)
            .expect("parse cli reasoner")
            .expect("cli args");
    assert_eq!(cli_reasoner.config.default_model.id, "deepseek-reasoner");
    assert_eq!(cli_reasoner.config.default_model.api, "anthropic-messages");
    assert_eq!(
        cli_reasoner.config.default_model.base_url,
        "https://api.deepseek.com/anthropic"
    );
    assert!(cli_reasoner.config.default_model.reasoning);
    assert_eq!(cli_reasoner.config.default_model.context_window, 400_000);
    assert_eq!(cli_reasoner.config.default_model.max_tokens, 128_000);

    // Request-level overrides on POST /sessions
    let dir = tempdir().unwrap();
    let sessions_dir = dir.path().join("sessions");
    let faux = register_faux_provider(RegisterFauxProviderOptions::default());
    let cfg = base_config(dir.path().to_path_buf(), sessions_dir, faux.get_model());
    let server = spawn_test_server(cfg).await;

    let created: Value = server
        .client
        .post(format!("{}/sessions", server.base_url))
        .json(&json!({
            "api": "openai-responses",
            "base_url": "https://override.local",
            "context_window": 32000,
            "max_tokens": 4096
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sid = created["id"].as_str().unwrap();

    let sess: Value = server
        .client
        .get(format!("{}/sessions/{}", server.base_url, sid))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(sess["model"]["api"], "openai-responses");
    assert_eq!(sess["model"]["baseUrl"], "https://override.local");
    assert_eq!(sess["model"]["contextWindow"], 32_000);
    assert_eq!(sess["model"]["maxTokens"], 4_096);

    faux.unregister();
}

// =========================================================================
// Test 13: Base tools and GET /tools are sorted lexicographically by name
// =========================================================================
#[tokio::test]
async fn test_13_base_tools_and_get_tools_are_lexicographically_sorted() {
    let dir = tempdir().unwrap();
    let sessions_dir = dir.path().join("sessions");
    let faux = register_faux_provider(RegisterFauxProviderOptions::default());

    let (zeta, _, _) = RecordingTool::new("zeta_tool");
    let (alpha, _, _) = RecordingTool::new("alpha_tool");

    let mut cfg = base_config(dir.path().to_path_buf(), sessions_dir, faux.get_model());
    cfg.tools_mode = ToolsMode::All;
    cfg.extra_tools = vec![Arc::new(zeta), Arc::new(alpha)];

    let names: Vec<String> = cfg
        .build_base_tools()
        .into_iter()
        .map(|t| t.name().to_string())
        .collect();
    let mut expected = names.clone();
    expected.sort();
    assert_eq!(names, expected, "build_base_tools() must be lexicographically sorted");

    let server = spawn_test_server(cfg).await;
    let tools_json: Value = server
        .client
        .get(format!("{}/tools", server.base_url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let api_names: Vec<String> = tools_json
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(api_names, expected, "GET /tools must return lexicographically sorted tools");

    faux.unregister();
}

struct HugeOutputTool {
    payload: String,
}

#[async_trait]
impl AgentTool for HugeOutputTool {
    fn name(&self) -> &str {
        "huge_dump"
    }

    fn label(&self) -> &str {
        "huge_dump"
    }

    fn description(&self) -> &str {
        "Returns an oversized payload to trigger L1 disk spill"
    }

    fn parameters(&self) -> JsonValue {
        json!({ "type": "object", "properties": {} })
    }

    async fn execute(
        &self,
        _tool_call_id: String,
        _params: JsonValue,
        _signal: Option<AbortSignal>,
        _on_update: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String> {
        Ok(AgentToolResult::text(self.payload.clone()))
    }
}

// =========================================================================
// Test 14: L1 SpillPolicy spills oversized tool result to temp dir, never cwd
// =========================================================================
#[tokio::test]
async fn test_14_l1_spill_policy_spills_oversized_tool_result_to_temp_not_cwd() {
    let dir = tempdir().unwrap();
    let cwd = dir.path().join("workspace");
    let sessions_dir = dir.path().join("sessions");
    fs::create_dir_all(&cwd).unwrap();

    let faux = register_faux_provider(RegisterFauxProviderOptions::default());
    let model = faux.get_model();

    let huge_payload = format!(
        "HEAD_MARKER\n{}\nTAIL_MARKER",
        "X".repeat(70_000)
    );
    faux.set_responses(vec![
        FauxResponseStep::from(faux_assistant_message(
            vec![faux_tool_call("huge_dump", serde_json::Map::new(), None)],
            FauxAssistantMessageOptions {
                stop_reason: Some(StopReason::ToolUse),
                ..Default::default()
            },
        )),
        FauxResponseStep::from(faux_assistant_text("Inspected spilled output.")),
    ]);

    let mut cfg = base_config(cwd.clone(), sessions_dir, model);
    cfg.tools_mode = ToolsMode::None;
    cfg.extra_tools = vec![Arc::new(HugeOutputTool {
        payload: huge_payload.clone(),
    })];

    let server = spawn_test_server(cfg).await;

    let created: Value = server
        .client
        .post(format!("{}/sessions", server.base_url))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sid = created["id"].as_str().unwrap().to_string();

    let sse_resp = server
        .client
        .post(format!("{}/sessions/{}/prompt", server.base_url, sid))
        .json(&json!({ "message": "Dump huge data" }))
        .send()
        .await
        .unwrap();
    let events = collect_sse_events(sse_resp).await;
    assert!(events.iter().any(|e| e.event == "agent_end"));

    let sess: Value = server
        .client
        .get(format!("{}/sessions/{}", server.base_url, sid))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let tool_result_text = sess["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "toolResult")
        .and_then(|m| m["content"][0]["text"].as_str())
        .expect("persisted toolResult text");

    assert!(
        tool_result_text.contains("Full formatted result stored at:"),
        "expected L1 spill notice, got len={}",
        tool_result_text.len()
    );
    assert!(tool_result_text.contains("HEAD_MARKER"));
    assert!(tool_result_text.contains("TAIL_MARKER"));

    // Extract spilled path and verify it lives under temp_dir/pi-server-spill/<sid>, NOT cwd
    let marker = "Full formatted result stored at: ";
    let after = tool_result_text.split(marker).nth(1).expect("spill path");
    let spilled_path_str = after
        .split(". Use read")
        .next()
        .expect("spill path end")
        .trim();
    let spilled_path = PathBuf::from(spilled_path_str);
    assert!(
        spilled_path.exists(),
        "spilled file must exist at {}",
        spilled_path.display()
    );
    assert!(
        spilled_path.starts_with(std::env::temp_dir().join("pi-server-spill")),
        "spilled file must live under temp_dir/pi-server-spill, got {}",
        spilled_path.display()
    );
    assert_eq!(fs::read_to_string(&spilled_path).unwrap(), huge_payload);

    // User workspace `cwd` must remain 100% untouched!
    let cwd_entries: Vec<_> = fs::read_dir(&cwd).unwrap().collect();
    assert!(
        cwd_entries.is_empty(),
        "cwd must remain completely clean of spill files, found {cwd_entries:?}"
    );

    // Deleting session cleans up session spill dir too
    let del = server
        .client
        .delete(format!("{}/sessions/{}", server.base_url, sid))
        .send()
        .await
        .unwrap();
    assert_eq!(del.status().as_u16(), 200);
    assert!(!spilled_path.exists());

    faux.unregister();
}

// =========================================================================
// Test 15: GET /sessions/{id} exposes compactionStats & model window metadata,
//          and SSE turn_end carries usage.cacheRead & usage.cacheWrite
// =========================================================================
#[tokio::test]
async fn test_15_get_session_exposes_compaction_stats_and_model_telemetry() {
    let dir = tempdir().unwrap();
    let sessions_dir = dir.path().join("sessions");

    let faux = register_faux_provider(RegisterFauxProviderOptions::default());
    let mut model = faux.get_model();
    model.context_window = 400_000;
    model.max_tokens = 128_000;
    model.base_url = "https://api.deepseek.com/anthropic".to_string();

    faux.set_responses(vec![
        FauxResponseStep::from(faux_assistant_text("First turn response!")),
        FauxResponseStep::from(faux_assistant_text("Second cached turn response!")),
    ]);

    let cfg = base_config(dir.path().to_path_buf(), sessions_dir, model.clone());
    let server = spawn_test_server(cfg).await;

    let created: Value = server
        .client
        .post(format!("{}/sessions", server.base_url))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sid = created["id"].as_str().unwrap().to_string();

    // Turn 1 populates prefix KV cache (`cacheWrite > 0`)
    let sse_resp1 = server
        .client
        .post(format!("{}/sessions/{}/prompt", server.base_url, sid))
        .json(&json!({ "message": "Hello cache turn one" }))
        .send()
        .await
        .unwrap();
    let events1 = collect_sse_events(sse_resp1).await;
    let turn_end1 = events1
        .iter()
        .find(|e| e.event == "turn_end")
        .expect("turn_end 1 SSE event");
    assert!(
        turn_end1.data["message"]["usage"]["cacheWrite"]
            .as_u64()
            .unwrap_or(0)
            > 0,
        "turn 1 should report non-zero usage.cacheWrite in SSE turn_end"
    );

    // Turn 2 hits the warm prefix KV cache (`cacheRead > 0`)
    let sse_resp2 = server
        .client
        .post(format!("{}/sessions/{}/prompt", server.base_url, sid))
        .json(&json!({ "message": "Hello cache turn two" }))
        .send()
        .await
        .unwrap();
    let events2 = collect_sse_events(sse_resp2).await;
    let turn_end2 = events2
        .iter()
        .find(|e| e.event == "turn_end")
        .expect("turn_end 2 SSE event");
    assert!(
        turn_end2.data["message"]["usage"]["cacheRead"]
            .as_u64()
            .unwrap_or(0)
            > 0,
        "turn 2 should report non-zero usage.cacheRead in SSE turn_end"
    );
    let agent_end2 = events2
        .iter()
        .find(|e| e.event == "agent_end")
        .expect("agent_end 2 SSE event");
    let asst_in_end = agent_end2.data["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "assistant")
        .expect("assistant message in agent_end");
    assert!(asst_in_end["usage"]["cacheRead"].as_u64().unwrap_or(0) > 0);
    assert!(asst_in_end["usage"]["cacheWrite"].is_u64());

    let sess: Value = server
        .client
        .get(format!("{}/sessions/{}", server.base_url, sid))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    assert_eq!(sess["compactionStats"]["l2Prunes"], 0);
    assert_eq!(sess["compactionStats"]["l3Compactions"], 0);
    assert_eq!(sess["compactionStats"]["overflowRecoveries"], 0);
    assert_eq!(sess["compactionStats"]["l3SkippedAfterL2"], 0);

    assert_eq!(sess["model"]["id"], model.id);
    assert_eq!(sess["model"]["provider"], model.provider);
    assert_eq!(sess["model"]["api"], model.api);
    assert_eq!(sess["model"]["baseUrl"], "https://api.deepseek.com/anthropic");
    assert_eq!(sess["model"]["contextWindow"], 400_000);
    assert_eq!(sess["model"]["maxTokens"], 128_000);

    faux.unregister();
}

// =========================================================================
// Test 16: GET /tools includes `subagent` in strict lexicographic order
// =========================================================================
#[tokio::test]
async fn test_16_get_tools_includes_subagent_in_lexicographic_order() {
    let dir = tempdir().unwrap();
    let sessions_dir = dir.path().join("sessions");
    let faux = register_faux_provider(RegisterFauxProviderOptions::default());

    let mut cfg = base_config(dir.path().to_path_buf(), sessions_dir, faux.get_model());
    cfg.tools_mode = ToolsMode::All;

    let names: Vec<String> = cfg
        .build_base_tools()
        .into_iter()
        .map(|t| t.name().to_string())
        .collect();
    assert_eq!(names.len(), 9, "ToolsMode::All + subagent should expose 9 tools: {names:?}");
    let mut expected = names.clone();
    expected.sort();
    assert_eq!(names, expected, "build_base_tools() must be lexicographically sorted");

    let read_pos = names.iter().position(|n| n == "read").expect("read tool");
    let subagent_pos = names
        .iter()
        .position(|n| n == "subagent")
        .expect("subagent tool");
    let write_pos = names.iter().position(|n| n == "write").expect("write tool");
    assert!(
        read_pos < subagent_pos && subagent_pos < write_pos,
        "subagent must sit between read and write: {names:?}"
    );

    let server = spawn_test_server(cfg).await;

    let health: Value = server
        .client
        .get(format!("{}/health", server.base_url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health["tools_count"], 9);

    let tools_json: Value = server
        .client
        .get(format!("{}/tools", server.base_url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let api_names: Vec<String> = tools_json
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(api_names, expected);
    assert!(api_names.iter().any(|n| n == "subagent"));

    faux.unregister();
}

// =========================================================================
// Test 17: Skill isolation (parent gets general-helper only; document child gets document-office only)
// =========================================================================
#[tokio::test]
async fn test_17_skill_isolation_parent_vs_document_subagent() {
    let dir = tempdir().unwrap();
    let sessions_dir = dir.path().join("sessions");
    let skills_root = dir.path().join("skills");

    let doc_skill_dir = skills_root.join("document-office");
    fs::create_dir_all(&doc_skill_dir).unwrap();
    fs::write(
        doc_skill_dir.join("SKILL.md"),
        "---\nname: document-office\ndescription: Institutional office workbook and document recipes.\n---\n# Document Office\nUse formualizer.\n",
    )
    .unwrap();

    let general_skill_dir = skills_root.join("general-helper");
    fs::create_dir_all(&general_skill_dir).unwrap();
    fs::write(
        general_skill_dir.join("SKILL.md"),
        "---\nname: general-helper\ndescription: General workspace helper instructions.\n---\n# General Helper\nBe concise.\n",
    )
    .unwrap();

    let faux = register_faux_provider(RegisterFauxProviderOptions::default());
    let model = faux.get_model();

    let parent_dump = Arc::new(Mutex::new(Option::<String>::None));
    let child_dump = Arc::new(Mutex::new(Option::<String>::None));
    let parent_dump_clone = Arc::clone(&parent_dump);
    let child_dump_clone = Arc::clone(&child_dump);

    faux.set_responses(vec![
        // Turn 1 (parent): capture parent prompt/messages
        FauxResponseStep::from_sync(move |ctx, _, _, _| {
            *parent_dump_clone.lock().unwrap() = Some(format!("{:?}", ctx.messages));
            Ok(faux_assistant_message(
                vec![faux_tool_call(
                    "subagent",
                    make_args(&[
                        ("preset", json!("document")),
                        ("task", json!("Create summary.xlsx in workspace")),
                    ]),
                    Some("call_sub_skill".to_string()),
                )],
                FauxAssistantMessageOptions {
                    stop_reason: Some(StopReason::ToolUse),
                    ..Default::default()
                },
            ))
        }),
        // Turn 2 (child document subagent): capture child prompt/messages
        FauxResponseStep::from_sync(move |ctx, _, _, _| {
            *child_dump_clone.lock().unwrap() = Some(format!("{:?}", ctx.messages));
            Ok(faux_assistant_text("Child built summary.xlsx cleanly."))
        }),
        // Turn 3 (parent final): wrap up
        FauxResponseStep::from(faux_assistant_text("Done via document subagent.")),
    ]);

    let mut cfg = base_config(dir.path().to_path_buf(), sessions_dir, model);
    cfg.skill_dirs = vec![skills_root];
    cfg.tools_mode = ToolsMode::ReadOnly;

    let server = spawn_test_server(cfg).await;

    let skills_resp: Value = server
        .client
        .get(format!("{}/skills", server.base_url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(skills_resp["skills"].as_array().unwrap().len(), 2);
    assert!(skills_resp["diagnostics"].as_array().unwrap().is_empty());

    let created: Value = server
        .client
        .post(format!("{}/sessions", server.base_url))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sid = created["id"].as_str().unwrap();

    let sse = server
        .client
        .post(format!("{}/sessions/{}/prompt", server.base_url, sid))
        .json(&json!({ "message": "Please build summary.xlsx" }))
        .send()
        .await
        .unwrap();
    let events = collect_sse_events(sse).await;
    assert!(events.iter().any(|e| e.event == "agent_end"));

    let parent_str = parent_dump
        .lock()
        .unwrap()
        .clone()
        .expect("parent turn captured");
    assert!(
        parent_str.contains("general-helper"),
        "parent must receive general-helper skill"
    );
    assert!(
        !parent_str.contains("document-office"),
        "parent MUST NOT receive subagent-only document-office skill"
    );

    let child_str = child_dump
        .lock()
        .unwrap()
        .clone()
        .expect("child turn captured");
    assert!(
        child_str.contains("document-office"),
        "document child must receive document-office skill"
    );
    assert!(
        !child_str.contains("general-helper"),
        "document child MUST NOT receive parent general-helper skill"
    );

    faux.unregister();
}

// =========================================================================
// Test 18: End-to-end subagent(preset="document") defaults to Deep & reports telemetry
// =========================================================================
#[tokio::test]
async fn test_18_prompt_delegates_to_document_subagent_deep_and_reports_telemetry() {
    let dir = tempdir().unwrap();
    let sessions_dir = dir.path().join("sessions");

    let faux = register_faux_provider(RegisterFauxProviderOptions::default());
    let model = faux.get_model();

    let (audit_tool, _, audit_count) = RecordingTool::new("audit_sheet");
    let resolved_modes = Arc::new(Mutex::new(Vec::<SubagentMode>::new()));
    let resolved_modes_clone = Arc::clone(&resolved_modes);

    faux.set_responses(vec![
        // Parent delegates to document subagent without explicit mode -> defaults to Deep
        FauxResponseStep::from(faux_assistant_message(
            vec![faux_tool_call(
                "subagent",
                make_args(&[
                    ("preset", json!("document")),
                    ("task", json!("Audit Q4 financial workbook")),
                ]),
                Some("call_doc_deep".to_string()),
            )],
            FauxAssistantMessageOptions {
                stop_reason: Some(StopReason::ToolUse),
                ..Default::default()
            },
        )),
        // Child Turn 1: calls audit_sheet
        FauxResponseStep::from(faux_assistant_message(
            vec![faux_tool_call(
                "audit_sheet",
                make_args(&[("target", json!("q4.xlsx"))]),
                Some("call_child_audit".to_string()),
            )],
            FauxAssistantMessageOptions {
                stop_reason: Some(StopReason::ToolUse),
                ..Default::default()
            },
        )),
        // Child Turn 2: returns compact summary
        FauxResponseStep::from(faux_assistant_text(
            "Workbook q4.xlsx verified: 0 formula errors.",
        )),
        // Parent final reply
        FauxResponseStep::from(faux_assistant_text("Q4 workbook audit complete.")),
    ]);

    let mut cfg = base_config(dir.path().to_path_buf(), sessions_dir, model);
    cfg.tools_mode = ToolsMode::None;
    cfg.extra_tools = vec![Arc::new(audit_tool)];
    cfg.subagent_model_resolver = Some(Arc::new(move |mode, parent_model| {
        resolved_modes_clone.lock().unwrap().push(mode);
        let mut m = parent_model.clone();
        m.id = match mode {
            SubagentMode::Deep => "mock-deep-reasoner".to_string(),
            SubagentMode::Fast => "mock-fast-chat".to_string(),
        };
        m
    }));

    let server = spawn_test_server(cfg).await;

    let created: Value = server
        .client
        .post(format!("{}/sessions", server.base_url))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sid = created["id"].as_str().unwrap();

    let sse = server
        .client
        .post(format!("{}/sessions/{}/prompt", server.base_url, sid))
        .json(&json!({ "message": "Audit q4.xlsx" }))
        .send()
        .await
        .unwrap();
    let events = collect_sse_events(sse).await;
    assert!(events.iter().any(|e| e.event == "agent_end"));
    assert_eq!(audit_count.load(Ordering::SeqCst), 1);
    assert_eq!(*resolved_modes.lock().unwrap(), vec![SubagentMode::Deep]);

    let sess: Value = server
        .client
        .get(format!("{}/sessions/{}", server.base_url, sid))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    let runs = sess["subagentRuns"]
        .as_array()
        .expect("subagentRuns array on GET /sessions/{id}");
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["preset"], "document");
    assert_eq!(runs[0]["mode"], "deep");
    assert_eq!(runs[0]["modelId"], "mock-deep-reasoner");
    assert_eq!(runs[0]["turns"], 2);
    assert_eq!(runs[0]["toolCalls"], 1);
    assert_eq!(runs[0]["isError"], false);

    let totals = &sess["subagentTotals"];
    assert_eq!(totals["runs"], 1);
    assert_eq!(totals["turns"], 2);
    assert_eq!(totals["toolCalls"], 1);
    assert!(totals["inputTokens"].is_u64());
    assert!(totals["outputTokens"].as_u64().unwrap() > 0);
    assert!(totals["cacheReadTokens"].is_u64());
    assert!(totals["cacheWriteTokens"].is_u64());
    assert!(totals["costUsd"].is_f64());

    faux.unregister();
}

// =========================================================================
// Test 19: Explicit mode="fast" routes child to SubagentMode::Fast and records mode="fast"
// =========================================================================
#[tokio::test]
async fn test_19_subagent_explicit_fast_mode_routes_and_records_fast() {
    let dir = tempdir().unwrap();
    let sessions_dir = dir.path().join("sessions");

    let faux = register_faux_provider(RegisterFauxProviderOptions::default());
    let model = faux.get_model();

    let resolved_modes = Arc::new(Mutex::new(Vec::<SubagentMode>::new()));
    let resolved_modes_clone = Arc::clone(&resolved_modes);

    faux.set_responses(vec![
        FauxResponseStep::from(faux_assistant_message(
            vec![faux_tool_call(
                "subagent",
                make_args(&[
                    ("preset", json!("document")),
                    ("mode", json!("fast")),
                    ("task", json!("Mechanically fill template.xlsx from single CSV")),
                ]),
                Some("call_doc_fast".to_string()),
            )],
            FauxAssistantMessageOptions {
                stop_reason: Some(StopReason::ToolUse),
                ..Default::default()
            },
        )),
        FauxResponseStep::from(faux_assistant_text("Filled template.xlsx.")),
        FauxResponseStep::from(faux_assistant_text("Template filled via fast mode.")),
    ]);

    let mut cfg = base_config(dir.path().to_path_buf(), sessions_dir, model);
    cfg.tools_mode = ToolsMode::None;
    cfg.subagent_model_resolver = Some(Arc::new(move |mode, parent_model| {
        resolved_modes_clone.lock().unwrap().push(mode);
        let mut m = parent_model.clone();
        m.id = match mode {
            SubagentMode::Deep => "mock-deep-reasoner".to_string(),
            SubagentMode::Fast => "mock-fast-chat".to_string(),
        };
        m
    }));

    let server = spawn_test_server(cfg).await;

    let created: Value = server
        .client
        .post(format!("{}/sessions", server.base_url))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sid = created["id"].as_str().unwrap();

    let sse = server
        .client
        .post(format!("{}/sessions/{}/prompt", server.base_url, sid))
        .json(&json!({ "message": "Fill template fast" }))
        .send()
        .await
        .unwrap();
    let events = collect_sse_events(sse).await;
    assert!(events.iter().any(|e| e.event == "agent_end"));
    assert_eq!(*resolved_modes.lock().unwrap(), vec![SubagentMode::Fast]);

    let sess: Value = server
        .client
        .get(format!("{}/sessions/{}", server.base_url, sid))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    let runs = sess["subagentRuns"].as_array().expect("subagentRuns array");
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["preset"], "document");
    assert_eq!(runs[0]["mode"], "fast");
    assert_eq!(runs[0]["modelId"], "mock-fast-chat");
    assert_eq!(sess["subagentTotals"]["runs"], 1);

    faux.unregister();
}

// =========================================================================
// Test 20: Parent system prompt appends <subagent_delegation> idempotently
// =========================================================================
#[tokio::test]
async fn test_20_parent_system_prompt_appends_delegation_guidance_idempotently() {
    let dir = tempdir().unwrap();
    let sessions_dir = dir.path().join("sessions");

    let faux = register_faux_provider(RegisterFauxProviderOptions::default());
    let model = faux.get_model();

    let captured = Arc::new(Mutex::new(Vec::<String>::new()));
    let c1 = Arc::clone(&captured);
    let c2 = Arc::clone(&captured);
    let c3 = Arc::clone(&captured);

    faux.set_responses(vec![
        FauxResponseStep::from_sync(move |ctx, _, _, _| {
            c1.lock()
                .unwrap()
                .push(pi_ai::get_current_system_prompt(&ctx.messages));
            Ok(faux_assistant_text("ok 1"))
        }),
        FauxResponseStep::from_sync(move |ctx, _, _, _| {
            c2.lock()
                .unwrap()
                .push(pi_ai::get_current_system_prompt(&ctx.messages));
            Ok(faux_assistant_text("ok 2"))
        }),
        FauxResponseStep::from_sync(move |ctx, _, _, _| {
            c3.lock()
                .unwrap()
                .push(pi_ai::get_current_system_prompt(&ctx.messages));
            Ok(faux_assistant_text("ok 3"))
        }),
    ]);

    let mut cfg = base_config(dir.path().to_path_buf(), sessions_dir, model);
    cfg.tools_mode = ToolsMode::ReadOnly;
    let server = spawn_test_server(cfg).await;

    // Case A: default system prompt
    let s1: Value = server
        .client
        .post(format!("{}/sessions", server.base_url))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let r1 = server
        .client
        .post(format!(
            "{}/sessions/{}/prompt",
            server.base_url,
            s1["id"].as_str().unwrap()
        ))
        .json(&json!({ "message": "hi default" }))
        .send()
        .await
        .unwrap();
    let _ = collect_sse_events(r1).await;

    // Case B: custom system prompt
    let s2: Value = server
        .client
        .post(format!("{}/sessions", server.base_url))
        .json(&json!({ "system_prompt": "Custom institutional analyst prompt." }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let r2 = server
        .client
        .post(format!(
            "{}/sessions/{}/prompt",
            server.base_url,
            s2["id"].as_str().unwrap()
        ))
        .json(&json!({ "message": "hi custom" }))
        .send()
        .await
        .unwrap();
    let _ = collect_sse_events(r2).await;

    // Case C: custom prompt already containing <subagent_delegation> (must be idempotent)
    let already = "Custom prompt.\n\n<subagent_delegation>\nCustom rule\n</subagent_delegation>";
    let s3: Value = server
        .client
        .post(format!("{}/sessions", server.base_url))
        .json(&json!({ "system_prompt": already }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let r3 = server
        .client
        .post(format!(
            "{}/sessions/{}/prompt",
            server.base_url,
            s3["id"].as_str().unwrap()
        ))
        .json(&json!({ "message": "hi idempotent" }))
        .send()
        .await
        .unwrap();
    let _ = collect_sse_events(r3).await;

    let prompts = captured.lock().unwrap();
    assert_eq!(prompts.len(), 3);
    assert!(
        prompts[0].contains("<subagent_delegation>"),
        "default prompt must include <subagent_delegation>: {}",
        prompts[0]
    );
    assert!(prompts[0].contains("document"));
    assert!(
        prompts[1].contains("Custom institutional analyst prompt.")
            && prompts[1].contains("<subagent_delegation>"),
        "custom prompt must append <subagent_delegation>: {}",
        prompts[1]
    );
    assert_eq!(
        prompts[2].matches("<subagent_delegation>").count(),
        1,
        "must not duplicate <subagent_delegation>: {}",
        prompts[2]
    );
    assert!(prompts[2].starts_with(already));

    faux.unregister();
}

// =========================================================================
// Test 21: Delegation guidance omitted when registry empty or ToolsMode::None
// =========================================================================
#[tokio::test]
async fn test_21_delegation_guidance_omitted_when_registry_empty_or_tools_none() {
    let dir = tempdir().unwrap();
    let faux = register_faux_provider(RegisterFauxProviderOptions::default());
    let model = faux.get_model();

    let captured = Arc::new(Mutex::new(Vec::<String>::new()));
    let c1 = Arc::clone(&captured);
    let c2 = Arc::clone(&captured);

    faux.set_responses(vec![
        FauxResponseStep::from_sync(move |ctx, _, _, _| {
            c1.lock()
                .unwrap()
                .push(pi_ai::get_current_system_prompt(&ctx.messages));
            Ok(faux_assistant_text("ok empty"))
        }),
        FauxResponseStep::from_sync(move |ctx, _, _, _| {
            c2.lock()
                .unwrap()
                .push(pi_ai::get_current_system_prompt(&ctx.messages));
            Ok(faux_assistant_text("ok none"))
        }),
    ]);

    // Case A: empty SubagentRegistry with ToolsMode::ReadOnly
    let mut cfg_empty = base_config(
        dir.path().to_path_buf(),
        dir.path().join("sessions_empty"),
        model.clone(),
    );
    cfg_empty.tools_mode = ToolsMode::ReadOnly;
    cfg_empty.subagent_registry = SubagentRegistry::new();
    let srv_empty = spawn_test_server(cfg_empty).await;
    let s1: Value = srv_empty
        .client
        .post(format!("{}/sessions", srv_empty.base_url))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let r1 = srv_empty
        .client
        .post(format!(
            "{}/sessions/{}/prompt",
            srv_empty.base_url,
            s1["id"].as_str().unwrap()
        ))
        .json(&json!({ "message": "hi" }))
        .send()
        .await
        .unwrap();
    let _ = collect_sse_events(r1).await;

    // Case B: default SubagentRegistry with ToolsMode::None
    let mut cfg_none = base_config(
        dir.path().to_path_buf(),
        dir.path().join("sessions_none"),
        model,
    );
    cfg_none.tools_mode = ToolsMode::None;
    let srv_none = spawn_test_server(cfg_none).await;
    let s2: Value = srv_none
        .client
        .post(format!("{}/sessions", srv_none.base_url))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let r2 = srv_none
        .client
        .post(format!(
            "{}/sessions/{}/prompt",
            srv_none.base_url,
            s2["id"].as_str().unwrap()
        ))
        .json(&json!({ "message": "hi" }))
        .send()
        .await
        .unwrap();
    let _ = collect_sse_events(r2).await;

    let prompts = captured.lock().unwrap();
    assert_eq!(prompts.len(), 2);
    assert!(
        !prompts[0].contains("<subagent_delegation>"),
        "empty registry must not inject <subagent_delegation>"
    );
    assert!(
        !prompts[1].contains("<subagent_delegation>"),
        "ToolsMode::None must not inject <subagent_delegation>"
    );

    faux.unregister();
}

// =========================================================================
// Test 22: Default config (enable_web_tools = false) omits web_search / web_fetch
// =========================================================================
#[tokio::test]
async fn test_22_default_config_omits_web_tools_and_health_reports_disabled() {
    let dir = tempdir().unwrap();
    let sessions_dir = dir.path().join("sessions");
    let faux = register_faux_provider(RegisterFauxProviderOptions::default());

    let mut cfg = base_config(dir.path().to_path_buf(), sessions_dir, faux.get_model());
    cfg.tools_mode = ToolsMode::All;
    assert!(!cfg.enable_web_tools);

    let server = spawn_test_server(cfg).await;

    let health: Value = server
        .client
        .get(format!("{}/health", server.base_url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health["web_tools_enabled"], false);
    assert_eq!(health["tools_count"], 9);

    let tools_json: Value = server
        .client
        .get(format!("{}/tools", server.base_url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let names: Vec<String> = tools_json
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    assert!(!names.iter().any(|n| n == "web_search" || n == "web_fetch"));

    faux.unregister();
}

// =========================================================================
// Test 23: --enable-web-tools CLI flag + DSH readiness gate + lexicographic order
// =========================================================================
#[tokio::test]
async fn test_23_enable_web_tools_cli_flag_and_readiness_gate() {
    let dir = tempdir().unwrap();
    let empty_env = HashMap::new();

    // Case A: --enable-web-tools + --web-tools-base-url + explicit API key -> ready & mounted
    let cli = parse_cli_args_with_env(
        [
            "--cwd",
            dir.path().to_str().unwrap(),
            "--sessions-dir",
            dir.path().join("sessions_a").to_str().unwrap(),
            "--tools",
            "all",
            "--enable-web-tools",
            "--web-tools-base-url",
            "http://127.0.0.1:9999/v1/tools",
            "--api-key",
            "sk-ready-key",
        ],
        &empty_env,
    )
    .expect("parse cli")
    .expect("cli args");

    assert!(cli.config.enable_web_tools);
    let resolved_web = cli.config.resolve_web_tools_config();
    assert_eq!(resolved_web.base_url, "http://127.0.0.1:9999/v1/tools");
    assert!(resolved_web.is_ready());

    let server_ready = spawn_test_server(cli.config).await;
    let health_ready: Value = server_ready
        .client
        .get(format!("{}/health", server_ready.base_url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health_ready["web_tools_enabled"], true);
    assert_eq!(health_ready["tools_count"], 11);

    let tools_ready: Value = server_ready
        .client
        .get(format!("{}/tools", server_ready.base_url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let names_ready: Vec<String> = tools_ready
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    let mut sorted = names_ready.clone();
    sorted.sort();
    assert_eq!(names_ready, sorted, "GET /tools must remain lexicographically sorted");
    assert!(names_ready.iter().any(|n| n == "web_fetch"));
    assert!(names_ready.iter().any(|n| n == "web_search"));
    let sub_pos = names_ready.iter().position(|n| n == "subagent").unwrap();
    let fetch_pos = names_ready.iter().position(|n| n == "web_fetch").unwrap();
    let search_pos = names_ready.iter().position(|n| n == "web_search").unwrap();
    let write_pos = names_ready.iter().position(|n| n == "write").unwrap();
    assert!(sub_pos < fetch_pos && fetch_pos < search_pos && search_pos < write_pos);

    // Also verify PI_ENABLE_WEB_TOOLS=true env var works
    let mut env_on = HashMap::new();
    env_on.insert("PI_ENABLE_WEB_TOOLS".to_string(), "true".to_string());
    let cli_env = parse_cli_args_with_env(Vec::<String>::new(), &env_on)
        .expect("parse env")
        .expect("cli args");
    assert!(cli_env.config.enable_web_tools);

    // Case B: enable_web_tools = true with NO API key -> DSH readiness gate omits web tools cleanly
    let mut cfg_no_key = ServerConfig {
        cwd: dir.path().to_path_buf(),
        sessions_dir: dir.path().join("sessions_b"),
        tools_mode: ToolsMode::All,
        enable_web_tools: true,
        api_key: None,
        web_tools_config: Some(pi_tools::WebToolsConfig {
            api_key: Some(String::new()),
            ..Default::default()
        }),
        ..Default::default()
    };
    assert!(!cfg_no_key.resolve_web_tools_config().is_ready());
    cfg_no_key.tools_mode = ToolsMode::All;

    let server_no_key = spawn_test_server(cfg_no_key).await;
    let health_no_key: Value = server_no_key
        .client
        .get(format!("{}/health", server_no_key.base_url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health_no_key["web_tools_enabled"], false);
    assert_eq!(health_no_key["tools_count"], 9);

    let tools_no_key: Value = server_no_key
        .client
        .get(format!("{}/tools", server_no_key.base_url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let names_no_key: Vec<String> = tools_no_key
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    assert!(!names_no_key
        .iter()
        .any(|n| n == "web_search" || n == "web_fetch"));
}

// =========================================================================
// Test 24: Per-session enableWebTools=true mounts web_search & runs end-to-end
// =========================================================================
#[tokio::test]
async fn test_24_per_session_enable_web_tools_executes_web_search_end_to_end() {
    use axum::http::HeaderMap;
    use axum::routing::post;
    use axum::{Json, Router};

    let saw_auth = Arc::new(Mutex::new(Option::<String>::None));
    let saw_auth_clone = Arc::clone(&saw_auth);
    let mock_app = Router::new().route(
        "/search",
        post(move |headers: HeaderMap, Json(body): Json<Value>| {
            let saw_auth = Arc::clone(&saw_auth_clone);
            async move {
                let auth = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .map(ToString::to_string);
                *saw_auth.lock().unwrap() = auth;
                let query = body["query"].as_str().unwrap_or("");
                Json(json!({
                    "results": [
                        {
                            "url": "https://example.com/q4-report",
                            "title": "Q4 Earnings Report",
                            "snippet": format!("Matched query: {query}"),
                            "summary": "Revenue rose 25% YoY to $4.2B."
                        }
                    ]
                }))
            }
        }),
    );

    let mock_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = mock_listener.local_addr().unwrap();
    let mock_handle = tokio::spawn(async move {
        let _ = axum::serve(mock_listener, mock_app).await;
    });

    let dir = tempdir().unwrap();
    let sessions_dir = dir.path().join("sessions");
    let faux = register_faux_provider(RegisterFauxProviderOptions::default());
    let model = faux.get_model();

    let tool_result_seen = Arc::new(Mutex::new(Option::<String>::None));
    let tool_result_clone = Arc::clone(&tool_result_seen);

    faux.set_responses(vec![
        FauxResponseStep::from(faux_assistant_message(
            vec![faux_tool_call(
                "web_search",
                make_args(&[("queries", json!(["Q4 earnings revenue"]))]),
                Some("call_ws_1".to_string()),
            )],
            FauxAssistantMessageOptions {
                stop_reason: Some(StopReason::ToolUse),
                ..Default::default()
            },
        )),
        FauxResponseStep::from_sync(move |ctx, _, _, _| {
            let tr_text = ctx
                .messages
                .iter()
                .find_map(|m| match m {
                    Message::ToolResult(tr) if tr.tool_name == "web_search" => {
                        assert!(!tr.is_error, "web_search must succeed, got {:?}", tr.content);
                        Some(
                            tr.content
                                .iter()
                                .filter_map(|b| match b {
                                    UserContentBlock::Text(t) => Some(t.text.as_str()),
                                    _ => None,
                                })
                                .collect::<Vec<_>>()
                                .join("\n"),
                        )
                    }
                    _ => None,
                })
                .unwrap_or_default();
            *tool_result_clone.lock().unwrap() = Some(tr_text);
            Ok(faux_assistant_text(
                "According to the Q4 Earnings Report, revenue rose 25% YoY to $4.2B.",
            ))
        }),
    ]);

    // Server default has enable_web_tools = false; session explicitly opts in via enableWebTools: true
    let mut cfg = base_config(dir.path().to_path_buf(), sessions_dir, model);
    cfg.tools_mode = ToolsMode::ReadOnly;
    cfg.enable_web_tools = false;
    cfg.api_key = Some("sk-web-test".to_string());
    cfg.web_tools_config = Some(pi_tools::WebToolsConfig {
        base_url: format!("http://{mock_addr}"),
        api_key: None, // inherits cfg.api_key via resolve_web_tools_config()
        allow_private_urls: true,
        ..Default::default()
    });

    let server = spawn_test_server(cfg).await;

    let health: Value = server
        .client
        .get(format!("{}/health", server.base_url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health["web_tools_enabled"], false);

    let created: Value = server
        .client
        .post(format!("{}/sessions", server.base_url))
        .json(&json!({ "enableWebTools": true }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sid = created["id"].as_str().unwrap();

    let sse = server
        .client
        .post(format!("{}/sessions/{}/prompt", server.base_url, sid))
        .json(&json!({ "message": "Search for Q4 earnings revenue" }))
        .send()
        .await
        .unwrap();
    let events = collect_sse_events(sse).await;
    assert!(events.iter().any(|e| e.event == "agent_end"));

    assert_eq!(
        saw_auth.lock().unwrap().as_deref(),
        Some("Bearer sk-web-test")
    );
    let tr = tool_result_seen
        .lock()
        .unwrap()
        .clone()
        .expect("web_search tool result captured");
    assert!(tr.contains(pi_tools::EXTERNAL_WEB_CONTENT_NOTICE));
    assert!(tr.contains("https://example.com/q4-report"));
    assert!(tr.contains("Q4 Earnings Report"));
    assert!(tr.contains("Revenue rose 25% YoY to $4.2B."));

    mock_handle.abort();
    faux.unregister();
}

// =========================================================================
// Test 25: current_time tool in lexicographic order + idempotent static date context
// =========================================================================
#[tokio::test]
async fn test_25_current_time_tool_and_idempotent_static_date_context() {
    let dir = tempdir().unwrap();
    let sessions_dir = dir.path().join("sessions");
    let faux = register_faux_provider(RegisterFauxProviderOptions::default());
    let model = faux.get_model();

    let captured = Arc::new(Mutex::new(Vec::<String>::new()));
    let c1 = Arc::clone(&captured);
    let c2 = Arc::clone(&captured);

    faux.set_responses(vec![
        FauxResponseStep::from_sync(move |ctx, _, _, _| {
            c1.lock()
                .unwrap()
                .push(pi_ai::get_current_system_prompt(&ctx.messages));
            Ok(faux_assistant_text("ok default date"))
        }),
        FauxResponseStep::from_sync(move |ctx, _, _, _| {
            c2.lock()
                .unwrap()
                .push(pi_ai::get_current_system_prompt(&ctx.messages));
            Ok(faux_assistant_text("ok preset date"))
        }),
    ]);

    let mut cfg = base_config(dir.path().to_path_buf(), sessions_dir, model);
    cfg.tools_mode = ToolsMode::All;
    let server = spawn_test_server(cfg).await;

    // GET /tools contains current_time between shell/bash and edit in strict lexicographic order
    let tools_json: Value = server
        .client
        .get(format!("{}/tools", server.base_url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let names: Vec<String> = tools_json
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    let mut sorted = names.clone();
    sorted.sort();
    assert_eq!(names, sorted);
    let ct_pos = names
        .iter()
        .position(|n| n == "current_time")
        .expect("current_time in GET /tools");
    let edit_pos = names.iter().position(|n| n == "edit").expect("edit tool");
    assert!(ct_pos < edit_pos);

    // Session 1: default prompt gets static Current date: YYYY-MM-DD
    let s1: Value = server
        .client
        .post(format!("{}/sessions", server.base_url))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let r1 = server
        .client
        .post(format!(
            "{}/sessions/{}/prompt",
            server.base_url,
            s1["id"].as_str().unwrap()
        ))
        .json(&json!({ "message": "hi" }))
        .send()
        .await
        .unwrap();
    let _ = collect_sse_events(r1).await;

    // Session 2: custom prompt already containing "Current date: 2026-01-01" is idempotent
    let s2: Value = server
        .client
        .post(format!("{}/sessions", server.base_url))
        .json(&json!({ "system_prompt": "Custom prompt.\n\nCurrent date: 2026-01-01." }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let r2 = server
        .client
        .post(format!(
            "{}/sessions/{}/prompt",
            server.base_url,
            s2["id"].as_str().unwrap()
        ))
        .json(&json!({ "message": "hi again" }))
        .send()
        .await
        .unwrap();
    let _ = collect_sse_events(r2).await;

    let prompts = captured.lock().unwrap();
    assert_eq!(prompts.len(), 2);
    let expected_date = format!("Current date: {}", pi_tools::current_date_utc());
    assert!(
        prompts[0].contains(&expected_date),
        "parent prompt must include static date '{expected_date}', got: {}",
        prompts[0]
    );
    assert!(prompts[0].contains("current_time"));
    assert_eq!(
        prompts[1].matches("Current date:").count(),
        1,
        "static date injection must be idempotent: {}",
        prompts[1]
    );
    assert!(prompts[1].contains("Current date: 2026-01-01."));

    faux.unregister();
}

// =========================================================================
// Test 26: discoverable_tools mounts single tool_hub, hides tools from GET /tools,
//          and supports list / describe / run end-to-end
// =========================================================================
#[tokio::test]
async fn test_26_discoverable_tools_mounts_tool_hub_and_runs_hidden_tool() {
    let dir = tempdir().unwrap();
    let sessions_dir = dir.path().join("sessions");
    let faux = register_faux_provider(RegisterFauxProviderOptions::default());
    let model = faux.get_model();

    let (fx_tool, fx_calls, fx_count) = RecordingTool::new("fx_quote");
    let mut discoverable = pi_tools::DiscoverableToolRegistry::new();
    discoverable.register_with_category(
        "finance",
        "Fetch FX spot quote",
        Arc::new(fx_tool),
    );

    let tr_outputs = Arc::new(Mutex::new(Vec::<String>::new()));
    let tr_outputs_clone = Arc::clone(&tr_outputs);

    faux.set_responses(vec![
        // Turn 1: list
        FauxResponseStep::from(faux_assistant_message(
            vec![faux_tool_call(
                "tool_hub",
                make_args(&[("action", json!("list")), ("category", json!("finance"))]),
                Some("call_hub_list".to_string()),
            )],
            FauxAssistantMessageOptions {
                stop_reason: Some(StopReason::ToolUse),
                ..Default::default()
            },
        )),
        // Turn 2: describe
        FauxResponseStep::from(faux_assistant_message(
            vec![faux_tool_call(
                "tool_hub",
                make_args(&[("action", json!("describe")), ("name", json!("fx_quote"))]),
                Some("call_hub_desc".to_string()),
            )],
            FauxAssistantMessageOptions {
                stop_reason: Some(StopReason::ToolUse),
                ..Default::default()
            },
        )),
        // Turn 3: run
        FauxResponseStep::from(faux_assistant_message(
            vec![faux_tool_call(
                "tool_hub",
                make_args(&[
                    ("action", json!("run")),
                    ("name", json!("fx_quote")),
                    ("arguments", json!({ "target": "USD/CNY" })),
                ]),
                Some("call_hub_run".to_string()),
            )],
            FauxAssistantMessageOptions {
                stop_reason: Some(StopReason::ToolUse),
                ..Default::default()
            },
        )),
        // Turn 4: inspect all 3 tool_hub results and respond
        FauxResponseStep::from_sync(move |ctx, _, _, _| {
            let mut outputs = Vec::new();
            for m in &ctx.messages {
                if let Message::ToolResult(tr) = m {
                    if tr.tool_name == "tool_hub" {
                        assert!(!tr.is_error, "tool_hub call failed: {:?}", tr.content);
                        let txt = tr
                            .content
                            .iter()
                            .filter_map(|b| match b {
                                UserContentBlock::Text(t) => Some(t.text.as_str()),
                                _ => None,
                            })
                            .collect::<Vec<_>>()
                            .join("\n");
                        outputs.push(txt);
                    }
                }
            }
            *tr_outputs_clone.lock().unwrap() = outputs;
            Ok(faux_assistant_text("FX quote executed via tool_hub."))
        }),
    ]);

    let mut cfg = base_config(dir.path().to_path_buf(), sessions_dir, model);
    cfg.tools_mode = ToolsMode::ReadOnly;
    cfg.discoverable_tools = discoverable;

    let server = spawn_test_server(cfg).await;

    // GET /tools exposes tool_hub (lexicographically sorted) and hides fx_quote
    let tools_json: Value = server
        .client
        .get(format!("{}/tools", server.base_url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let names: Vec<String> = tools_json
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    let mut sorted = names.clone();
    sorted.sort();
    assert_eq!(names, sorted);
    assert!(names.iter().any(|n| n == "tool_hub"));
    assert!(
        !names.iter().any(|n| n == "fx_quote"),
        "hidden discoverable tool must NOT appear in GET /tools"
    );

    let created: Value = server
        .client
        .post(format!("{}/sessions", server.base_url))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sid = created["id"].as_str().unwrap();

    let sse = server
        .client
        .post(format!("{}/sessions/{}/prompt", server.base_url, sid))
        .json(&json!({ "message": "Discover and run fx_quote" }))
        .send()
        .await
        .unwrap();
    let events = collect_sse_events(sse).await;
    assert!(events.iter().any(|e| e.event == "agent_end"));

    assert_eq!(fx_count.load(Ordering::SeqCst), 1);
    assert_eq!(fx_calls.lock().unwrap()[0], json!({ "target": "USD/CNY" }));
    let outs = tr_outputs.lock().unwrap();
    assert_eq!(outs.len(), 3);
    assert!(outs[0].contains("fx_quote"));
    assert!(outs[1].contains("Recording test tool"));
    assert!(outs[2].contains("executed:USD/CNY"));

    faux.unregister();
}

// =========================================================================
// Test 27: Audit ledger records governance events & detects 1-byte tampering
// =========================================================================
#[tokio::test]
async fn test_27_audit_ledger_records_governance_events_and_detects_tampering() {
    let dir = tempdir().unwrap();
    let sessions_dir = dir.path().join("sessions");
    let faux = register_faux_provider(RegisterFauxProviderOptions::default());
    let model = faux.get_model();

    let (wire_tool, _, _) = RecordingTool::new("wire_transfer");
    let shell_name = pi_tools::default_shell_tool_name().to_string();

    let mut cfg = base_config(dir.path().to_path_buf(), sessions_dir.clone(), model);
    cfg.tools_mode = ToolsMode::All;
    cfg.confirm_tools = vec!["wire_transfer".to_string()];
    cfg.extra_tools = vec![Arc::new(wire_tool)];

    let server = spawn_test_server(cfg).await;

    // 1) Create session -> records `session_created`
    let created: Value = server
        .client
        .post(format!("{}/sessions", server.base_url))
        .json(&json!({ "name": "Audit Session" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sid = created["id"].as_str().unwrap().to_string();

    // 2) Approve wire_transfer -> `tool_approval_requested` + `tool_approved`
    faux.set_responses(vec![
        FauxResponseStep::from(faux_assistant_message(
            vec![faux_tool_call(
                "wire_transfer",
                make_args(&[("target", json!("acct-ok"))]),
                Some("call_audit_ok".to_string()),
            )],
            FauxAssistantMessageOptions {
                stop_reason: Some(StopReason::ToolUse),
                ..Default::default()
            },
        )),
        FauxResponseStep::from(faux_assistant_text("Approved transfer done.")),
    ]);
    let mut resp1 = server
        .client
        .post(format!("{}/sessions/{}/prompt", server.base_url, sid))
        .json(&json!({ "message": "Transfer ok" }))
        .send()
        .await
        .unwrap();
    let mut dec1 = SseDecoder::new();
    while let Some(chunk) = resp1.chunk().await.unwrap() {
        for ev in dec1.push(&chunk) {
            if ev.event.as_deref() == Some("approval_required") {
                let data: Value = serde_json::from_str(&ev.data).unwrap();
                let tc_id = data["tool_call_id"].as_str().unwrap();
                let c = server
                    .client
                    .post(format!("{}/sessions/{}/confirm", server.base_url, sid))
                    .json(&json!({ "tool_call_id": tc_id, "approval_id": data["approval_id"], "decision": "approve" }))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(c.status().as_u16(), 200);
            }
        }
    }

    // 3) Reject wire_transfer -> `tool_approval_requested` + `tool_rejected`
    faux.set_responses(vec![
        FauxResponseStep::from(faux_assistant_message(
            vec![faux_tool_call(
                "wire_transfer",
                make_args(&[("target", json!("acct-bad"))]),
                Some("call_audit_rej".to_string()),
            )],
            FauxAssistantMessageOptions {
                stop_reason: Some(StopReason::ToolUse),
                ..Default::default()
            },
        )),
        FauxResponseStep::from(faux_assistant_text("Rejected transfer.")),
    ]);
    let mut resp2 = server
        .client
        .post(format!("{}/sessions/{}/prompt", server.base_url, sid))
        .json(&json!({ "message": "Transfer bad" }))
        .send()
        .await
        .unwrap();
    let mut dec2 = SseDecoder::new();
    while let Some(chunk) = resp2.chunk().await.unwrap() {
        for ev in dec2.push(&chunk) {
            if ev.event.as_deref() == Some("approval_required") {
                let data: Value = serde_json::from_str(&ev.data).unwrap();
                let tc_id = data["tool_call_id"].as_str().unwrap();
                let c = server
                    .client
                    .post(format!("{}/sessions/{}/confirm", server.base_url, sid))
                    .json(&json!({
                        "approval_id": data["approval_id"],
                        "tool_call_id": tc_id,
                        "decision": "reject",
                        "reason": "Policy violation"
                    }))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(c.status().as_u16(), 200);
            }
        }
    }

    // 4) Trigger shell guard block -> `shell_guard_blocked`
    faux.set_responses(vec![
        FauxResponseStep::from(faux_assistant_message(
            vec![faux_tool_call(
                &shell_name,
                make_args(&[("command", json!("rm -rf /"))]),
                Some("call_audit_guard".to_string()),
            )],
            FauxAssistantMessageOptions {
                stop_reason: Some(StopReason::ToolUse),
                ..Default::default()
            },
        )),
        FauxResponseStep::from(faux_assistant_text("Command was blocked.")),
    ]);
    let resp3 = server
        .client
        .post(format!("{}/sessions/{}/prompt", server.base_url, sid))
        .json(&json!({ "message": "Wipe root" }))
        .send()
        .await
        .unwrap();
    let _ = collect_sse_events(resp3).await;

    // Inspect GET /audit?session_id=...
    let audit_resp: Value = server
        .client
        .get(format!("{}/audit?session_id={}", server.base_url, sid))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let entries = audit_resp["entries"].as_array().expect("audit entries array");
    assert_eq!(audit_resp["count"].as_u64().unwrap() as usize, entries.len());
    let types: Vec<&str> = entries
        .iter()
        .filter_map(|e| e["eventType"].as_str())
        .collect();
    assert!(types.contains(&"session_created"), "missing session_created in {types:?}");
    assert!(
        types.contains(&"tool_approval_requested"),
        "missing tool_approval_requested in {types:?}"
    );
    assert!(types.contains(&"tool_approved"), "missing tool_approved in {types:?}");
    assert!(types.contains(&"tool_rejected"), "missing tool_rejected in {types:?}");
    assert!(
        types.contains(&"shell_guard_blocked"),
        "missing shell_guard_blocked in {types:?}"
    );

    // Verify intact chain
    let verify_ok: Value = server
        .client
        .get(format!("{}/audit/verify", server.base_url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(verify_ok["valid"], true);
    assert_eq!(verify_ok["entriesChecked"].as_u64().unwrap() as usize, entries.len());
    assert!(verify_ok["firstCorruptedSeq"].is_null());

    // Tamper with 1 byte on entry #3 in audit_ledger.jsonl
    let ledger_path = sessions_dir.join("audit_ledger.jsonl");
    assert!(ledger_path.exists());
    let raw = fs::read_to_string(&ledger_path).unwrap();
    let mut lines: Vec<String> = raw.lines().map(ToString::to_string).collect();
    assert!(lines.len() >= 4);
    lines[2] = lines[2].replacen("approve", "approvX", 1);
    fs::write(&ledger_path, format!("{}\n", lines.join("\n"))).unwrap();

    let verify_bad: Value = server
        .client
        .get(format!("{}/audit/verify", server.base_url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(verify_bad["valid"], false);
    assert_eq!(verify_bad["firstCorruptedSeq"], 3);
    assert!(verify_bad["error"].is_string());

    faux.unregister();
}

// =========================================================================
// Test 28: Unified deepseek-flash default, --thinking / PI_THINKING_LEVEL, GET /health
// =========================================================================
#[tokio::test]
async fn test_28_default_deepseek_flash_and_thinking_cli_overrides() {
    let empty_env = HashMap::new();

    // Default config: deepseek-flash + High thinking
    let default_cfg = ServerConfig::default();
    assert_eq!(default_cfg.default_model.id, "deepseek-flash");
    assert!(default_cfg.default_model.reasoning);
    assert_eq!(default_cfg.default_model.api, "anthropic-messages");
    assert_eq!(default_cfg.default_model.context_window, 400_000);
    assert_eq!(default_cfg.default_model.max_tokens, 128_000);
    assert_eq!(default_cfg.default_thinking_level, ThinkingLevel::High);

    // Explicit --thinking low
    let dir = tempdir().unwrap();
    let cli_low = parse_cli_args_with_env(
        [
            "--cwd",
            dir.path().to_str().unwrap(),
            "--sessions-dir",
            dir.path().join("sessions").to_str().unwrap(),
            "--thinking",
            "low",
        ],
        &empty_env,
    )
    .expect("parse --thinking low")
    .expect("cli args");
    assert_eq!(cli_low.config.default_thinking_level, ThinkingLevel::Low);

    // Env PI_THINKING_LEVEL=max
    let mut env_max = HashMap::new();
    env_max.insert("PI_THINKING_LEVEL".to_string(), "max".to_string());
    let cli_env = parse_cli_args_with_env(Vec::<String>::new(), &env_max)
        .expect("parse PI_THINKING_LEVEL")
        .expect("cli args");
    assert_eq!(cli_env.config.default_thinking_level, ThinkingLevel::Max);

    // Non-reasoning model (--model deepseek-chat) with no explicit --thinking -> Off
    let cli_chat = parse_cli_args_with_env(["--model", "deepseek-chat"], &empty_env)
        .expect("parse --model deepseek-chat")
        .expect("cli args");
    assert_eq!(cli_chat.config.default_model.id, "deepseek-chat");
    assert!(!cli_chat.config.default_model.reasoning);
    assert_eq!(cli_chat.config.default_thinking_level, ThinkingLevel::Off);

    // GET /health reports thinking_level
    let server = spawn_test_server(cli_low.config).await;
    let health: Value = server
        .client
        .get(format!("{}/health", server.base_url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health["model"], "deepseek-flash");
    assert_eq!(health["thinking_level"], "low");
}

// =========================================================================
// Test 29: DSH diff-gated cwd runtime context (never in static system_prompt)
// =========================================================================
#[tokio::test]
async fn test_29_dsh_diff_gated_cwd_reminder_not_in_static_system_prompt() {
    let dir = tempdir().unwrap();
    let cwd = dir.path().join("unique_proj_dir_9876");
    fs::create_dir_all(&cwd).unwrap();
    let sessions_dir = dir.path().join("sessions");

    let faux = register_faux_provider(RegisterFauxProviderOptions::default());
    let model = faux.get_model();

    let captured_sys = Arc::new(Mutex::new(Vec::<String>::new()));
    let captured_last_user = Arc::new(Mutex::new(Vec::<String>::new()));
    let s1 = Arc::clone(&captured_sys);
    let u1 = Arc::clone(&captured_last_user);
    let s2 = Arc::clone(&captured_sys);
    let u2 = Arc::clone(&captured_last_user);

    fn extract_last_user_text(msgs: &[Message]) -> String {
        msgs.iter()
            .rev()
            .find_map(|m| match m {
                Message::User(u) => Some(match &u.content {
                    UserContent::Text(s) => s.clone(),
                    UserContent::Blocks(bs) => bs
                        .iter()
                        .filter_map(|b| match b {
                            UserContentBlock::Text(t) => Some(t.text.as_str()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join(""),
                }),
                _ => None,
            })
            .unwrap_or_default()
    }

    faux.set_responses(vec![
        FauxResponseStep::from_sync(move |ctx, _, _, _| {
            s1.lock()
                .unwrap()
                .push(pi_ai::get_current_system_prompt(&ctx.messages));
            u1.lock()
                .unwrap()
                .push(extract_last_user_text(&ctx.messages));
            Ok(faux_assistant_text("Turn 1 ack"))
        }),
        FauxResponseStep::from_sync(move |ctx, _, _, _| {
            s2.lock()
                .unwrap()
                .push(pi_ai::get_current_system_prompt(&ctx.messages));
            u2.lock()
                .unwrap()
                .push(extract_last_user_text(&ctx.messages));
            Ok(faux_assistant_text("Turn 2 ack"))
        }),
    ]);

    let cfg = base_config(cwd.clone(), sessions_dir, model);
    let server = spawn_test_server(cfg).await;

    let created: Value = server
        .client
        .post(format!("{}/sessions", server.base_url))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sid = created["id"].as_str().unwrap();

    for msg in ["First turn question", "Second turn follow-up"] {
        let r = server
            .client
            .post(format!("{}/sessions/{}/prompt", server.base_url, sid))
            .json(&json!({ "message": msg }))
            .send()
            .await
            .unwrap();
        let _ = collect_sse_events(r).await;
    }

    let cwd_str = cwd.to_string_lossy().into_owned();
    let expected_cwd_line = pi_session::format_cwd_reminder(&cwd_str);

    let sys_prompts = captured_sys.lock().unwrap();
    assert_eq!(sys_prompts.len(), 2);
    assert!(
        !sys_prompts[0].contains("unique_proj_dir_9876"),
        "static system_prompt must NEVER contain cwd: {}",
        sys_prompts[0]
    );
    assert_eq!(
        sys_prompts[0], sys_prompts[1],
        "static system_prompt must be byte-identical across turns"
    );

    let user_turns = captured_last_user.lock().unwrap();
    assert_eq!(user_turns.len(), 2);
    assert!(
        user_turns[0].contains("<system-reminder>") && user_turns[0].contains(&expected_cwd_line),
        "Turn 1 user message must carry diff-gated cwd reminder '{expected_cwd_line}', got: {}",
        user_turns[0]
    );
    assert!(
        !user_turns[1].contains("Current working directory:"),
        "Turn 2 user message must NOT repeat unchanged cwd, got: {}",
        user_turns[1]
    );

    faux.unregister();
}

// =========================================================================
// Test 30: Parent thinkingLevel (high & low) propagates to document subagent
// =========================================================================
#[tokio::test]
async fn test_30_parent_thinking_level_propagates_to_document_subagent() {
    let dir = tempdir().unwrap();
    let sessions_dir = dir.path().join("sessions");

    let faux = register_faux_provider(RegisterFauxProviderOptions::default());
    let model = faux.get_model();

    let cfg = base_config(dir.path().to_path_buf(), sessions_dir, model);
    let server = spawn_test_server(cfg).await;

    for (requested_level, expected_str) in [("high", "high"), ("low", "low")] {
        faux.set_responses(vec![
            FauxResponseStep::from(faux_assistant_message(
                vec![faux_tool_call(
                    "subagent",
                    make_args(&[
                        ("preset", json!("document")),
                        ("task", json!("Audit workbook")),
                    ]),
                    Some(format!("call_think_{requested_level}")),
                )],
                FauxAssistantMessageOptions {
                    stop_reason: Some(StopReason::ToolUse),
                    ..Default::default()
                },
            )),
            FauxResponseStep::from(faux_assistant_text("Child done.")),
            FauxResponseStep::from(faux_assistant_text("Parent done.")),
        ]);

        let created: Value = server
            .client
            .post(format!("{}/sessions", server.base_url))
            .json(&json!({ "thinkingLevel": requested_level }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let sid = created["id"].as_str().unwrap();

        let sse = server
            .client
            .post(format!("{}/sessions/{}/prompt", server.base_url, sid))
            .json(&json!({ "message": "Delegate audit" }))
            .send()
            .await
            .unwrap();
        let events = collect_sse_events(sse).await;
        assert!(events.iter().any(|e| e.event == "agent_end"));

        let sess: Value = server
            .client
            .get(format!("{}/sessions/{}", server.base_url, sid))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(sess["thinkingLevel"], expected_str);
        let runs = sess["subagentRuns"].as_array().expect("subagentRuns");
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0]["thinkingLevel"], expected_str);
    }

    faux.unregister();
}

#[path = "support/memory.rs"]
mod memory;

#[path = "support/context.rs"]
mod context;

#[path = "support/extensions.rs"]
mod extensions;

#[path = "support/recovery.rs"]
mod recovery;

#[path = "support/delivery.rs"]
mod delivery;

#[path = "support/budget.rs"]
mod budget;

#[path = "support/guard.rs"]
mod guard;

#[path = "support/consistency.rs"]
mod consistency;

#[path = "support/retry.rs"]
mod retry;

#[path = "support/hardening.rs"]
mod hardening;

#[path = "support/intelligent_ui.rs"]
mod intelligent_ui;

#[path = "support/providers.rs"]
mod providers;
