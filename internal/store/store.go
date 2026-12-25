package store

import (
	"crypto/sha256"
	"database/sql"
	"encoding/hex"
	"fmt"
	"math"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"sync"
	"unicode"
	"unicode/utf8"

	"github.com/wuonhai/XGbot/internal/simdaccel"
	_ "modernc.org/sqlite"
)

const (
	// TombstoneTTLMs is the 14-day memory deletion tombstone retention period.
	TombstoneTTLMs int64 = 14 * 24 * 60 * 60 * 1000
)

// TranscriptDoc represents a single transcript message for bulk or live indexing.
type TranscriptDoc struct {
	MsgID     string `json:"msg_id"`
	SessionID string `json:"session_id"`
	Role      string `json:"role"`
	Content   string `json:"content"`
	CreatedMs int64  `json:"created_ms"`
}

// TranscriptHit is returned by SearchTranscripts.
type TranscriptHit struct {
	SessionID string  `json:"session_id"`
	Role      string  `json:"role"`
	Snippet   string  `json:"snippet"`
	Score     float64 `json:"score"`
}

// BunnySearchRequest configures 3-stage CJK FTS5 search with self-match exclusion.
type BunnySearchRequest struct {
	Query         string   `json:"query"`
	Limit         int      `json:"limit"`
	ExcludeMsgIDs []string `json:"exclude_msg_ids,omitempty"`
	BeforeMs      int64    `json:"before_ms,omitempty"`
	NowMs         int64    `json:"now_ms,omitempty"`
}

// BunnySearchHit is a time-decayed BM25 result from bunny_fts.
type BunnySearchHit struct {
	MsgID     string  `json:"msg_id"`
	SessionID string  `json:"session_id"`
	Role      string  `json:"role"`
	CreatedMs int64   `json:"created_ms"`
	Snippet   string  `json:"snippet"`
	CharCount int     `json:"char_count"`
	Stage     string  `json:"stage"`
	Score     float64 `json:"score"`
}

// RareWordPointer is a compact zero-sort rare-word recall pointer injected before a turn.
type RareWordPointer struct {
	Term      string `json:"term"`
	DF        int    `json:"df"`
	MsgID     string `json:"msg_id"`
	SessionID string `json:"session_id"`
	Snippet   string `json:"snippet"`
	Label     string `json:"label"` // includes （原文 N 字）
}

// ConversationTurn is returned by ConversationRead (skipping tool/card noise).
type ConversationTurn struct {
	MsgID     string `json:"msg_id"`
	SessionID string `json:"session_id"`
	Role      string `json:"role"`
	Content   string `json:"content"`
	CreatedMs int64  `json:"created_ms"`
}

// Store is a pure-Go zero-CGO WAL SQLite + dual-column CJK FTS5 store with
// serialized write connection, concurrent WAL reader pool, and cached prepared statements.
type Store struct {
	path    string
	writeDB *sql.DB
	readDB  *sql.DB
	writeMu sync.Mutex

	stmtUpsertSession *sql.Stmt
	stmtInsertMsg     *sql.Stmt
	stmtInsertFTS     *sql.Stmt
	stmtInsertBunny   *sql.Stmt
}

// LazyStore defers opening SQLite until the first actual DB operation so cold server
// startup and idle memory remain minimal.
type LazyStore struct {
	path string
	once sync.Once
	st   *Store
	err  error
}

// NewLazyStore creates a LazyStore pointing at dbPath without opening SQLite yet.
func NewLazyStore(dbPath string) *LazyStore {
	return &LazyStore{path: dbPath}
}

// Path returns the configured SQLite database file path.
func (l *LazyStore) Path() string { return l.path }

// Get opens (on first call) and returns the underlying Store.
func (l *LazyStore) Get() (*Store, error) {
	l.once.Do(func() {
		l.st, l.err = OpenStore(l.path)
	})
	return l.st, l.err
}

// Opened reports whether SQLite has been initialized yet.
func (l *LazyStore) Opened() bool {
	return l.st != nil
}

// Close closes the underlying Store if it was opened.
func (l *LazyStore) Close() error {
	if l.st != nil {
		return l.st.Close()
	}
	return nil
}

// OpenStore opens or creates the WAL SQLite database at dbPath and prepares statements.
func OpenStore(dbPath string) (*Store, error) {
	if dbPath != ":memory:" {
		if err := os.MkdirAll(filepath.Dir(dbPath), 0o755); err != nil {
			return nil, fmt.Errorf("store mkdir: %w", err)
		}
	}

	writerDSN := dbPath
	if dbPath != ":memory:" {
		if strings.Contains(dbPath, "?") {
			writerDSN = dbPath + "&_txlock=immediate"
		} else {
			writerDSN = dbPath + "?_txlock=immediate"
		}
	}
	writeDB, err := sql.Open("sqlite", writerDSN)
	if err != nil {
		return nil, fmt.Errorf("store open writer: %w", err)
	}
	writeDB.SetMaxOpenConns(1)
	writeDB.SetMaxIdleConns(1)

	pragmas := []string{
		// Alma store.go ordering: auto_vacuum MUST precede journal_mode=WAL on fresh DBs.
		"PRAGMA auto_vacuum=INCREMENTAL;",
		"PRAGMA journal_mode=WAL;",
		"PRAGMA synchronous=NORMAL;",
		"PRAGMA temp_store=MEMORY;",
		"PRAGMA cache_size=-4096;",
		"PRAGMA busy_timeout=5000;",
		"PRAGMA foreign_keys=ON;",
	}
	for _, p := range pragmas {
		if _, err := writeDB.Exec(p); err != nil {
			_ = writeDB.Close()
			return nil, fmt.Errorf("store pragma %q: %w", p, err)
		}
	}

	schema := `
CREATE TABLE IF NOT EXISTS sessions (
	id TEXT PRIMARY KEY,
	name TEXT NOT NULL DEFAULT '',
	created_at INTEGER NOT NULL,
	updated_at INTEGER NOT NULL,
	message_count INTEGER NOT NULL DEFAULT 0,
	first_message TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS messages (
	id INTEGER PRIMARY KEY AUTOINCREMENT,
	msg_id TEXT NOT NULL UNIQUE,
	session_id TEXT NOT NULL,
	role TEXT NOT NULL,
	content TEXT NOT NULL,
	created_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_messages_session_id ON messages(session_id, id);
CREATE INDEX IF NOT EXISTS idx_messages_created ON messages(created_ms);

CREATE VIRTUAL TABLE IF NOT EXISTS transcripts_fts USING fts5(
	session_id UNINDEXED,
	role UNINDEXED,
	content,
	tokenize='unicode61'
);
CREATE VIRTUAL TABLE IF NOT EXISTS bunny_fts USING fts5(
	msg_id UNINDEXED,
	session_id UNINDEXED,
	role UNINDEXED,
	created_ms UNINDEXED,
	words,
	chars,
	tokenize='unicode61'
);

CREATE TABLE IF NOT EXISTS memory_tombstones (
	key TEXT PRIMARY KEY,
	deleted_at_ms INTEGER NOT NULL,
	expires_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS audit_log (
	seq INTEGER PRIMARY KEY AUTOINCREMENT,
	ts_ms INTEGER NOT NULL,
	actor TEXT NOT NULL,
	action TEXT NOT NULL,
	payload TEXT NOT NULL,
	prev_hash TEXT NOT NULL,
	hash TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS kv_settings (
	key TEXT PRIMARY KEY,
	value TEXT NOT NULL,
	updated_ms INTEGER NOT NULL
);
`
	if _, err := writeDB.Exec(schema); err != nil {
		_ = writeDB.Close()
		return nil, fmt.Errorf("store schema: %w", err)
	}

	readDB := writeDB
	if dbPath != ":memory:" {
		rdb, err := sql.Open("sqlite", dbPath)
		if err == nil {
			rdb.SetMaxOpenConns(4)
			rdb.SetMaxIdleConns(4)
			_, _ = rdb.Exec("PRAGMA query_only=ON;")
			_, _ = rdb.Exec("PRAGMA temp_store=MEMORY;")
			_, _ = rdb.Exec("PRAGMA cache_size=-4096;")
			_, _ = rdb.Exec("PRAGMA busy_timeout=5000;")
			readDB = rdb
		}
	}

	s := &Store{
		path:    dbPath,
		writeDB: writeDB,
		readDB:  readDB,
	}
	if err := s.prepareStatements(); err != nil {
		_ = s.Close()
		return nil, err
	}
	return s, nil
}

func (s *Store) prepareStatements() error {
	var err error
	s.stmtUpsertSession, err = s.writeDB.Prepare(`
INSERT INTO sessions(id, name, created_at, updated_at, message_count, first_message)
VALUES (?, ?, ?, ?, ?, ?)
ON CONFLICT(id) DO UPDATE SET
	updated_at = excluded.updated_at,
	message_count = sessions.message_count + excluded.message_count,
	first_message = CASE WHEN sessions.first_message = '' THEN excluded.first_message ELSE sessions.first_message END`)
	if err != nil {
		return err
	}
	s.stmtInsertMsg, err = s.writeDB.Prepare(`
INSERT OR REPLACE INTO messages(msg_id, session_id, role, content, created_ms)
VALUES (?, ?, ?, ?, ?)`)
	if err != nil {
		return err
	}
	s.stmtInsertFTS, err = s.writeDB.Prepare(`
INSERT INTO transcripts_fts(session_id, role, content) VALUES (?, ?, ?)`)
	if err != nil {
		return err
	}
	s.stmtInsertBunny, err = s.writeDB.Prepare(`
INSERT INTO bunny_fts(msg_id, session_id, role, created_ms, words, chars) VALUES (?, ?, ?, ?, ?, ?)`)
	return err
}

// Close shuts down prepared statements and both reader/writer connection pools.
func (s *Store) Close() error {
	s.writeMu.Lock()
	defer s.writeMu.Unlock()
	for _, st := range []*sql.Stmt{s.stmtUpsertSession, s.stmtInsertMsg, s.stmtInsertFTS, s.stmtInsertBunny} {
		if st != nil {
			_ = st.Close()
		}
	}
	if s.readDB != nil && s.readDB != s.writeDB {
		_ = s.readDB.Close()
	}
	if s.writeDB != nil {
		return s.writeDB.Close()
	}
	return nil
}

// AppendMessage inserts a single message and updates both FTS5 indexes inside one transaction.
func (s *Store) AppendMessage(doc TranscriptDoc) error {
	s.writeMu.Lock()
	defer s.writeMu.Unlock()

	tx, err := s.writeDB.Begin()
	if err != nil {
		return err
	}
	defer func() { _ = tx.Rollback() }()

	if _, err := tx.Stmt(s.stmtUpsertSession).Exec(doc.SessionID, "", doc.CreatedMs, doc.CreatedMs, 1, truncateSnippet(doc.Content, 120)); err != nil {
		return err
	}
	if _, err := tx.Stmt(s.stmtInsertMsg).Exec(doc.MsgID, doc.SessionID, doc.Role, doc.Content, doc.CreatedMs); err != nil {
		return err
	}
	if doc.Role != "tool" && doc.Role != "card" {
		if _, err := tx.Stmt(s.stmtInsertFTS).Exec(doc.SessionID, doc.Role, doc.Content); err != nil {
			return err
		}
		chars := simdaccel.BuildCJKCharsColumn(doc.Content)
		if _, err := tx.Stmt(s.stmtInsertBunny).Exec(doc.MsgID, doc.SessionID, doc.Role, doc.CreatedMs, doc.Content, chars); err != nil {
			return err
		}
	}
	return tx.Commit()
}

// AppendTurnPair atomically persists both user and assistant messages and indexes them in FTS5.
func (s *Store) AppendTurnPair(sessionID, userMsgID, userText, asstMsgID, asstText string, nowMs int64) error {
	s.writeMu.Lock()
	defer s.writeMu.Unlock()

	tx, err := s.writeDB.Begin()
	if err != nil {
		return err
	}
	defer func() { _ = tx.Rollback() }()

	if _, err := tx.Stmt(s.stmtUpsertSession).Exec(sessionID, "", nowMs, nowMs, 2, truncateSnippet(userText, 120)); err != nil {
		return err
	}
	insMsg := tx.Stmt(s.stmtInsertMsg)
	insFTS := tx.Stmt(s.stmtInsertFTS)
	insBunny := tx.Stmt(s.stmtInsertBunny)

	if _, err := insMsg.Exec(userMsgID, sessionID, "user", userText, nowMs); err != nil {
		return err
	}
	if _, err := insFTS.Exec(sessionID, "user", userText); err != nil {
		return err
	}
	if _, err := insBunny.Exec(userMsgID, sessionID, "user", nowMs, userText, simdaccel.BuildCJKCharsColumn(userText)); err != nil {
		return err
	}

	if _, err := insMsg.Exec(asstMsgID, sessionID, "assistant", asstText, nowMs+1); err != nil {
		return err
	}
	if _, err := insFTS.Exec(sessionID, "assistant", asstText); err != nil {
		return err
	}
	if _, err := insBunny.Exec(asstMsgID, sessionID, "assistant", nowMs+1, asstText, simdaccel.BuildCJKCharsColumn(asstText)); err != nil {
		return err
	}

	return tx.Commit()
}

// BulkIndexTranscripts indexes a slice of documents inside a single high-throughput transaction.
func (s *Store) BulkIndexTranscripts(docs []TranscriptDoc) error {
	if len(docs) == 0 {
		return nil
	}
	s.writeMu.Lock()
	defer s.writeMu.Unlock()

	tx, err := s.writeDB.Begin()
	if err != nil {
		return err
	}
	defer func() { _ = tx.Rollback() }()

	insMsg := tx.Stmt(s.stmtInsertMsg)
	insFTS := tx.Stmt(s.stmtInsertFTS)
	insBunny := tx.Stmt(s.stmtInsertBunny)

	charsBuf := make([]byte, 0, 256)
	for i := range docs {
		d := &docs[i]
		if _, err := insMsg.Exec(d.MsgID, d.SessionID, d.Role, d.Content, d.CreatedMs); err != nil {
			return err
		}
		if d.Role == "tool" || d.Role == "card" {
			continue
		}
		if _, err := insFTS.Exec(d.SessionID, d.Role, d.Content); err != nil {
			return err
		}
		charsBuf = simdaccel.BuildCJKCharsColumnAppend(charsBuf[:0], []byte(d.Content))
		if _, err := insBunny.Exec(d.MsgID, d.SessionID, d.Role, d.CreatedMs, d.Content, string(charsBuf)); err != nil {
			return err
		}
	}
	return tx.Commit()
}

// SearchTranscripts queries transcripts_fts via BM25 ranking.
func (s *Store) SearchTranscripts(query string, limit int) ([]TranscriptHit, error) {
	if limit <= 0 {
		limit = 20
	}
	if limit > 200 {
		limit = 200
	}
	terms := extractWordTerms(query)
	if len(terms) == 0 {
		// Try CJK fallback via bunny_fts.
		bhits, err := s.SearchBunnyTranscripts(BunnySearchRequest{Query: query, Limit: limit})
		if err != nil {
			return nil, err
		}
		out := make([]TranscriptHit, 0, len(bhits))
		for _, h := range bhits {
			out = append(out, TranscriptHit{
				SessionID: h.SessionID,
				Role:      h.Role,
				Snippet:   h.Snippet,
				Score:     h.Score,
			})
		}
		return out, nil
	}
	ftsQuery := strings.Join(quoteFTSTerms(terms), " AND ")
	rows, err := s.readDB.Query(`
SELECT session_id, role, snippet(transcripts_fts, 2, '[', ']', '...', 18), -bm25(transcripts_fts)
FROM transcripts_fts
WHERE transcripts_fts MATCH ?
ORDER BY bm25(transcripts_fts)
LIMIT ?`, ftsQuery, limit)
	if err != nil {
		return nil, err
	}
	defer rows.Close()

	var hits []TranscriptHit
	for rows.Next() {
		var h TranscriptHit
		if err := rows.Scan(&h.SessionID, &h.Role, &h.Snippet, &h.Score); err != nil {
			return nil, err
		}
		hits = append(hits, h)
	}
	if len(hits) == 0 {
		// Fallback to CJK / relaxed bunny search so Chinese queries always succeed.
		bhits, err := s.SearchBunnyTranscripts(BunnySearchRequest{Query: query, Limit: limit})
		if err != nil {
			return nil, err
		}
		for _, h := range bhits {
			hits = append(hits, TranscriptHit{
				SessionID: h.SessionID,
				Role:      h.Role,
				Snippet:   h.Snippet,
				Score:     h.Score,
			})
		}
	}
	return hits, nil
}

// SearchBunnyTranscripts executes Bunny's 3-stage FTS5 retrieval:
//  1. Strict AND on `words`
//  2. Relaxed OR on `words`
//  3. CJK `chars` (`uXXXX` tokens built with AVX2 SIMD)
// Applies 30-day time-decayed BM25 scoring and excludes self-matching messages (`exclude_msg_ids` / `before_ms`).
func (s *Store) SearchBunnyTranscripts(req BunnySearchRequest) ([]BunnySearchHit, error) {
	limit := req.Limit
	if limit <= 0 {
		limit = 10
	}
	if limit > 100 {
		limit = 100
	}
	excludeSet := make(map[string]struct{}, len(req.ExcludeMsgIDs))
	for _, id := range req.ExcludeMsgIDs {
		if id != "" {
			excludeSet[id] = struct{}{}
		}
	}

	runStage := func(stageName, matchExpr string) ([]BunnySearchHit, error) {
		if matchExpr == "" {
			return nil, nil
		}
		fetchLimit := limit*3 + len(excludeSet)
		if fetchLimit < 24 {
			fetchLimit = 24
		}
		var rows *sql.Rows
		var err error
		if req.BeforeMs > 0 {
			rows, err = s.readDB.Query(`
SELECT msg_id, session_id, role, created_ms, words, -bm25(bunny_fts)
FROM bunny_fts
WHERE bunny_fts MATCH ? AND created_ms < ?
ORDER BY bm25(bunny_fts)
LIMIT ?`, matchExpr, req.BeforeMs, fetchLimit)
		} else {
			rows, err = s.readDB.Query(`
SELECT msg_id, session_id, role, created_ms, words, -bm25(bunny_fts)
FROM bunny_fts
WHERE bunny_fts MATCH ?
ORDER BY bm25(bunny_fts)
LIMIT ?`, matchExpr, fetchLimit)
		}
		if err != nil {
			return nil, err
		}
		defer rows.Close()

		var out []BunnySearchHit
		for rows.Next() {
			var msgID, sessID, role, words string
			var createdMs int64
			var rawScore float64
			if err := rows.Scan(&msgID, &sessID, &role, &createdMs, &words, &rawScore); err != nil {
				return nil, err
			}
			if _, skip := excludeSet[msgID]; skip {
				continue
			}
			if rawScore < 0.001 {
				rawScore = 0.001
			}
			score := rawScore
			if req.NowMs > 0 && createdMs > 0 && req.NowMs > createdMs {
				ageDays := float64(req.NowMs-createdMs) / (24.0 * 3600.0 * 1000.0)
				score = rawScore / (1.0 + ageDays/30.0)
			}
			out = append(out, BunnySearchHit{
				MsgID:     msgID,
				SessionID: sessID,
				Role:      role,
				CreatedMs: createdMs,
				Snippet:   truncateSnippet(words, 220),
				CharCount: simdaccel.CountUTF8RunesString(words),
				Stage:     stageName,
				Score:     math.Round(score*10000) / 10000,
			})
		}
		sort.Slice(out, func(i, j int) bool {
			return out[i].Score > out[j].Score
		})
		if len(out) > limit {
			out = out[:limit]
		}
		return out, nil
	}

	wordTerms := extractWordTerms(req.Query)
	if len(wordTerms) > 0 {
		quoted := quoteFTSTerms(wordTerms)
		andExpr := "words:(" + strings.Join(quoted, " AND ") + ")"
		hits, err := runStage("words_and", andExpr)
		if err == nil && len(hits) > 0 {
			return hits, nil
		}
		if len(quoted) > 1 {
			orExpr := "words:(" + strings.Join(quoted, " OR ") + ")"
			hits, err = runStage("words_or", orExpr)
			if err == nil && len(hits) > 0 {
				return hits, nil
			}
		}
	}

	cjkTokens := strings.Fields(simdaccel.BuildCJKCharsColumn(req.Query))
	if len(cjkTokens) > 0 {
		if len(cjkTokens) > 12 {
			cjkTokens = cjkTokens[:12]
		}
		cjkAnd := "chars:(" + strings.Join(cjkTokens, " AND ") + ")"
		hits, err := runStage("cjk_chars_and", cjkAnd)
		if err == nil && len(hits) > 0 {
			return hits, nil
		}
		if len(cjkTokens) > 1 {
			cjkOr := "chars:(" + strings.Join(cjkTokens, " OR ") + ")"
			hits, err = runStage("cjk_chars_or", cjkOr)
			if err == nil && len(hits) > 0 {
				return hits, nil
			}
		}
	}
	return []BunnySearchHit{}, nil
}

// PrecheckRareWords implements Bunny's zero-sort rare-word precheck:
// extracts <= 12 candidate terms, checks DF in [1..5] using `LIMIT 6` (zero global sort),
// and returns <= 3 compact pointers (<= 400 tokens total) with `（原文 N 字）`.
func (s *Store) PrecheckRareWords(prompt string, excludeMsgIDs []string, beforeMs int64) ([]RareWordPointer, error) {
	excludeSet := make(map[string]struct{}, len(excludeMsgIDs))
	for _, id := range excludeMsgIDs {
		if id != "" {
			excludeSet[id] = struct{}{}
		}
	}

	type candidate struct {
		display   string
		matchExpr string
	}
	seen := make(map[string]struct{})
	var cands []candidate

	// Extract ASCII rare identifiers (len >= 4) and CJK 2-4 char chunks.
	for _, term := range extractWordTerms(prompt) {
		if len(term) < 4 {
			continue
		}
		low := strings.ToLower(term)
		if isStopWord(low) {
			continue
		}
		if _, ok := seen[low]; ok {
			continue
		}
		seen[low] = struct{}{}
		cands = append(cands, candidate{
			display:   term,
			matchExpr: `words:"` + escapeFTS(term) + `"`,
		})
		if len(cands) >= 12 {
			break
		}
	}
	if len(cands) < 12 {
		for _, chunk := range extractCJKChunks(prompt) {
			if _, ok := seen[chunk]; ok {
				continue
			}
			cjkToks := strings.Fields(simdaccel.BuildCJKCharsColumn(chunk))
			if len(cjkToks) < 2 {
				continue
			}
			if len(cjkToks) > 4 {
				cjkToks = cjkToks[:4]
			}
			seen[chunk] = struct{}{}
			cands = append(cands, candidate{
				display:   chunk,
				matchExpr: "chars:(" + strings.Join(cjkToks, " AND ") + ")",
			})
			if len(cands) >= 12 {
				break
			}
		}
	}

	var pointers []RareWordPointer
	seenMsg := make(map[string]struct{})
	totalTokens := 0

	for _, c := range cands {
		if len(pointers) >= 3 || totalTokens >= 380 {
			break
		}
		// Zero-sort DF check: LIMIT 6 stops SQLite as soon as 6 rows match (DF >= 6 is too common).
		var rows *sql.Rows
		var err error
		if beforeMs > 0 {
			rows, err = s.readDB.Query(`
SELECT msg_id, session_id, words
FROM bunny_fts
WHERE bunny_fts MATCH ? AND created_ms < ?
LIMIT 6`, c.matchExpr, beforeMs)
		} else {
			rows, err = s.readDB.Query(`
SELECT msg_id, session_id, words
FROM bunny_fts
WHERE bunny_fts MATCH ?
LIMIT 6`, c.matchExpr)
		}
		if err != nil {
			continue
		}

		var matched []struct {
			msgID, sessID, words string
		}
		for rows.Next() {
			var mid, sid, w string
			if scanErr := rows.Scan(&mid, &sid, &w); scanErr == nil {
				if _, skip := excludeSet[mid]; !skip {
					matched = append(matched, struct{ msgID, sessID, words string }{mid, sid, w})
				}
			}
		}
		_ = rows.Close()

		df := len(matched)
		if df < 1 || df > 5 {
			continue
		}
		first := matched[0]
		if _, dup := seenMsg[first.msgID]; dup {
			continue
		}
		seenMsg[first.msgID] = struct{}{}
		charCount := simdaccel.CountUTF8RunesString(first.words)
		snip := truncateSnippet(first.words, 160)
		label := fmt.Sprintf("[%s | df=%d] %s（原文 %d 字）", c.display, df, snip, charCount)
		toks := simdaccel.EstimateTokens(label)
		if totalTokens+toks > 400 && len(pointers) > 0 {
			break
		}
		totalTokens += toks
		pointers = append(pointers, RareWordPointer{
			Term:      c.display,
			DF:        df,
			MsgID:     first.msgID,
			SessionID: first.sessID,
			Snippet:   snip,
			Label:     label,
		})
	}
	if pointers == nil {
		pointers = []RareWordPointer{}
	}
	return pointers, nil
}

// ConversationRead returns `around` conversational turns before and after anchorMsgID
// within sessionID, skipping `tool` and `card` noise so user vetoes retain 100% recall.
func (s *Store) ConversationRead(sessionID, anchorMsgID string, around int) ([]ConversationTurn, error) {
	if around <= 0 {
		around = 3
	}
	if around > 20 {
		around = 20
	}
	rows, err := s.readDB.Query(`
SELECT msg_id, session_id, role, content, created_ms
FROM messages
WHERE session_id = ? AND role NOT IN ('tool', 'card')
ORDER BY id ASC`, sessionID)
	if err != nil {
		return nil, err
	}
	defer rows.Close()

	var all []ConversationTurn
	anchorIdx := -1
	for rows.Next() {
		var t ConversationTurn
		if err := rows.Scan(&t.MsgID, &t.SessionID, &t.Role, &t.Content, &t.CreatedMs); err != nil {
			return nil, err
		}
		if t.MsgID == anchorMsgID {
			anchorIdx = len(all)
		}
		all = append(all, t)
	}
	if len(all) == 0 {
		return []ConversationTurn{}, nil
	}
	if anchorIdx < 0 {
		start := len(all) - around*2
		if start < 0 {
			start = 0
		}
		return all[start:], nil
	}
	start := anchorIdx - around
	if start < 0 {
		start = 0
	}
	end := anchorIdx + around + 1
	if end > len(all) {
		end = len(all)
	}
	return all[start:end], nil
}

// RecordTombstone records a 14-day deletion tombstone for a forgotten memory key.
func (s *Store) RecordTombstone(key string, nowMs int64) error {
	s.writeMu.Lock()
	defer s.writeMu.Unlock()
	_, err := s.writeDB.Exec(`
INSERT INTO memory_tombstones(key, deleted_at_ms, expires_at_ms)
VALUES (?, ?, ?)
ON CONFLICT(key) DO UPDATE SET deleted_at_ms = excluded.deleted_at_ms, expires_at_ms = excluded.expires_at_ms`,
		key, nowMs, nowMs+TombstoneTTLMs)
	return err
}

// IsTombstoned reports whether key is currently protected by an active (unexpired) tombstone.
func (s *Store) IsTombstoned(key string, nowMs int64) (bool, error) {
	var exp int64
	err := s.readDB.QueryRow(`SELECT expires_at_ms FROM memory_tombstones WHERE key = ?`, key).Scan(&exp)
	if err == sql.ErrNoRows {
		return false, nil
	}
	if err != nil {
		return false, err
	}
	return nowMs < exp, nil
}

// AppendAudit appends a SHA-256 hash-chained audit record.
func (s *Store) AppendAudit(tsMs int64, actor, action, payload string) (string, error) {
	s.writeMu.Lock()
	defer s.writeMu.Unlock()

	var prevHash string
	err := s.writeDB.QueryRow(`SELECT hash FROM audit_log ORDER BY seq DESC LIMIT 1`).Scan(&prevHash)
	if err == sql.ErrNoRows {
		prevHash = "genesis"
	} else if err != nil {
		return "", err
	}
	raw := fmt.Sprintf("%d|%s|%s|%s|%s", tsMs, actor, action, payload, prevHash)
	sum := sha256.Sum256([]byte(raw))
	hash := hex.EncodeToString(sum[:])
	_, err = s.writeDB.Exec(`
INSERT INTO audit_log(ts_ms, actor, action, payload, prev_hash, hash)
VALUES (?, ?, ?, ?, ?, ?)`, tsMs, actor, action, payload, prevHash, hash)
	return hash, err
}

// VerifyAuditChain validates every SHA-256 link in audit_log.
func (s *Store) VerifyAuditChain() (int, bool, error) {
	rows, err := s.readDB.Query(`SELECT ts_ms, actor, action, payload, prev_hash, hash FROM audit_log ORDER BY seq ASC`)
	if err != nil {
		return 0, false, err
	}
	defer rows.Close()

	expectedPrev := "genesis"
	count := 0
	for rows.Next() {
		var tsMs int64
		var actor, action, payload, prevHash, hash string
		if err := rows.Scan(&tsMs, &actor, &action, &payload, &prevHash, &hash); err != nil {
			return count, false, err
		}
		if prevHash != expectedPrev {
			return count, false, nil
		}
		raw := fmt.Sprintf("%d|%s|%s|%s|%s", tsMs, actor, action, payload, prevHash)
		sum := sha256.Sum256([]byte(raw))
		if hex.EncodeToString(sum[:]) != hash {
			return count, false, nil
		}
		expectedPrev = hash
		count++
	}
	return count, true, nil
}

// CountIndexedMessages returns the total indexed messages in bunny_fts.
func (s *Store) CountIndexedMessages() (int, error) {
	var n int
	err := s.readDB.QueryRow(`SELECT COUNT(*) FROM bunny_fts`).Scan(&n)
	return n, err
}

func truncateSnippet(s string, maxRunes int) string {
	s = strings.TrimSpace(strings.ReplaceAll(s, "\n", " "))
	if utf8.RuneCountInString(s) <= maxRunes {
		return s
	}
	var b strings.Builder
	b.Grow(maxRunes * 2)
	n := 0
	for _, r := range s {
		if n >= maxRunes {
			break
		}
		b.WriteRune(r)
		n++
	}
	b.WriteString("...")
	return b.String()
}

func escapeFTS(t string) string {
	return strings.ReplaceAll(t, `"`, `""`)
}

func quoteFTSTerms(terms []string) []string {
	out := make([]string, 0, len(terms))
	for _, t := range terms {
		out = append(out, `"`+escapeFTS(t)+`"`)
	}
	return out
}

func extractWordTerms(q string) []string {
	var terms []string
	var cur strings.Builder
	flush := func() {
		if cur.Len() > 0 {
			terms = append(terms, cur.String())
			cur.Reset()
		}
	}
	for _, r := range q {
		if unicode.IsLetter(r) && r < 0x2E80 || unicode.IsDigit(r) || r == '_' || r == '-' {
			cur.WriteRune(r)
		} else {
			flush()
		}
	}
	flush()
	return terms
}

func extractCJKChunks(q string) []string {
	var chunks []string
	var cur strings.Builder
	flush := func() {
		if cur.Len() > 0 {
			chunks = append(chunks, cur.String())
			cur.Reset()
		}
	}
	for _, r := range q {
		if (r >= 0x4E00 && r <= 0x9FFF) || (r >= 0x3400 && r <= 0x4DBF) {
			cur.WriteRune(r)
		} else {
			flush()
		}
	}
	flush()
	return chunks
}

func isStopWord(w string) bool {
	switch w {
	case "that", "this", "with", "from", "have", "what", "when", "where", "which", "about", "there", "their", "would", "could", "should", "please", "into", "then", "than", "just", "like", "more", "some", "also", "only":
		return true
	}
	return false
}
