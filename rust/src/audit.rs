//! Hardware-accelerated SHA-256 hash-chained tamper-evident governance audit ledger.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const GENESIS_HASH: &str = "0000000000000000000000000000000000000000000000000000000000000000";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditEntry {
    pub seq: u64,
    pub timestamp_ms: i64,
    pub session_id: String,
    pub event_type: String,
    pub detail: String,
    pub prev_hash: String,
    pub entry_hash: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditVerifyReport {
    pub valid: bool,
    pub count: u64,
    pub broken_at: Option<u64>,
    pub head_hash: String,
}

#[inline]
pub fn hex_encode_32(digest: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = Vec::with_capacity(64);
    for &b in digest {
        out.push(HEX[(b >> 4) as usize]);
        out.push(HEX[(b & 0x0f) as usize]);
    }
    // SAFETY: HEX only contains valid ASCII hex characters.
    unsafe { String::from_utf8_unchecked(out) }
}

#[inline]
pub fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    let digest: [u8; 32] = hasher.finalize().into();
    hex_encode_32(&digest)
}

pub fn compute_entry_hash(
    seq: u64,
    timestamp_ms: i64,
    session_id: &str,
    event_type: &str,
    detail: &str,
    prev_hash: &str,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(seq.to_le_bytes());
    hasher.update(b"|");
    hasher.update(timestamp_ms.to_le_bytes());
    hasher.update(b"|");
    hasher.update(session_id.as_bytes());
    hasher.update(b"|");
    hasher.update(event_type.as_bytes());
    hasher.update(b"|");
    hasher.update(detail.as_bytes());
    hasher.update(b"|");
    hasher.update(prev_hash.as_bytes());
    let digest: [u8; 32] = hasher.finalize().into();
    hex_encode_32(&digest)
}

#[derive(Default)]
pub struct AuditLedger {
    pub entries: Vec<AuditEntry>,
    head_hash: String,
}

impl AuditLedger {
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
            head_hash: GENESIS_HASH.to_string(),
        }
    }

    pub fn append(
        &mut self,
        timestamp_ms: i64,
        session_id: &str,
        event_type: &str,
        detail: &str,
    ) -> AuditEntry {
        let seq = (self.entries.len() as u64) + 1;
        let prev_hash = self.head_hash.clone();
        let entry_hash =
            compute_entry_hash(seq, timestamp_ms, session_id, event_type, detail, &prev_hash);
        self.head_hash = entry_hash.clone();
        let entry = AuditEntry {
            seq,
            timestamp_ms,
            session_id: session_id.to_string(),
            event_type: event_type.to_string(),
            detail: detail.to_string(),
            prev_hash,
            entry_hash,
        };
        self.entries.push(entry.clone());
        entry
    }

    pub fn verify(&self) -> AuditVerifyReport {
        verify_entries(&self.entries)
    }
}

pub fn verify_entries(entries: &[AuditEntry]) -> AuditVerifyReport {
    let mut expected_prev = GENESIS_HASH.to_string();
    for (idx, e) in entries.iter().enumerate() {
        let expected_seq = (idx as u64) + 1;
        if e.seq != expected_seq || e.prev_hash != expected_prev {
            return AuditVerifyReport {
                valid: false,
                count: entries.len() as u64,
                broken_at: Some(expected_seq),
                head_hash: expected_prev,
            };
        }
        let recomputed = compute_entry_hash(
            e.seq,
            e.timestamp_ms,
            &e.session_id,
            &e.event_type,
            &e.detail,
            &e.prev_hash,
        );
        if recomputed != e.entry_hash {
            return AuditVerifyReport {
                valid: false,
                count: entries.len() as u64,
                broken_at: Some(e.seq),
                head_hash: expected_prev,
            };
        }
        expected_prev = e.entry_hash.clone();
    }
    AuditVerifyReport {
        valid: true,
        count: entries.len() as u64,
        broken_at: None,
        head_hash: expected_prev,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audit_chain_detects_single_byte_tampering() {
        let mut ledger = AuditLedger::new();
        ledger.append(1000, "s1", "session.create", "mode=default");
        ledger.append(1001, "s1", "turn.complete", "latency_ms=1");
        let ok = ledger.verify();
        assert!(ok.valid);
        assert_eq!(ok.count, 2);

        let mut tampered = ledger.entries.clone();
        tampered[0].detail = "mode=yolo".to_string();
        let bad = verify_entries(&tampered);
        assert!(!bad.valid);
        assert_eq!(bad.broken_at, Some(1));
    }
}
