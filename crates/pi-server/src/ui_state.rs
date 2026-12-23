//! Durable, isolated per-session UI interaction state (`.ui.json` sidecar).
//!
//! Kept strictly outside `.jsonl` conversation transcripts and `.runs` recovery
//! checkpoints so slider drags, tab switches, or checkbox toggles never pollute
//! LLM context, compaction summaries, or SHA-256 frozen-input checksums.
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::ServerError;

/// Maximum serialized `.ui.json` payload size per session (128 KiB).
pub const MAX_UI_STATE_BYTES: usize = 128 * 1024;
/// Maximum number of distinct scoped components stored per session.
pub const MAX_UI_SCOPES: usize = 256;
/// Maximum keys allowed inside a single component's state map.
pub const MAX_KEYS_PER_SCOPE: usize = 64;
/// Maximum nesting depth allowed inside component state JSON values.
pub const MAX_VALUE_DEPTH: usize = 8;

/// Payload for `PUT /sessions/{id}/ui-state`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UpdateUiStateRequest {
    pub scope_key: String,
    pub state: Option<Value>,
    /// When present, compare only the fields in expected ∪ state. Missing
    /// values mean absence, so null is still a valid control value.
    pub expected: Option<Value>,
}

pub(crate) fn ui_state_path(session_file: &Path) -> PathBuf {
    session_file.with_extension("ui.json")
}

fn is_forbidden_key(key: &str) -> bool {
    matches!(key, "__proto__" | "constructor" | "prototype")
}

/// Validates `<turn>:<step>:<attempt>:<componentId>` scope keys.
pub fn validate_scope_key(scope_key: &str) -> Result<(), ServerError> {
    if scope_key.is_empty() || scope_key.len() > 160 {
        return Err(ServerError::BadRequest(
            "scopeKey must be 1..=160 bytes in '<turn>:<step>:<attempt>:<componentId>' format"
                .into(),
        ));
    }
    let mut parts = scope_key.splitn(4, ':');
    let (Some(turn), Some(step), Some(attempt), Some(component_id)) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(ServerError::BadRequest(
            "scopeKey must have 4 colon-separated parts: '<turn>:<step>:<attempt>:<componentId>'"
                .into(),
        ));
    };
    for num in [turn, step, attempt] {
        if num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit()) {
            return Err(ServerError::BadRequest(
                "scopeKey turn/step/attempt must be non-negative integers".into(),
            ));
        }
    }
    if component_id.is_empty()
        || component_id.len() > 96
        || is_forbidden_key(component_id)
        || !component_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        || component_id.contains("..")
    {
        return Err(ServerError::BadRequest(
            "Invalid componentId in scopeKey".into(),
        ));
    }
    Ok(())
}

fn validate_value(val: &Value, depth: usize) -> Result<(), ServerError> {
    if depth > MAX_VALUE_DEPTH {
        return Err(ServerError::BadRequest(
            "UI state value exceeds maximum nesting depth".into(),
        ));
    }
    match val {
        Value::Null | Value::Bool(_) | Value::Number(_) => Ok(()),
        Value::String(s) => {
            if s.len() > 16 * 1024 {
                return Err(ServerError::BadRequest(
                    "UI state string value exceeds 16 KiB limit".into(),
                ));
            }
            Ok(())
        }
        Value::Array(items) => {
            if items.len() > 256 {
                return Err(ServerError::BadRequest(
                    "UI state array exceeds 256 items".into(),
                ));
            }
            for item in items {
                validate_value(item, depth + 1)?;
            }
            Ok(())
        }
        Value::Object(map) => {
            if map.len() > MAX_KEYS_PER_SCOPE {
                return Err(ServerError::BadRequest(
                    "UI state object exceeds key limit".into(),
                ));
            }
            for (k, v) in map {
                if k.is_empty() || k.len() > 96 || is_forbidden_key(k) {
                    return Err(ServerError::BadRequest(format!(
                        "Invalid UI state key '{k}'"
                    )));
                }
                validate_value(v, depth + 1)?;
            }
            Ok(())
        }
    }
}

fn validate_state_object(state: &Value) -> Result<&Map<String, Value>, ServerError> {
    let obj = state
        .as_object()
        .ok_or_else(|| ServerError::BadRequest("UI state must be a JSON object or null".into()))?;
    validate_value(state, 0)?;
    Ok(obj)
}

#[derive(Default)]
struct Inner {
    path: Option<PathBuf>,
    unavailable: bool,
    scopes: BTreeMap<String, Value>,
}

/// Thread-safe, atomically persisted UI interaction state sidecar for one session.
#[derive(Clone, Default)]
pub struct UiStateStore(Arc<Mutex<Inner>>);

impl UiStateStore {
    /// A broken preference file must never block the transcript or be silently overwritten.
    pub(crate) fn unavailable(session_file: Option<&Path>) -> Self {
        Self(Arc::new(Mutex::new(Inner {
            path: session_file.map(ui_state_path),
            unavailable: true,
            ..Default::default()
        })))
    }

    /// Only an explicit reset can move a broken sidecar out of the way.
    pub(crate) fn reset_unavailable(&self) -> Result<(), ServerError> {
        let mut guard = self.0.lock().expect("ui_state lock");
        let Some(path) = guard.path.as_ref().filter(|_| guard.unavailable) else {
            return Err(ServerError::Conflict(
                "No broken UI preferences to reset".into(),
            ));
        };
        if !path.is_file() {
            return Err(ServerError::Conflict(
                "Cannot back up UI preferences".into(),
            ));
        }
        let backup = path.with_extension(format!("{}.bak", uuid::Uuid::new_v4()));
        fs::rename(path, backup).map_err(|e| ServerError::Internal(e.to_string()))?;
        guard.unavailable = false;
        Ok(())
    }

    pub fn is_unavailable(&self) -> bool {
        self.0.lock().expect("ui_state lock").unavailable
    }

    pub fn open(session_file: Option<&Path>) -> Result<Self, ServerError> {
        let Some(session_path) = session_file else {
            return Ok(Self::default());
        };
        let path = ui_state_path(session_path);
        let scopes = match File::open(&path) {
            Ok(file) => {
                if file
                    .metadata()
                    .map_err(|e| ServerError::Internal(e.to_string()))?
                    .len()
                    > MAX_UI_STATE_BYTES as u64
                {
                    return Err(ServerError::BadRequest(
                        "UI preferences exceed size limit".into(),
                    ));
                }
                let raw: BTreeMap<String, Value> = serde_json::from_reader(file)
                    .map_err(|e| ServerError::Internal(format!("ui_state: {e}")))?;
                if raw.len() > MAX_UI_SCOPES {
                    return Err(ServerError::BadRequest("Too many UI scopes".into()));
                }
                for (key, state) in &raw {
                    validate_scope_key(key)?;
                    validate_state_object(state)?;
                }
                raw
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => return Err(ServerError::Internal(format!("ui_state: {e}"))),
        };
        Ok(Self(Arc::new(Mutex::new(Inner {
            path: Some(path),
            unavailable: false,
            scopes,
        }))))
    }

    pub fn snapshot(&self) -> Value {
        let guard = self.0.lock().expect("ui_state lock");
        serde_json::to_value(&guard.scopes).unwrap_or_else(|_| Value::Object(Map::new()))
    }

    pub fn update(&self, req: UpdateUiStateRequest) -> Result<Value, ServerError> {
        validate_scope_key(&req.scope_key)?;
        let mut guard = self.0.lock().expect("ui_state lock");
        if guard.unavailable {
            return Err(ServerError::Conflict(
                "UI preferences unavailable, original file preserved".into(),
            ));
        }
        let state = if let Some(expected) = req.expected {
            let expected = validate_state_object(&expected)?;
            let patch = req
                .state
                .as_ref()
                .ok_or_else(|| ServerError::BadRequest("Missing field patch".into()))?;
            let patch = validate_state_object(patch)?;
            let mut merged = guard
                .scopes
                .get(&req.scope_key)
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            for key in expected.keys().chain(patch.keys()) {
                if merged.get(key) != expected.get(key) && merged.get(key) != patch.get(key) {
                    return Err(ServerError::Conflict(
                        "UI field changed in another view".into(),
                    ));
                }
                if let Some(value) = patch.get(key) {
                    merged.insert(key.clone(), value.clone());
                } else {
                    merged.remove(key);
                }
            }
            let result = Value::Object(merged);
            if guard.scopes.get(&req.scope_key) == Some(&result) {
                return Ok(serde_json::to_value(&guard.scopes).expect("JSON values"));
            }
            Some(result)
        } else {
            req.state
        };
        let clean_state = match state {
            None | Some(Value::Null) => None,
            Some(val) => {
                let obj = validate_state_object(&val)?;
                if obj.is_empty() {
                    None
                } else {
                    Some(val)
                }
            }
        };

        let mut next = guard.scopes.clone();
        match clean_state {
            None => {
                next.remove(&req.scope_key);
            }
            Some(val) => {
                if !next.contains_key(&req.scope_key) && next.len() >= MAX_UI_SCOPES {
                    return Err(ServerError::BadRequest(format!(
                        "UI state exceeds maximum of {MAX_UI_SCOPES} component scopes"
                    )));
                }
                next.insert(req.scope_key, val);
            }
        }

        let serialized = serde_json::to_vec(&next)
            .map_err(|e| ServerError::Internal(format!("ui_state serialize: {e}")))?;
        if serialized.len() > MAX_UI_STATE_BYTES {
            return Err(ServerError::BadRequest(format!(
                "UI state exceeds maximum size of {MAX_UI_STATE_BYTES} bytes"
            )));
        }

        if let Some(path) = &guard.path {
            if next.is_empty() {
                if path.exists() {
                    fs::remove_file(path).map_err(|e| ServerError::Internal(e.to_string()))?;
                }
            } else {
                let dir = path.parent().expect("ui_state directory");
                let mut tmp = tempfile::NamedTempFile::new_in(dir)
                    .map_err(|e| ServerError::Internal(format!("ui_state temp: {e}")))?;
                use std::io::Write;
                tmp.as_file_mut()
                    .write_all(&serialized)
                    .map_err(|e| ServerError::Internal(format!("ui_state write: {e}")))?;
                tmp.as_file()
                    .sync_all()
                    .map_err(|e| ServerError::Internal(format!("ui_state sync: {e}")))?;
                tmp.persist(path)
                    .map_err(|e| ServerError::Internal(format!("ui_state persist: {e}")))?;
            }
        }
        guard.scopes = next;
        Ok(serde_json::to_value(&guard.scopes).unwrap_or_else(|_| Value::Object(Map::new())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn scope_key_and_state_validation_enforces_security_boundaries() {
        assert!(validate_scope_key("1:1:1:report-plan").is_ok());
        assert!(validate_scope_key("12:3:2:plan_v1.0").is_ok());
        assert!(validate_scope_key("").is_err());
        assert!(validate_scope_key("1:1:report-plan").is_err());
        assert!(validate_scope_key("a:1:1:plan").is_err());
        assert!(validate_scope_key("1:1:1:../etc").is_err());
        assert!(validate_scope_key("1:1:1:__proto__").is_err());
        assert!(validate_state_object(&json!({"__proto__": 1})).is_err());
        assert!(validate_state_object(&json!({"nested": {"constructor": 1}})).is_err());
        assert!(validate_state_object(&json!({"batchSize": 13, "tabs": "b"})).is_ok());
    }
}
