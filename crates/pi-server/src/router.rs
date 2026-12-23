use std::collections::HashSet;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, Query, Request, State};
use axum::http::{header, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::stream::{self, Stream};
use pi_agent::ThinkingLevel;
use pi_ai::{complete_simple, AssistantMessage, Context, Message, SimpleStreamOptions, Tool};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::oneshot;

use crate::approval::{ApprovalDecision, ServerEvent};
use crate::checkpoint::{ResumeRequest, Start};
use crate::config::apply_model_overrides;
use crate::error::ServerError;
use crate::providers::{SetActiveProviderRequest, UpsertProviderRequest};
use crate::state::{AppState, ManagedSession};
use crate::ui_state::UpdateUiStateRequest;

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
    #[serde(default, alias = "enableUi")]
    pub enable_ui: Option<bool>,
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

/// Request body for `POST /sessions/{id}/prompt`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PromptRequest {
    pub message: String,
    #[serde(default)]
    pub budget: crate::RunBudget,
}

#[derive(Deserialize)]
struct PauseRequest {
    turn: u64,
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
    #[serde(default)]
    pub approval_id: String,
    pub tool_call_id: String,
    pub decision: String,
    #[serde(default)]
    pub updated_args: Option<Value>,
    #[serde(default)]
    pub reason: Option<String>,
}

fn is_same_origin(origin: &str, host: Option<&str>) -> bool {
    let Some(host) = host.map(str::trim).filter(|h| !h.is_empty()) else {
        return false;
    };
    let rest = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"));
    let Some(authority) = rest else {
        return false;
    };
    // Reject paths, query strings, fragments, or userinfo in Origin.
    !authority.contains(['/', '?', '#', '@']) && authority.eq_ignore_ascii_case(host)
}

fn allowed_cors_origin(origin: &str, allowed: &[String]) -> Option<HeaderValue> {
    if allowed.iter().any(|item| item == "*") {
        return Some(HeaderValue::from_static("*"));
    }
    if allowed
        .iter()
        .any(|item| item.trim().eq_ignore_ascii_case(origin))
    {
        return HeaderValue::from_str(origin).ok();
    }
    None
}

async fn cors_middleware(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let allowed = &state.config().cors_origins;
    let origin = req
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);

    if let Some(ref origin_val) = origin {
        if is_same_origin(origin_val, host.as_deref()) {
            if req.method() == Method::OPTIONS {
                return StatusCode::NO_CONTENT.into_response();
            }
            return next.run(req).await;
        }
        if let Some(acao) = allowed_cors_origin(origin_val, allowed) {
            if req.method() == Method::OPTIONS {
                let mut resp = StatusCode::NO_CONTENT.into_response();
                apply_cors_headers(&mut resp, acao);
                return resp;
            }
            let mut resp = next.run(req).await;
            apply_cors_headers(&mut resp, acao);
            return resp;
        }
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "Cross-origin request blocked" })),
        )
            .into_response();
    }

    if req.method() == Method::OPTIONS {
        return StatusCode::NO_CONTENT.into_response();
    }
    next.run(req).await
}

fn apply_cors_headers(resp: &mut Response, origin: HeaderValue) {
    let headers = resp.headers_mut();
    headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, POST, PUT, PATCH, DELETE, OPTIONS"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("Content-Type, Idempotency-Key, Authorization"),
    );
    headers.append(header::VARY, HeaderValue::from_static("Origin"));
}

/// Build the chat UI and Pi HTTP/SSE API.
pub fn build_router(state: AppState) -> Router {
    let cors_state = state.clone();
    Router::new()
        .merge(crate::web::routes())
        .route("/health", get(get_health))
        .route("/providers", get(get_providers))
        .route("/providers/active", axum::routing::put(set_active_provider))
        .route("/providers/reload", post(reload_providers))
        .route(
            "/providers/{id}",
            axum::routing::put(upsert_provider).delete(delete_provider),
        )
        .route("/tools", get(get_tools))
        .route("/extensions", get(get_extensions))
        .route("/memories", get(memories))
        .route(
            "/memories/{key}",
            axum::routing::put(correct_memory).delete(forget_memory),
        )
        .route("/skills", get(get_skills))
        .route("/audit", get(get_audit))
        .route("/audit/verify", get(verify_audit))
        .route("/complete", post(complete_turn))
        .route("/sessions", get(list_sessions).post(create_session))
        .route("/sessions/{id}", get(get_session).delete(delete_session))
        .route("/sessions/{id}/tree", get(get_session_tree))
        .route("/sessions/{id}/context", get(get_context))
        .route(
            "/sessions/{id}/ui-state",
            get(get_ui_state)
                .put(update_ui_state)
                .delete(reset_unavailable_ui_state),
        )
        .route("/sessions/{id}/branch", post(branch_session))
        .route("/sessions/{id}/compact", post(compact_session))
        .route("/sessions/{id}/prompt", post(prompt_session))
        .route("/sessions/{id}/turns", get(turns))
        .route("/sessions/{id}/turns/{turn}/steps/{step}", get(step))
        .route("/sessions/{id}/resume", post(resume_session))
        .route("/sessions/{id}/inbox", get(inbox))
        .route("/sessions/{id}/steer", post(steer_session))
        .route("/sessions/{id}/interrupt", post(interrupt_session))
        .route("/sessions/{id}/follow-up", post(follow_up_session))
        .route("/sessions/{id}/abort", post(abort_session))
        .route("/sessions/{id}/pause", post(pause_session))
        .route("/sessions/{id}/confirm", post(confirm_tool_call))
        .with_state(state)
        .layer(middleware::from_fn_with_state(cors_state, cors_middleware))
}

async fn get_health(State(state): State<AppState>) -> Json<Value> {
    let cfg = state.config();
    let active_model = state.active_model();
    let snap = state.providers().snapshot();
    let tools_count = state.build_base_tools().len();
    let skills_count = state.skills_result().skills.len();
    let web_tools_enabled = state.web_tools_active(None);
    let web_tools_ready = state.web_tools_ready();
    let memory_enabled = state.memory().is_ok();
    Json(json!({
        "status": "ok",
        "provider": active_model.provider,
        "model": active_model.id,
        "api": active_model.api,
        "base_url": active_model.base_url,
        "context_window": active_model.context_window,
        "max_tokens": active_model.max_tokens,
        "thinking_level": cfg.default_thinking_level,
        "active_provider_id": snap.active_id,
        "config_path": snap.config_path,
        "tools_count": tools_count,
        "skills_count": skills_count,
        "web_tools_enabled": web_tools_enabled,
        "web_tools_ready": web_tools_ready,
        "memory_enabled": memory_enabled,
    }))
}

async fn get_providers(State(state): State<AppState>) -> Json<Value> {
    Json(serde_json::to_value(state.providers().snapshot()).unwrap_or(Value::Null))
}

async fn set_active_provider(
    State(state): State<AppState>,
    Json(req): Json<SetActiveProviderRequest>,
) -> Result<Json<Value>, ServerError> {
    let snap = state.providers().set_active(&req.id)?;
    Ok(Json(serde_json::to_value(snap).unwrap_or(Value::Null)))
}

async fn upsert_provider(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<UpsertProviderRequest>,
) -> Result<Json<Value>, ServerError> {
    let snap = state.providers().upsert(&id, req)?;
    Ok(Json(serde_json::to_value(snap).unwrap_or(Value::Null)))
}

async fn delete_provider(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ServerError> {
    let snap = state.providers().delete(&id)?;
    Ok(Json(serde_json::to_value(snap).unwrap_or(Value::Null)))
}

async fn reload_providers(State(state): State<AppState>) -> Result<Json<Value>, ServerError> {
    let snap = state.providers().reload()?;
    Ok(Json(serde_json::to_value(snap).unwrap_or(Value::Null)))
}

#[derive(Deserialize)]
struct MemoryQuery {
    #[serde(default)]
    q: String,
    limit: Option<usize>,
}

async fn memories(
    State(state): State<AppState>,
    Query(query): Query<MemoryQuery>,
) -> Result<Json<Vec<crate::Memory>>, ServerError> {
    Ok(Json(
        state
            .memory()?
            .search(&query.q, query.limit.unwrap_or(50).min(200)),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Correction {
    revision: u64,
    value: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Forget {
    revision: u64,
}

async fn correct_memory(
    State(state): State<AppState>,
    Path(key): Path<String>,
    Json(edit): Json<Correction>,
) -> Result<Json<Option<crate::Memory>>, ServerError> {
    Ok(Json(state.memory()?.edit(
        &key,
        edit.revision,
        Some(edit.value),
    )?))
}

async fn forget_memory(
    State(state): State<AppState>,
    Path(key): Path<String>,
    Json(edit): Json<Forget>,
) -> Result<Json<Value>, ServerError> {
    state.memory()?.edit(&key, edit.revision, None)?;
    Ok(Json(json!({"ok":true})))
}

async fn get_extensions(State(state): State<AppState>) -> Json<Vec<crate::ExtensionInfo>> {
    Json(state.extensions().to_vec())
}

async fn get_tools(State(state): State<AppState>) -> Json<Vec<ToolInfo>> {
    let cfg = state.config();
    let confirm_set: HashSet<&str> = cfg.confirm_tools.iter().map(String::as_str).collect();
    let tools = state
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

async fn get_audit(State(state): State<AppState>, Query(query): Query<AuditQuery>) -> Json<Value> {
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
    let active_default = state.active_model();
    let model = apply_model_overrides(
        &active_default,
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
    opts.base.api_key = state.resolve_api_key(&model.provider, Some(&model.base_url));
    opts.base.cache_retention = cfg.cache_retention;
    opts.base.temperature = req.temperature;
    opts.base.max_tokens = req.max_tokens.map(u64::from);

    let assistant_message = complete_simple(&model, &ctx, Some(&opts)).await?;
    Ok(Json(assistant_message))
}

async fn list_sessions(State(state): State<AppState>) -> Result<Json<Value>, ServerError> {
    let summaries = state.list_sessions()?;
    Ok(Json(
        serde_json::to_value(summaries).map_err(|e| ServerError::Internal(e.to_string()))?,
    ))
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
            "enableUi": managed.enable_ui,
            "enableWebTools": managed.enable_web_tools,
            "session_file": session_file,
        })),
    ))
}

async fn get_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ServerError> {
    let managed = state.get_or_open_session(&id).await?;
    let mut agent_state = managed.session.state();
    let inbox = managed.journal.pending_inbox(&mut agent_state.messages);
    let compaction_stats = managed.session.compaction_stats();
    let subagent_runs = managed.subagent_runs();
    let subagent_totals = managed.subagent_totals();
    Ok(Json(json!({
        "id": managed.session.session_id(),
        "name": managed.name(),
        "leaf_id": managed.session.leaf_id(),
        "is_streaming": agent_state.is_streaming,
        "thinkingLevel": agent_state.thinking_level,
        "enableUi": managed.enable_ui,
        "enableWebTools": managed.enable_web_tools,
        "messages": agent_state.messages,
        "answerScopes": managed.journal.answer_scopes(),
        "uiState": managed.ui_state.snapshot(),
        "uiStateUnavailable": managed.ui_state.is_unavailable(),
        "pending_approvals": managed.approval_gate.list_pending(),
        "run":managed.journal.cursor(),
        "inbox": inbox,
        "outputs": managed.journal.outputs(&agent_state.messages),
        "confirm_tools":managed.confirm_tools,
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

async fn get_ui_state(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ServerError> {
    let managed = state.get_or_open_session(&id).await?;
    Ok(Json(managed.ui_state.snapshot()))
}

async fn reset_unavailable_ui_state(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ServerError> {
    let managed = state.get_or_open_session(&id).await?;
    managed.ui_state.reset_unavailable()?;
    Ok(Json(json!({ "ok": true })))
}

async fn update_ui_state(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<UpdateUiStateRequest>,
) -> Result<Json<Value>, ServerError> {
    let managed = state.get_or_open_session(&id).await?;
    if !managed.enable_ui {
        return Err(ServerError::BadRequest(
            "Interactive UI is disabled for this session".into(),
        ));
    }
    Ok(Json(managed.ui_state.update(req)?))
}

async fn get_context(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ServerError> {
    let managed = state.get_or_open_session(&id).await?;
    let current = managed.session.state();
    let budget = crate::ContextBudget::new(
        &current.model,
        managed.session.compaction_settings(),
        &current.messages,
    );
    Ok(Json(json!({
        "budget": budget,
        "compactionStats": managed.session.compaction_stats(),
        "lastStep": managed.journal.last_context(),
    })))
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
    let _lease = managed.reserve()?;
    managed.journal.ready()?;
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
    let _lease = managed.reserve()?;
    managed.journal.ready()?;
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

async fn turns(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ServerError> {
    Ok(Json(state.get_or_open_session(&id).await?.journal.turns()))
}

async fn step(
    State(state): State<AppState>,
    Path((id, turn, step)): Path<(String, usize, usize)>,
) -> Result<Json<Value>, ServerError> {
    Ok(Json(
        state
            .get_or_open_session(&id)
            .await?
            .journal
            .snapshot(turn, step)?,
    ))
}

async fn resume_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<ResumeRequest>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, ServerError> {
    let managed = state.get_or_open_session(&id).await?;
    let lease = managed.reserve()?;
    let action = managed
        .journal
        .resume(req, &managed.session.state().tools)?;
    stream_run(managed, lease, action)
}

async fn prompt_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
    Json(req): Json<PromptRequest>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, ServerError> {
    let managed = state.get_or_open_session(&id).await?;
    let lease = managed.reserve()?;
    let key = idempotency_key(&headers)?;
    let action = managed.journal.begin(
        req.message,
        req.budget,
        managed.session.leaf_id(),
        key,
        &managed.runtime,
        managed.memory.as_ref(),
    )?;
    stream_run(managed, lease, action)
}

async fn execute_run(managed: &ManagedSession, action: Start) -> Result<(), ServerError> {
    let session = &managed.session;
    match action {
        Start::Prompt(text) => session.prompt(text).await?,
        Start::RetryPrompt(leaf, text) => {
            if let Some(id) = leaf {
                session.branch(&id)?
            } else {
                session
                    .session_manager()
                    .lock()
                    .expect("session lock")
                    .reset_leaf();
                session.agent().replace_messages(
                    session
                        .messages()
                        .into_iter()
                        .filter(|m| m.role() == "system")
                        .collect(),
                );
            }
            session.prompt(text).await?;
        }
        Start::Resume(leaf, messages, recovery) => {
            managed.journal.emit(&managed.runtime, "step_start");
            session.resume_step(&leaf, messages, *recovery).await?;
        }
    }
    session
        .session_manager()
        .lock()
        .expect("session lock")
        .checkpoint()?;
    Ok(())
}

fn stream_run(
    managed: Arc<ManagedSession>,
    lease: tokio::sync::OwnedMutexGuard<()>,
    action: Start,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, ServerError> {
    let rx = managed.event_tx.subscribe();
    let (done_tx, done_rx) = oneshot::channel::<Result<(), String>>();
    tokio::spawn(async move {
        let tx = &managed.runtime;
        managed.journal.emit(
            tx,
            if matches!(action, Start::Prompt(_)) {
                "run_start"
            } else {
                "run_resume"
            },
        );
        let res = execute_run(&managed, action).await;
        let end = managed.last_end.lock().expect("end event lock").take();
        let stop = managed
            .session
            .messages()
            .last()
            .and_then(|m| m.as_assistant())
            .map(|a| a.stop_reason);
        let failed = res.is_err() || end.is_none();
        let res = managed
            .journal
            .finish(
                failed,
                stop == Some(pi_ai::StopReason::Aborted),
                managed.memory.as_ref(),
            )
            .and(res);
        managed.journal.emit(tx, "run_end");
        if let Err(err) = &res {
            tx.send(ServerEvent::Error {
                message: err.to_string(),
            });
        } else if let Some(event) = end {
            tx.send(ServerEvent::Agent(Box::new(event)));
        }
        drop(lease);
        let _ = done_tx.send(res.map_err(|e| e.to_string()));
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
                                let sse_ev =
                                    Event::default().event("error").data(payload.to_string());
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

fn idempotency_key(headers: &axum::http::HeaderMap) -> Result<Option<String>, ServerError> {
    headers
        .get("idempotency-key")
        .map(|v| {
            v.to_str()
                .ok()
                .map(str::trim)
                .filter(|s| !s.is_empty() && s.len() <= 128)
                .map(str::to_owned)
                .ok_or_else(|| ServerError::BadRequest("Invalid Idempotency-Key".into()))
        })
        .transpose()
}

#[derive(Deserialize)]
struct InboxRequest {
    message: String,
    turn: Option<u64>,
}

async fn inbox(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ServerError> {
    Ok(Json(state.get_or_open_session(&id).await?.journal.inbox()))
}

async fn interrupt_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
    Json(req): Json<InboxRequest>,
) -> Result<Json<Value>, ServerError> {
    let managed = state.get_or_open_session(&id).await?;
    Ok(Json(managed.journal.enqueue(
        pi_agent::InboxKind::Interrupt,
        req.message,
        idempotency_key(&headers)?,
        req.turn,
    )?))
}

async fn steer_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
    Json(req): Json<InboxRequest>,
) -> Result<Json<Value>, ServerError> {
    let managed = state.get_or_open_session(&id).await?;
    Ok(Json(managed.journal.enqueue(
        pi_agent::InboxKind::Steer,
        req.message,
        idempotency_key(&headers)?,
        req.turn,
    )?))
}

async fn follow_up_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
    Json(req): Json<InboxRequest>,
) -> Result<Json<Value>, ServerError> {
    let managed = state.get_or_open_session(&id).await?;
    Ok(Json(managed.journal.enqueue(
        pi_agent::InboxKind::FollowUp,
        req.message,
        idempotency_key(&headers)?,
        req.turn,
    )?))
}

async fn pause_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<PauseRequest>,
) -> Result<Json<Value>, ServerError> {
    let managed = state.get_or_open_session(&id).await?;
    let (cursor, accepted) = managed.journal.pause(req.turn)?;
    if accepted {
        // Publish the snapshot that was admitted, even if the run has since ended.
        let mut event = cursor.clone();
        event["type"] = json!("pause_requested");
        managed
            .runtime
            .send(ServerEvent::Lifecycle("pause_requested", event));
    }
    Ok(Json(cursor))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AbortRequest {
    turn: Option<u64>,
}

async fn abort_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Option<Json<AbortRequest>>,
) -> Result<Json<Value>, ServerError> {
    let managed = state.get_or_open_session(&id).await?;
    // The run signal also withdraws its own approval waiters.
    managed
        .journal
        .abort(body.and_then(|r| r.turn), || managed.session.abort())?;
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

    if req.approval_id.trim().is_empty() {
        return Err(ServerError::BadRequest(
            "Missing approval_id. Use the current approval_required event or pending_approvals."
                .into(),
        ));
    }
    if !managed
        .approval_gate
        .resolve(&req.tool_call_id, &req.approval_id, decision)
    {
        return Err(ServerError::Conflict(
            "Approval is stale, mismatched or already resolved".into(),
        ));
    }

    Ok(Json(json!({
        "ok": true,
        "tool_call_id": req.tool_call_id,
        "approval_id":req.approval_id,
        "decision": req.decision,
    })))
}
