//! Exhaustive BFS Formal Model Checker ported directly from Blood's `pkg/verify`.
//!
//! Proves 100% of reachable states for:
//! 1. `TurnHitlModel`: HITL Approval / Pause / Abort / RunBudget / LoopGuard invariants
//! 2. `TombstoneModel`: 14-day anti-resurrection memory consolidation invariant

use std::collections::{HashSet, VecDeque};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProofReport {
    pub model_name: &'static str,
    pub proved: bool,
    pub states_explored: usize,
    pub transitions_checked: usize,
    pub violation: Option<String>,
}

// ============================================================================
// Model 1: TurnHitlModel (HITL Approval / Pause / Abort / Budget / LoopGuard)
// ============================================================================
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum TurnPhase {
    Idle,
    Running,
    AwaitingApproval,
    Paused,
    Completed,
    Aborted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct TurnState {
    phase: TurnPhase,
    approved: bool,
    side_effect_ran: bool,
    steps: u8,
    loop_streak: u8,
}

const MAX_BUDGET_STEPS: u8 = 4;
const MAX_LOOP_STREAK: u8 = 3;

fn turn_invariant(s: TurnState) -> Result<(), &'static str> {
    if s.side_effect_ran && !s.approved {
        return Err("side effect executed without approval");
    }
    if s.steps > MAX_BUDGET_STEPS {
        return Err("run budget exceeded");
    }
    if s.loop_streak > MAX_LOOP_STREAK {
        return Err("loop guard streak exceeded");
    }
    if s.phase == TurnPhase::Aborted && s.side_effect_ran && !s.approved {
        return Err("aborted state violated approval invariant");
    }
    Ok(())
}

fn turn_next_states(s: TurnState) -> Vec<TurnState> {
    let mut next = Vec::with_capacity(6);
    match s.phase {
        TurnPhase::Idle => {
            next.push(TurnState {
                phase: TurnPhase::Running,
                ..s
            });
        }
        TurnPhase::Running => {
            // Request guarded side-effect -> MUST enter AwaitingApproval first
            if !s.approved {
                next.push(TurnState {
                    phase: TurnPhase::AwaitingApproval,
                    ..s
                });
            }
            // Execute side effect ONLY if already approved and within budget
            if s.approved && s.steps < MAX_BUDGET_STEPS {
                next.push(TurnState {
                    side_effect_ran: true,
                    steps: s.steps + 1,
                    loop_streak: 0,
                    ..s
                });
            }
            // Read-only tool step with loop guard check
            if s.steps < MAX_BUDGET_STEPS && s.loop_streak < MAX_LOOP_STREAK {
                next.push(TurnState {
                    steps: s.steps + 1,
                    loop_streak: s.loop_streak + 1,
                    ..s
                });
            }
            // Pause / Abort / Complete
            next.push(TurnState {
                phase: TurnPhase::Paused,
                ..s
            });
            next.push(TurnState {
                phase: TurnPhase::Aborted,
                ..s
            });
            next.push(TurnState {
                phase: TurnPhase::Completed,
                ..s
            });
        }
        TurnPhase::AwaitingApproval => {
            // Approve
            next.push(TurnState {
                phase: TurnPhase::Running,
                approved: true,
                ..s
            });
            // Deny -> resume without approval
            next.push(TurnState {
                phase: TurnPhase::Running,
                approved: false,
                ..s
            });
            // Abort while waiting
            next.push(TurnState {
                phase: TurnPhase::Aborted,
                ..s
            });
        }
        TurnPhase::Paused => {
            next.push(TurnState {
                phase: TurnPhase::Running,
                ..s
            });
            next.push(TurnState {
                phase: TurnPhase::Aborted,
                ..s
            });
        }
        TurnPhase::Completed | TurnPhase::Aborted => {}
    }
    next
}

pub fn verify_turn_hitl_model() -> ProofReport {
    let init = TurnState {
        phase: TurnPhase::Idle,
        approved: false,
        side_effect_ran: false,
        steps: 0,
        loop_streak: 0,
    };
    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();
    visited.insert(init);
    queue.push_back(init);
    let mut transitions = 0usize;

    while let Some(cur) = queue.pop_front() {
        if let Err(reason) = turn_invariant(cur) {
            return ProofReport {
                model_name: "TurnHitlModel",
                proved: false,
                states_explored: visited.len(),
                transitions_checked: transitions,
                violation: Some(reason.to_string()),
            };
        }
        for nxt in turn_next_states(cur) {
            transitions += 1;
            if visited.insert(nxt) {
                queue.push_back(nxt);
            }
        }
    }

    ProofReport {
        model_name: "TurnHitlModel",
        proved: true,
        states_explored: visited.len(),
        transitions_checked: transitions,
        violation: None,
    }
}

// ============================================================================
// Model 2: TombstoneModel (14-Day Anti-Resurrection Long-Term Memory)
// ============================================================================
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct TombstoneState {
    inbox_pending: bool,
    topic_exists: bool,
    tombstoned: bool,
    age_days: u8,
}

const TOMBSTONE_TTL_DAYS: u8 = 14;
const MAX_SIM_DAYS: u8 = 18;

fn tombstone_invariant(s: TombstoneState) -> Result<(), &'static str> {
    if s.tombstoned && s.age_days < TOMBSTONE_TTL_DAYS && s.topic_exists {
        return Err("forgotten memory resurrected inside 14-day tombstone window");
    }
    Ok(())
}

fn tombstone_next_states(s: TombstoneState) -> Vec<TombstoneState> {
    let mut next = Vec::with_capacity(4);
    // 1. Add inbox observation
    next.push(TombstoneState {
        inbox_pending: true,
        ..s
    });
    // 2. Forget topic -> removes topic & writes fresh tombstone
    next.push(TombstoneState {
        topic_exists: false,
        tombstoned: true,
        age_days: 0,
        ..s
    });
    // 3. Consolidate inbox -> ONLY promotes if not actively tombstoned (< 14 days)
    if s.inbox_pending {
        let blocked = s.tombstoned && s.age_days < TOMBSTONE_TTL_DAYS;
        next.push(TombstoneState {
            inbox_pending: false,
            topic_exists: if blocked { false } else { true },
            tombstoned: if blocked { true } else { false },
            ..s
        });
    }
    // 4. Advance clock by 1 day
    if s.age_days < MAX_SIM_DAYS {
        let next_age = s.age_days + 1;
        next.push(TombstoneState {
            age_days: next_age,
            tombstoned: s.tombstoned && next_age < TOMBSTONE_TTL_DAYS,
            ..s
        });
    }
    next
}

pub fn verify_tombstone_model() -> ProofReport {
    let init = TombstoneState {
        inbox_pending: false,
        topic_exists: false,
        tombstoned: false,
        age_days: 0,
    };
    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();
    visited.insert(init);
    queue.push_back(init);
    let mut transitions = 0usize;

    while let Some(cur) = queue.pop_front() {
        if let Err(reason) = tombstone_invariant(cur) {
            return ProofReport {
                model_name: "TombstoneModel",
                proved: false,
                states_explored: visited.len(),
                transitions_checked: transitions,
                violation: Some(reason.to_string()),
            };
        }
        for nxt in tombstone_next_states(cur) {
            transitions += 1;
            if visited.insert(nxt) {
                queue.push_back(nxt);
            }
        }
    }

    ProofReport {
        model_name: "TombstoneModel",
        proved: true,
        states_explored: visited.len(),
        transitions_checked: transitions,
        violation: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formal_proof_turn_hitl_model_exhaustive() {
        let r = verify_turn_hitl_model();
        assert!(r.proved, "TurnHitlModel failed: {:?}", r.violation);
        assert!(r.states_explored >= 40);
        assert!(r.transitions_checked >= 100);
    }

    #[test]
    fn formal_proof_tombstone_model_exhaustive() {
        let r = verify_tombstone_model();
        assert!(r.proved, "TombstoneModel failed: {:?}", r.violation);
        assert!(r.states_explored >= 40);
        assert!(r.transitions_checked >= 100);
    }
}
