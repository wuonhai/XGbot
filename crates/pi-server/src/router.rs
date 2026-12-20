use std::collections::HashSet;
use std::convert::Infallible;
use std::time::Duration;

use axum::extract::{Path, Query, Request, State};
use axum::http::{header, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::stream::{self, Stream};
use pi_agent::{AgentMessage, ThinkingLevel};
use pi_ai::{complete_simple, AssistantMessage, Context, Message, SimpleStreamOptions, Tool};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::oneshot;

use crate::approval::{ApprovalDecision, ServerEvent};
use crate::config::apply_model_overrides;
use crate::error::ServerError;
use crate::state::AppState;

/// Metadata for an active tool returned by `GET /tools`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolInfo {
    pub name: String,
    pub label: String,
    pub description: String,
    pub parameters: Value,
    pub requires_confirmation: bool,
}

/// Request body for `POST /sessions`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CreateSessionRequest {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub system_prompt: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub api: Option<String>,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub context_window: Option<u64>,
    #[serde(default)]
    pub max_tokens: Option<u64>,
    #[serde(default)]
    pub confirm_tools: Option<Vec<String>>,
    #[serde(default, alias = "enableWebTools")]
    pub enable_web_tools: Option<bool>,
    #[serde(default, alias = "thinkingLevel")]
    pub thinking_level: Option<ThinkingLevel>,
}

/// Request body for `POST /sessions/{id}/branch`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BranchRequest {
    pub entry_id: String,
}

/// Request body for `POST /sessions/{id}/compact`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CompactRequest {
    #[serde(default)]
    pub custom_instructions: Option<String>,
}

/// Request body for `POST /sessions/{id}/prompt`, `/steer`, and `/follow-up`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PromptRequest {
    pub message: String,
}

/// Request body for `POST /complete` (stateless single-turn completion with custom tools).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CompleteRequest {
    #[serde(default)]
    pub system_prompt: Option<String>,
    pub messages: Vec<Message>,
    #[serde(default)]
    pub tools: Option<Vec<Tool>>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub api: Option<String>,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub temperature: Option<f64>,
    #[serde(default)]
    pub max_tokens: Option<u32>,
}

/// Query parameters for `GET /audit`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AuditQuery {
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
}

/// Request body for `POST /sessions/{id}/confirm`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfirmRequest {
    pub tool_call_id: String,
    pub decision: String,
    #[serde(default)]
    pub updated_args: Option<Value>,
    #[serde(default)]
    pub reason: Option<String>,
}

async fn cors_middleware(req: Request, next: Next) -> Response {
    if req.method() == Method::OPTIONS {
        let mut resp = StatusCode::NO_CONTENT.into_response();
        apply_cors_headers(&mut resp);
        return resp;
    }
    let mut resp = next.run(req).await;
    apply_cors_headers(&mut resp);
    resp
}

fn apply_cors_headers(resp: &mut Response) {
    let headers = resp.headers_mut();
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, POST, PUT, PATCH, DELETE, OPTIONS"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("*"),
    );
}

/// Build the headless Pi HTTP/SSE Axum router with permissive CORS.
pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(get_health))
        .route("/tools", get(get_tools))
        .route("/skills", get(get_skills))
        .route("/audit", get(get_audit))
        .route("/audit/verify", get(verify_audit))
        .route("/complete", post(complete_turn))
        .route("/sessions", get(list_sessions).post(create_session))
        .route("/sessions/{id}", get(get_session).delete(delete_session))
        .route("/sessions/{id}/tree", get(get_session_tree))
        .route("/sessions/{id}/branch", post(branch_session))
        .route("/sessions/{id}/compact", post(compact_session))
        .route("/sessions/{id}/prompt", post(prompt_session))
        .route("/sessions/{id}/steer", post(steer_session))
        .route("/sessions/{id}/follow-up", post(follow_up_session))
        .route("/sessions/{id}/abort", post(abort_session))
        .route("/sessions/{id}/confirm", post(confirm_tool_call))
        .with_state(state)
        .layer(middleware::from_fn(cors_middleware))
}

async fn get_health(State(state): State<AppState>) -> Json<Value> {
    let cfg = state.config();
    let tools_count = cfg.build_base_tools().len();
    let skills_count = state.skills_result().skills.len();
    let web_tools_enabled = cfg.web_tools_active(None);
    Json(json!({
        "status": "ok",
        "provider": cfg.default_model.provider,
        "model": cfg.default_model.id,
        "api": cfg.default_model.api,
        "base_url": cfg.default_model.base_url,
        "context_window": cfg.default_model.context_window,
        "max_tokens": cfg.default_model.max_tokens,
        "thinking_level": cfg.default_thinking_level,
        "tools_count": tools_count,
        "skills_count": skills_count,
        "web_tools_enabled": web_tools_enabled,
    }))
}

async fn get_tools(State(state): State<AppState>) -> Json<Vec<ToolInfo>> {
    let cfg = state.config();
    let confirm_set: HashSet<&str> = cfg.confirm_tools.iter().map(String::as_str).collect();
    let tools = cfg
        .build_base_tools()
        .into_iter()
        .map(|t| ToolInfo {
            requires_confirmation: confirm_set.contains(t.name()),
            name: t.name().to_string(),
            label: t.label().to_string(),
            description: t.description().to_string(),
            parameters: t.parameters(),
        })
        .collect();
    Json(tools)
}

async fn get_skills(State(state): State<AppState>) -> Json<Value> {
    let res = state.skills_result();
    Json(json!({
        "skills": res.skills,
        "diagnostics": res.diagnostics,
    }))
}

async fn get_audit(
    State(state): State<AppState>,
    Query(query): Query<AuditQuery>,
) -> Json<Value> {
    let entries = state
        .audit_ledger()
        .list(query.session_id.as_deref(), query.limit);
    let count = entries.len();
    Json(json!({
        "entries": entries,
        "count": count,
    }))
}

async fn verify_audit(State(state): State<AppState>) -> Json<Value> {
    let report = state.audit_ledger().verify_chain();
    Json(serde_json::to_value(report).unwrap_or(Value::Null))
}

async fn complete_turn(
    State(state): State<AppState>,
    Json(req): Json<CompleteRequest>,
) -> Result<Json<AssistantMessage>, ServerError> {
    let cfg = state.config();
    let model = apply_model_overrides(
        &cfg.default_model,
        req.provider,
        req.model,
        req.api,
        req.base_url,
        None,
        None,
    );

    let ctx = Context {
        system_prompt: req.system_prompt,
        messages: req.messages,
        tools: req.tools.filter(|t| !t.is_empty()),
    };

    let mut opts = SimpleStreamOptions::default();
    opts.base.api_key = cfg.resolve_api_key(&model.provider);
    opts.base.cache_retention = cfg.cache_retention;
    opts.base.temperature = req.temperature;
    opts.base.max_tokens = req.max_tokens.map(u64::from);

    let assistant_message = complete_simple(&model, &ctx, Some(&opts)).await?;
    Ok(Json(assistant_message))
}

async fn list_sessions(State(state): State<AppState>) -> Result<Json<Value>, ServerError> {
    let summaries = state.list_sessions()?;
    Ok(Json(serde_json::to_value(summaries).map_err(|e| {
        ServerError::Internal(e.to_string())
    })?))
}

async fn create_session(
    State(state): State<AppState>,
    payload: Option<Json<CreateSessionRequest>>,
) -> Result<(StatusCode, Json<Value>), ServerError> {
    let req = payload.map(|Json(r)| r).unwrap_or_default();
    let managed = state.create_session(req).await?;
    let agent_state = managed.session.state();
    let session_file = managed
        .session
        .session_file()
        .map(|p| p.to_string_lossy().into_owned());
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "id": managed.session.session_id(),
            "name": managed.name(),
            "leaf_id": managed.session.leaf_id(),
            "model": agent_state.model.id,
            "provider": agent_state.model.provider,
            "api": agent_state.model.api,
            "thinkingLevel": agent_state.thinking_level,
            "session_file": session_file,
        })),
    ))
}

async fn get_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ServerError> {
    let managed = state.get_or_open_session(&id).await?;
    let agent_state = managed.session.state();
    let compaction_stats = managed.session.compaction_stats();
    let subagent_runs = managed.subagent_runs();
    let subagent_totals = managed.subagent_totals();
    Ok(Json(json!({
        "id": managed.session.session_id(),
        "name": managed.name(),
        "leaf_id": managed.session.leaf_id(),
        "is_streaming": agent_state.is_streaming,
        "thinkingLevel": agent_state.thinking_level,
        "messages": agent_state.messages,
        "pending_approvals": managed.approval_gate.list_pending(),
        "compactionStats": compaction_stats,
        "subagentRuns": subagent_runs,
        "subagentTotals": subagent_totals,
        "model": {
            "id": agent_state.model.id,
            "provider": agent_state.model.provider,
            "api": agent_state.model.api,
            "baseUrl": agent_state.model.base_url,
            "contextWindow": agent_state.model.context_window,
            "maxTokens": agent_state.model.max_tokens,
        },
    })))
}

async fn delete_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ServerError> {
    state.delete_session(&id).await?;
    Ok(Json(json!({ "ok": true, "id": id })))
}

async fn get_session_tree(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ServerError> {
    let managed = state.get_or_open_session(&id).await?;
    Ok(Json(json!({
        "session_id": managed.session.session_id(),
        "leaf_id": managed.session.leaf_id(),
        "tree": managed.session.get_tree(),
    })))
}

async fn branch_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<BranchRequest>,
) -> Result<Json<Value>, ServerError> {
    let managed = state.get_or_open_session(&id).await?;
    if managed.session.is_streaming() {
        return Err(ServerError::Conflict(
            "Cannot branch while session is streaming".to_string(),
        ));
    }
    managed.session.branch(&req.entry_id)?;
    Ok(Json(json!({
        "ok": true,
        "leaf_id": managed.session.leaf_id(),
        "message_count": managed.session.messages().len(),
    })))
}

async fn compact_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
    payload: Option<Json<CompactRequest>>,
) -> Result<Json<Value>, ServerError> {
    let managed = state.get_or_open_session(&id).await?;
    if managed.session.is_streaming() {
        return Err(ServerError::Conflict(
            "Cannot compact while session is streaming".to_string(),
        ));
    }
    let req = payload.map(|Json(r)| r).unwrap_or_default();
    let result = managed
        .session
        .compact_now(req.custom_instructions.as_deref())
        .await?;

    match result {
        Some(res) => Ok(Json(json!({
            "ok": true,
            "entry_id": managed.session.leaf_id(),
            "summary": res.summary,
            "tokens_before": res.tokens_before,
            "first_kept_entry_id": res.first_kept_entry_id,
        }))),
        None => Ok(Json(json!({
            "ok": true,
            "entry_id": Value::Null,
            "summary": Value::Null,
            "tokens_before": 0,
            "first_kept_entry_id": Value::Null,
        }))),
    }
}

async fn prompt_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<PromptRequest>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, ServerError> {
    let managed = state.get_or_open_session(&id).await?;
    if managed.session.is_streaming() {
        return Err(ServerError::Conflict(
            "Session is already streaming; use /steer, /follow-up, or /abort".to_string(),
        ));
    }

    // Subscribe BEFORE spawning prompt so zero events can be missed.
    let rx = managed.event_tx.subscribe();
    let (done_tx, done_rx) = oneshot::channel::<Result<(), String>>();

    let session_for_task = managed.session.clone();
    let tx_for_err = managed.event_tx.clone();
    let message = req.message;
    tokio::spawn(async move {
        let res = session_for_task.prompt(message).await;
        match res {
            Ok(()) => {
                let _ = done_tx.send(Ok(()));
            }
            Err(err) => {
                let msg = err.to_string();
                let _ = tx_for_err.send(ServerEvent::Error {
                    message: msg.clone(),
                });
                let _ = done_tx.send(Err(msg));
            }
        }
    });

    struct SseState {
        rx: tokio::sync::broadcast::Receiver<ServerEvent>,
        done_rx: Option<oneshot::Receiver<Result<(), String>>>,
        prompt_err: Option<String>,
        finished: bool,
    }

    let sse_stream = stream::unfold(
        SseState {
            rx,
            done_rx: Some(done_rx),
            prompt_err: None,
            finished: false,
        },
        |mut st| async move {
            if st.finished {
                return None;
            }
            loop {
                let recv_res = if let Some(done_rx) = st.done_rx.as_mut() {
                    tokio::select! {
                        biased;
                        ev = st.rx.recv() => Some(ev),
                        done = done_rx => {
                            st.done_rx = None;
                            match done {
                                Ok(Err(msg)) => st.prompt_err = Some(msg),
                                Err(_) => st.prompt_err = Some("Prompt task terminated unexpectedly".to_string()),
                                Ok(Ok(())) => {}
                            }
                            continue;
                        }
                    }
                } else {
                    match st.rx.try_recv() {
                        Ok(ev) => Some(Ok(ev)),
                        Err(tokio::sync::broadcast::error::TryRecvError::Lagged(skipped)) => {
                            Some(Err(RecvError::Lagged(skipped)))
                        }
                        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
                        | Err(tokio::sync::broadcast::error::TryRecvError::Closed) => {
                            st.finished = true;
                            if let Some(msg) = st.prompt_err.take() {
                                let payload = json!({ "type": "error", "message": msg });
                                let sse_ev = Event::default()
                                    .event("error")
                                    .data(payload.to_string());
                                return Some((Ok(sse_ev), st));
                            }
                            return None;
                        }
                    }
                };

                match recv_res {
                    Some(Ok(ev)) => {
                        let event_name = ev.event_type();
                        let data = ev.to_json_value().to_string();
                        if event_name == "agent_end" || event_name == "error" {
                            st.finished = true;
                        }
                        let sse_ev = Event::default().event(event_name).data(data);
                        return Some((Ok(sse_ev), st));
                    }
                    Some(Err(RecvError::Lagged(skipped))) => {
                        tracing::warn!(skipped, "SSE subscriber lagged behind session broadcast");
                        continue;
                    }
                    Some(Err(RecvError::Closed)) | None => {
                        return None;
                    }
                }
            }
        },
    );

    Ok(Sse::new(sse_stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keep-alive"),
    ))
}

async fn steer_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<PromptRequest>,
) -> Result<Json<Value>, ServerError> {
    let managed = state.get_or_open_session(&id).await?;
    managed.session.steer(AgentMessage::user_text(req.message));
    Ok(Json(json!({ "ok": true })))
}

async fn follow_up_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<PromptRequest>,
) -> Result<Json<Value>, ServerError> {
    let managed = state.get_or_open_session(&id).await?;
    managed
        .session
        .follow_up(AgentMessage::user_text(req.message));
    Ok(Json(json!({ "ok": true })))
}

async fn abort_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ServerError> {
    let managed = state.get_or_open_session(&id).await?;
    managed.approval_gate.cancel_all();
    managed.session.abort();
    Ok(Json(json!({ "ok": true })))
}

async fn confirm_tool_call(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<ConfirmRequest>,
) -> Result<Json<Value>, ServerError> {
    let managed = state.get_or_open_session(&id).await?;
    let decision = match req.decision.trim().to_ascii_lowercase().as_str() {
        "approve" => ApprovalDecision::Approve {
            updated_args: req.updated_args,
        },
        "reject" => ApprovalDecision::Reject {
            reason: req
                .reason
                .unwrap_or_else(|| "Tool execution rejected by user".to_string()),
        },
        other => {
            return Err(ServerError::BadRequest(format!(
                "invalid decision '{other}' (expected 'approve' or 'reject')"
            )));
        }
    };

    if !managed.approval_gate.resolve(&req.tool_call_id, decision) {
        return Err(ServerError::NotFound(format!(
            "No pending approval found for tool_call_id '{}'",
            req.tool_call_id
        )));
    }

    Ok(Json(json!({
        "ok": true,
        "tool_call_id": req.tool_call_id,
        "decision": req.decision,
    })))
}
