//! Durable delivery is defined by the request that first contains the message.
//! A claim belongs to the current in-process loop and never survives a reopen.
use super::*;
use pi_agent::InboxKind;
use pi_ai::{Message, UserMessage};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Item {
    id: u64,
    kind: InboxKind,
    message: String,
    at: u64,
    #[serde(skip)]
    key: Option<String>,
    #[serde(skip)]
    interrupt_turn: Option<u64>,
    consumed: Option<Delivery>,
}

#[derive(Serialize)]
struct Delivery {
    turn: usize,
    step: usize,
}

impl Item {
    fn input(&self) -> Message {
        Message::User(UserMessage::text(self.message.clone(), self.at))
    }

    fn receipt(&self) -> Value {
        json!({"ok":true, "id":self.id, "kind":self.kind, "consumed":self.consumed})
    }
}

#[derive(Default)]
pub(super) struct Inbox {
    items: BTreeMap<u64, Item>,
    pending: Vec<u64>,
    claimed: Option<u64>,
    interrupt_wake: pi_ai::AbortController,
}

impl Inbox {
    pub(super) fn push(
        &mut self,
        id: u64,
        at: u64,
        kind: InboxKind,
        message: String,
        key: Option<String>,
        turn: u64,
    ) {
        self.items.insert(
            id,
            Item {
                id,
                at,
                kind,
                message,
                key,
                interrupt_turn: (kind == InboxKind::Interrupt).then_some(turn),
                consumed: None,
            },
        );
        self.pending.push(id);
        if kind == InboxKind::Interrupt {
            self.interrupt_wake.abort();
        }
    }

    pub(super) fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    pub(super) fn interrupt(&self) -> Option<u64> {
        if !self.interrupt_wake.is_aborted() {
            return None;
        }
        self.pending
            .iter()
            .copied()
            .find(|id| self.items[id].kind == InboxKind::Interrupt)
    }

    pub(super) fn has_claim(&self) -> bool {
        self.claimed.is_some()
    }

    pub(super) fn claim(&mut self, kind: InboxKind) -> Option<AgentMessage> {
        if self.claimed.is_some() {
            return None;
        }
        let priority = if kind == InboxKind::Steer {
            self.interrupt()
        } else {
            None
        };
        let id = priority.or_else(|| {
            self.pending
                .iter()
                .copied()
                .find(|id| self.items[id].kind == kind)
        })?;
        self.claimed = Some(id);
        Some(self.items[&id].input().into())
    }

    pub(super) fn context(&self, previous: Option<u64>) -> Option<&str> {
        let id = self.claimed.or(previous)?;
        Some(&self.items.get(&id)?.message)
    }

    pub(super) fn revise(&self, plan: &crate::memory::Plan) -> Option<crate::memory::Plan> {
        let item = self.items.get(&self.claimed?)?;
        if item.kind == InboxKind::FollowUp {
            return None;
        }
        plan.revised(&item.message)
    }

    pub(super) fn verify(
        &self,
        transcript: &pi_ai::TranscriptContext,
    ) -> Result<Option<u64>, PiAgentError> {
        if let Some(id) = self.claimed {
            let message = self.items[&id].input();
            if !transcript.messages.contains(&message) {
                return Err(PiAgentError::InvalidState(
                    "Inbox message missing from prepared request".into(),
                ));
            }
        }
        Ok(self.claimed)
    }

    pub(super) fn consume(&mut self, id: u64, turn: usize, step: usize) -> Result<(), String> {
        let ix = self
            .pending
            .iter()
            .position(|&item| item == id)
            .ok_or("Unknown or already delivered inbox message")?;
        self.pending.remove(ix);
        self.items
            .get_mut(&id)
            .ok_or("Missing inbox entry")?
            .consumed = Some(Delivery { turn, step });
        if self.interrupt_wake.is_aborted() && self.interrupt().is_none() {
            self.interrupt_wake = pi_ai::AbortController::new();
        }
        self.release();
        Ok(())
    }

    pub(super) fn release(&mut self) {
        self.claimed = None;
    }
}

impl Journal {
    // Independent of the run's abort signal. Only pre-dispatch waiters listen.
    pub async fn wait_for_interrupt(&self) {
        let signal = self.lock().h.inbox.interrupt_wake.signal();
        signal.cancelled().await;
    }

    pub fn inbox(&self) -> Value {
        json!(self.lock().h.inbox.items.values().collect::<Vec<_>>())
    }

    pub fn pending_inbox(&self, messages: &mut Vec<AgentMessage>) -> Value {
        let s = self.lock();
        let inbox = &s.h.inbox;
        let pending: Vec<_> = inbox.pending.iter().map(|id| &inbox.items[id]).collect();
        // MessageEnd can reach the tree before Prepared. Show the abandoned
        // suffix only as pending. At most one queue head can be claimed.
        if s.h.turns.last().is_some_and(|t| {
            matches!(
                t.status,
                Status::Interrupted | Status::Paused | Status::Aborted
            )
        }) {
            for kind in [InboxKind::Interrupt, InboxKind::Steer, InboxKind::FollowUp] {
                let Some(item) = pending.iter().find(|i| i.kind == kind) else {
                    continue;
                };
                let candidate = AgentMessage::from(item.input());
                let frozen = s.h.messages.iter().filter(|m| **m == candidate).count();
                if let Some((index, _)) = messages
                    .iter()
                    .enumerate()
                    .filter(|(_, m)| **m == candidate)
                    .nth(frozen)
                {
                    messages.truncate(index);
                }
            }
        }
        json!(pending)
    }

    pub fn enqueue(
        &self,
        kind: InboxKind,
        message: String,
        key: Option<String>,
        turn: Option<u64>,
    ) -> Result<Value, ServerError> {
        if message.trim().is_empty() {
            return Err(ServerError::BadRequest("Empty inbox message".into()));
        }
        if kind == InboxKind::Interrupt && turn.is_none() {
            return Err(ServerError::BadRequest("Interrupt requires a turn".into()));
        }
        let mut s = self.lock();
        // Check the receipt first: the original HTTP acknowledgement may have
        // been lost, even if the request was already consumed and completed.
        if let Some(k) = &key {
            if let Some(item) = s.h.inbox.items.values().find(|i| i.key.as_ref() == Some(k)) {
                if item.kind != kind
                    || item.message != message
                    || (kind == InboxKind::Interrupt && item.interrupt_turn != turn)
                {
                    return Err(conflict(
                        "Idempotency-Key already used for a different inbox message",
                    ));
                }
                return Ok(item.receipt());
            }
        }
        if let Some(turn) = turn {
            if s.h.aborted()
                || turn != s.h.turns.len() as u64
                || s.h.turns.last().is_none_or(|t| {
                    t.status != Status::Running
                        && !(kind == InboxKind::Steer
                            && t.status == Status::Paused
                            && matches!(t.control.pause, Some(Pause::LoopGuard(_))))
                })
            {
                return Err(conflict("Turn is no longer running"));
            }
        }
        s.append(Record::Enqueued { kind, message, key })
            .map_err(io)?;
        Ok(s.h.inbox.items[&s.h.seq].receipt())
    }
}
