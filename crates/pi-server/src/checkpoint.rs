//! Durable, append-only model and tool boundaries for HTTP-managed sessions.
//! The Pi tree is still the conversation. This log owns execution recovery.
mod control;
mod limits;
use control::{Control, Pause};
pub use control::{PreStep, RunBudget, RunUsage};
mod inbox;
mod loop_guard;
mod output;
mod retry;
use crate::context::FrozenInput;
use crate::{ContextBudget, ServerError, ServerEvent, StepContext};
use pi_agent::{
    AgentContext, AgentEvent, AgentMessage, AgentTool, PiAgentError, StepRecorder, StepRecovery,
    ThinkingLevel, ToolReplayPolicy,
};
use pi_ai::{
    now_millis, AssistantMessage, ContentBlock, Model, StopReason, ToolResultMessage,
    UserContentBlock,
};
use pi_session::{session_convert_to_llm, SessionManager};
pub use retry::RequestError;
pub(crate) use retry::ResponseHint;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Settings {
    pub session_id: String,
    pub model: Model,
    pub thinking: ThinkingLevel,
    pub system_prompt: String,
    pub confirm_tools: Vec<String>,
    pub web: bool,
    #[serde(default)]
    pub enable_ui: bool,
    #[serde(default)]
    pub extensions: Vec<crate::ExtensionInfo>,
    #[serde(default)]
    pub compaction: Option<pi_session::CompactionSettings>,
}

impl Settings {
    // A v1-only reader must refuse a session that relies on extension policy.
    fn version(&self) -> u32 {
        if self.extensions.is_empty() {
            1
        } else {
            2
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResumeRequest {
    turn: u64,
    step: usize,
    attempt: u32,
    #[serde(default)]
    resolutions: Vec<Resolution>,
    #[serde(default)]
    action: Option<TruncationAction>,
    #[serde(default)]
    extend_budget: Option<RunBudget>,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum TruncationAction {
    Continue,
    Regenerate,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Resolution {
    tool_call_id: String,
    outcome: Outcome,
    result: Option<String>,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    Completed,
    Failed,
    NotExecuted,
}

pub(crate) enum Start {
    Prompt(String),
    RetryPrompt(Option<String>, String),
    Resume(String, Vec<AgentMessage>, Box<StepRecovery>),
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum Record {
    Settings {
        version: u32,
        config: Box<Settings>,
    },
    Begin {
        #[serde(default)]
        guard_version: u8,
        #[serde(default)]
        budget: RunBudget,
        prompt: String,
        #[serde(default)]
        user_bytes: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        memory: Option<crate::memory::Plan>,
        leaf: Option<String>,
        key: Option<String>,
    },
    Enqueued {
        kind: pi_agent::InboxKind,
        message: String,
        key: Option<String>,
    },
    // Older logs only stored the internal messages. Use a distinct tag so old
    // readers cannot silently ignore the frozen projection on newer steps.
    Prepared {
        leaf: String,
        keep: usize,
        tail: Vec<AgentMessage>,
        input: Box<FrozenInput>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        inbox_id: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        revised_memory: Option<crate::memory::Plan>,
        #[serde(default)]
        parallel_tools: Option<Vec<String>>,
    },
    Request {
        leaf: String,
        keep: usize,
        tail: Vec<AgentMessage>,
    },
    Answer {
        message: Box<AssistantMessage>,
    },
    Output {
        attempt: u32,
        patch: output::Patch,
    },
    Intent {
        id: String,
        args: Value,
        safe: bool,
    },
    Result {
        result: Box<ToolResultMessage>,
        terminate: bool,
    },
    Uncertain {
        id: String,
        reason: String,
    },
    ChildDispatch {
        parent: String,
        effect_key: String,
    },
    ChildLimit {
        parent: String,
    },
    Nested {
        parent: String,
        entry: Value,
    },
    Abort,
    Pause {
        reason: Pause,
    },
    AutoRetry {
        plan: retry::RetryPlan,
    },
    ModelDispatch {
        attempt: u32,
    },
    Retry {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        budget: Option<RunBudget>,
        resolutions: Vec<Resolution>,
    },
    // A distinct record prevents an older reader from treating a decision as
    // an ordinary retry. It survives a crash before the next Prepared/Answer.
    Continue {
        message: Box<AgentMessage>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        budget: Option<RunBudget>,
    },
    Regenerate {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        budget: Option<RunBudget>,
    },
    End {
        status: Status,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        memory_outcome: Option<String>,
    },
}
#[derive(Serialize, Deserialize)]
struct Line {
    seq: u64,
    at: u64,
    #[serde(flatten)]
    record: Record,
}

#[derive(Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    #[default]
    Running,
    Paused,
    Completed,
    Incomplete,
    Failed,
    Aborted,
    Interrupted,
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct Call {
    name: String,
    args: Option<Value>,
    safe: bool,
    started: bool,
    result: Option<ToolResultMessage>,
    terminate: bool,
    uncertainty: Option<String>,
    nested: Vec<Value>,
    child_model_calls: u64,
    child_limited: bool,
}
impl Call {
    fn skipped(&self) -> Option<&str> {
        // A safe read may already have been charged before a crash. If the
        // intervention prevents its replay, preserve that charge and show a skip.
        if self.started && !self.safe {
            return None;
        }
        self.result.as_ref()?.details.as_ref()?["skipped"]
            .as_str()
            .filter(|reason| matches!(*reason, "interrupt" | "abort"))
    }

    fn unknown(&self) -> bool {
        self.started && !self.safe && (self.result.is_none() || self.uncertainty.is_some())
    }
}

#[derive(Serialize)]
struct TruncatedAttempt {
    attempt: u32,
    answer: AssistantMessage,
    calls: BTreeMap<String, Call>,
}

// Scheduling is a host-side contract. It isn't in the model's tool schemas.
fn parallel_tools(tools: &[Arc<dyn AgentTool>]) -> Vec<String> {
    let mut names: Vec<_> = tools
        .iter()
        .filter(|t| t.execution_mode() == Some(pi_agent::ToolExecutionMode::Parallel))
        .map(|t| t.name().to_owned())
        .collect();
    names.sort();
    names
}

#[derive(Serialize)]
struct FailedAttempt {
    attempt: u32,
    #[serde(flatten)]
    message: AssistantMessage,
}

#[derive(Default)]
struct Step {
    abandoned: bool,
    guard_settled: bool,
    guard_ack: bool,
    report: Option<loop_guard::Report>,
    retries: Vec<retry::RetryPlan>,
    dispatched: Option<u32>,
    drafts: BTreeMap<u32, output::Draft>,
    inbox_id: Option<u64>,
    parallel_tools: Option<Vec<String>>,
    continuation: Option<AgentMessage>,
    truncated_attempts: Vec<TruncatedAttempt>,
    input: Option<Box<FrozenInput>>,
    leaf: String,
    keep: usize,
    tail: Vec<AgentMessage>,
    answer: Option<AssistantMessage>,
    // Derived from the original Answer on replay, independent of later tool retries.
    answer_attempt: u32,
    calls: BTreeMap<String, Call>,
    failures: Vec<FailedAttempt>,
    attempt: u32,
    started_at: u64,
}
impl Step {
    fn transcript(&self, raw: &[AgentMessage]) -> Result<pi_ai::TranscriptContext, ServerError> {
        match &self.input {
            Some(input) => input.restore(raw).map_err(ServerError::Conflict),
            None => Ok(pi_ai::TranscriptContext {
                messages: session_convert_to_llm(raw),
            }),
        }
    }
    fn unresolved(&self) -> Vec<&str> {
        self.calls
            .iter()
            .filter(|(_, c)| c.unknown())
            .map(|(k, _)| k.as_str())
            .collect()
    }
    fn current_failure(&self) -> Option<&AssistantMessage> {
        self.failures
            .last()
            .filter(|f| f.attempt == self.attempt)
            .map(|f| &f.message)
    }
    fn stop_reason(&self) -> Option<StopReason> {
        self.answer
            .as_ref()
            .or_else(|| self.current_failure())
            .map(|m| m.stop_reason)
    }
    fn status(&self) -> &'static str {
        if !self.unresolved().is_empty() {
            "needs_review"
        } else if self.answer.is_none() {
            if self.current_failure().is_some() {
                "failed"
            } else {
                "requesting"
            }
        } else if self.calls.values().any(|c| c.result.is_none()) {
            "tools_pending"
        } else if self.stop_reason() == Some(StopReason::Length) {
            "truncated"
        } else {
            "completed"
        }
    }
}

#[derive(Default)]
struct Turn {
    guard: loop_guard::Guard,
    guard_version: u8,
    last_inbox: Option<u64>,
    control: Control,
    memory: Option<crate::memory::Plan>,
    memory_outcome: Option<String>,
    user_bytes: usize,
    key: Option<String>,
    prompt: String,
    leaf: Option<String>,
    status: Status,
    started_at: u64,
    attempts: u32,
    steps: Vec<Step>,
}
impl Turn {
    fn cursor(&self, turn: u64) -> Value {
        let step = self.steps.last();
        let live = self.status == Status::Running;
        let review = if live {
            Vec::new()
        } else {
            step.map(Step::unresolved).unwrap_or_default()
        };
        let stop = step.and_then(Step::stop_reason);
        let reason = match self.status {
            Status::Running => None,
            Status::Paused => self.control.pause.as_ref().map(Pause::end_reason),
            Status::Completed if stop == Some(StopReason::ToolUse) => Some("tool_terminated"),
            Status::Completed => Some("stop"),
            Status::Incomplete => Some("output_limit"),
            Status::Failed if !review.is_empty() => Some("needs_review"),
            Status::Failed if stop == Some(StopReason::Error) => Some("model_error"),
            Status::Failed => Some("failed"),
            Status::Aborted => Some("aborted"),
            Status::Interrupted => Some("interrupted"),
        };
        json!({
            "turn": turn,
            "endReason": reason,
            "budget": self.control.budget,
            "usage": self.control.usage,
            "childUsage": {"modelCalls": self.control.child_model_calls},
            "pause": self.control.pause,
            "loopGuard": step.and_then(|st| st.report.as_ref()),
            "pauseRequested": live && self.control.pause.is_some(),
            "abortRequested": live && self.control.aborted,
            "stopReason": stop,
            "step": self.steps.len(),
            "attempt": step.map_or(self.attempts, |s| s.attempt),
            "answerAttempt": step.filter(|s| s.answer.is_some()).map(|s| s.answer_attempt),
            "status": self.status,
            "stepStatus": step.map(Step::status),
            "inboxId": step.and_then(|s|s.inbox_id),
            "memory":self.memory_outcome,
            "idempotencyKey": self.key,
            "needsReview": review
        })
    }
}

#[derive(Default)]
struct History {
    inbox: inbox::Inbox,
    settings: Option<Settings>,
    seq: u64,
    turns: Vec<Turn>,
    // Each request stores only the suffix after its longest common prefix.
    messages: Vec<AgentMessage>,
}
impl History {
    fn apply(&mut self, line: Line) -> Result<(), String> {
        if line.seq != self.seq + 1 {
            return Err("checkpoint sequence gap".into());
        }
        self.seq = line.seq;
        let at = line.at;
        match line.record {
            Record::Settings { version, config }
                if line.seq == 1
                    && version == config.version()
                    && (version == 1 || config.compaction.is_some()) =>
            {
                self.settings = Some(*config)
            }
            Record::Settings { .. } => {
                return Err("unsupported or misplaced checkpoint header".into())
            }
            Record::Enqueued { kind, message, key } => {
                self.inbox
                    .push(self.seq, at, kind, message, key, self.turns.len() as u64);
            }
            Record::Begin {
                guard_version,
                budget,
                prompt,
                leaf,
                key,
                user_bytes,
                memory,
            } => {
                let user_bytes = user_bytes.unwrap_or(prompt.len());
                if !prompt.is_char_boundary(user_bytes) {
                    return Err("Invalid prompt length".into());
                }
                if guard_version > loop_guard::VERSION {
                    return Err("Unsupported loop guard version".into());
                }
                self.turns.push(Turn {
                    guard_version,
                    control: Control {
                        budget,
                        ..Default::default()
                    },
                    user_bytes,
                    memory,
                    key,
                    prompt,
                    leaf,
                    started_at: at,
                    attempts: 1,
                    ..Default::default()
                });
            }
            other => {
                let (other, input, parallel_tools, inbox_id, revised_memory) = match other {
                    Record::Prepared {
                        leaf,
                        keep,
                        tail,
                        input,
                        parallel_tools,
                        inbox_id,
                        revised_memory,
                    } => (
                        Record::Request { leaf, keep, tail },
                        Some(input),
                        parallel_tools,
                        inbox_id,
                        revised_memory,
                    ),
                    other => (other, None, None, None, None),
                };
                let turn_id = self.turns.len();
                let turn = self.turns.last_mut().ok_or("missing turn")?;
                let settle = matches!(&other, Record::Result { .. } | Record::Retry { .. });
                match other {
                    Record::Abort => {
                        turn.control.aborted = true;
                        turn.control.pause = None;
                        self.inbox.release();
                        if let Some(step) = turn.steps.last_mut() {
                            step.abandoned = step.answer.is_some();
                        }
                    }
                    Record::Pause { reason } => turn.control.pause(reason),
                    Record::End {
                        status,
                        memory_outcome,
                    } => {
                        self.inbox.release();
                        turn.status = status;
                        turn.memory_outcome = memory_outcome;
                    }
                    Record::Request { leaf, keep, tail } => {
                        if keep > self.messages.len() {
                            return Err("invalid request prefix".into());
                        }
                        if let Some(id) = inbox_id {
                            self.inbox.consume(id, turn_id, turn.steps.len() + 1)?;
                            turn.last_inbox = Some(id);
                            if let Some(plan) = revised_memory {
                                turn.memory = Some(plan);
                            }
                            turn.guard = loop_guard::Guard::default();
                        }
                        self.messages.truncate(keep);
                        self.messages.extend_from_slice(&tail);
                        turn.control.usage.steps += 1;
                        turn.steps.push(Step {
                            inbox_id,
                            input,
                            parallel_tools,
                            leaf,
                            keep,
                            tail,
                            attempt: 1,
                            started_at: at,
                            ..Default::default()
                        });
                    }
                    Record::Continue { .. } | Record::Regenerate { .. } => {
                        let step = turn.steps.last_mut().ok_or("missing truncated step")?;
                        if turn.status != Status::Incomplete
                            || step.status() != "truncated"
                            || step.calls.values().any(|c| c.started)
                        {
                            return Err("invalid output limit decision".into());
                        }
                        match other {
                            Record::Continue { message, budget } => {
                                turn.control.resume(budget);
                                step.continuation = Some(*message);
                            }
                            Record::Regenerate { budget } => {
                                turn.control.resume(budget);
                                step.truncated_attempts.push(TruncatedAttempt {
                                    attempt: step.attempt,
                                    answer: step.answer.take().ok_or("missing truncated answer")?,
                                    calls: std::mem::take(&mut step.calls),
                                });
                                step.continuation = None;
                            }
                            _ => unreachable!(),
                        }
                        step.attempt += 1;
                        turn.status = Status::Running;
                    }
                    Record::Retry {
                        resolutions,
                        budget,
                    } => {
                        let ack = matches!(turn.control.pause, Some(Pause::LoopGuard(_)));
                        turn.control.resume(budget);
                        turn.status = Status::Running;
                        if let Some(step) = turn.steps.last_mut() {
                            step.guard_ack |= ack;
                            step.attempt += 1;
                            for r in resolutions {
                                let c = step
                                    .calls
                                    .get_mut(&r.tool_call_id)
                                    .ok_or("missing resolution target")?;
                                c.uncertainty = None;
                                c.started = false;
                                c.result = match r.outcome {
                                    Outcome::NotExecuted => None,
                                    _ => Some(ToolResultMessage {
                                        tool_call_id: r.tool_call_id,
                                        tool_name: c.name.clone(),
                                        content: vec![UserContentBlock::text(
                                            r.result.unwrap_or_default(),
                                        )],
                                        details: Some(json!({"reconciled":true})),
                                        usage: None,
                                        is_error: matches!(r.outcome, Outcome::Failed),
                                        timestamp: at,
                                        duration_ms: None,
                                    }),
                                };
                            }
                        } else {
                            turn.attempts += 1
                        }
                    }
                    record => {
                        let step = turn.steps.last_mut().ok_or("missing step")?;
                        match record {
                            Record::AutoRetry { plan } => {
                                if step.current_failure().is_none()
                                    || step.attempt != plan.attempt
                                    || step.answer.is_some()
                                    || step.dispatched != Some(step.attempt)
                                {
                                    return Err("Invalid model retry".into());
                                }
                                step.retries.push(plan);
                                step.attempt += 1;
                            }
                            Record::ModelDispatch { attempt } => {
                                if attempt != step.attempt
                                    || step.dispatched == Some(attempt)
                                    || step.answer.is_some()
                                {
                                    return Err("Invalid model dispatch".into());
                                }
                                step.dispatched = Some(attempt);
                                turn.control.usage.model_calls += 1;
                            }
                            Record::Output { attempt, patch } => {
                                if step.attempt != attempt
                                    || step.answer.is_some()
                                    || step.current_failure().is_some()
                                {
                                    return Err("Stream outside active attempt".into());
                                }
                                step.drafts
                                    .entry(attempt)
                                    .or_default()
                                    .apply(self.seq, patch)?;
                            }
                            Record::Answer { message } => {
                                step.settle_output(self.seq, &message);
                                if matches!(
                                    message.stop_reason,
                                    StopReason::Error | StopReason::Aborted
                                ) {
                                    step.failures.push(FailedAttempt {
                                        attempt: step.attempt,
                                        message: *message,
                                    });
                                } else {
                                    for block in &message.content {
                                        if let ContentBlock::ToolCall(tc) = block {
                                            if step
                                                .calls
                                                .insert(
                                                    tc.id.clone(),
                                                    Call {
                                                        name: tc.name.clone(),
                                                        ..Default::default()
                                                    },
                                                )
                                                .is_some()
                                            {
                                                return Err("duplicate tool call id".into());
                                            }
                                        }
                                    }
                                    step.abandoned = turn.control.aborted;
                                    step.answer_attempt = step.attempt;
                                    step.answer = Some(*message);
                                }
                            }
                            Record::Intent { id, args, safe } => {
                                turn.control.usage.tool_calls += 1;
                                let call = step.calls.get_mut(&id).ok_or("unplanned tool call")?;
                                call.started = true;
                                call.child_limited = false;
                                call.args = Some(args);
                                call.safe = safe;
                            }
                            Record::ChildDispatch { parent, .. } => {
                                let call =
                                    step.calls.get_mut(&parent).ok_or("missing child effect")?;
                                call.child_model_calls += 1;
                                turn.control.child_model_calls += 1;
                            }
                            Record::ChildLimit { parent } => {
                                step.calls
                                    .get_mut(&parent)
                                    .ok_or("missing child effect")?
                                    .child_limited = true;
                            }
                            Record::Nested { parent, entry } => step
                                .calls
                                .get_mut(&parent)
                                .ok_or("unplanned nested call")?
                                .nested
                                .push(entry),
                            Record::Uncertain { id, reason } => {
                                step.calls
                                    .get_mut(&id)
                                    .ok_or("unplanned tool error")?
                                    .uncertainty = Some(reason)
                            }
                            Record::Result { result, terminate } => {
                                let call = step
                                    .calls
                                    .get_mut(&result.tool_call_id)
                                    .ok_or("unplanned tool result")?;
                                call.result = Some(*result);
                                call.terminate = terminate;
                            }
                            _ => unreachable!(),
                        }
                    }
                }
                if settle {
                    turn.settle_guard();
                }
            }
        }
        Ok(())
    }
    fn aborted(&self) -> bool {
        self.turns.last().is_some_and(|t| t.control.aborted)
    }

    fn skip_batch(&self) -> bool {
        self.aborted() || self.step().is_some_and(|st| st.abandoned)
    }

    fn step(&self) -> Option<&Step> {
        self.turns.last()?.steps.last()
    }
}
// Display-only streaming draft patches are written immediately to the OS file
// (surviving process exit and visible to live snapshots) while coalescing
// `sync_data()` flushes so high-throughput streams avoid per-token fsync stalls.
// Every durability boundary (`Begin`, `Prepared`, `ModelDispatch`, `Answer`,
// `Intent`, `Result`, `Uncertain`, `End`, etc.) still flushes synchronously.
const OUTPUT_SYNC_INTERVAL_MS: u64 = 250;
const OUTPUT_SYNC_BYTES: usize = 4096;

struct Store {
    response: retry::ResponseHint,
    deferred: HashSet<String>,
    file: File,
    h: History,
    fault: Option<String>,
    last_output_sync: Option<std::time::Instant>,
    unsynced_output_bytes: usize,
    #[cfg(test)]
    sync_count: u64,
}
impl Store {
    // On an I/O failure no subsequent tool or model call is allowed in this process.
    fn append(&mut self, record: Record) -> Result<(), String> {
        self.append_inner(record, true)
    }

    fn append_output(&mut self, attempt: u32, patch: output::Patch) -> Result<(), String> {
        self.append_inner(Record::Output { attempt, patch }, false)
    }

    fn append_inner(&mut self, record: Record, force_sync: bool) -> Result<(), String> {
        if let Some(f) = &self.fault {
            return Err(f.clone());
        }
        let line = Line {
            seq: self.h.seq + 1,
            at: now_millis(),
            record,
        };
        let mut bytes = serde_json::to_vec(&line).map_err(|e| e.to_string())?;
        bytes.push(b'\n');
        let written_len = bytes.len();
        let should_sync = force_sync
            || self.unsynced_output_bytes.saturating_add(written_len) >= OUTPUT_SYNC_BYTES
            || self.last_output_sync.is_none_or(|t| {
                t.elapsed() >= std::time::Duration::from_millis(OUTPUT_SYNC_INTERVAL_MS)
            });
        let result = self
            .file
            .write_all(&bytes)
            .and_then(|_| {
                if should_sync {
                    self.file.sync_data()?;
                }
                Ok(())
            })
            .map_err(|e| e.to_string())
            .and_then(|_| self.h.apply(line));
        if result.is_ok() {
            if should_sync {
                self.unsynced_output_bytes = 0;
                self.last_output_sync = Some(std::time::Instant::now());
                #[cfg(test)]
                {
                    self.sync_count += 1;
                }
            } else {
                self.unsynced_output_bytes = self.unsynced_output_bytes.saturating_add(written_len);
            }
        }
        if let Err(e) = &result {
            self.fault = Some(e.clone())
        }
        result
    }
}

#[derive(Clone)]
pub(crate) struct Journal(Arc<Mutex<Store>>);

pub(crate) fn log_path(session: &Path) -> PathBuf {
    session.with_extension("runs")
}
fn io(e: impl std::fmt::Display) -> ServerError {
    ServerError::Internal(format!("checkpoint: {e}"))
}
fn conflict(msg: &str) -> ServerError {
    ServerError::Conflict(msg.into())
}

impl Journal {
    pub fn open(path: &Path) -> Result<Self, ServerError> {
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(log_path(path))
            .map_err(io)?;
        file.try_lock()
            .map_err(|_| conflict("Session is already open in another writer"))?;
        let mut h = History::default();
        let mut offset = 0;
        let mut reader = BufReader::new(&file);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            if reader.read_until(b'\n', &mut buf).map_err(io)? == 0 {
                break;
            }
            if !buf.ends_with(b"\n") {
                // A commit requires the frame delimiter. Never skip a corrupt complete frame.
                file.set_len(offset).map_err(io)?;
                file.sync_data().map_err(io)?;
                break;
            }
            offset += buf.len() as u64;
            h.apply(serde_json::from_slice(&buf).map_err(io)?)
                .map_err(io)?;
        }
        file.seek(SeekFrom::End(0)).map_err(io)?;
        if h.seq > 0 && h.settings.is_none() {
            return Err(io("invalid journal header"));
        }
        if let Some(t) = h.turns.last_mut() {
            if t.status == Status::Running {
                t.status = if t.control.aborted {
                    Status::Aborted
                } else if t.control.pause.is_some()
                    && t.steps.last().is_none_or(|s| s.unresolved().is_empty())
                {
                    Status::Paused
                } else {
                    Status::Interrupted
                }
            }
        }
        Ok(Self(Arc::new(Mutex::new(Store {
            response: Default::default(),
            deferred: HashSet::new(),
            file,
            h,
            fault: None,
            last_output_sync: None,
            unsynced_output_bytes: 0,
            #[cfg(test)]
            sync_count: 0,
        }))))
    }
    #[cfg(test)]
    pub(crate) fn sync_count(&self) -> u64 {
        self.lock().sync_count
    }
    fn lock(&self) -> std::sync::MutexGuard<'_, Store> {
        self.0.lock().expect("checkpoint lock")
    }
    pub fn settings(&self) -> Option<Settings> {
        self.lock().h.settings.clone()
    }
    pub fn initialize(&self, mut config: Settings) -> Result<(), ServerError> {
        config.model.headers = None;
        if config.model.base_url.contains(['?', '#', '@']) {
            return Err(ServerError::BadRequest(
                "Use a credential-free model base URL".into(),
            ));
        }
        self.lock()
            .append(Record::Settings {
                version: config.version(),
                config: Box::new(config),
            })
            .map_err(io)
    }
    pub fn cursor(&self) -> Value {
        let s = self.lock();
        s.h.turns
            .last()
            .map_or(Value::Null, |t| t.cursor(s.h.turns.len() as u64))
    }
    pub fn last_context(&self) -> Value {
        let s = self.lock();
        let Some(turn) = s.h.turns.last() else {
            return Value::Null;
        };
        let Some(step) = turn.steps.last() else {
            return Value::Null;
        };
        json!({
            "turn": s.h.turns.len(), "step": turn.steps.len(), "attempt": step.attempt,
            "context": step.input.as_ref().map(|i| &i.report)
        })
    }

    /// Stable `(turn, step, attempt, timestamp)` scopes for every committed
    /// assistant answer so clients restore attempt-isolated UI state cleanly.
    pub fn answer_scopes(&self) -> Vec<Value> {
        let s = self.lock();
        let mut scopes = Vec::new();
        for (i, turn) in s.h.turns.iter().enumerate() {
            for (j, step) in turn.steps.iter().enumerate() {
                if let Some(answer) = &step.answer {
                    scopes.push(json!({
                        "turn": i + 1,
                        "step": j + 1,
                        "attempt": step.answer_attempt,
                        "timestamp": answer.timestamp,
                    }));
                }
            }
        }
        scopes
    }

    pub fn turns(&self) -> Value {
        let s = self.lock();
        let session = &s.h.settings.as_ref().expect("journal settings").session_id;
        let mut turns = Vec::new();
        for (i, t) in s.h.turns.iter().enumerate() {
            let mut summary = t.cursor(i as u64 + 1);
            summary["startedAt"] = json!(t.started_at);
            let mut steps = Vec::new();
            for (j, st) in t.steps.iter().enumerate() {
                let calls: Vec<_> = st
                    .answer
                    .iter()
                    .flat_map(|answer| &answer.content)
                    .filter_map(|block| {
                        let ContentBlock::ToolCall(call) = block else {
                            return None;
                        };
                        let id = &call.id;
                        let c = st.calls.get(id)?;
                        let skipped =
                            if c.result.is_some() && st.stop_reason() == Some(StopReason::Length) {
                                Some("output_limit")
                            } else {
                                c.skipped()
                            };
                        let state =
                            if t.status == Status::Running && c.started && c.result.is_none() {
                                "running"
                            } else if c.unknown() {
                                "needs_review"
                            } else if skipped.is_some() {
                                "skipped"
                            } else if c.result.is_some() {
                                "recorded"
                            } else if c.started {
                                "retryable"
                            } else {
                                "pending"
                            };
                        Some(json!({
                            "id": id, "name": c.name, "state": state,
                            "skipped": skipped,
                            "childModelCalls": c.child_model_calls, "childLimited": c.child_limited,
                            "effectKey": format!("{session}/{}/{}/{id}", i+1, j+1)
                        }))
                    })
                    .collect();
                steps.push(json!({
                    "step": j+1, "attempt": st.attempt, "startedAt": st.started_at,
                    "status": st.status(), "stopReason": st.stop_reason(), "calls": calls,
                    "inboxId": st.inbox_id, "loopGuard": st.report,
                    "context":st.input.as_ref().map(|i| &i.report)
                }));
            }
            summary["steps"] = Value::Array(steps);
            turns.push(summary);
        }
        Value::Array(turns)
    }

    pub fn snapshot(&self, turn: usize, step: usize) -> Result<Value, ServerError> {
        let s = self.lock();
        let mut msgs = Vec::new();
        for (i, t) in s.h.turns.iter().enumerate() {
            for (j, st) in t.steps.iter().enumerate() {
                msgs.truncate(st.keep);
                msgs.extend_from_slice(&st.tail);
                if (i + 1, j + 1) == (turn, step) {
                    let cfg = s.h.settings.as_ref().expect("journal settings");
                    return Ok(json!({
                        "turn": turn, "step": step, "attempt": st.attempt, "leaf": st.leaf,
                        "model": cfg.model, "thinkingLevel": st.input.as_ref().map_or(cfg.thinking, |i|i.thinking),
                        "messages": st.transcript(&msgs)?.messages,
                        "context": st.input.as_ref().map(|i| &i.report),
                        "answer": st.answer, "loopGuard": st.report, "calls": st.calls, "failedAttempts": st.failures,
                        "autoRetries": st.retries,
                        "truncatedAttempts": st.truncated_attempts,
                        "outputs": st.outputs(turn,step,t.status==Status::Running && step==t.steps.len()),
                        "parallelTools": st.parallel_tools, "inboxId": st.inbox_id,
                        "status": st.status(), "stopReason": st.stop_reason()
                    }));
                }
            }
        }
        Err(ServerError::NotFound("Unknown turn or step".into()))
    }

    pub fn ready(&self) -> Result<(), ServerError> {
        let s = self.lock();
        if let Some(e) = &s.fault {
            return Err(io(e));
        }
        if let Some(t) = s.h.turns.last() {
            if matches!(
                t.status,
                Status::Running
                    | Status::Paused
                    | Status::Interrupted
                    | Status::Failed
                    | Status::Incomplete
            ) || (t.status == Status::Aborted && s.h.inbox.has_pending())
                || t.steps.last().is_some_and(|st| !st.unresolved().is_empty())
            {
                return Err(conflict(
                    "Unfinished turn: inspect /turns, then POST /resume",
                ));
            }
        }
        Ok(())
    }
    pub fn begin(
        &self,
        prompt: String,
        budget: RunBudget,
        leaf: Option<String>,
        key: Option<String>,
        runtime: &crate::extensions::ExtensionRuntime,
        store: Option<&crate::MemoryStore>,
    ) -> Result<Start, ServerError> {
        self.ready()?;
        if budget.tool_timeout_ms == Some(0) {
            return Err(ServerError::BadRequest(
                "toolTimeoutMs must be positive".into(),
            ));
        }
        if let Some(k) = &key {
            let s = self.lock();
            if let Some(index) = s.h.turns.iter().position(|t| t.key.as_ref() == Some(k)) {
                return Err(conflict(&format!(
                    "Idempotency-Key already accepted as turn {}",
                    index + 1
                )));
            }
        }
        // The session operation lease serializes submissions. Don't call extensions under the log lock.
        let user_bytes = Some(prompt.len());
        let memory = store.and_then(|m| m.plan(&prompt));
        let prompt = runtime.prepare_prompt(prompt)?;
        self.lock()
            .append(Record::Begin {
                guard_version: loop_guard::VERSION,
                budget,
                memory,
                user_bytes,
                prompt: prompt.clone(),
                leaf,
                key,
            })
            .map_err(io)?;
        Ok(Start::Prompt(prompt))
    }
    pub fn resume(
        &self,
        req: ResumeRequest,
        tools: &[Arc<dyn AgentTool>],
    ) -> Result<Start, ServerError> {
        let mut s = self.lock();
        let t =
            s.h.turns
                .last()
                .ok_or_else(|| conflict("No turn to resume"))?;
        if !matches!(
            t.status,
            Status::Paused
                | Status::Failed
                | Status::Interrupted
                | Status::Aborted
                | Status::Incomplete
        ) || req.turn != s.h.turns.len() as u64
            || req.step != t.steps.len()
            || req.attempt != t.steps.last().map_or(t.attempts, |st| st.attempt)
        {
            return Err(conflict("Completed turn or stale recovery cursor"));
        }
        if (t.status == Status::Incomplete) != req.action.is_some() {
            return Err(conflict(
                "Only an incomplete turn requires action: continue or regenerate",
            ));
        }
        let budget = t.control.grant(req.extend_budget)?;
        let Some(st) = t.steps.last() else {
            if !req.resolutions.is_empty() {
                return Err(conflict("No tool to reconcile"));
            }
            let start = Start::RetryPrompt(t.leaf.clone(), t.prompt.clone());
            s.append(Record::Retry {
                budget,
                resolutions: vec![],
            })
            .map_err(io)?;
            return Ok(start);
        };
        // Verify the exact projection before committing a retry or its resolutions.
        let input = st.transcript(&s.h.messages)?;
        let thinking = st.input.as_ref().map_or_else(
            || s.h.settings.as_ref().expect("journal settings").thinking,
            |i| i.thinking,
        );
        let mut expected = pi_ai::get_current_tools(&input.messages);
        expected.sort_by(|a, b| a.name.cmp(&b.name));
        let current: Vec<_> = tools
            .iter()
            .map(|t| pi_ai::to_tool_declaration(&t.to_tool()))
            .collect();
        if current != expected {
            return Err(conflict("Tool declarations changed since checkpoint"));
        }
        if st
            .parallel_tools
            .as_ref()
            .is_some_and(|names| *names != parallel_tools(tools))
        {
            return Err(conflict("Tool execution modes changed since checkpoint"));
        }
        let mut needed: HashSet<_> = st.unresolved().into_iter().collect();
        for r in &req.resolutions {
            if !needed.remove(r.tool_call_id.as_str())
                || !matches!(r.outcome, Outcome::NotExecuted)
                    && r.result.as_ref().is_none_or(|v| v.trim().is_empty())
            {
                return Err(ServerError::BadRequest("Expected one decision per unknown call, with a verified result for completed/failed".into()));
            }
        }
        if !needed.is_empty() {
            return Err(conflict(
                "Unknown side effects: reconcile every needsReview call first",
            ));
        }
        for c in st
            .calls
            .values()
            .filter(|c| c.safe && c.started && c.result.is_none())
        {
            if !tools
                .iter()
                .any(|tool| tool.name() == c.name && tool.replay() == Some(ToolReplayPolicy::Safe))
            {
                return Err(conflict("Tool replay contract changed"));
            }
        }
        let decision = match req.action {
            Some(TruncationAction::Continue) => Record::Continue {
                budget,
                message: Box::new(AgentMessage::user_text(
                    "<system-reminder>Continue from the output limit without repeating the previous answer or completed actions. Reissue any skipped tool calls with complete arguments if still needed.</system-reminder>",
                )),
            },
            Some(TruncationAction::Regenerate) => Record::Regenerate {budget},
            None => Record::Retry { budget, resolutions: req.resolutions },
        };
        s.append(decision).map_err(io)?;
        let st = s.h.step().unwrap();
        let results = st
            .calls
            .iter()
            .filter_map(|(id, c)| c.result.clone().map(|r| (id.clone(), (r, c.terminate))))
            .collect();
        Ok(Start::Resume(
            st.leaf.clone(),
            s.h.messages.clone(),
            Box::new(StepRecovery {
                input,
                thinking,
                answer: st.answer.clone(),
                continuation: st.continuation.clone(),
                results,
            }),
        ))
    }
    pub fn saved_args(&self, id: &str) -> Option<Value> {
        self.lock().h.step()?.calls.get(id)?.args.clone()
    }
    pub fn intent(
        &self,
        id: &str,
        name: &str,
        args: Value,
        safe: bool,
    ) -> Result<Option<String>, String> {
        let mut s = self.lock();
        // Admission and charging share the lock with /pause and /interrupt. A call
        // is either pending or has a durable intent and must drain.
        if s.h.skip_batch() || s.h.inbox.interrupt().is_some() || s.tool_window()? == 0 {
            s.deferred.insert(id.to_owned());
            return Ok(None);
        }
        let call =
            s.h.step()
                .and_then(|st| st.calls.get(id))
                .ok_or("Missing tool intent")?;
        if call.name != name || call.result.is_some() || call.unknown() {
            return Err("Unresolved or duplicate tool effect".into());
        }
        let effect_key = format!(
            "{}/{}/{}/{}",
            s.h.settings.as_ref().ok_or("missing settings")?.session_id,
            s.h.turns.len(),
            s.h.turns.last().ok_or("missing turn")?.steps.len(),
            id
        );
        s.append(Record::Intent {
            id: id.into(),
            args,
            safe,
        })?;
        Ok(Some(effect_key))
    }
    pub fn nested(&self, parent: &str, entry: Value) -> Result<(), String> {
        let mut s = self.lock();
        let call =
            s.h.step()
                .and_then(|st| st.calls.get(parent))
                .ok_or("Missing parent tool")?;
        if call.uncertainty.is_some() {
            return Err("Reconcile previous nested effect first".into());
        }
        s.append(Record::Nested {
            parent: parent.into(),
            entry,
        })
    }
    pub fn uncertain(&self, id: &str, reason: String) -> Result<(), String> {
        self.lock().append(Record::Uncertain {
            id: id.into(),
            reason,
        })
    }
    pub fn observe(&self, event: &AgentEvent) -> Result<(), String> {
        if let AgentEvent::MessageStart { message } | AgentEvent::MessageUpdate { message, .. } =
            event
        {
            if let Some(answer) = message.as_assistant() {
                return self.record_output(answer);
            }
        }
        if let AgentEvent::ToolExecutionEnd {
            tool_call_id,
            tool_name,
            result,
            is_error,
            duration_ms,
        } = event
        {
            let msg = ToolResultMessage {
                tool_call_id: tool_call_id.clone(),
                tool_name: tool_name.clone(),
                content: result.content.clone(),
                details: Some(result.details.clone()),
                usage: result.usage.clone(),
                is_error: *is_error,
                timestamp: now_millis(),
                duration_ms: *duration_ms,
            };
            self.lock().append(Record::Result {
                result: Box::new(msg),
                terminate: result.terminate == Some(true),
            })?;
        }
        Ok(())
    }
    pub fn finish(
        &self,
        failed: bool,
        aborted: bool,
        memory: Option<&crate::MemoryStore>,
    ) -> Result<(), ServerError> {
        let mut s = self.lock();
        if let Some(fault) = &s.fault {
            return Err(io(fault));
        }
        let status = if aborted || s.h.aborted() {
            Status::Aborted
        } else if failed || s.h.step().is_some_and(|st| !st.unresolved().is_empty()) {
            Status::Failed
        } else if s
            .h
            .step()
            .is_some_and(|st| st.status() == "truncated" && st.continuation.is_none())
        {
            Status::Incomplete
        } else if s.h.turns.last().is_some_and(|t| t.control.pause.is_some()) {
            Status::Paused
        } else {
            match s.h.step().map(Step::status) {
                Some("truncated") => Status::Incomplete,
                // A submission may have won the lock just after the final queue poll.
                // Keep its turn resumable instead of committing success past it.
                Some("completed") if s.h.inbox.has_pending() => Status::Interrupted,
                Some("completed") => Status::Completed,
                _ => Status::Failed,
            }
        };
        // Terminal answer and tool receipts have been synced. Commit the derived
        // effect before End. A crash in this gap reuses the same store receipt.
        let mut memory_outcome = None;
        if status == Status::Completed {
            if let Some(plan) = s.h.turns.last().and_then(|t| t.memory.as_ref()) {
                let settings = s.h.settings.as_ref().expect("journal settings");
                let store = memory.ok_or_else(|| conflict("Missing learned memory store"))?;
                match store.commit(&settings.session_id, s.h.turns.len() as u64, plan) {
                    Ok(outcome) => memory_outcome = Some(outcome),
                    Err(err) => {
                        s.append(Record::End {
                            status: Status::Failed,
                            memory_outcome: Some("failed".into()),
                        })
                        .map_err(io)?;
                        return Err(err);
                    }
                }
            }
        }
        s.append(Record::End {
            status,
            memory_outcome,
        })
        .map_err(io)
    }
    pub fn emit(&self, tx: &crate::extensions::ExtensionRuntime, kind: &'static str) {
        let mut cursor = self.cursor();
        cursor["type"] = json!(kind);
        tx.send(ServerEvent::Lifecycle(kind, cursor));
    }
}

pub(crate) struct Recorder {
    pub journal: Journal,
    pub manager: Arc<Mutex<SessionManager>>,
    pub compaction: pi_session::CompactionSettings,
    pub tx: crate::extensions::ExtensionRuntime,
}
impl StepRecorder for Recorder {
    fn pre_step(&self, retry: bool) -> Result<bool, PiAgentError> {
        self.check_step(retry)
    }
    fn dispatch_model(&self) -> Result<bool, PiAgentError> {
        self.charge_model()
    }
    fn retry_model<'a>(
        &'a self,
        answer: &'a AssistantMessage,
        signal: Option<pi_ai::AbortSignal>,
    ) -> pi_agent::BoxFuture<'a, Result<Option<pi_ai::TranscriptContext>, PiAgentError>> {
        Box::pin(self.retry_input(answer, signal))
    }
    fn tool_window(&self) -> usize {
        self.journal.lock().tool_window().unwrap_or(0)
    }
    fn skip_tool(&self) -> Option<pi_agent::AgentToolResult> {
        let s = self.journal.lock();
        if s.h.skip_batch() {
            return Some(
                pi_agent::AgentToolResult::text("Skipped because the user stopped this batch.")
                    .with_is_error(true)
                    .with_details(json!({"skipped":"abort"})),
            );
        }
        let id = s.h.inbox.interrupt()?;
        Some(pi_agent::AgentToolResult::text(
            "Skipped before execution because the user interrupted this batch. Follow the new instruction."
        ).with_is_error(true).with_details(json!({"skipped":"interrupt","inboxId":id})))
    }
    fn tool_deferred(&self, id: &str) -> bool {
        self.journal.lock().deferred.remove(id)
    }
    fn claim_inbox(&self, kind: pi_agent::InboxKind) -> Option<AgentMessage> {
        let mut s = self.journal.lock();
        if s.fault.is_some() || s.h.aborted() || s.h.turns.last()?.status != Status::Running {
            return None;
        }
        s.h.inbox.claim(kind)
    }

    fn must_pause(&self) -> bool {
        let store = self.journal.lock();
        store.fault.is_some()
            || store
                .h
                .turns
                .last()
                .is_some_and(|t| t.control.pause.is_some())
            || store
                .h
                .step()
                .is_some_and(|step| !step.unresolved().is_empty())
    }

    fn request(
        &self,
        ctx: &AgentContext,
        input: &mut pi_ai::TranscriptContext,
        thinking: ThinkingLevel,
    ) -> Result<(), PiAgentError> {
        let manager = self.manager.lock().expect("session lock");
        let leaf = manager
            .get_leaf_id()
            .ok_or_else(|| PiAgentError::InvalidState("Missing session anchor".into()))?
            .to_string();
        let mut compaction_id = None;
        if ctx.messages.iter().any(|m| m.role() == "compactionSummary") {
            let mut entry = manager.get_entry(&leaf);
            while let Some(current) = entry {
                if matches!(current, pi_session::SessionEntry::Compaction { .. }) {
                    compaction_id = Some(current.id().to_owned());
                    break;
                }
                entry = current.parent_id().and_then(|id| manager.get_entry(id));
            }
        }
        manager
            .checkpoint()
            .map_err(|e| PiAgentError::Stream(e.to_string()))?;
        drop(manager);
        let s = self.journal.lock();
        if !s
            .h
            .turns
            .last()
            .is_some_and(|t| t.status == Status::Running)
        {
            return Err(PiAgentError::InvalidState("No active server turn".into()));
        }
        if s.h.step().is_some_and(|st| !st.unresolved().is_empty()) {
            return Err(PiAgentError::InvalidState(
                "Uncertain tool effect. Reconcile before continuing.".into(),
            ));
        }
        let turn = s.h.turns.len();
        let current = s.h.turns.last().unwrap();
        let guard_note =
            s.h.step()
                .and_then(|st| st.report.as_ref())
                .filter(|_| !s.h.inbox.has_claim())
                .map(loop_guard::Report::note);
        let user_prompt = current.prompt[..current.user_bytes].to_owned();
        let latest_instruction = s.h.inbox.context(current.last_inbox).map(str::to_owned);
        let step = current.steps.len() + 1;
        let model = &s.h.settings.as_ref().expect("journal settings").model;
        let budget = ContextBudget::new(model, self.compaction, &ctx.messages);
        drop(s);
        // A user can start a fresh turn after aborting. Never send an
        // abandoned partial answer or its unfinished tool arguments forward.
        input.messages.retain(|m| {
            !matches!(m, pi_ai::Message::Assistant(answer)
            if matches!(answer.stop_reason, StopReason::Aborted | StopReason::Error))
        });
        // The session lease covers this whole operation. No extension runs with
        // the session manager or journal locked.
        let mut notes = self.tx.notes(&StepContext {
            user_prompt: &user_prompt,
            latest_instruction: latest_instruction.as_deref(),
            turn,
            step,
            messages: &input.messages,
            budget: &budget,
            compaction_id: compaction_id.as_deref(),
        });
        if let Some(note) = guard_note {
            notes.insert(0, ("loop_guard".into(), note));
        }
        let frozen =
            FrozenInput::prepare(&ctx.messages, input, thinking, budget, compaction_id, notes)
                .map_err(PiAgentError::Stream)?;
        let parallel_tools = Some(parallel_tools(&ctx.tools));
        let mut s = self.journal.lock();
        // An abort can arrive while extensions are preparing context.
        // dispatch_model will also refuse admission without a charge.
        if s.h.aborted() {
            return Ok(());
        }
        let keep =
            s.h.messages
                .iter()
                .zip(&ctx.messages)
                .take_while(|(a, b)| a == b)
                .count();
        let inbox_id = s.h.inbox.verify(input)?;
        let revised_memory =
            s.h.turns
                .last()
                .and_then(|t| t.memory.as_ref())
                .and_then(|plan| s.h.inbox.revise(plan));
        s.append(Record::Prepared {
            inbox_id,
            revised_memory,
            input: Box::new(frozen),
            parallel_tools,
            leaf,
            keep,
            tail: ctx.messages[keep..].to_vec(),
        })
        .map_err(PiAgentError::Stream)?;
        drop(s);
        self.journal.emit(&self.tx, "step_start");
        Ok(())
    }
    fn answer(&self, answer: &AssistantMessage) -> Result<(), PiAgentError> {
        let mut ids = HashSet::new();
        for block in &answer.content {
            if let ContentBlock::ToolCall(tc) = block {
                if !ids.insert(&tc.id) || tc.id.is_empty() {
                    return Err(PiAgentError::InvalidState(
                        "Duplicate or empty tool call id".into(),
                    ));
                }
            }
        }
        self.journal
            .lock()
            .append(Record::Answer {
                message: Box::new(answer.clone()),
            })
            .map_err(PiAgentError::Stream)
    }
}
