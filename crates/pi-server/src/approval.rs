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
    pub tool_call_id: String,
    pub tool_name: String,
    pub args: Value,
}

/// Server-level SSE event broadcast for a session.
#[derive(Debug, Clone)]
pub enum ServerEvent {
    Agent(Box<AgentEvent>),
    ApprovalRequired(PendingApprovalInfo),
    ApprovalResolved {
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
            ServerEvent::Agent(ev) => ev.event_type(),
            ServerEvent::ApprovalRequired(_) => "approval_required",
            ServerEvent::ApprovalResolved { .. } => "approval_resolved",
            ServerEvent::Error { .. } => "error",
        }
    }

    pub fn to_json_value(&self) -> Value {
        match self {
            ServerEvent::Agent(ev) => serde_json::to_value(ev.as_ref()).unwrap_or(Value::Null),
            ServerEvent::ApprovalRequired(info) => {
                serde_json::to_value(info).unwrap_or(Value::Null)
            }
            ServerEvent::ApprovalResolved {
                session_id,
                tool_call_id,
                decision,
            } => json!({
                "type": "approval_resolved",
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
    event_tx: broadcast::Sender<ServerEvent>,
    audit_ledger: Option<AuditLedger>,
}

impl ApprovalGate {
    pub fn new(event_tx: broadcast::Sender<ServerEvent>) -> Self {
        Self {
            pending: Arc::new(Mutex::new(HashMap::new())),
            event_tx,
            audit_ledger: None,
        }
    }

    pub fn with_audit(event_tx: broadcast::Sender<ServerEvent>, audit_ledger: AuditLedger) -> Self {
        Self {
            pending: Arc::new(Mutex::new(HashMap::new())),
            event_tx,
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
            session_id: session_id.to_string(),
            tool_call_id: tool_call_id.to_string(),
            tool_name: tool_name.to_string(),
            args,
        };

        {
            let mut guard = self.pending.lock().expect("approval gate lock");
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
                Some(format!("tool_call_id={tool_call_id}")),
                Some("agent".to_string()),
            );
        }

        let _ = self.event_tx.send(ServerEvent::ApprovalRequired(info));

        let decision = match signal {
            Some(sig) => {
                tokio::select! {
                    res = rx => res.ok(),
                    _ = sig.cancelled() => {
                        self.pending
                            .lock()
                            .expect("approval gate lock")
                            .remove(tool_call_id);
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

    /// Resolve a pending approval by `tool_call_id`. Returns `false` if not found.
    pub fn resolve(&self, tool_call_id: &str, decision: ApprovalDecision) -> bool {
        let entry = self
            .pending
            .lock()
            .expect("approval gate lock")
            .remove(tool_call_id);
        let Some(entry) = entry else {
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
        if let Some(ledger) = &self.audit_ledger {
            let _ = ledger.record(
                Some(entry.info.session_id.clone()),
                audit_event,
                Some(entry.info.tool_name.clone()),
                label,
                audit_reason,
                Some("human".to_string()),
            );
        }
        let _ = self.event_tx.send(ServerEvent::ApprovalResolved {
            session_id: entry.info.session_id,
            tool_call_id: entry.info.tool_call_id,
            decision: label.to_string(),
        });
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

/// Tool wrapper that routes executions through [`ApprovalGate`] before calling `inner.execute`.
pub struct ApprovalGatedTool {
    inner: Arc<dyn AgentTool>,
    session_id: String,
    gate: ApprovalGate,
}

impl ApprovalGatedTool {
    pub fn new(inner: Arc<dyn AgentTool>, session_id: String, gate: ApprovalGate) -> Self {
        Self {
            inner,
            session_id,
            gate,
        }
    }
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

    fn replay(&self) -> Option<ToolReplayPolicy> {
        self.inner.replay()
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
        let decision = self
            .gate
            .check_approval(
                &self.session_id,
                &tool_call_id,
                self.inner.name(),
                params.clone(),
                signal.clone(),
            )
            .await;

        if decision.block {
            return Err(decision
                .reason
                .unwrap_or_else(|| "Tool execution blocked".to_string()));
        }

        let effective_params = decision.args.unwrap_or(params);
        self.inner
            .execute(tool_call_id, effective_params, signal, on_update)
            .await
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
