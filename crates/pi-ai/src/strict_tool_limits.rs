//! Strict tool limit error classification and session-scoped LRU tracking
//! matching `pi-mono/packages/ai/src/api/strict-tool-limits.ts` and `session-resources.ts`.

use std::sync::{LazyLock, Mutex};

use indexmap::IndexSet;

const STRICT_TOOL_LIMIT_ERROR_MESSAGES: [&str; 3] = [
    "The compiled grammar is too large",
    "Too many strict tools (",
    "Schemas contains too many parameters with union types (",
];

const MAX_SESSIONS_OVER_STRICT_TOOL_LIMITS: usize = 10_000;

static SESSIONS_OVER_STRICT_TOOL_LIMITS: LazyLock<Mutex<IndexSet<String>>> =
    LazyLock::new(|| Mutex::new(IndexSet::new()));

pub fn is_strict_tool_limit_error_message(message: &str) -> bool {
    STRICT_TOOL_LIMIT_ERROR_MESSAGES
        .iter()
        .any(|needle| message.contains(needle))
}

pub fn mark_strict_tool_limits_exceeded(session_id: Option<&str>) {
    let Some(sid) = session_id else {
        return;
    };
    let mut set = SESSIONS_OVER_STRICT_TOOL_LIMITS
        .lock()
        .expect("strict tool limits lock");
    set.insert(sid.to_string());
    if set.len() > MAX_SESSIONS_OVER_STRICT_TOOL_LIMITS {
        set.shift_remove_index(0);
    }
}

pub fn has_exceeded_strict_tool_limits(session_id: Option<&str>) -> bool {
    let Some(sid) = session_id else {
        return false;
    };
    let set = SESSIONS_OVER_STRICT_TOOL_LIMITS
        .lock()
        .expect("strict tool limits lock");
    set.contains(sid)
}

pub fn cleanup_session_resources(session_id: Option<&str>) {
    let mut set = SESSIONS_OVER_STRICT_TOOL_LIMITS
        .lock()
        .expect("strict tool limits lock");
    match session_id {
        Some(sid) => {
            set.shift_remove(sid);
        }
        None => {
            set.clear();
        }
    }
}
