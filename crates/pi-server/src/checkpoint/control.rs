//! Per-turn admission. Counters are projections of durable boundaries, never
//! counters of SSE events, restored receipts or calls to /resume.
use super::*;

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RunBudget {
    pub max_steps: Option<u64>,
    pub max_model_calls: Option<u64>,
    pub max_tool_calls: Option<u64>,
    /// Per outer delegation. Child and parent model calls have separate counters.
    pub max_child_model_calls: Option<u64>,
    /// Cooperative execution limit after approval. Does not cancel sibling calls.
    pub tool_timeout_ms: Option<u64>,
    /// Absolute Unix time in milliseconds. Waiting and downtime do not reset it.
    pub deadline_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunUsage {
    pub steps: u64,
    pub model_calls: u64,
    pub tool_calls: u64,
}

/// A read-only admission check, called before preparing or resending a model input.
/// Replaying a saved answer does not invoke it.
#[derive(Debug, Clone, Copy)]
pub struct PreStep {
    pub turn: usize,
    pub step: usize,
    pub attempt: u32,
    pub retry: bool,
    pub budget: RunBudget,
    pub usage: RunUsage,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "reason", content = "detail", rename_all = "snake_case")]
pub(super) enum Pause {
    User,
    MaxSteps,
    MaxModelCalls,
    MaxToolCalls,
    Deadline,
    PreStep(String),
    LoopGuard(loop_guard::Report),
    RequestError(String),
}

impl Pause {
    pub(super) fn end_reason(&self) -> &'static str {
        match self {
            Self::User => "user_pause",
            Self::PreStep(_) => "pre_step",
            Self::LoopGuard(_) => "loop_guard",
            Self::RequestError(_) => "request_error",
            _ => "budget_exhausted",
        }
    }
}

#[derive(Default)]
pub(super) struct Control {
    pub budget: RunBudget,
    pub usage: RunUsage,
    pub child_model_calls: u64,
    pub pause: Option<Pause>,
    pub aborted: bool,
    // Wakes approval and retry waiters only. Never passed to a running tool or provider.
    pub(super) wake: pi_ai::AbortController,
}

impl Control {
    pub fn pause(&mut self, reason: Pause) {
        self.pause = Some(reason);
        self.wake.abort();
    }
    pub fn resume(&mut self, budget: Option<RunBudget>) {
        if let Some(budget) = budget {
            self.budget = budget;
        }
        self.pause = None;
        self.aborted = false;
        self.wake = pi_ai::AbortController::new();
    }

    /// Grants are absolute ceilings, applied atomically with the recovery cursor.
    pub fn grant(&self, grant: Option<RunBudget>) -> Result<Option<RunBudget>, ServerError> {
        let mut limits = self.budget;
        if let Some(next) = grant {
            for (current, proposed) in [
                (&mut limits.max_steps, next.max_steps),
                (&mut limits.max_model_calls, next.max_model_calls),
                (&mut limits.max_tool_calls, next.max_tool_calls),
                (
                    &mut limits.max_child_model_calls,
                    next.max_child_model_calls,
                ),
                (&mut limits.tool_timeout_ms, next.tool_timeout_ms),
                (&mut limits.deadline_ms, next.deadline_ms),
            ] {
                if let Some(n) = proposed {
                    if current.is_none_or(|old| n <= old) {
                        return Err(conflict(
                            "extendBudget must raise an existing finite ceiling",
                        ));
                    }
                    *current = Some(n);
                }
            }
        }
        let blocked = match self.pause {
            Some(Pause::MaxSteps) => limits.max_steps.is_some_and(|n| n <= self.usage.steps),
            Some(Pause::MaxModelCalls) => limits
                .max_model_calls
                .is_some_and(|n| n <= self.usage.model_calls),
            Some(Pause::MaxToolCalls) => limits
                .max_tool_calls
                .is_some_and(|n| n <= self.usage.tool_calls),
            Some(Pause::Deadline) => limits.deadline_ms.is_some_and(|n| n <= now_millis()),
            _ => false,
        };
        if blocked {
            return Err(conflict(
                "Budget exhausted. Raise the exhausted ceiling with extendBudget",
            ));
        }
        Ok(grant.map(|_| limits))
    }

    fn expired(&self) -> bool {
        self.budget.deadline_ms.is_some_and(|ms| now_millis() >= ms)
    }
    fn tool_slots(&self) -> usize {
        self.budget.max_tool_calls.map_or(usize::MAX, |n| {
            n.saturating_sub(self.usage.tool_calls)
                .try_into()
                .unwrap_or(usize::MAX)
        })
    }
}

impl Store {
    pub(super) fn pause(&mut self, reason: Pause) -> Result<(), String> {
        let t = self.h.turns.last().ok_or("Missing turn")?;
        if t.status != Status::Running {
            return Err("No running turn".into());
        }
        if !t.control.aborted && t.control.pause.is_none() {
            self.append(Record::Pause { reason })?;
        }
        Ok(())
    }

    pub(super) fn model_allowed(&mut self, new_step: bool) -> Result<bool, String> {
        let control = &self.h.turns.last().ok_or("No running turn")?.control;
        if control.aborted || control.pause.is_some() {
            return Ok(false);
        }
        if new_step && !self.h.inbox.has_claim() {
            if let Some(report) = self.h.step().and_then(Step::guard_pause) {
                self.pause(Pause::LoopGuard(report))?;
                return Ok(false);
            }
        }
        let reason = if control.expired() {
            Pause::Deadline
        } else if new_step
            && control
                .budget
                .max_steps
                .is_some_and(|n| control.usage.steps >= n)
        {
            Pause::MaxSteps
        } else if control
            .budget
            .max_model_calls
            .is_some_and(|n| control.usage.model_calls >= n)
        {
            Pause::MaxModelCalls
        } else {
            return Ok(true);
        };
        self.pause(reason)?;
        Ok(false)
    }

    pub fn tool_window(&mut self) -> Result<usize, String> {
        let t = self.h.turns.last().ok_or("Missing turn")?;
        let control = &t.control;
        if t.status != Status::Running || control.pause.is_some() {
            return Ok(0);
        }
        // No permits needed to emit skip receipts. intent() rechecks the
        // pending interruption under the same lock that admits effects.
        if self.h.skip_batch() || self.h.inbox.interrupt().is_some() {
            return Ok(usize::MAX);
        }
        let slots = control.tool_slots();
        if control.expired() {
            self.pause(Pause::Deadline)?;
        } else if slots == 0 {
            self.pause(Pause::MaxToolCalls)?;
        } else {
            return Ok(slots);
        }
        Ok(0)
    }
}

impl Journal {
    // Commit before signalling. Hold the lock so a delayed cancel cannot
    // reach a successor between cursor validation and signal delivery.
    pub fn abort(&self, turn: Option<u64>, cancel: impl FnOnce()) -> Result<(), ServerError> {
        let mut s = self.lock();
        if turn.is_some_and(|n| n != s.h.turns.len() as u64) {
            return Err(conflict("Stale abort target"));
        }
        match s.h.turns.last() {
            Some(t) if t.control.aborted => return Ok(()),
            Some(t) if t.status == Status::Running => {}
            _ if turn.is_none() => return Ok(()),
            _ => return Err(conflict("No matching running turn")),
        }
        s.append(Record::Abort).map_err(io)?;
        cancel();
        Ok(())
    }

    pub fn pause(&self, turn: u64) -> Result<(Value, bool), ServerError> {
        let mut s = self.lock();
        let t = s.h.turns.last().ok_or_else(|| conflict("No turn"))?;
        if turn != s.h.turns.len() as u64 || !matches!(t.status, Status::Running | Status::Paused) {
            return Err(conflict("No matching running turn"));
        }
        let accepted =
            t.status == Status::Running && !t.control.aborted && t.control.pause.is_none();
        if accepted {
            s.pause(Pause::User).map_err(io)?;
        }
        Ok((s.h.turns.last().unwrap().cursor(turn), accepted))
    }

    pub async fn wait_for_pause(&self) {
        let (signal, deadline) = {
            let s = self.lock();
            let t = s.h.turns.last().expect("active tool turn");
            (t.control.wake.signal(), t.control.budget.deadline_ms)
        };
        if let Some(end) = deadline {
            loop {
                let remaining = end.saturating_sub(now_millis());
                if remaining == 0 {
                    let _ = self.lock().pause(Pause::Deadline);
                    return;
                }
                tokio::select! {
                    _ = signal.cancelled() => return,
                    _ = tokio::time::sleep(std::time::Duration::from_millis(remaining.min(60_000))) => {}
                }
            }
        }
        signal.cancelled().await;
    }

    pub fn defer(&self, id: &str) {
        self.lock().deferred.insert(id.to_string());
    }
}

impl Recorder {
    pub(super) fn check_step(&self, retry: bool) -> Result<bool, PiAgentError> {
        let position = {
            let mut s = self.journal.lock();
            if !s.model_allowed(!retry).map_err(PiAgentError::Stream)? {
                return Ok(false);
            }
            let turn = s.h.turns.last().unwrap();
            PreStep {
                turn: s.h.turns.len(),
                step: turn.steps.len() + usize::from(!retry),
                attempt: if turn.steps.is_empty() {
                    turn.attempts
                } else if retry {
                    turn.steps.last().map_or(1, |st| st.attempt)
                } else {
                    1
                },
                retry,
                budget: turn.control.budget,
                usage: turn.control.usage,
            }
        };
        // Host hooks never run under the journal lock.
        if let Some(detail) = self.tx.pre_step(&position) {
            self.journal
                .lock()
                .pause(Pause::PreStep(detail))
                .map_err(PiAgentError::Stream)?;
            return Ok(false);
        }
        Ok(true)
    }

    pub(super) fn charge_model(&self) -> Result<bool, PiAgentError> {
        let mut s = self.journal.lock();
        if !s.model_allowed(false).map_err(PiAgentError::Stream)? {
            return Ok(false);
        }
        let attempt =
            s.h.step()
                .ok_or_else(|| PiAgentError::InvalidState("No prepared step".into()))?
                .attempt;
        s.append(Record::ModelDispatch { attempt })
            .map_err(PiAgentError::Stream)?;
        drop(s);
        self.journal.emit(&self.tx, "budget_update");
        Ok(true)
    }
}
