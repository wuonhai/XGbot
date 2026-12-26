package store

import (
	"database/sql"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"time"
	"unicode"

	_ "modernc.org/sqlite"
)

// SessionMeta holds indexed metadata for a persisted session stored in xgbot.db.
type SessionMeta struct {
	ID            string `json:"id"`
	Cwd           string `json:"cwd"`
	Name          string `json:"name,omitempty"`
	TimelineID    string `json:"timelineId,omitempty"`
	TaskID        string `json:"taskId,omitempty"`
	ParentSession string `json:"parentSession,omitempty"`
	LeafID        string `json:"leafId,omitempty"`
	FirstMessage  string `json:"firstMessage,omitempty"`
	MessageCount  int    `json:"messageCount"`
	CreatedMs     int64  `json:"createdMs"`
	UpdatedMs     int64  `json:"updatedMs"`
	HeaderJSON    string `json:"headerJson,omitempty"`
}

// SessionEntryRow represents a single immutable entry in a session's branch tree.
type SessionEntryRow struct {
	Seq         int64  `json:"seq"`
	SessionID   string `json:"sessionId"`
	EntryID     string `json:"entryId"`
	ParentID    string `json:"parentId,omitempty"`
	EntryType   string `json:"entryType"`
	TimestampMs int64  `json:"timestampMs"`
	PayloadJSON string `json:"payloadJson"`
}

// JournalRecordRow represents one durable Turn/Step/Call/Inbox journal record in SQLite WAL.
type JournalRecordRow struct {
	SessionID   string `json:"sessionId"`
	RecordSeq   uint64 `json:"recordSeq"`
	PayloadJSON string `json:"payloadJson"`
}

// SearchHit represents a single CJK/English FTS5 search hit across transcripts or Markdown memories.
type SearchHit struct {
	DocID     string  `json:"doc_id"`
	Source    string  `json:"source"` // "session" | "memory"
	SessionID string  `json:"session_id,omitempty"`
	Title     string  `json:"title,omitempty"`
	Snippet   string  `json:"snippet"`
	Score     float64 `json:"score"`
	UpdatedMs int64   `json:"updated_ms"`
}

// Store is the single pure-Go SQLite WAL persistence & CJK FTS5 search engine for XGbot.
// It owns all machine-managed state (sessions, message entry trees, turn/step journal records,
// and rebuildable FTS5 search indexes) while long-term human-readable memory stays in Markdown files.
type Store struct {
	path string
	db   *sql.DB
	mu   sync.Mutex
}

// Open initializes or opens the SQLite WAL database at dbPath with production hardening:
//   - auto_vacuum=INCREMENTAL configured BEFORE WAL
//   - WAL mode + synchronous=NORMAL + busy_timeout=5000ms
//   - _txlock=immediate + MaxOpenConns(1) to prevent SQLITE_BUSY write-upgrade deadlocks (PM-415)
func Open(dbPath string) (*Store, error) {
	if strings.TrimSpace(dbPath) == "" {
		return nil, fmt.Errorf("store: dbPath is required")
	}
	if dbPath != ":memory:" {
		if err := os.MkdirAll(filepath.Dir(dbPath), 0o755); err != nil {
			return nil, fmt.Errorf("store: mkdir %s: %w", filepath.Dir(dbPath), err)
		}
	}

	dsn := dbPath
	if dbPath != ":memory:" {
		dsn = fmt.Sprintf("file:%s?_txlock=immediate&_pragma=busy_timeout(5000)&_pragma=foreign_keys(ON)", filepath.ToSlash(dbPath))
	}
	db, err := sql.Open("sqlite", dsn)
	if err != nil {
		return nil, fmt.Errorf("store: open sqlite: %w", err)
	}
	// Single connection eliminates write-upgrade deadlocks in pure-Go SQLite WAL (PM-415).
	db.SetMaxOpenConns(1)
	db.SetMaxIdleConns(1)

	if dbPath != ":memory:" {
		// auto_vacuum must be set before enabling WAL mode on a fresh DB.
		_, _ = db.Exec(`PRAGMA auto_vacuum = INCREMENTAL;`)
		if _, err := db.Exec(`PRAGMA journal_mode = WAL;`); err != nil {
			_ = db.Close()
			return nil, fmt.Errorf("store: enable WAL: %w", err)
		}
		_, _ = db.Exec(`PRAGMA synchronous = NORMAL;`)
		_, _ = db.Exec(`PRAGMA temp_store = MEMORY;`)
		_, _ = db.Exec(`PRAGMA cache_size = -16000;`)
	}

	s := &Store{path: dbPath, db: db}
	if err := s.initSchema(); err != nil {
		_ = db.Close()
		return nil, err
	}
	return s, nil
}

// Path returns the filesystem path of the SQLite database.
func (s *Store) Path() string {
	if s == nil {
		return ""
	}
	return s.path
}

// DB exposes the underlying *sql.DB for diagnostics/tests.
func (s *Store) DB() *sql.DB { return s.db }

// Close cleanly checkpoints and closes the SQLite connection.
func (s *Store) Close() error {
	if s == nil || s.db == nil {
		return nil
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.path != ":memory:" {
		_, _ = s.db.Exec(`PRAGMA incremental_vacuum(200);`)
		_, _ = s.db.Exec(`PRAGMA wal_checkpoint(TRUNCATE);`)
	}
	return s.db.Close()
}

func (s *Store) initSchema() error {
	stmts := []string{
		`CREATE TABLE IF NOT EXISTS sessions (
			id             TEXT PRIMARY KEY,
			cwd            TEXT NOT NULL DEFAULT '',
			name           TEXT NOT NULL DEFAULT '',
			timeline_id    TEXT NOT NULL DEFAULT '',
			task_id        TEXT NOT NULL DEFAULT '',
			parent_session TEXT NOT NULL DEFAULT '',
			leaf_id        TEXT NOT NULL DEFAULT '',
			first_message  TEXT NOT NULL DEFAULT '',
			message_count  INTEGER NOT NULL DEFAULT 0,
			created_ms     INTEGER NOT NULL,
			updated_ms     INTEGER NOT NULL,
			header_json    TEXT NOT NULL DEFAULT '{}'
		);`,
		`CREATE INDEX IF NOT EXISTS idx_sessions_updated ON sessions(updated_ms DESC);`,
		`CREATE INDEX IF NOT EXISTS idx_sessions_timeline ON sessions(timeline_id, task_id);`,

		`CREATE TABLE IF NOT EXISTS session_ui_state (
			session_id   TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
			payload_json TEXT NOT NULL
		);`,

		`CREATE TABLE IF NOT EXISTS session_entries (
			seq          INTEGER PRIMARY KEY AUTOINCREMENT,
			session_id   TEXT NOT NULL,
			entry_id     TEXT NOT NULL,
			parent_id    TEXT NOT NULL DEFAULT '',
			entry_type   TEXT NOT NULL,
			timestamp_ms INTEGER NOT NULL DEFAULT 0,
			payload_json TEXT NOT NULL,
			UNIQUE(session_id, entry_id),
			FOREIGN KEY(session_id) REFERENCES sessions(id) ON DELETE CASCADE
		);`,
		`CREATE INDEX IF NOT EXISTS idx_entries_session_seq ON session_entries(session_id, seq ASC);`,

		`CREATE TABLE IF NOT EXISTS journal_records (
			seq          INTEGER PRIMARY KEY AUTOINCREMENT,
			session_id   TEXT NOT NULL,
			record_seq   INTEGER NOT NULL,
			payload_json TEXT NOT NULL,
			UNIQUE(session_id, record_seq)
		);`,
		`CREATE INDEX IF NOT EXISTS idx_journal_session_seq ON journal_records(session_id, record_seq ASC);`,

		`CREATE TABLE IF NOT EXISTS fts_docs (
			doc_id     TEXT PRIMARY KEY,
			source     TEXT NOT NULL,
			session_id TEXT NOT NULL DEFAULT '',
			title      TEXT NOT NULL DEFAULT '',
			content    TEXT NOT NULL,
			updated_ms INTEGER NOT NULL
		);`,
		`CREATE VIRTUAL TABLE IF NOT EXISTS fts_index USING fts5(
			doc_id UNINDEXED,
			source UNINDEXED,
			words,
			chars,
			tokenize='unicode61'
		);`,
	}
	for _, stmt := range stmts {
		if _, err := s.db.Exec(stmt); err != nil {
			return fmt.Errorf("store: schema init failed: %w", err)
		}
	}
	return nil
}

// ---- Session & Entry Tree Persistence ----

// UpsertSession inserts or updates a session metadata row.
func (s *Store) UpsertSession(meta SessionMeta) error {
	if s == nil {
		return nil
	}
	now := time.Now().UnixMilli()
	if meta.CreatedMs == 0 {
		meta.CreatedMs = now
	}
	if meta.UpdatedMs == 0 {
		meta.UpdatedMs = now
	}
	if strings.TrimSpace(meta.HeaderJSON) == "" {
		meta.HeaderJSON = "{}"
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	_, err := s.db.Exec(`
		INSERT INTO sessions (id, cwd, name, timeline_id, task_id, parent_session, leaf_id, first_message, message_count, created_ms, updated_ms, header_json)
		VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
		ON CONFLICT(id) DO UPDATE SET
			cwd            = CASE WHEN excluded.cwd != '' THEN excluded.cwd ELSE sessions.cwd END,
			name           = CASE WHEN excluded.name != '' THEN excluded.name ELSE sessions.name END,
			timeline_id    = CASE WHEN excluded.timeline_id != '' THEN excluded.timeline_id ELSE sessions.timeline_id END,
			task_id        = CASE WHEN excluded.task_id != '' THEN excluded.task_id ELSE sessions.task_id END,
			parent_session = CASE WHEN excluded.parent_session != '' THEN excluded.parent_session ELSE sessions.parent_session END,
			leaf_id        = CASE WHEN excluded.leaf_id != '' THEN excluded.leaf_id ELSE sessions.leaf_id END,
			first_message  = CASE WHEN excluded.first_message != '' THEN excluded.first_message ELSE sessions.first_message END,
			message_count  = CASE WHEN excluded.message_count > sessions.message_count THEN excluded.message_count ELSE sessions.message_count END,
			updated_ms     = excluded.updated_ms,
			header_json    = CASE WHEN excluded.header_json != '{}' THEN excluded.header_json ELSE sessions.header_json END
	`, meta.ID, meta.Cwd, meta.Name, meta.TimelineID, meta.TaskID, meta.ParentSession, meta.LeafID, meta.FirstMessage, meta.MessageCount, meta.CreatedMs, meta.UpdatedMs, meta.HeaderJSON)
	return err
}

// SetSessionName updates the display name of an existing session.
func (s *Store) SetSessionName(sessionID, name string) error {
	if s == nil {
		return nil
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	_, err := s.db.Exec(`UPDATE sessions SET name = ?, updated_ms = ? WHERE id = ?`, name, time.Now().UnixMilli(), sessionID)
	return err
}

// GetSession returns metadata for one session, or (nil, nil) if not found.
func (s *Store) GetSession(sessionID string) (*SessionMeta, error) {
	if s == nil {
		return nil, nil
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	var m SessionMeta
	err := s.db.QueryRow(`
		SELECT id, cwd, name, timeline_id, task_id, parent_session, leaf_id, first_message, message_count, created_ms, updated_ms, header_json
		FROM sessions WHERE id = ?
	`, sessionID).Scan(&m.ID, &m.Cwd, &m.Name, &m.TimelineID, &m.TaskID, &m.ParentSession, &m.LeafID, &m.FirstMessage, &m.MessageCount, &m.CreatedMs, &m.UpdatedMs, &m.HeaderJSON)
	if err == sql.ErrNoRows {
		return nil, nil
	}
	if err != nil {
		return nil, err
	}
	return &m, nil
}

// ListSessions returns all persisted sessions ordered newest first.
func (s *Store) ListSessions() ([]SessionMeta, error) {
	if s == nil {
		return nil, nil
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	rows, err := s.db.Query(`
		SELECT id, cwd, name, timeline_id, task_id, parent_session, leaf_id, first_message, message_count, created_ms, updated_ms, header_json
		FROM sessions ORDER BY updated_ms DESC, id ASC
	`)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	var out []SessionMeta
	for rows.Next() {
		var m SessionMeta
		if err := rows.Scan(&m.ID, &m.Cwd, &m.Name, &m.TimelineID, &m.TaskID, &m.ParentSession, &m.LeafID, &m.FirstMessage, &m.MessageCount, &m.CreatedMs, &m.UpdatedMs, &m.HeaderJSON); err != nil {
			return nil, err
		}
		out = append(out, m)
	}
	return out, rows.Err()
}

// AppendSessionEntry atomically appends an entry to session_entries, updates session leaf/timestamp,
// and optionally indexes text into the FTS5 table inside the same ACID transaction.
func (s *Store) AppendSessionEntry(meta SessionMeta, row SessionEntryRow, ftsTitle, ftsText string) error {
	return s.AppendSessionEntryWithJournal(meta, row, ftsTitle, ftsText, nil)
}

// AppendSessionEntryWithJournal includes an optional journal record in the
// entry transaction. A sequence conflict rolls back the leaf and index too.
func (s *Store) AppendSessionEntryWithJournal(meta SessionMeta, row SessionEntryRow, ftsTitle, ftsText string, journal *JournalRecordRow) error {
	if s == nil {
		return nil
	}
	if journal != nil && (journal.SessionID != row.SessionID || meta.ID != row.SessionID) {
		return fmt.Errorf("store: journal and entry must belong to the same session")
	}
	now := time.Now().UnixMilli()
	if row.TimestampMs == 0 {
		row.TimestampMs = now
	}
	if meta.CreatedMs == 0 {
		meta.CreatedMs = now
	}
	meta.UpdatedMs = now
	if strings.TrimSpace(meta.HeaderJSON) == "" {
		meta.HeaderJSON = "{}"
	}

	s.mu.Lock()
	defer s.mu.Unlock()
	tx, err := s.db.Begin()
	if err != nil {
		return err
	}
	defer func() { _ = tx.Rollback() }()

	if _, err := tx.Exec(`
		INSERT INTO sessions (id, cwd, name, timeline_id, task_id, parent_session, leaf_id, first_message, message_count, created_ms, updated_ms, header_json)
		VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
		ON CONFLICT(id) DO UPDATE SET
			name          = CASE WHEN excluded.name != '' THEN excluded.name ELSE sessions.name END,
			leaf_id       = CASE WHEN excluded.leaf_id != '' THEN excluded.leaf_id ELSE sessions.leaf_id END,
			first_message = CASE WHEN sessions.first_message = '' AND excluded.first_message != '' THEN excluded.first_message ELSE sessions.first_message END,
			message_count = CASE WHEN excluded.message_count > sessions.message_count THEN excluded.message_count ELSE sessions.message_count END,
			updated_ms    = excluded.updated_ms,
			header_json   = CASE WHEN excluded.header_json != '{}' THEN excluded.header_json ELSE sessions.header_json END
	`, meta.ID, meta.Cwd, meta.Name, meta.TimelineID, meta.TaskID, meta.ParentSession, meta.LeafID, meta.FirstMessage, meta.MessageCount, meta.CreatedMs, meta.UpdatedMs, meta.HeaderJSON); err != nil {
		return err
	}

	if _, err := tx.Exec(`
		INSERT OR REPLACE INTO session_entries (session_id, entry_id, parent_id, entry_type, timestamp_ms, payload_json)
		VALUES (?, ?, ?, ?, ?, ?)
	`, row.SessionID, row.EntryID, row.ParentID, row.EntryType, row.TimestampMs, row.PayloadJSON); err != nil {
		return err
	}

	if strings.TrimSpace(ftsText) != "" {
		docID := "msg:" + row.SessionID + ":" + row.EntryID
		if err := upsertFTSTx(tx, docID, "session", row.SessionID, ftsTitle, ftsText, now); err != nil {
			return err
		}
	}
	if journal != nil {
		if _, err := tx.Exec(insertJournalRecord, journal.SessionID, journal.RecordSeq, journal.PayloadJSON); err != nil {
			return err
		}
	}

	return tx.Commit()
}

// LoadSessionEntries loads all entries for a session in insertion order.
func (s *Store) LoadSessionEntries(sessionID string) ([]SessionEntryRow, error) {
	if s == nil {
		return nil, nil
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	rows, err := s.db.Query(`
		SELECT seq, session_id, entry_id, parent_id, entry_type, timestamp_ms, payload_json
		FROM session_entries WHERE session_id = ? ORDER BY seq ASC
	`, sessionID)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	var out []SessionEntryRow
	for rows.Next() {
		var r SessionEntryRow
		if err := rows.Scan(&r.Seq, &r.SessionID, &r.EntryID, &r.ParentID, &r.EntryType, &r.TimestampMs, &r.PayloadJSON); err != nil {
			return nil, err
		}
		out = append(out, r)
	}
	return out, rows.Err()
}

// DeleteSession atomically deletes a session, all its entries, its journal records, and its FTS entries.
func (s *Store) DeleteSession(sessionID string) error {
	if s == nil {
		return nil
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	tx, err := s.db.Begin()
	if err != nil {
		return err
	}
	defer func() { _ = tx.Rollback() }()

	if _, err := tx.Exec(`DELETE FROM journal_records WHERE session_id = ?`, sessionID); err != nil {
		return err
	}
	if _, err := tx.Exec(`DELETE FROM fts_index WHERE doc_id IN (SELECT doc_id FROM fts_docs WHERE session_id = ?)`, sessionID); err != nil {
		return err
	}
	if _, err := tx.Exec(`DELETE FROM fts_docs WHERE session_id = ?`, sessionID); err != nil {
		return err
	}
	if _, err := tx.Exec(`DELETE FROM session_ui_state WHERE session_id = ?`, sessionID); err != nil {
		return err
	}
	if _, err := tx.Exec(`DELETE FROM session_entries WHERE session_id = ?`, sessionID); err != nil {
		return err
	}
	if _, err := tx.Exec(`DELETE FROM sessions WHERE id = ?`, sessionID); err != nil {
		return err
	}
	return tx.Commit()
}

// ---- Turn/Step/ToolCall Journal Persistence (SQLite WAL replacement for .run.jsonl) ----

const insertJournalRecord = `INSERT INTO journal_records (session_id, record_seq, payload_json) VALUES (?, ?, ?)`

// AppendJournalRecord appends one immutable record. Duplicate sequences fail.
func (s *Store) AppendJournalRecord(sessionID string, recordSeq uint64, payload any) error {
	if s == nil {
		return nil
	}
	raw, err := json.Marshal(payload)
	if err != nil {
		return err
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	_, err = s.db.Exec(insertJournalRecord, sessionID, recordSeq, string(raw))
	return err
}

// LoadJournalRecords loads all journal records for sessionID ordered by record_seq ASC.
func (s *Store) LoadJournalRecords(sessionID string) ([]JournalRecordRow, error) {
	if s == nil {
		return nil, nil
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	rows, err := s.db.Query(`
		SELECT session_id, record_seq, payload_json
		FROM journal_records WHERE session_id = ? ORDER BY record_seq ASC
	`, sessionID)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	var out []JournalRecordRow
	for rows.Next() {
		var r JournalRecordRow
		if err := rows.Scan(&r.SessionID, &r.RecordSeq, &r.PayloadJSON); err != nil {
			return nil, err
		}
		out = append(out, r)
	}
	return out, rows.Err()
}

// ListJournalSessionIDs returns all session IDs that have durable journal records.
func (s *Store) ListJournalSessionIDs() ([]string, error) {
	if s == nil {
		return nil, nil
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	rows, err := s.db.Query(`SELECT DISTINCT session_id FROM journal_records ORDER BY session_id ASC`)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	var out []string
	for rows.Next() {
		var id string
		if err := rows.Scan(&id); err != nil {
			return nil, err
		}
		out = append(out, id)
	}
	return out, rows.Err()
}

// ---- Dual-Column CJK + English FTS5 Search Index (Session Transcripts + Markdown Memories) ----

// BuildCJKCharsColumn converts CJK runes into space-separated `uXXXX` tokens so SQLite FTS5
// matches Chinese/Japanese/Korean substrings accurately using pure Go stdlib.
func BuildCJKCharsColumn(text string) string {
	var b strings.Builder
	b.Grow(len(text) * 2)
	for _, r := range text {
		if isCJKRune(r) {
			if b.Len() > 0 {
				b.WriteByte(' ')
			}
			fmt.Fprintf(&b, "u%04x", r)
		}
	}
	return b.String()
}

func isCJKRune(r rune) bool {
	return unicode.Is(unicode.Han, r) || unicode.Is(unicode.Hiragana, r) || unicode.Is(unicode.Katakana, r) || unicode.Is(unicode.Hangul, r)
}

func upsertFTSTx(tx *sql.Tx, docID, source, sessionID, title, content string, nowMs int64) error {
	if _, err := tx.Exec(`DELETE FROM fts_index WHERE doc_id = ?`, docID); err != nil {
		return err
	}
	if _, err := tx.Exec(`
		INSERT INTO fts_docs (doc_id, source, session_id, title, content, updated_ms)
		VALUES (?, ?, ?, ?, ?, ?)
		ON CONFLICT(doc_id) DO UPDATE SET
			source = excluded.source,
			session_id = excluded.session_id,
			title = excluded.title,
			content = excluded.content,
			updated_ms = excluded.updated_ms
	`, docID, source, sessionID, title, content, nowMs); err != nil {
		return err
	}
	combined := strings.TrimSpace(title + "\n" + content)
	chars := BuildCJKCharsColumn(combined)
	_, err := tx.Exec(`INSERT INTO fts_index (doc_id, source, words, chars) VALUES (?, ?, ?, ?)`, docID, source, combined, chars)
	return err
}

// IndexDocument upserts a single document (e.g., Markdown memory note or transcript message) into FTS5.
func (s *Store) IndexDocument(docID, source, sessionID, title, content string) error {
	if s == nil || strings.TrimSpace(docID) == "" {
		return nil
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	tx, err := s.db.Begin()
	if err != nil {
		return err
	}
	defer func() { _ = tx.Rollback() }()
	if err := upsertFTSTx(tx, docID, source, sessionID, title, content, time.Now().UnixMilli()); err != nil {
		return err
	}
	return tx.Commit()
}

// DeleteIndexedDocument removes a document from the FTS5 index (e.g. when a memory topic is forgotten).
func (s *Store) DeleteIndexedDocument(docID string) error {
	if s == nil || strings.TrimSpace(docID) == "" {
		return nil
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	tx, err := s.db.Begin()
	if err != nil {
		return err
	}
	defer func() { _ = tx.Rollback() }()
	_, _ = tx.Exec(`DELETE FROM fts_index WHERE doc_id = ?`, docID)
	_, err = tx.Exec(`DELETE FROM fts_docs WHERE doc_id = ?`, docID)
	if err != nil {
		return err
	}
	return tx.Commit()
}

// SearchFTS performs dual-column English/CJK FTS5 search filtered by optional source ("session" | "memory" | "").
func (s *Store) SearchFTS(query, source string, limit int) ([]SearchHit, error) {
	if s == nil {
		return nil, nil
	}
	q := strings.TrimSpace(query)
	if q == "" {
		return nil, nil
	}
	if limit <= 0 {
		limit = 20
	}
	if limit > 100 {
		limit = 100
	}

	matchExpr := buildFTSQuery(q)
	if matchExpr == "" {
		return nil, nil
	}

	s.mu.Lock()
	defer s.mu.Unlock()

	var rows *sql.Rows
	var err error
	if source != "" {
		rows, err = s.db.Query(`
			SELECT d.doc_id, d.source, d.session_id, d.title, d.content, d.updated_ms, bm25(fts_index) AS score
			FROM fts_index
			JOIN fts_docs d ON d.doc_id = fts_index.doc_id
			WHERE fts_index MATCH ? AND d.source = ?
			ORDER BY score ASC, d.updated_ms DESC
			LIMIT ?
		`, matchExpr, source, limit)
	} else {
		rows, err = s.db.Query(`
			SELECT d.doc_id, d.source, d.session_id, d.title, d.content, d.updated_ms, bm25(fts_index) AS score
			FROM fts_index
			JOIN fts_docs d ON d.doc_id = fts_index.doc_id
			WHERE fts_index MATCH ?
			ORDER BY score ASC, d.updated_ms DESC
			LIMIT ?
		`, matchExpr, limit)
	}
	if err != nil {
		return nil, err
	}
	defer rows.Close()

	var hits []SearchHit
	for rows.Next() {
		var h SearchHit
		var content string
		if err := rows.Scan(&h.DocID, &h.Source, &h.SessionID, &h.Title, &content, &h.UpdatedMs, &h.Score); err != nil {
			return nil, err
		}
		h.Snippet = extractSnippet(content, q, 220)
		hits = append(hits, h)
	}
	return hits, rows.Err()
}

func buildFTSQuery(raw string) string {
	var parts []string
	// Extract ASCII/Latin words for the `words` column.
	var cur strings.Builder
	flushWord := func() {
		if cur.Len() > 0 {
			w := strings.ToLower(cur.String())
			parts = append(parts, `words:"`+strings.ReplaceAll(w, `"`, `""`)+`"`)
			cur.Reset()
		}
	}
	var cjkTokens []string
	for _, r := range raw {
		if isCJKRune(r) {
			flushWord()
			cjkTokens = append(cjkTokens, fmt.Sprintf("u%04x", r))
		} else if unicode.IsLetter(r) || unicode.IsDigit(r) || r == '_' {
			cur.WriteRune(r)
		} else {
			flushWord()
		}
	}
	flushWord()

	if len(cjkTokens) > 0 {
		// Phrase match on CJK characters for high precision, or single char match.
		parts = append(parts, `chars:"`+strings.Join(cjkTokens, " ")+`"`)
	}
	if len(parts) == 0 {
		return ""
	}
	return strings.Join(parts, " AND ")
}

func extractSnippet(content, query string, maxRunes int) string {
	runes := []rune(strings.TrimSpace(content))
	if len(runes) <= maxRunes {
		return string(runes)
	}
	lowContent := strings.ToLower(content)
	lowQuery := strings.ToLower(strings.TrimSpace(query))
	if idx := strings.Index(lowContent, lowQuery); idx >= 0 {
		rIdx := len([]rune(content[:idx]))
		start := rIdx - 40
		if start < 0 {
			start = 0
		}
		end := start + maxRunes
		if end > len(runes) {
			end = len(runes)
		}
		prefix := ""
		if start > 0 {
			prefix = "…"
		}
		suffix := ""
		if end < len(runes) {
			suffix = "…"
		}
		return prefix + string(runes[start:end]) + suffix
	}
	return string(runes[:maxRunes]) + "…"
}

// LazyStore defers opening xgbot.db until first access so startup stays instantaneous.
type LazyStore struct {
	path string
	mu   sync.Mutex
	s    *Store
	err  error
}

// NewLazyStore creates a lazily-opened SQLite WAL Store.
func NewLazyStore(dbPath string) *LazyStore {
	return &LazyStore{path: dbPath}
}

// Path returns the configured database path.
func (l *LazyStore) Path() string { return l.path }

// Get opens the database on first call and returns the shared *Store.
func (l *LazyStore) Get() (*Store, error) {
	l.mu.Lock()
	defer l.mu.Unlock()
	if l.s != nil || l.err != nil {
		return l.s, l.err
	}
	l.s, l.err = Open(l.path)
	return l.s, l.err
}

// Close closes the underlying Store if it was opened.
func (l *LazyStore) Close() error {
	l.mu.Lock()
	defer l.mu.Unlock()
	if l.s != nil {
		err := l.s.Close()
		l.s = nil
		return err
	}
	return nil
}
