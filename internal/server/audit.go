package server

import (
	"bufio"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"sync"
)

// AuditGenesisHash is the prevHash of seq 1 in an audit ledger.
const AuditGenesisHash = "GENESIS"

// AuditEntry is a single tamper-evident SHA-256 hash-linked audit ledger entry.
type AuditEntry struct {
	Seq         uint64 `json:"seq"`
	TimestampMs int64  `json:"timestampMs"`
	SessionID   string `json:"sessionId,omitempty"`
	EventType   string `json:"eventType"`
	ToolName    string `json:"toolName,omitempty"`
	Decision    string `json:"decision"`
	Reason      string `json:"reason,omitempty"`
	Actor       string `json:"actor,omitempty"`
	PrevHash    string `json:"prevHash"`
	EntryHash   string `json:"entryHash"`
}

// AuditVerificationReport is returned by AuditLedger.VerifyChain and GET /audit/verify.
type AuditVerificationReport struct {
	Valid             bool    `json:"valid"`
	EntriesChecked    int     `json:"entriesChecked"`
	HeadHash          string  `json:"headHash"`
	FirstCorruptedSeq *uint64 `json:"firstCorruptedSeq,omitempty"`
	Error             string  `json:"error,omitempty"`
}

type auditHashPayload struct {
	Seq         uint64 `json:"seq"`
	TimestampMs int64  `json:"timestampMs"`
	SessionID   string `json:"sessionId,omitempty"`
	EventType   string `json:"eventType"`
	ToolName    string `json:"toolName,omitempty"`
	Decision    string `json:"decision"`
	Reason      string `json:"reason,omitempty"`
	Actor       string `json:"actor,omitempty"`
	PrevHash    string `json:"prevHash"`
}

func computeAuditEntryHash(entry AuditEntry) (string, error) {
	payload := auditHashPayload{
		Seq:         entry.Seq,
		TimestampMs: entry.TimestampMs,
		SessionID:   entry.SessionID,
		EventType:   entry.EventType,
		ToolName:    entry.ToolName,
		Decision:    entry.Decision,
		Reason:      entry.Reason,
		Actor:       entry.Actor,
		PrevHash:    entry.PrevHash,
	}
	canonical, err := json.Marshal(payload)
	if err != nil {
		return "", err
	}
	sum := sha256.Sum256(canonical)
	return hex.EncodeToString(sum[:]), nil
}

func loadExistingAuditTail(path string) (uint64, string) {
	f, err := os.Open(path)
	if err != nil {
		return 1, AuditGenesisHash
	}
	defer f.Close()

	scanner := bufio.NewScanner(f)
	scanner.Buffer(make([]byte, 0, 64*1024), 4*1024*1024)
	var lastSeq uint64
	lastHash := AuditGenesisHash
	for scanner.Scan() {
		line := strings.TrimSpace(scanner.Text())
		if line == "" {
			continue
		}
		var entry AuditEntry
		if err := json.Unmarshal([]byte(line), &entry); err == nil {
			lastSeq = entry.Seq
			lastHash = entry.EntryHash
		}
	}
	return lastSeq + 1, lastHash
}

// AuditLedger is a persistent append-only SHA-256 hash-linked audit ledger (<sessions_dir>/audit_ledger.jsonl).
type AuditLedger struct {
	mu       sync.Mutex
	path     string
	nextSeq  uint64
	headHash string
}

// NewAuditLedger creates or resumes an AuditLedger backed by path.
func NewAuditLedger(path string) *AuditLedger {
	nextSeq, headHash := loadExistingAuditTail(path)
	return &AuditLedger{
		path:     path,
		nextSeq:  nextSeq,
		headHash: headHash,
	}
}

// Path returns the ledger file path.
func (l *AuditLedger) Path() string {
	l.mu.Lock()
	defer l.mu.Unlock()
	return l.path
}

// Record appends a new hash-linked AuditEntry to disk and updates head state.
func (l *AuditLedger) Record(sessionID, eventType, toolName, decision, reason, actor string) (AuditEntry, error) {
	l.mu.Lock()
	defer l.mu.Unlock()

	if parent := filepath.Dir(l.path); parent != "" {
		if err := os.MkdirAll(parent, 0o755); err != nil {
			return AuditEntry{}, ErrInternal(err.Error())
		}
	}

	entry := AuditEntry{
		Seq:         l.nextSeq,
		TimestampMs: nowMillis(),
		SessionID:   sessionID,
		EventType:   eventType,
		ToolName:    toolName,
		Decision:    decision,
		Reason:      reason,
		Actor:       actor,
		PrevHash:    l.headHash,
	}
	h, err := computeAuditEntryHash(entry)
	if err != nil {
		return AuditEntry{}, ErrInternal(err.Error())
	}
	entry.EntryHash = h

	line, err := json.Marshal(entry)
	if err != nil {
		return AuditEntry{}, ErrInternal(err.Error())
	}
	f, err := os.OpenFile(l.path, os.O_CREATE|os.O_APPEND|os.O_WRONLY, 0o600)
	if err != nil {
		return AuditEntry{}, ErrInternal(err.Error())
	}
	_, writeErr := f.Write(append(line, '\n'))
	closeErr := f.Close()
	if writeErr != nil {
		return AuditEntry{}, ErrInternal(writeErr.Error())
	}
	if closeErr != nil {
		return AuditEntry{}, ErrInternal(closeErr.Error())
	}

	l.nextSeq = entry.Seq + 1
	l.headHash = entry.EntryHash
	return entry, nil
}

// List reads entries filtered by optional sessionID and optional trailing limit (>0).
func (l *AuditLedger) List(sessionID string, limit int) []AuditEntry {
	l.mu.Lock()
	path := l.path
	l.mu.Unlock()

	f, err := os.Open(path)
	if err != nil {
		return []AuditEntry{}
	}
	defer f.Close()

	entries := make([]AuditEntry, 0)
	scanner := bufio.NewScanner(f)
	scanner.Buffer(make([]byte, 0, 64*1024), 4*1024*1024)
	for scanner.Scan() {
		line := strings.TrimSpace(scanner.Text())
		if line == "" {
			continue
		}
		var entry AuditEntry
		if err := json.Unmarshal([]byte(line), &entry); err != nil {
			continue
		}
		if sessionID != "" && entry.SessionID != sessionID {
			continue
		}
		entries = append(entries, entry)
	}
	if limit > 0 && len(entries) > limit {
		entries = entries[len(entries)-limit:]
	}
	return entries
}

// VerifyChain validates the entire ledger's sequence numbers, prevHash links, and SHA-256 entry hashes.
func (l *AuditLedger) VerifyChain() AuditVerificationReport {
	l.mu.Lock()
	path := l.path
	l.mu.Unlock()

	f, err := os.Open(path)
	if err != nil {
		if errors.Is(err, os.ErrNotExist) {
			return AuditVerificationReport{
				Valid:          true,
				EntriesChecked: 0,
				HeadHash:       AuditGenesisHash,
			}
		}
		seq := uint64(1)
		return AuditVerificationReport{
			Valid:             false,
			EntriesChecked:    0,
			HeadHash:          AuditGenesisHash,
			FirstCorruptedSeq: &seq,
			Error:             fmt.Sprintf("Failed to open audit ledger: %v", err),
		}
	}
	defer f.Close()

	scanner := bufio.NewScanner(f)
	scanner.Buffer(make([]byte, 0, 64*1024), 4*1024*1024)

	expectedSeq := uint64(1)
	expectedPrev := AuditGenesisHash
	checked := 0

	for scanner.Scan() {
		line := strings.TrimSpace(scanner.Text())
		if line == "" {
			continue
		}
		var entry AuditEntry
		if err := json.Unmarshal([]byte(line), &entry); err != nil {
			seq := expectedSeq
			return AuditVerificationReport{
				Valid:             false,
				EntriesChecked:    checked,
				HeadHash:          expectedPrev,
				FirstCorruptedSeq: &seq,
				Error:             fmt.Sprintf("Malformed JSON at seq %d: %v", expectedSeq, err),
			}
		}
		if entry.Seq != expectedSeq {
			seq := expectedSeq
			return AuditVerificationReport{
				Valid:             false,
				EntriesChecked:    checked,
				HeadHash:          expectedPrev,
				FirstCorruptedSeq: &seq,
				Error:             fmt.Sprintf("Sequence mismatch: expected %d, found %d", expectedSeq, entry.Seq),
			}
		}
		if entry.PrevHash != expectedPrev {
			seq := entry.Seq
			return AuditVerificationReport{
				Valid:             false,
				EntriesChecked:    checked,
				HeadHash:          expectedPrev,
				FirstCorruptedSeq: &seq,
				Error:             fmt.Sprintf("Broken prev_hash chain at seq %d: expected '%s', found '%s'", entry.Seq, expectedPrev, entry.PrevHash),
			}
		}
		computed, err := computeAuditEntryHash(entry)
		if err != nil {
			seq := entry.Seq
			return AuditVerificationReport{
				Valid:             false,
				EntriesChecked:    checked,
				HeadHash:          expectedPrev,
				FirstCorruptedSeq: &seq,
				Error:             fmt.Sprintf("Hash error at seq %d: %v", entry.Seq, err),
			}
		}
		if entry.EntryHash != computed {
			seq := entry.Seq
			return AuditVerificationReport{
				Valid:             false,
				EntriesChecked:    checked,
				HeadHash:          expectedPrev,
				FirstCorruptedSeq: &seq,
				Error:             fmt.Sprintf("Hash mismatch at seq %d: expected '%s', found '%s'", entry.Seq, computed, entry.EntryHash),
			}
		}
		expectedPrev = entry.EntryHash
		expectedSeq++
		checked++
	}
	if err := scanner.Err(); err != nil {
		seq := expectedSeq
		return AuditVerificationReport{
			Valid:             false,
			EntriesChecked:    checked,
			HeadHash:          expectedPrev,
			FirstCorruptedSeq: &seq,
			Error:             fmt.Sprintf("I/O error at seq %d: %v", expectedSeq, err),
		}
	}

	return AuditVerificationReport{
		Valid:          true,
		EntriesChecked: checked,
		HeadHash:       expectedPrev,
	}
}
