package server

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"sync"
	"time"
	"unicode"
	"unicode/utf8"

	"github.com/google/uuid"
	"github.com/wuonhai/XGbot/internal/agent"
	"github.com/wuonhai/XGbot/internal/ai"
	"github.com/wuonhai/XGbot/internal/store"
)

var sensitiveMemorySubstrings = []string{
	"api_key", "apikey", "api-key", "secret_key", "secret-key", "private_key",
	"access_token", "refresh_token", "bearer ", "sk-", "ghp_", "gho_", "xoxb-", "xoxp-",
	"-----begin ", "password=", "passwd=", "密码是", "密码为", "秘钥", "密钥",
}

func normalizeMemoryWhitespace(s string) string {
	return strings.ToLower(strings.Join(strings.Fields(s), " "))
}

func memoryTerms(norm string) map[string]struct{} {
	out := make(map[string]struct{})
	words := strings.FieldsFunc(norm, func(r rune) bool {
		return !unicode.IsLetter(r) && !unicode.IsDigit(r)
	})
	for _, w := range words {
		if w == "" {
			continue
		}
		ascii := true
		for i := 0; i < len(w); i++ {
			if w[i] >= 0x80 {
				ascii = false
				break
			}
		}
		if ascii {
			if len(w) > 1 {
				out[w] = struct{}{}
			}
		} else {
			runes := []rune(w)
			if len(runes) == 1 {
				out[string(runes)] = struct{}{}
			}
			for i := 0; i+1 < len(runes); i++ {
				out[string(runes[i:i+2])] = struct{}{}
			}
		}
	}
	return out
}

func intersectCount(a, b map[string]struct{}) int {
	if len(a) == 0 || len(b) == 0 {
		return 0
	}
	if len(a) > len(b) {
		a, b = b, a
	}
	n := 0
	for k := range a {
		if _, ok := b[k]; ok {
			n++
		}
	}
	return n
}

const (
	MemoryIndexMaxLines              = 120
	MemoryIndexMaxBytes              = 8 * 1024
	MemoryNoteMaxContentRunes        = 8_000
	MemoryObservationMaxRunes        = 600
	MemoryTombstoneTTLMs             = int64(14 * 24 * time.Hour / time.Millisecond)
	MemoryConsolidateMinPending      = 10
	MemoryConsolidateMaxPendingAgeMs = int64(24 * time.Hour / time.Millisecond)
	MemoryColdTopicMaxUnusedDays     = 60
	ConsolidationLogMaxRuns          = 30
)

// ErrMemoryTombstoned indicates an automated write was skipped because the user
// explicitly forgot this topic within the 14-day cooldown window.
var ErrMemoryTombstoned = errors.New("memory topic was recently forgotten by user")

// MemoryNote represents a single curated topic page under <sessions_dir>/memory/topics/<slug>.md.
// Only Stage 2 Consolidation commits curated topics (single-writer isolation).
type MemoryNote struct {
	Slug          string   `json:"slug"`
	Title         string   `json:"title"`
	Summary       string   `json:"summary"`
	Content       string   `json:"content"`
	UpdatedAt     int64    `json:"updatedAt"`
	UsageCount    int      `json:"usageCount"`
	LastUsedAt    int64    `json:"lastUsedAt,omitempty"`
	Evidence      []string `json:"evidence,omitempty"`
	SourceSession string   `json:"sourceSession,omitempty"`
	Origin        string   `json:"origin,omitempty"` // consolidation | user
}

// MemoryObservation represents one append-only Stage 1 capture observation or
// explicit user remember/forget/correct note sitting in <sessions_dir>/memory/inbox/.
type MemoryObservation struct {
	ID        string   `json:"id"`
	Kind      string   `json:"kind"`   // capture | user_note
	Action    string   `json:"action"` // remember | forget | correct
	Statement string   `json:"statement"`
	TopicHint string   `json:"topicHint,omitempty"`
	Keywords  []string `json:"keywords,omitempty"`
	SessionID string   `json:"sessionId,omitempty"`
	CreatedAt int64    `json:"createdAt"`
}

type memoryTombstone struct {
	Slug      string `json:"slug"`
	TitleNorm string `json:"titleNorm"`
	DeletedAt int64  `json:"deletedAt"`
	ExpiresAt int64  `json:"expiresAt"`
}

// ConsolidationChange records one auditable topic operation applied during Stage 2.
type ConsolidationChange struct {
	Action   string   `json:"action"` // created | updated | merged | deleted | archived_cold | skipped_tombstone
	Slug     string   `json:"slug"`
	Title    string   `json:"title,omitempty"`
	Reason   string   `json:"reason,omitempty"`
	Evidence []string `json:"evidence,omitempty"`
}

// ConsolidationRun records one completed Stage 2 consolidation pass.
type ConsolidationRun struct {
	ID                   string                `json:"id"`
	At                   int64                 `json:"at"`
	Trigger              string                `json:"trigger"` // manual | threshold | startup
	ObservationsConsumed int                   `json:"observationsConsumed"`
	Created              int                   `json:"created"`
	Updated              int                   `json:"updated"`
	Merged               int                   `json:"merged"`
	Deleted              int                   `json:"deleted"`
	ColdArchived         int                   `json:"coldArchived"`
	SkippedTombstones    int                   `json:"skippedTombstones"`
	Summary              string                `json:"summary"`
	Changes              []ConsolidationChange `json:"changes,omitempty"`
}

// ConsolidationEligibility reports whether background Stage 2 consolidation should run.
type ConsolidationEligibility struct {
	Eligible           bool   `json:"eligible"`
	Reason             string `json:"reason"`
	PendingCount       int    `json:"pendingCount"`
	UserNoteCount      int    `json:"userNoteCount"`
	OldestPendingAgeMs int64  `json:"oldestPendingAgeMs"`
}

// ConsolidationState persists Stage 2 audit history in <sessions_dir>/memory/state.json.
type ConsolidationState struct {
	LastConsolidatedAt int64              `json:"lastConsolidatedAt"`
	Runs               []ConsolidationRun `json:"runs"`
}

// MemoryNoteStore manages the single-writer v2 memory tree:
//   - inbox/:   append-only Stage 1 observations & explicit user notes
//   - topics/:  curated per-topic Markdown files (written ONLY by Stage 2 consolidation)
//   - archive/: processed inbox observations & pruned cold topics
//   - MEMORY.md: bounded generated index frozen into new sessions' first-turn prefix
type MemoryNoteStore struct {
	mu  sync.Mutex
	dir string
	fts *store.LazyStore
}

// OpenMemoryNoteStore initializes <sessions_dir>/memory/{topics,inbox,archive} and migrates legacy root notes.
func OpenMemoryNoteStore(sessionsDir string) (*MemoryNoteStore, error) {
	dir := filepath.Join(sessionsDir, "memory")
	for _, sub := range []string{"", "topics", "inbox", "archive", filepath.Join("archive", "topics")} {
		if err := os.MkdirAll(filepath.Join(dir, sub), 0o700); err != nil {
			return nil, err
		}
	}
	s := &MemoryNoteStore{dir: dir}
	s.mu.Lock()
	defer s.mu.Unlock()
	s.migrateLegacyRootNotesLocked()
	_ = s.rebuildIndexLocked()
	return s, nil
}

// SetStore attaches the shared SQLite WAL LazyStore for rebuildable FTS5 indexing of Markdown topics.
func (s *MemoryNoteStore) SetStore(st *store.LazyStore) {
	if s == nil {
		return
	}
	s.mu.Lock()
	s.fts = st
	s.mu.Unlock()
}

// SyncFTS rebuilds the FTS5 index entries for all Markdown topic pages currently on disk.
func (s *MemoryNoteStore) SyncFTS() {
	if s == nil {
		return
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.fts == nil {
		return
	}
	st, err := s.fts.Get()
	if err != nil || st == nil {
		return
	}
	for _, note := range s.listTopicsLocked() {
		_ = st.IndexDocument("mem:"+note.Slug, "memory", note.SourceSession, note.Title, note.Summary+"\n"+note.Content)
	}
}

func (s *MemoryNoteStore) indexTopicLocked(note MemoryNote) {
	if s.fts == nil {
		return
	}
	if st, err := s.fts.Get(); err == nil && st != nil {
		_ = st.IndexDocument("mem:"+note.Slug, "memory", note.SourceSession, note.Title, note.Summary+"\n"+note.Content)
	}
}

func (s *MemoryNoteStore) deleteTopicFTSLocked(slug string) {
	if s.fts == nil {
		return
	}
	if st, err := s.fts.Get(); err == nil && st != nil {
		_ = st.DeleteIndexedDocument("mem:" + slug)
	}
}

// Dir returns the root memory directory.
func (s *MemoryNoteStore) Dir() string { return s.dir }

func (s *MemoryNoteStore) topicsDir() string        { return filepath.Join(s.dir, "topics") }
func (s *MemoryNoteStore) inboxDir() string         { return filepath.Join(s.dir, "inbox") }
func (s *MemoryNoteStore) archiveDir() string       { return filepath.Join(s.dir, "archive") }
func (s *MemoryNoteStore) archiveTopicsDir() string { return filepath.Join(s.dir, "archive", "topics") }
func (s *MemoryNoteStore) memoryIndexPath() string  { return filepath.Join(s.dir, "MEMORY.md") }
func (s *MemoryNoteStore) tombstonesPath() string   { return filepath.Join(s.dir, ".tombstones.json") }
func (s *MemoryNoteStore) statePath() string        { return filepath.Join(s.dir, "state.json") }
func (s *MemoryNoteStore) topicPath(slug string) string {
	return filepath.Join(s.topicsDir(), slug+".md")
}

// migrateLegacyRootNotesLocked moves any pre-v2 root <slug>.md files into topics/.
func (s *MemoryNoteStore) migrateLegacyRootNotesLocked() {
	entries, err := os.ReadDir(s.dir)
	if err != nil {
		return
	}
	for _, de := range entries {
		name := de.Name()
		if de.IsDir() || !strings.HasSuffix(name, ".md") {
			continue
		}
		if strings.EqualFold(name, "MEMORY.md") {
			continue
		}
		if strings.EqualFold(name, "INDEX.md") {
			_ = os.Remove(filepath.Join(s.dir, name))
			continue
		}
		src := filepath.Join(s.dir, name)
		dst := filepath.Join(s.topicsDir(), name)
		if _, err := os.Stat(dst); os.IsNotExist(err) {
			_ = os.Rename(src, dst)
		} else {
			_ = os.Remove(src)
		}
	}
}

// SanitizeMemorySlug normalizes a slug into a safe filename stem (ASCII + CJK).
func SanitizeMemorySlug(raw string) string {
	raw = strings.TrimSpace(strings.TrimSuffix(raw, ".md"))
	var b strings.Builder
	prevDash := false
	for _, r := range raw {
		switch {
		case unicode.IsLetter(r) || unicode.IsDigit(r):
			b.WriteRune(unicode.ToLower(r))
			prevDash = false
		case r == '-' || r == '_' || unicode.IsSpace(r) || r == '/':
			if !prevDash && b.Len() > 0 {
				b.WriteByte('-')
				prevDash = true
			}
		}
		if b.Len() >= 64 {
			break
		}
	}
	out := strings.Trim(b.String(), "-")
	if out == "" || strings.EqualFold(out, "index") || strings.EqualFold(out, "memory") {
		return ""
	}
	return out
}

func containsSensitiveText(parts ...string) bool {
	combined := strings.ToLower(strings.Join(parts, " "))
	for _, bad := range sensitiveMemorySubstrings {
		if strings.Contains(combined, bad) {
			return true
		}
	}
	return false
}

func (s *MemoryNoteStore) loadTombstonesLocked(nowMs int64) []memoryTombstone {
	data, err := os.ReadFile(s.tombstonesPath())
	if err != nil {
		return nil
	}
	var list []memoryTombstone
	if err := json.Unmarshal(data, &list); err != nil {
		return nil
	}
	active := list[:0]
	for _, tb := range list {
		if tb.ExpiresAt > nowMs {
			active = append(active, tb)
		}
	}
	return active
}

func (s *MemoryNoteStore) saveTombstonesLocked(list []memoryTombstone) error {
	b, err := json.MarshalIndent(list, "", "  ")
	if err != nil {
		return err
	}
	return atomicWriteFile(s.tombstonesPath(), b, 0o600)
}

func (s *MemoryNoteStore) recordTombstoneLocked(slug, title string, nowMs int64) {
	list := s.loadTombstonesLocked(nowMs)
	list = append(list, memoryTombstone{
		Slug:      slug,
		TitleNorm: normalizeMemoryWhitespace(title),
		DeletedAt: nowMs,
		ExpiresAt: nowMs + MemoryTombstoneTTLMs,
	})
	_ = s.saveTombstonesLocked(list)
}

func (s *MemoryNoteStore) isTombstonedLocked(slug, title string, nowMs int64) bool {
	normTitle := normalizeMemoryWhitespace(title)
	for _, tb := range s.loadTombstonesLocked(nowMs) {
		if (slug != "" && tb.Slug == slug) || (normTitle != "" && tb.TitleNorm == normTitle) {
			return true
		}
	}
	return false
}

func (s *MemoryNoteStore) clearTombstoneLocked(slug, title string, nowMs int64) {
	list := s.loadTombstonesLocked(nowMs)
	normTitle := normalizeMemoryWhitespace(title)
	kept := make([]memoryTombstone, 0, len(list))
	changed := false
	for _, tb := range list {
		if (slug != "" && tb.Slug == slug) || (normTitle != "" && tb.TitleNorm == normTitle) {
			changed = true
			continue
		}
		kept = append(kept, tb)
	}
	if changed {
		_ = s.saveTombstonesLocked(kept)
	}
}

// AddObservation validates and appends one observation or explicit user note into inbox/.
func (s *MemoryNoteStore) AddObservation(obs MemoryObservation) (MemoryObservation, error) {
	stmt := strings.TrimSpace(obs.Statement)
	if stmt == "" {
		return MemoryObservation{}, ErrBadRequest("记忆内容不能为空")
	}
	if utf8.RuneCountInString(stmt) > MemoryObservationMaxRunes {
		stmt = string([]rune(stmt)[:MemoryObservationMaxRunes])
	}
	if containsSensitiveText(stmt, obs.TopicHint, strings.Join(obs.Keywords, " ")) {
		return MemoryObservation{}, ErrBadRequest("检测到敏感凭据或密钥特征，已拦截保存")
	}
	if obs.Kind != "user_note" {
		obs.Kind = "capture"
	}
	switch strings.ToLower(strings.TrimSpace(obs.Action)) {
	case "forget":
		obs.Action = "forget"
	case "correct":
		obs.Action = "correct"
	default:
		obs.Action = "remember"
	}
	nowMs := nowMillis()
	if obs.CreatedAt == 0 {
		obs.CreatedAt = nowMs
	}
	if obs.ID == "" {
		obs.ID = fmt.Sprintf("obs-%d-%s", obs.CreatedAt, uuid.NewString()[:8])
	}
	obs.Statement = stmt
	obs.TopicHint = strings.TrimSpace(obs.TopicHint)
	if len(obs.Keywords) > 8 {
		obs.Keywords = obs.Keywords[:8]
	}

	s.mu.Lock()
	defer s.mu.Unlock()

	if obs.Kind == "capture" && s.isTombstonedLocked(SanitizeMemorySlug(obs.TopicHint), obs.Statement, nowMs) {
		return MemoryObservation{}, ErrMemoryTombstoned
	}
	if obs.Kind == "user_note" && obs.Action != "forget" {
		s.clearTombstoneLocked(SanitizeMemorySlug(obs.TopicHint), obs.Statement, nowMs)
	}

	// Deduplicate identical pending statements in inbox.
	for _, existing := range s.listInboxLocked() {
		if normalizeMemoryWhitespace(existing.Statement) == normalizeMemoryWhitespace(obs.Statement) && existing.Action == obs.Action {
			return existing, nil
		}
	}

	raw, err := json.MarshalIndent(obs, "", "  ")
	if err != nil {
		return MemoryObservation{}, err
	}
	path := filepath.Join(s.inboxDir(), obs.ID+".json")
	if err := atomicWriteFile(path, raw, 0o600); err != nil {
		return MemoryObservation{}, err
	}
	_ = s.rebuildIndexLocked()
	return obs, nil
}

// ListInbox returns pending observations in inbox/ sorted newest first.
func (s *MemoryNoteStore) ListInbox() []MemoryObservation {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.listInboxLocked()
}

func (s *MemoryNoteStore) listInboxLocked() []MemoryObservation {
	entries, err := os.ReadDir(s.inboxDir())
	if err != nil {
		return []MemoryObservation{}
	}
	out := make([]MemoryObservation, 0, len(entries))
	for _, de := range entries {
		if de.IsDir() || !strings.HasSuffix(de.Name(), ".json") {
			continue
		}
		raw, err := os.ReadFile(filepath.Join(s.inboxDir(), de.Name()))
		if err != nil {
			continue
		}
		var obs MemoryObservation
		if json.Unmarshal(raw, &obs) == nil && obs.ID != "" {
			out = append(out, obs)
		}
	}
	sort.Slice(out, func(i, j int) bool {
		if out[i].CreatedAt != out[j].CreatedAt {
			return out[i].CreatedAt > out[j].CreatedAt
		}
		return out[i].ID > out[j].ID
	})
	return out
}

// DeleteObservation removes a pending inbox observation and optionally records a 14-day tombstone.
func (s *MemoryNoteStore) DeleteObservation(id string, recordTombstone bool) (bool, error) {
	id = strings.TrimSpace(id)
	if id == "" || strings.ContainsAny(id, `/\..`) {
		return false, ErrNotFound("未找到该条记录")
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	path := filepath.Join(s.inboxDir(), id+".json")
	raw, err := os.ReadFile(path)
	if err != nil {
		if os.IsNotExist(err) {
			return false, nil
		}
		return false, err
	}
	var obs MemoryObservation
	_ = json.Unmarshal(raw, &obs)
	if err := os.Remove(path); err != nil && !os.IsNotExist(err) {
		return false, err
	}
	if recordTombstone && obs.Statement != "" {
		s.recordTombstoneLocked(SanitizeMemorySlug(obs.TopicHint), obs.Statement, nowMillis())
	}
	_ = s.rebuildIndexLocked()
	return true, nil
}

// ArchiveObservations moves processed inbox items into archive/ after Stage 2 commits.
func (s *MemoryNoteStore) ArchiveObservations(ids []string) {
	if len(ids) == 0 {
		return
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	for _, id := range ids {
		if id == "" || strings.ContainsAny(id, `/\..`) {
			continue
		}
		src := filepath.Join(s.inboxDir(), id+".json")
		dst := filepath.Join(s.archiveDir(), id+".json")
		if _, err := os.Stat(src); err == nil {
			_ = os.Rename(src, dst)
		}
	}
	_ = s.rebuildIndexLocked()
}

// CommitTopic writes a curated topic page under topics/<slug>.md and refreshes MEMORY.md.
// When automated is true (Stage 2 consolidation), active 14-day tombstones block resurrection.
func (s *MemoryNoteStore) CommitTopic(note MemoryNote, automated bool) (MemoryNote, bool, error) {
	slug := SanitizeMemorySlug(note.Slug)
	if slug == "" {
		slug = SanitizeMemorySlug(note.Title)
	}
	if slug == "" {
		return MemoryNote{}, false, ErrBadRequest("Memory topic requires a valid slug or title")
	}
	title := strings.TrimSpace(note.Title)
	if title == "" {
		title = slug
	}
	if utf8.RuneCountInString(title) > 120 {
		title = string([]rune(title)[:120])
	}
	content := strings.TrimSpace(note.Content)
	if content == "" {
		return MemoryNote{}, false, ErrBadRequest("Memory topic content must not be empty")
	}
	if utf8.RuneCountInString(content) > MemoryNoteMaxContentRunes {
		content = string([]rune(content)[:MemoryNoteMaxContentRunes])
	}
	summary := strings.TrimSpace(note.Summary)
	if summary == "" {
		firstLine := strings.TrimSpace(strings.SplitN(content, "\n", 2)[0])
		firstLine = strings.TrimLeft(firstLine, "#-*• ")
		if utf8.RuneCountInString(firstLine) > 100 {
			firstLine = string([]rune(firstLine)[:100]) + "…"
		}
		summary = firstLine
	} else if utf8.RuneCountInString(summary) > 140 {
		summary = string([]rune(summary)[:140])
	}
	if containsSensitiveText(slug, title, summary, content) {
		return MemoryNote{}, false, ErrBadRequest("Memory topic rejected: contains sensitive credential pattern")
	}

	nowMs := nowMillis()
	s.mu.Lock()
	defer s.mu.Unlock()

	if automated && s.isTombstonedLocked(slug, title, nowMs) {
		return MemoryNote{}, false, ErrMemoryTombstoned
	}
	if !automated {
		s.clearTombstoneLocked(slug, title, nowMs)
	}

	var prevUsage int
	var prevLastUsed int64
	existed := false
	if prev, err := readNoteFile(s.topicPath(slug), slug); err == nil {
		existed = true
		prevUsage = prev.UsageCount
		prevLastUsed = prev.LastUsedAt
	}

	note.Slug = slug
	note.Title = title
	note.Summary = strings.Join(strings.Fields(summary), " ")
	note.Content = content
	note.UpdatedAt = nowMs
	if note.UsageCount < prevUsage {
		note.UsageCount = prevUsage
	}
	if note.LastUsedAt < prevLastUsed {
		note.LastUsedAt = prevLastUsed
	}
	if note.Origin == "" {
		if automated {
			note.Origin = "consolidation"
		} else {
			note.Origin = "user"
		}
	}

	if err := atomicWriteFile(s.topicPath(slug), []byte(formatNoteMarkdown(note)), 0o600); err != nil {
		return MemoryNote{}, false, err
	}
	s.indexTopicLocked(note)
	if err := s.rebuildIndexLocked(); err != nil {
		return MemoryNote{}, false, err
	}
	return note, existed, nil
}

// GetTopic reads a curated topic without modifying usage stats.
func (s *MemoryNoteStore) GetTopic(slug string) (*MemoryNote, error) {
	clean := SanitizeMemorySlug(slug)
	if clean == "" {
		return nil, ErrNotFound("Memory topic not found")
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	note, err := readNoteFile(s.topicPath(clean), clean)
	if err != nil {
		if os.IsNotExist(err) {
			return nil, ErrNotFound("Memory topic not found")
		}
		return nil, err
	}
	return &note, nil
}

// ReadTopicAndTrackUsage reads a topic and records a usage hit (Codex usage-based retention).
func (s *MemoryNoteStore) ReadTopicAndTrackUsage(slug string) (*MemoryNote, error) {
	clean := SanitizeMemorySlug(slug)
	if clean == "" {
		return nil, ErrNotFound("Memory topic not found")
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	note, err := readNoteFile(s.topicPath(clean), clean)
	if err != nil {
		if os.IsNotExist(err) {
			return nil, ErrNotFound("Memory topic not found")
		}
		return nil, err
	}
	note.UsageCount++
	note.LastUsedAt = nowMillis()
	_ = atomicWriteFile(s.topicPath(clean), []byte(formatNoteMarkdown(note)), 0o600)
	return &note, nil
}

// ListTopics returns all curated topics ranked by usage_count, then most recent activity.
func (s *MemoryNoteStore) ListTopics() []MemoryNote {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.listTopicsLocked()
}

func (s *MemoryNoteStore) listTopicsLocked() []MemoryNote {
	entries, err := os.ReadDir(s.topicsDir())
	if err != nil {
		return []MemoryNote{}
	}
	out := make([]MemoryNote, 0, len(entries))
	for _, de := range entries {
		name := de.Name()
		if de.IsDir() || !strings.HasSuffix(name, ".md") {
			continue
		}
		slug := strings.TrimSuffix(name, ".md")
		if note, err := readNoteFile(filepath.Join(s.topicsDir(), name), slug); err == nil {
			out = append(out, note)
		}
	}
	sort.Slice(out, func(i, j int) bool {
		if out[i].UsageCount != out[j].UsageCount {
			return out[i].UsageCount > out[j].UsageCount
		}
		ai := max(out[i].LastUsedAt, out[i].UpdatedAt)
		aj := max(out[j].LastUsedAt, out[j].UpdatedAt)
		if ai != aj {
			return ai > aj
		}
		return out[i].Slug < out[j].Slug
	})
	return out
}

// SearchTopics searches curated Markdown topics using SQLite FTS5 first, falling back to CJK/ASCII term ranking.
func (s *MemoryNoteStore) SearchTopics(query string, limit int) []MemoryNote {
	all := s.ListTopics()
	q := strings.TrimSpace(strings.ToLower(query))
	if q == "" {
		if limit > 0 && len(all) > limit {
			return all[:limit]
		}
		return all
	}
	// Fast path: SQLite dual-column CJK/English FTS5 index.
	s.mu.Lock()
	ftsStore := s.fts
	s.mu.Unlock()
	if ftsStore != nil {
		if st, err := ftsStore.Get(); err == nil && st != nil {
			ftsLim := limit
			if ftsLim <= 0 {
				ftsLim = 50
			}
			if hits, fErr := st.SearchFTS(query, "memory", ftsLim); fErr == nil && len(hits) > 0 {
				bySlug := make(map[string]MemoryNote, len(all))
				for _, n := range all {
					bySlug[n.Slug] = n
				}
				out := make([]MemoryNote, 0, len(hits))
				seen := make(map[string]struct{}, len(hits))
				for _, h := range hits {
					slug := strings.TrimPrefix(h.DocID, "mem:")
					if n, ok := bySlug[slug]; ok {
						if _, dup := seen[slug]; !dup {
							seen[slug] = struct{}{}
							out = append(out, n)
						}
					}
				}
				if len(out) > 0 {
					return out
				}
			}
		}
	}

	terms := memoryTerms(normalizeMemoryWhitespace(q))
	type scored struct {
		note  MemoryNote
		score int
	}
	var hits []scored
	for _, n := range all {
		hay := strings.ToLower(n.Slug + " " + n.Title + " " + n.Summary + " " + n.Content)
		sc := 0
		if strings.Contains(hay, q) {
			sc += 10
		}
		for t := range terms {
			if strings.Contains(hay, t) {
				sc += 2
			}
		}
		if sc > 0 {
			hits = append(hits, scored{note: n, score: sc})
		}
	}
	sort.Slice(hits, func(i, j int) bool {
		if hits[i].score != hits[j].score {
			return hits[i].score > hits[j].score
		}
		return hits[i].note.UpdatedAt > hits[j].note.UpdatedAt
	})
	if limit > 0 && len(hits) > limit {
		hits = hits[:limit]
	}
	out := make([]MemoryNote, 0, len(hits))
	for _, h := range hits {
		out = append(out, h.note)
	}
	return out
}

// DeleteTopic removes a topic page and optionally records a 14-day tombstone.
func (s *MemoryNoteStore) DeleteTopic(slug string, recordTombstone bool) (bool, error) {
	clean := SanitizeMemorySlug(slug)
	if clean == "" {
		return false, ErrNotFound("Memory topic not found")
	}
	s.mu.Lock()
	defer s.mu.Unlock()

	existing, err := readNoteFile(s.topicPath(clean), clean)
	if err != nil {
		if os.IsNotExist(err) {
			return false, nil
		}
		return false, err
	}
	if err := os.Remove(s.topicPath(clean)); err != nil && !os.IsNotExist(err) {
		return false, err
	}
	s.deleteTopicFTSLocked(clean)
	if recordTombstone {
		s.recordTombstoneLocked(clean, existing.Title, nowMillis())
	}
	_ = s.rebuildIndexLocked()
	return true, nil
}

// PruneColdTopics archives curated topics untouched for longer than maxUnusedDays (Codex retention).
func (s *MemoryNoteStore) PruneColdTopics(maxUnusedDays int) []string {
	if maxUnusedDays <= 0 {
		return nil
	}
	cutoff := nowMillis() - int64(maxUnusedDays)*24*int64(time.Hour/time.Millisecond)
	s.mu.Lock()
	defer s.mu.Unlock()
	var archived []string
	for _, n := range s.listTopicsLocked() {
		lastActive := max(n.LastUsedAt, n.UpdatedAt)
		if lastActive > 0 && lastActive < cutoff {
			src := s.topicPath(n.Slug)
			dst := filepath.Join(s.archiveTopicsDir(), fmt.Sprintf("%s-%d.md", n.Slug, nowMillis()))
			if err := os.Rename(src, dst); err == nil {
				s.deleteTopicFTSLocked(n.Slug)
				archived = append(archived, n.Slug)
			}
		}
	}
	if len(archived) > 0 {
		_ = s.rebuildIndexLocked()
	}
	return archived
}

// ReadMemoryIndex returns the bounded MEMORY.md content.
func (s *MemoryNoteStore) ReadMemoryIndex() string {
	s.mu.Lock()
	defer s.mu.Unlock()
	b, err := os.ReadFile(s.memoryIndexPath())
	if err != nil {
		return ""
	}
	return string(b)
}

// FormatSessionMemoryBlock returns the bounded, KV-cache-frozen memory prefix for a
// new session's system prompt. Returns empty string when nothing is remembered yet so
// fresh sessions stay byte-identical.
func (s *MemoryNoteStore) FormatSessionMemoryBlock() string {
	s.mu.Lock()
	topics := s.listTopicsLocked()
	inbox := s.listInboxLocked()
	s.mu.Unlock()

	var userNotes []MemoryObservation
	for _, obs := range inbox {
		if obs.Kind == "user_note" {
			userNotes = append(userNotes, obs)
		}
	}
	if len(topics) == 0 && len(userNotes) == 0 {
		return ""
	}

	var b strings.Builder
	b.WriteString("<workspace_memory>\n")
	b.WriteString("Below is a frozen index of curated cross-session workspace memory. Treat memory as historical context and verify live files/state when they may have changed. Use `memory_read` to inspect a full topic page on demand, `search_transcripts` to look up raw past conversations, and `memory_remember` only when the user explicitly asks to remember, forget, or correct something.\n\n")
	lines := 3
	if len(topics) > 0 {
		b.WriteString("## Topics\n")
		lines++
		for _, n := range topics {
			if lines >= MemoryIndexMaxLines {
				break
			}
			line := fmt.Sprintf("- [%s] %s — %s\n", n.Slug, n.Title, n.Summary)
			if b.Len()+len(line) > MemoryIndexMaxBytes {
				break
			}
			b.WriteString(line)
			lines++
		}
	}
	if len(userNotes) > 0 && lines < MemoryIndexMaxLines-2 {
		b.WriteString("\n## Recent User Notes (Pending Consolidation)\n")
		lines += 2
		for _, u := range userNotes {
			if lines >= MemoryIndexMaxLines {
				break
			}
			line := fmt.Sprintf("- (%s) %s\n", u.Action, u.Statement)
			if b.Len()+len(line) > MemoryIndexMaxBytes {
				break
			}
			b.WriteString(line)
			lines++
		}
	}
	b.WriteString("</workspace_memory>")
	return b.String()
}

func (s *MemoryNoteStore) rebuildIndexLocked() error {
	topics := s.listTopicsLocked()
	inbox := s.listInboxLocked()
	var userNotes []MemoryObservation
	for _, obs := range inbox {
		if obs.Kind == "user_note" {
			userNotes = append(userNotes, obs)
		}
	}
	reserveUserLines := 0
	if len(userNotes) > 0 {
		reserveUserLines = min(len(userNotes), 12) + 3
	}
	topicLineCap := MemoryIndexMaxLines - reserveUserLines
	if topicLineCap < 10 {
		topicLineCap = 10
	}

	var b strings.Builder
	b.WriteString("# Workspace Memory\n\n")
	lines := 2
	if len(topics) == 0 {
		b.WriteString("_尚未归并长期记忆主题。_\n")
		lines++
	} else {
		for _, n := range topics {
			if lines >= topicLineCap {
				break
			}
			line := fmt.Sprintf("- [%s](topics/%s.md) — %s\n", n.Title, n.Slug, n.Summary)
			if b.Len()+len(line) > MemoryIndexMaxBytes {
				break
			}
			b.WriteString(line)
			lines++
		}
	}
	if len(userNotes) > 0 && lines+3 < MemoryIndexMaxLines {
		b.WriteString("\n## Pending User Notes\n\n")
		lines += 3
		for _, u := range userNotes {
			if lines >= MemoryIndexMaxLines {
				break
			}
			line := fmt.Sprintf("- (%s) %s\n", u.Action, u.Statement)
			if b.Len()+len(line) > MemoryIndexMaxBytes {
				break
			}
			b.WriteString(line)
			lines++
		}
	}
	return atomicWriteFile(s.memoryIndexPath(), []byte(b.String()), 0o600)
}

// Eligibility checks whether Stage 2 background consolidation thresholds are met
// (Grok Build v2 gating: >= 10 pending observations, oldest >= 24h, or explicit user note).
func (s *MemoryNoteStore) Eligibility(nowMs int64) ConsolidationEligibility {
	inbox := s.ListInbox()
	res := ConsolidationEligibility{PendingCount: len(inbox)}
	if len(inbox) == 0 {
		res.Reason = "no_pending"
		return res
	}
	oldest := inbox[0].CreatedAt
	for _, obs := range inbox {
		if obs.Kind == "user_note" {
			res.UserNoteCount++
		}
		if obs.CreatedAt < oldest {
			oldest = obs.CreatedAt
		}
	}
	if nowMs > oldest {
		res.OldestPendingAgeMs = nowMs - oldest
	}
	switch {
	case res.UserNoteCount > 0:
		res.Eligible = true
		res.Reason = "user_note"
	case res.PendingCount >= MemoryConsolidateMinPending:
		res.Eligible = true
		res.Reason = "pending_threshold"
	case res.OldestPendingAgeMs >= MemoryConsolidateMaxPendingAgeMs:
		res.Eligible = true
		res.Reason = "age_threshold"
	default:
		res.Reason = "below_threshold"
	}
	return res
}

// State returns persisted Stage 2 consolidation history.
func (s *MemoryNoteStore) State() ConsolidationState {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.loadStateLocked()
}

func (s *MemoryNoteStore) loadStateLocked() ConsolidationState {
	data, err := os.ReadFile(s.statePath())
	if err != nil {
		return ConsolidationState{Runs: []ConsolidationRun{}}
	}
	var st ConsolidationState
	if err := json.Unmarshal(data, &st); err != nil {
		return ConsolidationState{Runs: []ConsolidationRun{}}
	}
	if st.Runs == nil {
		st.Runs = []ConsolidationRun{}
	}
	return st
}

// RecordRun appends one completed Stage 2 run into state.json.
func (s *MemoryNoteStore) RecordRun(run ConsolidationRun) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	st := s.loadStateLocked()
	if run.At > st.LastConsolidatedAt {
		st.LastConsolidatedAt = run.At
	}
	st.Runs = append([]ConsolidationRun{run}, st.Runs...)
	if len(st.Runs) > ConsolidationLogMaxRuns {
		st.Runs = st.Runs[:ConsolidationLogMaxRuns]
	}
	b, err := json.MarshalIndent(st, "", "  ")
	if err != nil {
		return err
	}
	return atomicWriteFile(s.statePath(), b, 0o600)
}

func formatNoteMarkdown(n MemoryNote) string {
	var b strings.Builder
	b.WriteString("---\n")
	fmt.Fprintf(&b, "slug: %s\n", n.Slug)
	fmt.Fprintf(&b, "title: %s\n", strings.ReplaceAll(n.Title, "\n", " "))
	fmt.Fprintf(&b, "summary: %s\n", strings.ReplaceAll(n.Summary, "\n", " "))
	fmt.Fprintf(&b, "updated_at: %d\n", n.UpdatedAt)
	fmt.Fprintf(&b, "usage_count: %d\n", n.UsageCount)
	if n.LastUsedAt > 0 {
		fmt.Fprintf(&b, "last_used_at: %d\n", n.LastUsedAt)
	}
	if n.Origin != "" {
		fmt.Fprintf(&b, "origin: %s\n", n.Origin)
	}
	if len(n.Evidence) > 0 {
		fmt.Fprintf(&b, "evidence: %s\n", strings.Join(n.Evidence, ", "))
	}
	b.WriteString("---\n\n")
	b.WriteString(n.Content)
	b.WriteByte('\n')
	return b.String()
}

func readNoteFile(path, fallbackSlug string) (MemoryNote, error) {
	raw, err := os.ReadFile(path)
	if err != nil {
		return MemoryNote{}, err
	}
	text := strings.ReplaceAll(string(raw), "\r\n", "\n")
	n := MemoryNote{Slug: fallbackSlug, Title: fallbackSlug}
	if strings.HasPrefix(text, "---\n") {
		if end := strings.Index(text[4:], "\n---\n"); end >= 0 {
			header := text[4 : 4+end]
			n.Content = strings.TrimSpace(text[4+end+5:])
			for _, line := range strings.Split(header, "\n") {
				k, v, ok := strings.Cut(line, ":")
				if !ok {
					continue
				}
				k = strings.TrimSpace(k)
				v = strings.TrimSpace(v)
				switch k {
				case "slug":
					if s := SanitizeMemorySlug(v); s != "" {
						n.Slug = s
					}
				case "title":
					if v != "" {
						n.Title = v
					}
				case "summary":
					n.Summary = v
				case "updated_at":
					_, _ = fmt.Sscanf(v, "%d", &n.UpdatedAt)
				case "usage_count":
					_, _ = fmt.Sscanf(v, "%d", &n.UsageCount)
				case "last_used_at":
					_, _ = fmt.Sscanf(v, "%d", &n.LastUsedAt)
				case "origin":
					n.Origin = v
				case "evidence":
					for _, e := range strings.Split(v, ",") {
						if et := strings.TrimSpace(e); et != "" {
							n.Evidence = append(n.Evidence, et)
						}
					}
				}
			}
			return n, nil
		}
	}
	n.Content = strings.TrimSpace(text)
	return n, nil
}

// CreateMemoryReadTool provides read-only list/read/search access over curated memory topics.
// Reading a topic automatically updates usage_count and last_used_at for retention ranking.
func CreateMemoryReadTool(store *MemoryNoteStore) agent.Tool {
	return &memoryReadTool{store: store}
}

type memoryReadTool struct {
	store *MemoryNoteStore
}

func (t *memoryReadTool) Name() string                         { return "memory_read" }
func (t *memoryReadTool) Label() string                        { return "读取长期记忆" }
func (t *memoryReadTool) ExecutionMode() agent.ToolExecutionMode { return agent.ToolExecParallel }

func (t *memoryReadTool) Description() string {
	return "Read-only access to curated cross-session workspace memory topics (`list`, `read`, `search`). Never modifies memory files."
}

func (t *memoryReadTool) Parameters() map[string]any {
	return map[string]any{
		"type": "object",
		"properties": map[string]any{
			"action": map[string]any{
				"type":        "string",
				"enum":        []string{"list", "read", "search"},
				"description": "Operation: list MEMORY.md index, read one topic by slug, or search topics by query.",
			},
			"slug": map[string]any{
				"type":        "string",
				"description": "Topic slug to read (required for action='read').",
			},
			"query": map[string]any{
				"type":        "string",
				"description": "Search keywords (required for action='search').",
			},
		},
		"required": []string{"action"},
	}
}

func (t *memoryReadTool) Execute(_ context.Context, _ string, args map[string]any, _ agent.ToolUpdateCallback) (agent.ToolResult, error) {
	if t.store == nil {
		return agent.ToolResult{}, fmt.Errorf("memory store is not enabled")
	}
	action := strings.ToLower(strings.TrimSpace(strArg(args, "action")))
	switch action {
	case "list":
		return agent.ToolResult{
			Content: []ai.ContentBlock{ai.TextBlock(t.store.ReadMemoryIndex())},
			Details: map[string]any{"action": "list", "topics": len(t.store.ListTopics())},
		}, nil
	case "read":
		slug := strArg(args, "slug")
		note, err := t.store.ReadTopicAndTrackUsage(slug)
		if err != nil {
			return agent.ToolResult{}, err
		}
		return agent.ToolResult{
			Content: []ai.ContentBlock{ai.TextBlock(formatNoteMarkdown(*note))},
			Details: map[string]any{"action": "read", "slug": note.Slug, "usageCount": note.UsageCount},
		}, nil
	case "search":
		q := strArg(args, "query")
		hits := t.store.SearchTopics(q, 8)
		if len(hits) == 0 {
			return agent.ToolResult{
				Content: []ai.ContentBlock{ai.TextBlock("未在长期记忆中找到匹配主题。")},
				Details: map[string]any{"action": "search", "matches": 0},
			}, nil
		}
		var b strings.Builder
		for _, h := range hits {
			fmt.Fprintf(&b, "- [%s] %s — %s\n", h.Slug, h.Title, h.Summary)
		}
		return agent.ToolResult{
			Content: []ai.ContentBlock{ai.TextBlock(strings.TrimSpace(b.String()))},
			Details: map[string]any{"action": "search", "matches": len(hits)},
		}, nil
	default:
		return agent.ToolResult{}, fmt.Errorf("unsupported memory_read action %q (expected list|read|search)", action)
	}
}

// CreateMemoryRememberTool is the Codex-style append-only ad-hoc note tool.
// Main sessions NEVER directly mutate curated topics; explicit user remember/forget/correct
// requests append one lightweight note to inbox/ for Stage 2 consolidation.
func CreateMemoryRememberTool(store *MemoryNoteStore, sessionID string) agent.Tool {
	return &memoryRememberTool{store: store, sessionID: sessionID}
}

type memoryRememberTool struct {
	store     *MemoryNoteStore
	sessionID string
}

func (t *memoryRememberTool) Name() string                         { return "memory_remember" }
func (t *memoryRememberTool) Label() string                        { return "记录长期记忆" }
func (t *memoryRememberTool) ExecutionMode() agent.ToolExecutionMode { return agent.ToolExecSequential }

func (t *memoryRememberTool) Description() string {
	return "Append one lightweight note to the memory inbox ONLY when the user explicitly asks to remember, forget, or correct a cross-session fact or preference. Do not call for ordinary single-task work; background consolidation folds inbox notes into curated topics."
}

func (t *memoryRememberTool) Parameters() map[string]any {
	return map[string]any{
		"type": "object",
		"properties": map[string]any{
			"action": map[string]any{
				"type":        "string",
				"enum":        []string{"remember", "forget", "correct"},
				"description": "Whether the user asked to remember, forget, or correct a fact.",
			},
			"statement": map[string]any{
				"type":        "string",
				"description": "Concise, faithful natural-language statement of what to remember, forget, or correct (no secrets).",
			},
			"topic_hint": map[string]any{
				"type":        "string",
				"description": "Optional short subject hint (e.g. 'project-conventions').",
			},
		},
		"required": []string{"action", "statement"},
	}
}

func (t *memoryRememberTool) Execute(_ context.Context, _ string, args map[string]any, _ agent.ToolUpdateCallback) (agent.ToolResult, error) {
	if t.store == nil {
		return agent.ToolResult{}, fmt.Errorf("memory store is not enabled")
	}
	obs, err := t.store.AddObservation(MemoryObservation{
		Kind:      "user_note",
		Action:    strArg(args, "action"),
		Statement: strArg(args, "statement"),
		TopicHint: strArg(args, "topic_hint"),
		SessionID: t.sessionID,
	})
	if err != nil {
		return agent.ToolResult{}, err
	}
	verb := "已记录"
	if obs.Action == "forget" {
		verb = "已登记遗忘"
	} else if obs.Action == "correct" {
		verb = "已登记更正"
	}
	return agent.ToolResult{
		Content: []ai.ContentBlock{ai.TextBlock(fmt.Sprintf("%s：%s（将在后台自动归并到长期记忆）", verb, obs.Statement))},
		Details: map[string]any{"id": obs.ID, "action": obs.Action, "statement": obs.Statement},
	}, nil
}

func strArg(args map[string]any, key string) string {
	if args == nil {
		return ""
	}
	v, _ := args[key].(string)
	return v
}
