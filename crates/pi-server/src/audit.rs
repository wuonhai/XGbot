use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use pi_ai::now_millis;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::ServerError;

pub const AUDIT_GENESIS_HASH: &str = "GENESIS";

/// Single tamper-evident SHA-256 hash-linked audit ledger entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditEntry {
    pub seq: u64,
    pub timestamp_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub event_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    pub decision: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    pub prev_hash: String,
    pub entry_hash: String,
}

/// Result returned by [`AuditLedger::verify_chain`] and `GET /audit/verify`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditVerificationReport {
    pub valid: bool,
    pub entries_checked: usize,
    pub head_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_corrupted_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AuditHashPayload<'a> {
    seq: u64,
    timestamp_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    session_id: Option<&'a str>,
    event_type: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_name: Option<&'a str>,
    decision: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    actor: Option<&'a str>,
    prev_hash: &'a str,
}

fn to_lower_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn compute_entry_hash(entry: &AuditEntry) -> Result<String, String> {
    let payload = AuditHashPayload {
        seq: entry.seq,
        timestamp_ms: entry.timestamp_ms,
        session_id: entry.session_id.as_deref(),
        event_type: &entry.event_type,
        tool_name: entry.tool_name.as_deref(),
        decision: &entry.decision,
        reason: entry.reason.as_deref(),
        actor: entry.actor.as_deref(),
        prev_hash: &entry.prev_hash,
    };
    let canonical = serde_json::to_vec(&payload).map_err(|e| e.to_string())?;
    let digest = Sha256::digest(&canonical);
    Ok(to_lower_hex(&digest))
}

struct AuditLedgerInner {
    path: PathBuf,
    next_seq: u64,
    head_hash: String,
}

fn load_existing_tail(path: &Path) -> (u64, String) {
    let Ok(file) = fs::File::open(path) else {
        return (1, AUDIT_GENESIS_HASH.to_string());
    };
    let reader = BufReader::new(file);
    let mut last_seq = 0u64;
    let mut last_hash = AUDIT_GENESIS_HASH.to_string();
    for line in reader.lines().map_while(Result::ok) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(entry) = serde_json::from_str::<AuditEntry>(trimmed) {
            last_seq = entry.seq;
            last_hash = entry.entry_hash;
        }
    }
    (last_seq.saturating_add(1), last_hash)
}

/// Persistent append-only SHA-256 hash-linked audit ledger (`<sessions_dir>/audit_ledger.jsonl`).
#[derive(Clone)]
pub struct AuditLedger {
    inner: Arc<Mutex<AuditLedgerInner>>,
}

impl AuditLedger {
    pub fn new(path: PathBuf) -> Self {
        let (next_seq, head_hash) = load_existing_tail(&path);
        Self {
            inner: Arc::new(Mutex::new(AuditLedgerInner {
                path,
                next_seq,
                head_hash,
            })),
        }
    }

    pub fn path(&self) -> PathBuf {
        self.inner.lock().expect("audit ledger lock").path.clone()
    }

    pub fn record(
        &self,
        session_id: Option<String>,
        event_type: impl Into<String>,
        tool_name: Option<String>,
        decision: impl Into<String>,
        reason: Option<String>,
        actor: Option<String>,
    ) -> Result<AuditEntry, ServerError> {
        let mut guard = self.inner.lock().expect("audit ledger lock");

        if let Some(parent) = guard.path.parent() {
            fs::create_dir_all(parent).map_err(|e| ServerError::Internal(e.to_string()))?;
        }

        let mut entry = AuditEntry {
            seq: guard.next_seq,
            timestamp_ms: now_millis() as i64,
            session_id,
            event_type: event_type.into(),
            tool_name,
            decision: decision.into(),
            reason,
            actor,
            prev_hash: guard.head_hash.clone(),
            entry_hash: String::new(),
        };
        entry.entry_hash =
            compute_entry_hash(&entry).map_err(ServerError::Internal)?;

        let line = serde_json::to_string(&entry)
            .map_err(|e| ServerError::Internal(e.to_string()))?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&guard.path)
            .map_err(|e| ServerError::Internal(e.to_string()))?;
        writeln!(file, "{line}").map_err(|e| ServerError::Internal(e.to_string()))?;
        file.flush()
            .map_err(|e| ServerError::Internal(e.to_string()))?;

        guard.next_seq = entry.seq.saturating_add(1);
        guard.head_hash = entry.entry_hash.clone();
        Ok(entry)
    }

    pub fn list(&self, session_id: Option<&str>, limit: Option<usize>) -> Vec<AuditEntry> {
        let path = self.inner.lock().expect("audit ledger lock").path.clone();
        let Ok(file) = fs::File::open(&path) else {
            return Vec::new();
        };
        let reader = BufReader::new(file);
        let mut entries = Vec::new();
        for line in reader.lines().map_while(Result::ok) {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(entry) = serde_json::from_str::<AuditEntry>(trimmed) {
                if let Some(target) = session_id {
                    if entry.session_id.as_deref() != Some(target) {
                        continue;
                    }
                }
                entries.push(entry);
            }
        }
        if let Some(max) = limit {
            if entries.len() > max {
                entries = entries.split_off(entries.len() - max);
            }
        }
        entries
    }

    pub fn verify_chain(&self) -> AuditVerificationReport {
        let path = self.inner.lock().expect("audit ledger lock").path.clone();
        let file = match fs::File::open(&path) {
            Ok(f) => f,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return AuditVerificationReport {
                    valid: true,
                    entries_checked: 0,
                    head_hash: AUDIT_GENESIS_HASH.to_string(),
                    first_corrupted_seq: None,
                    error: None,
                };
            }
            Err(err) => {
                return AuditVerificationReport {
                    valid: false,
                    entries_checked: 0,
                    head_hash: AUDIT_GENESIS_HASH.to_string(),
                    first_corrupted_seq: Some(1),
                    error: Some(format!("Failed to open audit ledger: {err}")),
                };
            }
        };

        let reader = BufReader::new(file);
        let mut expected_seq = 1u64;
        let mut expected_prev = AUDIT_GENESIS_HASH.to_string();
        let mut checked = 0usize;

        for line_res in reader.lines() {
            let line = match line_res {
                Ok(l) => l,
                Err(err) => {
                    return AuditVerificationReport {
                        valid: false,
                        entries_checked: checked,
                        head_hash: expected_prev,
                        first_corrupted_seq: Some(expected_seq),
                        error: Some(format!("I/O error at seq {expected_seq}: {err}")),
                    };
                }
            };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }

            let entry: AuditEntry = match serde_json::from_str(trimmed) {
                Ok(e) => e,
                Err(err) => {
                    return AuditVerificationReport {
                        valid: false,
                        entries_checked: checked,
                        head_hash: expected_prev,
                        first_corrupted_seq: Some(expected_seq),
                        error: Some(format!("Malformed JSON at seq {expected_seq}: {err}")),
                    };
                }
            };

            if entry.seq != expected_seq {
                return AuditVerificationReport {
                    valid: false,
                    entries_checked: checked,
                    head_hash: expected_prev,
                    first_corrupted_seq: Some(expected_seq),
                    error: Some(format!(
                        "Sequence mismatch: expected {expected_seq}, found {}",
                        entry.seq
                    )),
                };
            }

            if entry.prev_hash != expected_prev {
                return AuditVerificationReport {
                    valid: false,
                    entries_checked: checked,
                    head_hash: expected_prev.clone(),
                    first_corrupted_seq: Some(entry.seq),
                    error: Some(format!(
                        "Broken prev_hash chain at seq {}: expected '{expected_prev}', found '{}'",
                        entry.seq, entry.prev_hash
                    )),
                };
            }

            let computed = match compute_entry_hash(&entry) {
                Ok(h) => h,
                Err(err) => {
                    return AuditVerificationReport {
                        valid: false,
                        entries_checked: checked,
                        head_hash: expected_prev,
                        first_corrupted_seq: Some(entry.seq),
                        error: Some(format!("Hash error at seq {}: {err}", entry.seq)),
                    };
                }
            };

            if entry.entry_hash != computed {
                return AuditVerificationReport {
                    valid: false,
                    entries_checked: checked,
                    head_hash: expected_prev,
                    first_corrupted_seq: Some(entry.seq),
                    error: Some(format!(
                        "Hash mismatch at seq {}: expected '{computed}', found '{}'",
                        entry.seq, entry.entry_hash
                    )),
                };
            }

            expected_prev = entry.entry_hash;
            expected_seq = expected_seq.saturating_add(1);
            checked += 1;
        }

        AuditVerificationReport {
            valid: true,
            entries_checked: checked,
            head_hash: expected_prev,
            first_corrupted_seq: None,
            error: None,
        }
    }
}
