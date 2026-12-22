use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use pi_agent::{
    AgentEvent, AgentTool, AgentToolResult, AgentToolUpdateCallback, BeforeToolCallContext,
    BeforeToolCallHook, BeforeToolCallResult, BoxFuture, ToolExecutionMode, ToolReplayPolicy,
};
use pi_ai::{AbortSignal, JsonValue, ToolConstrainedSampling};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{broadcast, oneshot};

use crate::audit::AuditLedger;
use crate::extensions::{ExtensionRuntime, Invocation};

/// Decision submitted via `POST /sessions/{id}/confirm`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum ApprovalDecision {
    Approve {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        updated_args: Option<Value>,
    },
    Reject {
        #[serde(default)]
        reason: String,
    },
}

/// Metadata for a tool call currently waiting on HITL approval.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PendingApprovalInfo {
    pub session_id: String,
    pub approval_id: String,
    pub tool_call_id: String,
    pub tool_name: String,
    pub args: Value,
}

/// Server-level SSE event broadcast for a session.
#[derive(Debug, Clone)]
pub enum ServerEvent {
    Lifecycle(&'static str, Value),
    Agent(Box<AgentEvent>),
    ApprovalRequired(PendingApprovalInfo),
    ApprovalResolved {
        approval_id: String,
        session_id: String,
        tool_call_id: String,
        decision: String,
    },
    Error {
        message: String,
    },
}

impl ServerEvent {
    pub fn event_type(&self) -> &'static str {
        match self {
            ServerEvent::Lifecycle(kind, _) => kind,
            ServerEvent::Agent(ev) => ev.event_type(),
            ServerEvent::ApprovalRequired(_) => "approval_required",
            ServerEvent::ApprovalResolved { .. } => "approval_resolved",
            ServerEvent::Error { .. } => "error",
        }
    }

    pub fn to_json_value(&self) -> Value {
        match self {
            ServerEvent::Lifecycle(_, data) => data.clone(),
            ServerEvent::Agent(ev) => serde_json::to_value(ev.as_ref()).unwrap_or(Value::Null),
            ServerEvent::ApprovalRequired(info) => {
                serde_json::to_value(info).unwrap_or(Value::Null)
            }
            ServerEvent::ApprovalResolved {
                approval_id,
                session_id,
                tool_call_id,
                decision,
            } => json!({
                "type": "approval_resolved",
                "approval_id": approval_id,
                "session_id": session_id,
                "tool_call_id": tool_call_id,
                "decision": decision,
            }),
            ServerEvent::Error { message } => json!({
                "type": "error",
                "message": message,
            }),
        }
    }
}

struct PendingEntry {
    info: PendingApprovalInfo,
    tx: oneshot::Sender<ApprovalDecision>,
}

/// Generic HITL approval gate backed by oneshot channels and SSE broadcast events.
#[derive(Clone)]
pub struct ApprovalGate {
    pending: Arc<Mutex<HashMap<String, PendingEntry>>>,
    runtime: ExtensionRuntime,
    audit_ledger: Option<AuditLedger>,
}

impl ApprovalGate {
    pub fn new(event_tx: broadcast::Sender<ServerEvent>) -> Self {
        Self {
            pending: Arc::new(Mutex::new(HashMap::new())),
            runtime: ExtensionRuntime::empty(event_tx),
            audit_ledger: None,
        }
    }

    pub fn with_audit(event_tx: broadcast::Sender<ServerEvent>, audit_ledger: AuditLedger) -> Self {
        Self::with_runtime(ExtensionRuntime::empty(event_tx), audit_ledger)
    }

    pub(crate) fn with_runtime(runtime: ExtensionRuntime, audit_ledger: AuditLedger) -> Self {
        Self {
            pending: Arc::new(Mutex::new(HashMap::new())),
            runtime,
            audit_ledger: Some(audit_ledger),
        }
    }

    /// Block tool execution until an explicit HITL decision arrives or `signal` is aborted.
    pub async fn check_approval(
        &self,
        session_id: &str,
        tool_call_id: &str,
        tool_name: &str,
        args: Value,
        signal: Option<AbortSignal>,
    ) -> BeforeToolCallResult {
        self.ask(
            &uuid::Uuid::new_v4().to_string(),
            session_id,
            tool_call_id,
            tool_name,
            args,
            signal,
        )
        .await
    }

    async fn ask(
        &self,
        approval_id: &str,
        session_id: &str,
        tool_call_id: &str,
        tool_name: &str,
        args: Value,
        signal: Option<AbortSignal>,
    ) -> BeforeToolCallResult {
        if signal.as_ref().is_some_and(AbortSignal::is_aborted) {
            return BeforeToolCallResult {
                block: true,
                reason: Some("Tool execution aborted".to_string()),
                terminate: None,
                args: None,
            };
        }

        let (tx, rx) = oneshot::channel::<ApprovalDecision>();
        let info = PendingApprovalInfo {
            approval_id: approval_id.to_owned(),
            session_id: session_id.to_string(),
            tool_call_id: tool_call_id.to_string(),
            tool_name: tool_name.to_string(),
            args,
        };

        {
            let mut guard = self.pending.lock().expect("approval gate lock");
            if guard.contains_key(tool_call_id) {
                return BeforeToolCallResult {
                    block: true,
                    reason: Some("Duplicate pending approval id".into()),
                    terminate: None,
                    args: None,
                };
            }
            guard.insert(
                tool_call_id.to_string(),
                PendingEntry {
                    info: info.clone(),
                    tx,
                },
            );
        }

        if let Some(ledger) = &self.audit_ledger {
            let _ = ledger.record(
                Some(session_id.to_string()),
                "tool_approval_requested",
                Some(tool_name.to_string()),
                "pending",
                Some(format!(
                    "tool_call_id={tool_call_id} approval_id={approval_id}"
                )),
                Some("agent".to_string()),
            );
        }

        self.runtime.send(ServerEvent::ApprovalRequired(info));

        let decision = match signal {
            Some(sig) => {
                tokio::select! {
                    res = rx => res.ok(),
                    _ = sig.cancelled() => {
                        self.withdraw(tool_call_id, approval_id, "cancelled");
                        return BeforeToolCallResult {
                            block: true,
                            reason: Some("Tool execution aborted".to_string()),
                            terminate: None,
                            args: None,
                        };
                    }
                }
            }
            None => rx.await.ok(),
        };

        match decision {
            Some(ApprovalDecision::Approve { updated_args }) => BeforeToolCallResult {
                block: false,
                reason: None,
                terminate: None,
                args: updated_args,
            },
            Some(ApprovalDecision::Reject { reason }) => BeforeToolCallResult {
                block: true,
                reason: Some(if reason.trim().is_empty() {
                    "Tool execution rejected by user".to_string()
                } else {
                    reason
                }),
                terminate: None,
                args: None,
            },
            None => BeforeToolCallResult {
                block: true,
                reason: Some("Approval gate closed".to_string()),
                terminate: None,
                args: None,
            },
        }
    }

    // Compare and remove under one lock. A stale reply must leave a newer
    // request for the same logical call intact, including after a restart.
    fn take(&self, tool_call_id: &str, approval_id: &str) -> Option<PendingEntry> {
        let mut pending = self.pending.lock().expect("approval gate lock");
        if pending.get(tool_call_id)?.info.approval_id != approval_id {
            return None;
        }
        pending.remove(tool_call_id)
    }

    fn settled(
        &self,
        info: PendingApprovalInfo,
        label: &str,
        event: &str,
        reason: Option<String>,
        actor: &str,
    ) {
        if let Some(ledger) = &self.audit_ledger {
            let ids = format!(
                "tool_call_id={} approval_id={}",
                info.tool_call_id, info.approval_id
            );
            let _ = ledger.record(
                Some(info.session_id.clone()),
                event,
                Some(info.tool_name),
                label,
                Some(reason.map_or_else(|| ids.clone(), |r| format!("{ids} {r}"))),
                Some(actor.to_string()),
            );
        }
        self.runtime.send(ServerEvent::ApprovalResolved {
            session_id: info.session_id,
            approval_id: info.approval_id,
            tool_call_id: info.tool_call_id,
            decision: label.to_string(),
        });
    }

    fn withdraw(&self, id: &str, approval_id: &str, label: &str) {
        if let Some(entry) = self.take(id, approval_id) {
            self.settled(entry.info, label, "tool_approval_withdrawn", None, "agent");
        }
    }

    pub fn resolve(
        &self,
        tool_call_id: &str,
        approval_id: &str,
        decision: ApprovalDecision,
    ) -> bool {
        let Some(entry) = self.take(tool_call_id, approval_id) else {
            return false;
        };
        let (label, audit_event, audit_reason) = match &decision {
            ApprovalDecision::Approve { .. } => ("approve", "tool_approved", None),
            ApprovalDecision::Reject { reason } => (
                "reject",
                "tool_rejected",
                (!reason.trim().is_empty()).then(|| reason.clone()),
            ),
        };
        self.settled(entry.info, label, audit_event, audit_reason, "human");
        let _ = entry.tx.send(decision);
        true
    }

    /// Cancel all currently pending approval gates (e.g. on `/abort` or `/delete`).
    pub fn cancel_all(&self) {
        let drained: Vec<PendingEntry> = {
            let mut guard = self.pending.lock().expect("approval gate lock");
            guard.drain().map(|(_, v)| v).collect()
        };
        for entry in drained {
            self.settled(
                entry.info,
                "cancelled",
                "tool_approval_withdrawn",
                None,
                "agent",
            );
            let _ = entry.tx.send(ApprovalDecision::Reject {
                reason: "Session aborted".to_string(),
            });
        }
    }

    /// Snapshot of all currently pending approval requests.
    pub fn list_pending(&self) -> Vec<PendingApprovalInfo> {
        self.pending
            .lock()
            .expect("approval gate lock")
            .values()
            .map(|e| e.info.clone())
            .collect()
    }

    /// Build a `pi_agent::BeforeToolCallHook` that gates any tool in `confirm_tools`.
    pub fn into_before_tool_call_hook(
        &self,
        session_id: String,
        confirm_tools: HashSet<String>,
    ) -> BeforeToolCallHook {
        let gate = self.clone();
        Arc::new(
            move |ctx: BeforeToolCallContext, signal: Option<AbortSignal>| {
                let gate = gate.clone();
                let session_id = session_id.clone();
                let requires_confirm = confirm_tools.contains(&ctx.tool_call.name);
                Box::pin(async move {
                    if !requires_confirm {
                        return Ok(None);
                    }
                    let res = gate
                        .check_approval(
                            &session_id,
                            &ctx.tool_call.id,
                            &ctx.tool_call.name,
                            ctx.args,
                            signal,
                        )
                        .await;
                    Ok(Some(res))
                })
                    as BoxFuture<'static, Result<Option<BeforeToolCallResult>, String>>
            },
        )
    }
}

// The context follows a delegated future, including parallel siblings. A nested
// invocation remains part of its parent's recovery unit, never a new root call.
tokio::task_local! {
    static OUTER_EFFECT: (crate::checkpoint::Journal,String,String);
}

const MAX_CHILD_AUTO_RETRIES: usize = 2;

/// Child model dispatches run in the existing outer effect scope. Only the
/// parent is recoverable, so no independent session or replay log is needed.
/// Transient pre-output failures (429/503/network/empty stop) retry up to
/// [`MAX_CHILD_AUTO_RETRIES`] times while strictly honoring `maxChildModelCalls`,
/// `deadlineMs`, and `AbortSignal`.
pub(crate) fn child_stream(runtime: ExtensionRuntime) -> pi_agent::StreamFn {
    let stream = pi_agent::stream_simple_fn();
    Arc::new(move |model, mut input, options| {
        let stream = stream.clone();
        let runtime = runtime.clone();
        Box::pin(async move {
            let options = options.unwrap_or_default();
            let signal = options.base.signal.clone().unwrap_or_default();
            if signal.is_aborted() {
                return Err(pi_agent::PiAgentError::InvalidState("Child stopped".into()));
            }
            let (log, parent_id, effect_key) = OUTER_EFFECT
                .try_with(Clone::clone)
                .map_err(|_| pi_agent::PiAgentError::InvalidState("No parent effect".into()))?;
            let mut last = log
                .child_admission(&parent_id, Some(&effect_key))
                .map_err(pi_agent::PiAgentError::Stream)?;
            log.emit(&runtime, "budget_update");
            if last {
                input.messages.push(pi_ai::Message::User(pi_ai::UserMessage::text(
                    "<system-reminder>This is the final child request. Return a handoff with completed work, evidence and unfinished items. No more tools are available.</system-reminder>",
                    pi_ai::now_millis(),
                )));
            }

            let out = pi_ai::create_assistant_message_event_stream();
            let out_task = out.clone();
            tokio::spawn(async move {
                let mut attempt = 0usize;
                loop {
                    let hint = Arc::new(Mutex::new(crate::checkpoint::ResponseHint::default()));
                    let mut attempt_opts = options.clone();
                    attempt_opts.base.max_retries = Some(0);
                    let prev_cb = attempt_opts.base.on_response.take();
                    let hint_cb = Arc::clone(&hint);
                    attempt_opts.base.on_response = Some(Arc::new(move |resp, m| {
                        *hint_cb.lock().expect("child response hint lock") =
                            crate::checkpoint::ResponseHint::from(&resp);
                        if let Some(cb) = &prev_cb {
                            cb(resp, m);
                        }
                    }));

                    let inner = match stream(model.clone(), input.clone(), Some(attempt_opts)).await {
                        Ok(s) => s,
                        Err(err) => {
                            let msg = pi_ai::AssistantMessage {
                                content: Vec::new(),
                                api: model.api.clone(),
                                provider: model.provider.clone(),
                                model: model.id.clone(),
                                response_model: None,
                                response_id: None,
                                provider_thinking_level: None,
                                thinking_level: None,
                                diagnostics: None,
                                usage: Default::default(),
                                stop_reason: pi_ai::StopReason::Error,
                                deferred: None,
                                error_message: Some(err.to_string()),
                                raw_stop_reason: None,
                                end_turn: None,
                                timestamp: pi_ai::now_millis(),
                                duration_ms: None,
                            };
                            out_task.push(pi_ai::AssistantMessageEvent::Start {
                                partial: msg.clone(),
                            });
                            out_task.push(pi_ai::AssistantMessageEvent::Error {
                                reason: pi_ai::StopReason::Error,
                                error: msg.clone(),
                            });
                            out_task.end(Some(msg));
                            return;
                        }
                    };

                    let mut held_start: Option<pi_ai::AssistantMessageEvent> = None;
                    let mut emitted_content = false;
                    while let Some(ev) = inner.next_event().await {
                        match ev {
                            pi_ai::AssistantMessageEvent::Start { .. } => {
                                held_start = Some(ev);
                            }
                            pi_ai::AssistantMessageEvent::Done { .. }
                            | pi_ai::AssistantMessageEvent::Error { .. } => break,
                            other => {
                                if let Some(s) = held_start.take() {
                                    out_task.push(s);
                                }
                                emitted_content = true;
                                out_task.push(other);
                            }
                        }
                    }

                    let mut final_msg = inner.result().await;
                    if pi_ai::is_empty_stop_response(&final_msg) {
                        final_msg.stop_reason = pi_ai::StopReason::Error;
                        final_msg.error_message =
                            Some("Provider returned an empty response".into());
                    }

                    let response_hint = *hint.lock().expect("child response hint lock");
                    let transient = final_msg.stop_reason == pi_ai::StopReason::Error
                        && !emitted_content
                        && final_msg.content.is_empty()
                        && !signal.is_aborted()
                        && !pi_ai::is_context_overflow(&final_msg, None)
                        && !pi_ai::retry::is_provider_limit_error(
                            final_msg.error_message.as_deref().unwrap_or_default(),
                        )
                        && response_hint
                            .retryable
                            .unwrap_or_else(|| pi_ai::is_retryable_assistant_error(&final_msg));

                    let delay_ms = response_hint.delay_ms.unwrap_or_else(|| {
                        pi_ai::deepseek_retry_delay_ms(attempt as u32 + 1)
                    });

                    let can_retry = attempt < MAX_CHILD_AUTO_RETRIES
                        && transient
                        && delay_ms <= pi_ai::retry::DEFAULT_MAX_AGENT_RETRY_DELAY_MS;

                    if can_retry {
                        if let Some(deadline_ms) = log.child_retry_deadline(&parent_id) {
                            let sleep_ms = match deadline_ms {
                                Some(end) => {
                                    let rem = end.saturating_sub(pi_ai::now_millis());
                                    if rem == 0 {
                                        None
                                    } else {
                                        Some(delay_ms.min(rem))
                                    }
                                }
                                None => Some(delay_ms),
                            };
                            if let Some(ms) = sleep_ms {
                                let aborted = tokio::select! {
                                    biased;
                                    _ = signal.cancelled() => true,
                                    _ = tokio::time::sleep(std::time::Duration::from_millis(ms)) => false,
                                };
                                if !aborted && !signal.is_aborted() {
                                    if let Ok(next_last) =
                                        log.child_admission(&parent_id, Some(&effect_key))
                                    {
                                        log.emit(&runtime, "budget_update");
                                        if next_last && !last {
                                            last = true;
                                            input.messages.push(pi_ai::Message::User(
                                                pi_ai::UserMessage::text(
                                                    "<system-reminder>This is the final child request. Return a handoff with completed work, evidence and unfinished items. No more tools are available.</system-reminder>",
                                                    pi_ai::now_millis(),
                                                ),
                                            ));
                                        }
                                        attempt += 1;
                                        continue;
                                    }
                                }
                            }
                        }
                    }

                    if !emitted_content {
                        out_task.push(held_start.unwrap_or_else(|| {
                            pi_ai::AssistantMessageEvent::Start {
                                partial: final_msg.clone(),
                            }
                        }));
                    }
                    let reason = final_msg.stop_reason;
                    if matches!(
                        reason,
                        pi_ai::StopReason::Error | pi_ai::StopReason::Aborted
                    ) {
                        out_task.push(pi_ai::AssistantMessageEvent::Error {
                            reason,
                            error: final_msg.clone(),
                        });
                    } else {
                        out_task.push(pi_ai::AssistantMessageEvent::Done {
                            reason,
                            message: final_msg.clone(),
                        });
                    }
                    out_task.end(Some(final_msg));
                    return;
                }
            });

            Ok(out)
        })
    })
}

// A timeout signals the tool, then continues polling the SAME future until
// settlement. Dropping a timed-out future cannot establish what was written.
async fn bounded<F, Fut>(
    signal: Option<AbortSignal>,
    limit: Option<u64>,
    run: F,
) -> (Result<AgentToolResult, String>, bool)
where
    F: FnOnce(Option<AbortSignal>) -> Fut,
    Fut: std::future::Future<Output = Result<AgentToolResult, String>>,
{
    let Some(ms) = limit else {
        return (run(signal).await, false);
    };
    let upstream = signal.unwrap_or_default();
    let local = pi_ai::AbortController::new();
    if upstream.is_aborted() {
        local.abort();
    }
    let task = run(Some(local.signal()));
    tokio::pin!(task);
    let expired = tokio::select! {
        biased;
        result = &mut task => return (result,false),
        _ = upstream.cancelled() => false,
        _ = tokio::time::sleep(std::time::Duration::from_millis(ms)) => true,
    };
    local.abort();
    (task.await, expired)
}

/// Tool wrapper that routes executions through [`ApprovalGate`] before calling `inner.execute`.
pub struct ApprovalGatedTool {
    require_approval: bool,
    journal: Option<crate::checkpoint::Journal>,
    inner: Arc<dyn AgentTool>,
    session_id: String,
    gate: ApprovalGate,
}

impl ApprovalGatedTool {
    pub fn new(inner: Arc<dyn AgentTool>, session_id: String, gate: ApprovalGate) -> Self {
        Self {
            require_approval: true,
            journal: None,
            inner,
            session_id,
            gate,
        }
    }
}

/// One dispatch boundary shared by root, delegated and discoverable tools.
/// Nested calls belong to the enclosing top-level effect in the run log.
pub(crate) fn governed_tool(
    inner: Arc<dyn AgentTool>,
    session_id: &str,
    gate: &ApprovalGate,
    confirm: &[String],
    journal: Option<crate::checkpoint::Journal>,
) -> Arc<dyn AgentTool> {
    Arc::new(ApprovalGatedTool {
        require_approval: confirm.iter().any(|n| n == inner.name()),
        inner,
        session_id: session_id.to_owned(),
        gate: gate.clone(),
        journal,
    })
}

#[async_trait]
impl AgentTool for ApprovalGatedTool {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn label(&self) -> &str {
        self.inner.label()
    }

    fn description(&self) -> &str {
        self.inner.description()
    }

    fn parameters(&self) -> JsonValue {
        self.inner.parameters()
    }

    fn constrained_sampling(&self) -> Option<ToolConstrainedSampling> {
        self.inner.constrained_sampling()
    }

    fn output_schema(&self) -> Option<JsonValue> {
        self.inner.output_schema()
    }

    fn timeout_ms(&self) -> Option<u64> {
        self.inner.timeout_ms()
    }

    fn replay(&self) -> Option<ToolReplayPolicy> {
        self.inner.replay()
    }

    fn is_pre_effect_error(&self, err: &str) -> bool {
        self.inner.is_pre_effect_error(err)
    }

    fn execution_mode(&self) -> Option<ToolExecutionMode> {
        self.inner.execution_mode()
    }

    fn prepare_arguments(&self, args: JsonValue) -> Result<JsonValue, String> {
        self.inner.prepare_arguments(args)
    }

    async fn execute(
        &self,
        tool_call_id: String,
        params: JsonValue,
        signal: Option<AbortSignal>,
        on_update: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String> {
        let mut args = self
            .journal
            .as_ref()
            .and_then(|j| j.saved_args(&tool_call_id))
            .unwrap_or(params);
        let parent = OUTER_EFFECT.try_with(Clone::clone).ok();
        let nested = parent.is_some();
        if let Some((log, id, _)) = &parent {
            if let Err(reason) = log.child_admission(id, None) {
                return Ok(AgentToolResult::text(reason).with_is_error(true));
            }
        }
        let check = |args: &Value| {
            self.gate.runtime.guard(&Invocation {
                id: &tool_call_id,
                name: self.name(),
                args,
                nested,
            })
        };
        let denied = |reason: String| {
            if let Some(ledger) = &self.gate.audit_ledger {
                let _ = ledger.record(
                    Some(self.session_id.clone()),
                    "extension_denied",
                    Some(self.name().into()),
                    "blocked",
                    Some(format!("tool_call_id={tool_call_id}")),
                    Some("extension".into()),
                );
            }
            AgentToolResult::text(reason).with_is_error(true)
        };
        let confirm = match check(&args) {
            Ok(confirm) => confirm,
            Err(reason) => return Ok(denied(reason)),
        };
        if self.require_approval || confirm {
            let approval_id = uuid::Uuid::new_v4().to_string();
            let approval = self.gate.ask(
                &approval_id,
                &self.session_id,
                &tool_call_id,
                self.inner.name(),
                args.clone(),
                signal.clone(),
            );
            // Top-level approvals are not yet effects. A pause withdraws
            // the waiter and leaves the call pending for fresh approval.
            let decision = if let Some(log) = &self.journal {
                tokio::select! {
                    biased;
                    _ = log.wait_for_interrupt() => {
                        log.defer(&tool_call_id);
                        self.gate.withdraw(&tool_call_id, &approval_id, "interrupted");
                        return Err("Approval interrupted".into());
                    }
                    _ = log.wait_for_pause() => {
                        log.defer(&tool_call_id);
                        self.gate.withdraw(&tool_call_id, &approval_id, "paused");
                        return Err("Approval deferred".into());
                    }
                    decision = approval => decision,
                }
            } else {
                approval.await
            };
            if decision.block {
                let reason = decision
                    .reason
                    .unwrap_or_else(|| "Tool execution blocked".to_string());
                return Ok(AgentToolResult::text(reason).with_is_error(true));
            }
            if let Some(updated) = decision.args {
                let call = pi_ai::ToolCall::new(
                    &tool_call_id,
                    self.inner.name(),
                    updated
                        .as_object()
                        .ok_or("Approved arguments must be an object")?
                        .clone(),
                );
                args = pi_ai::validate_tool_arguments(&self.inner.to_tool(), &call)
                    .map_err(|e| e.to_string())?;
                if let Err(reason) = check(&args) {
                    return Ok(denied(reason));
                }
            }
        }
        if signal.as_ref().is_some_and(AbortSignal::is_aborted) {
            return Err("Aborted before dispatch".into());
        }
        let safe = self.replay() == Some(ToolReplayPolicy::Safe);
        let filter_args = self.gate.runtime.result_args(&args);
        let log = self
            .journal
            .as_ref()
            .or_else(|| parent.as_ref().map(|p| &p.0));
        let delegated = nested || matches!(self.name(), "subagent" | "tool_hub");
        let limit = log.map_or_else(
            || self.timeout_ms(),
            |j| j.tool_timeout(self.timeout_ms(), delegated),
        );
        let (mut result, timed_out) = if let Some(log) = &self.journal {
            let Some(key) = log.intent(&tool_call_id, self.name(), args.clone(), safe)? else {
                return Err("Dispatch deferred".into());
            };
            log.emit(&self.gate.runtime, "budget_update");
            OUTER_EFFECT
                .scope(
                    (log.clone(), tool_call_id.clone(), key.clone()),
                    bounded(signal, limit, |sig| {
                        self.inner
                            .execute_effect(&key, tool_call_id.clone(), args, sig, on_update)
                    }),
                )
                .await
        } else if let Some((log, parent_id, key)) = &parent {
            let nested_key =
                log.nested_intent(parent_id, key, self.name(), &tool_call_id, &args, safe)?;
            let (result, expired) = bounded(signal, limit, |sig| {
                self.inner
                    .execute_effect(&nested_key, tool_call_id.clone(), args, sig, on_update)
            })
            .await;
            log.nested(
                parent_id,
                json!({"event":"settled","key":nested_key,
                "isError":result.as_ref().map_or(true,|r|r.is_error.unwrap_or(false))}),
            )?;
            (result, expired)
        } else {
            bounded(signal, limit, |sig| {
                self.inner
                    .execute(tool_call_id.clone(), args, sig, on_update)
            })
            .await
        };
        if self.name() == "subagent"
            && self
                .journal
                .as_ref()
                .is_some_and(|j| j.child_limited(&tool_call_id))
        {
            if let Ok(child) = &mut result {
                child.is_error = Some(true);
                child.details["code"] = json!("CHILD_BUDGET");
                child.content.push(pi_ai::UserContentBlock::text(
                    "Child request limit reached. Verify any unfinished work.",
                ));
            }
        }
        if let (Ok(output), Some(args)) = (&mut result, filter_args) {
            self.gate.runtime.filter(
                &Invocation {
                    id: &tool_call_id,
                    name: self.name(),
                    args: &args,
                    nested,
                },
                output,
            );
        }
        // An exception does not establish whether a write committed, unless the
        // tool explicitly classifies it as a deterministic pre-effect error.
        // Explicit tool-result errors (including denials) are ordinary model input.
        if let Err(err) = &result {
            if !safe && !self.is_pre_effect_error(err) {
                if let Some(log) = &self.journal {
                    log.uncertain(&tool_call_id, err.clone())?;
                } else if let Some((log, parent_id, _)) = parent {
                    log.uncertain(&parent_id, format!("{}: {err}", self.name()))?;
                }
            }
        }
        if timed_out {
            let ms = limit.expect("armed tool timer");
            let mut output = match result {
                Ok(output) if !safe && !output.is_error.unwrap_or(false) => output,
                _ => {
                    AgentToolResult::text(format!("Tool timed out after {ms} ms and has stopped."))
                        .with_is_error(true)
                }
            };
            if !output.details.is_object() {
                output.details = json!({"originalDetails":output.details});
            }
            output.details["code"] = json!("TOOL_TIMEOUT");
            output.details["timeoutMs"] = json!(ms);
            return Ok(output);
        }
        result
    }
}

/// Wrap any tool whose name appears in `confirm_tools` with [`ApprovalGatedTool`].
pub fn wrap_tools_with_approval(
    tools: Vec<Arc<dyn AgentTool>>,
    session_id: &str,
    confirm_tools: &[String],
    gate: &ApprovalGate,
) -> Vec<Arc<dyn AgentTool>> {
    if confirm_tools.is_empty() {
        return tools;
    }
    let set: HashSet<&str> = confirm_tools.iter().map(String::as_str).collect();
    tools
        .into_iter()
        .map(|tool| {
            if set.contains(tool.name()) {
                Arc::new(ApprovalGatedTool::new(
                    tool,
                    session_id.to_string(),
                    gate.clone(),
                )) as Arc<dyn AgentTool>
            } else {
                tool
            }
        })
        .collect()
}
