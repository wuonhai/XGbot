//! Admission and metering for work owned by an already-admitted effect.
//! The parent receipt remains the recovery boundary for the entire delegation.
use super::*;

impl Journal {
    pub fn tool_timeout(&self, declared: Option<u64>, delegated: bool) -> Option<u64> {
        let s = self.lock();
        let budget = s.h.turns.last()?.control.budget;
        let remaining = budget
            .deadline_ms
            .filter(|_| delegated)
            .map(|deadline| deadline.saturating_sub(now_millis()));
        [declared, budget.tool_timeout_ms, remaining]
            .into_iter()
            .flatten()
            .min()
    }

    /// The last permitted request is for returning a handoff. Child tools
    /// proposed at that point are refused before any approval or execution.
    pub fn child_admission(
        &self,
        parent: &str,
        dispatch_key: Option<&str>,
    ) -> Result<bool, String> {
        let mut s = self.lock();
        let t = s.h.turns.last().ok_or("Missing parent turn")?;
        if t.control.aborted || t.status != Status::Running {
            return Err("Parent stopped".into());
        }
        let budget = t.control.budget;
        if budget.deadline_ms.is_some_and(|ms| now_millis() >= ms) {
            s.pause(Pause::Deadline)?;
            return Err("Parent deadline reached".into());
        }
        let call =
            s.h.step()
                .and_then(|st| st.calls.get(parent))
                .ok_or("Missing parent effect")?;
        if !call.started || call.result.is_some() || call.uncertainty.is_some() {
            return Err("Parent effect no longer admits work".into());
        }
        // A tool_hub invocation has no language-model request allowance.
        if call.name != "subagent" && dispatch_key.is_none() {
            return Ok(false);
        }
        let used = call.child_model_calls;
        if budget
            .max_child_model_calls
            .is_some_and(|limit| used >= limit)
        {
            if !call.child_limited {
                s.append(Record::ChildLimit {
                    parent: parent.into(),
                })?;
            }
            return Err("Child model request limit reached".into());
        }
        if let Some(key) = dispatch_key {
            s.append(Record::ChildDispatch {
                parent: parent.into(),
                effect_key: key.into(),
            })?;
        }
        Ok(budget.max_child_model_calls == Some(used + 1))
    }

    // The same model call ID may be reused in a later child request.
    // Assign the identity and persist the intent together after approval.
    pub fn nested_intent(
        &self,
        parent: &str,
        outer: &str,
        name: &str,
        id: &str,
        args: &Value,
        safe: bool,
    ) -> Result<String, String> {
        let mut s = self.lock();
        let t = s.h.turns.last().ok_or("No parent turn")?;
        if t.control.aborted || t.status != Status::Running {
            return Err("Parent stopped before nested dispatch".into());
        }
        if t.control
            .budget
            .deadline_ms
            .is_some_and(|ms| now_millis() >= ms)
        {
            s.pause(Pause::Deadline)?;
            return Err("Deadline reached before nested dispatch".into());
        }
        let call =
            s.h.step()
                .and_then(|st| st.calls.get(parent))
                .ok_or("Missing parent effect")?;
        if call.uncertainty.is_some()
            || call.child_limited
            || !call.started
            || call.result.is_some()
        {
            return Err("Parent effect no longer admits work".into());
        }
        let key = if call.child_model_calls == 0 {
            format!("{outer}/{name}/{id}")
        } else {
            format!("{outer}/child/{}/{name}/{id}", call.child_model_calls)
        };
        s.append(Record::Nested {
            parent: parent.into(),
            entry: json!({"event":"intent","key":key,"args":args,"safe":safe}),
        })?;
        Ok(key)
    }

    pub fn child_limited(&self, parent: &str) -> bool {
        self.lock()
            .h
            .step()
            .and_then(|st| st.calls.get(parent))
            .is_some_and(|c| c.child_limited)
    }

    /// Non-charging pre-check used before sleeping for a transient child retry.
    /// Returns `Some(deadline_ms)` only if the parent turn and child budget still
    /// allow another dispatch; returns `None` if already stopped, expired, or capped.
    pub fn child_retry_deadline(&self, parent: &str) -> Option<Option<u64>> {
        let s = self.lock();
        let t = s.h.turns.last()?;
        if t.control.aborted || t.status != Status::Running {
            return None;
        }
        let budget = t.control.budget;
        if budget.deadline_ms.is_some_and(|ms| now_millis() >= ms) {
            return None;
        }
        let call = s.h.step()?.calls.get(parent)?;
        if !call.started || call.result.is_some() || call.uncertainty.is_some() {
            return None;
        }
        if budget
            .max_child_model_calls
            .is_some_and(|limit| call.child_model_calls >= limit)
        {
            return None;
        }
        Some(budget.deadline_ms)
    }
}
