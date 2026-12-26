package session

import (
	"bufio"
	"crypto/rand"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"sync"
	"time"

	"github.com/wuonhai/XGbot/internal/ai"
	"github.com/wuonhai/XGbot/internal/store"
)

const (
	CurrentSessionVersion uint32 = 3
	SessionSidecarVersion uint32 = 1

	CompactionSummaryPrefix = "The conversation history before this point was compacted into the following summary:\n\n<summary>\n"
	CompactionSummarySuffix = "\n</summary>"

	BranchSummaryPrefix = "The following is a summary of a branch that this conversation came back from:\n\n<summary>\n"
	BranchSummarySuffix = "</summary>"
)

// Sentinel errors returned by session operations.
var (
	ErrEntryNotFound      = errors.New("session entry not found")
	ErrInvalidSessionFile = errors.New("invalid session file")
	ErrInvalidSessionID   = errors.New("invalid session id")
	ErrCompaction         = errors.New("compaction error")
	ErrSkill              = errors.New("skill error")
)

// FormatStaticDateContext formats a byte-static daily date note for system prompts so volatile
// second-level timestamps never invalidate provider prefix KV caches.
func FormatStaticDateContext(dateYYYYMMDD string) string {
	return fmt.Sprintf("Current date: %s. Call the `current_time` tool whenever you need exact time-of-day or timezone.", dateYYYYMMDD)
}

func newUUIDv4() string {
	var b [16]byte
	if _, err := rand.Read(b[:]); err != nil {
		// Fallback to timestamp entropy if crypto/rand ever fails.
		now := time.Now().UnixNano()
		for i := 0; i < 8; i++ {
			b[i] = byte(now >> (8 * i))
			b[i+8] = byte((now ^ 0x5a5a5a5a5a5a5a5a) >> (8 * i))
		}
	}
	b[6] = (b[6] & 0x0f) | 0x40
	b[8] = (b[8] & 0x3f) | 0x80
	var out [36]byte
	hex.Encode(out[0:8], b[0:4])
	out[8] = '-'
	hex.Encode(out[9:13], b[4:6])
	out[13] = '-'
	hex.Encode(out[14:18], b[6:8])
	out[18] = '-'
	hex.Encode(out[19:23], b[8:10])
	out[23] = '-'
	hex.Encode(out[24:36], b[10:16])
	return string(out[:])
}

func newSimpleHex(bytesLen int) string {
	b := make([]byte, bytesLen)
	_, _ = rand.Read(b)
	return hex.EncodeToString(b)
}

func generateShortID(existing map[string]int) string {
	for i := 0; i < 100; i++ {
		id := newSimpleHex(4)
		if _, exists := existing[id]; !exists {
			return id
		}
	}
	return newUUIDv4()
}

func generateShortIDSet(existing map[string]struct{}) string {
	for i := 0; i < 100; i++ {
		id := newSimpleHex(4)
		if _, exists := existing[id]; !exists {
			return id
		}
	}
	return newUUIDv4()
}

const rfc3339MillisUTC = "2006-01-02T15:04:05.000Z"

func nowISO() string {
	return time.Now().UTC().Format(rfc3339MillisUTC)
}

func nowMillis() int64 {
	return time.Now().UnixMilli()
}

func isoToMillis(ts string) int64 {
	if ms, ok := parseISOMillis(ts); ok && ms >= 0 {
		return ms
	}
	return nowMillis()
}

func parseISOMillis(ts string) (int64, bool) {
	if ts == "" {
		return 0, false
	}
	if t, err := time.Parse(time.RFC3339Nano, ts); err == nil {
		return t.UnixMilli(), true
	}
	if t, err := time.Parse(time.RFC3339, ts); err == nil {
		return t.UnixMilli(), true
	}
	return 0, false
}

func millisToISO(ms int64) string {
	return time.UnixMilli(ms).UTC().Format(rfc3339MillisUTC)
}

func safeFileTimestamp(iso string) string {
	r := strings.NewReplacer(":", "-", ".", "-")
	return r.Replace(iso)
}

func strPtr(s string) *string {
	if s == "" {
		return nil
	}
	cp := s
	return &cp
}

func derefStr(p *string) string {
	if p == nil {
		return ""
	}
	return *p
}

// Entry type constants matching Pi v3 JSONL wire format.
const (
	EntryTypeSession             = "session"
	EntryTypeMessage             = "message"
	EntryTypeCompaction          = "compaction"
	EntryTypeBranchSummary       = "branch_summary"
	EntryTypeModelChange         = "model_change"
	EntryTypeThinkingLevelChange = "thinking_level_change"
	EntryTypeLabel               = "label"
	EntryTypeSessionInfo         = "session_info"
)

// TimelineBinding identifies a host-owned session. An empty TaskID denotes
// the chat lane. Standalone sessions have neither ID.
type TimelineBinding struct {
	ScheduleID  string `json:"scheduleId,omitempty"`
	ScheduledAt int64  `json:"scheduledAt,omitempty"`
	TimelineID  string `json:"timelineId,omitempty"`
	TaskID      string `json:"taskId,omitempty"`
	TopicID     string `json:"topicId,omitempty"`
}

// SessionHeader is the first line of a Pi v3 JSONL session file.
type SessionHeader struct {
	TimelineBinding
	RequiresRunLog bool   `json:"requiresRunLog,omitempty"`
	Type           string `json:"type"`
	Version        uint32 `json:"version"`
	ID             string `json:"id"`
	Timestamp      string `json:"timestamp"`
	Cwd            string `json:"cwd"`
	ParentSession  string `json:"parentSession,omitempty"`
}

// UnmarshalJSON applies Pi v3 defaults when omitted on wire.
func (h *SessionHeader) UnmarshalJSON(data []byte) error {
	type Alias SessionHeader
	var raw struct {
		Alias
		HasVersion *uint32 `json:"version"`
	}
	if err := json.Unmarshal(data, &raw); err != nil {
		return err
	}
	*h = SessionHeader(raw.Alias)
	if h.Type == "" {
		h.Type = EntryTypeSession
	}
	if raw.HasVersion == nil {
		h.Version = CurrentSessionVersion
	}
	return nil
}

// SessionEntry is an append-only tree node stored in a Pi v3 JSONL session file.
// Wire JSON is 100% compatible with the Rust `SessionEntry` tagged enum.
type SessionEntry struct {
	Type      string  `json:"type"`
	ID        string  `json:"id"`
	ParentID  *string `json:"parentId"`
	Timestamp string  `json:"timestamp"`

	// Message variant
	Message *ai.Message `json:"message,omitempty"`

	// Compaction variant
	Summary          string `json:"summary,omitempty"`
	FirstKeptEntryID string `json:"firstKeptEntryId,omitempty"`
	TokensBefore     int    `json:"tokensBefore,omitempty"`
	Details          any    `json:"details,omitempty"`

	// BranchSummary variant
	FromID string `json:"fromId,omitempty"`

	// ModelChange variant
	Provider string `json:"provider,omitempty"`
	ModelID  string `json:"modelId,omitempty"`

	// ThinkingLevelChange variant
	ThinkingLevel ai.ThinkingLevel `json:"thinkingLevel,omitempty"`

	// Label variant
	TargetID string  `json:"targetId,omitempty"`
	Label    *string `json:"label,omitempty"`

	// SessionInfo variant
	Name *string `json:"name,omitempty"`
}

// MarshalJSON emits the exact wire shape for each Pi v3 SessionEntry variant.
func (e SessionEntry) MarshalJSON() ([]byte, error) {
	switch e.Type {
	case EntryTypeMessage:
		return json.Marshal(struct {
			Type      string      `json:"type"`
			ID        string      `json:"id"`
			ParentID  *string     `json:"parentId"`
			Timestamp string      `json:"timestamp"`
			Message   *ai.Message `json:"message"`
		}{
			Type:      EntryTypeMessage,
			ID:        e.ID,
			ParentID:  e.ParentID,
			Timestamp: e.Timestamp,
			Message:   e.Message,
		})
	case EntryTypeCompaction:
		return json.Marshal(struct {
			Type             string  `json:"type"`
			ID               string  `json:"id"`
			ParentID         *string `json:"parentId"`
			Timestamp        string  `json:"timestamp"`
			Summary          string  `json:"summary"`
			FirstKeptEntryID string  `json:"firstKeptEntryId"`
			TokensBefore     int     `json:"tokensBefore"`
			Details          any     `json:"details,omitempty"`
		}{
			Type:             EntryTypeCompaction,
			ID:               e.ID,
			ParentID:         e.ParentID,
			Timestamp:        e.Timestamp,
			Summary:          e.Summary,
			FirstKeptEntryID: e.FirstKeptEntryID,
			TokensBefore:     e.TokensBefore,
			Details:          e.Details,
		})
	case EntryTypeBranchSummary:
		return json.Marshal(struct {
			Type      string  `json:"type"`
			ID        string  `json:"id"`
			ParentID  *string `json:"parentId"`
			Timestamp string  `json:"timestamp"`
			FromID    string  `json:"fromId"`
			Summary   string  `json:"summary"`
			Details   any     `json:"details,omitempty"`
		}{
			Type:      EntryTypeBranchSummary,
			ID:        e.ID,
			ParentID:  e.ParentID,
			Timestamp: e.Timestamp,
			FromID:    e.FromID,
			Summary:   e.Summary,
			Details:   e.Details,
		})
	case EntryTypeModelChange:
		return json.Marshal(struct {
			Type      string  `json:"type"`
			ID        string  `json:"id"`
			ParentID  *string `json:"parentId"`
			Timestamp string  `json:"timestamp"`
			Provider  string  `json:"provider"`
			ModelID   string  `json:"modelId"`
		}{
			Type:      EntryTypeModelChange,
			ID:        e.ID,
			ParentID:  e.ParentID,
			Timestamp: e.Timestamp,
			Provider:  e.Provider,
			ModelID:   e.ModelID,
		})
	case EntryTypeThinkingLevelChange:
		return json.Marshal(struct {
			Type          string           `json:"type"`
			ID            string           `json:"id"`
			ParentID      *string          `json:"parentId"`
			Timestamp     string           `json:"timestamp"`
			ThinkingLevel ai.ThinkingLevel `json:"thinkingLevel"`
		}{
			Type:          EntryTypeThinkingLevelChange,
			ID:            e.ID,
			ParentID:      e.ParentID,
			Timestamp:     e.Timestamp,
			ThinkingLevel: e.ThinkingLevel,
		})
	case EntryTypeLabel:
		return json.Marshal(struct {
			Type      string  `json:"type"`
			ID        string  `json:"id"`
			ParentID  *string `json:"parentId"`
			Timestamp string  `json:"timestamp"`
			TargetID  string  `json:"targetId"`
			Label     *string `json:"label,omitempty"`
		}{
			Type:      EntryTypeLabel,
			ID:        e.ID,
			ParentID:  e.ParentID,
			Timestamp: e.Timestamp,
			TargetID:  e.TargetID,
			Label:     e.Label,
		})
	case EntryTypeSessionInfo:
		return json.Marshal(struct {
			Type      string  `json:"type"`
			ID        string  `json:"id"`
			ParentID  *string `json:"parentId"`
			Timestamp string  `json:"timestamp"`
			Name      *string `json:"name,omitempty"`
		}{
			Type:      EntryTypeSessionInfo,
			ID:        e.ID,
			ParentID:  e.ParentID,
			Timestamp: e.Timestamp,
			Name:      e.Name,
		})
	default:
		type Alias SessionEntry
		return json.Marshal(Alias(e))
	}
}

// ParentIDValue returns the parent entry ID or empty string for root entries.
func (e SessionEntry) ParentIDValue() string {
	return derefStr(e.ParentID)
}

func cloneMessage(m *ai.Message) *ai.Message {
	if m == nil {
		return nil
	}
	cp := *m
	if m.Content != nil {
		cp.Content = make([]ai.ContentBlock, len(m.Content))
		copy(cp.Content, m.Content)
	}
	if m.Usage != nil {
		u := *m.Usage
		cp.Usage = &u
	}
	return &cp
}

func cloneEntry(e SessionEntry) SessionEntry {
	cp := e
	if e.ParentID != nil {
		s := *e.ParentID
		cp.ParentID = &s
	}
	if e.Message != nil {
		cp.Message = cloneMessage(e.Message)
	}
	if e.Label != nil {
		s := *e.Label
		cp.Label = &s
	}
	if e.Name != nil {
		s := *e.Name
		cp.Name = &s
	}
	return cp
}

// SessionTreeNode represents a node in the session entry tree returned by GetTree.
type SessionTreeNode struct {
	Entry    SessionEntry      `json:"entry"`
	Children []SessionTreeNode `json:"children"`
	Label    string            `json:"label,omitempty"`
}

// ModelRef identifies a (provider, modelID) pair recorded on a branch.
type ModelRef struct {
	Provider string `json:"provider"`
	ModelID  string `json:"modelId"`
}

// SessionContext is the resolved LLM-ready session state built from a branch.
type SessionContext struct {
	Messages      []ai.Message     `json:"messages"`
	ThinkingLevel ai.ThinkingLevel `json:"thinkingLevel"`
	Model         *ModelRef        `json:"model,omitempty"`
}

// SessionSummary is the lightweight metadata summary returned by ListSessions.
type SessionSummary struct {
	TimelineBinding
	ID            string `json:"id"`
	Path          string `json:"path"`
	Cwd           string `json:"cwd"`
	Name          string `json:"name,omitempty"`
	ParentSession string `json:"parentSession,omitempty"`
	Created       string `json:"created"`
	Modified      string `json:"modified"`
	MessageCount  int    `json:"messageCount"`
	FirstMessage  string `json:"firstMessage"`
	FileSize      int64  `json:"fileSize"`
}

// SessionSidecarIndex is the O(1) sidecar metadata and tail-offset index stored at `<session>.jsonl.idx.json`.
type SessionSidecarIndex struct {
	Version         uint32        `json:"version"`
	ID              string        `json:"id"`
	FileSize        int64         `json:"fileSize"`
	ModifiedMs      int64         `json:"modifiedMs"`
	CreatedAt       string        `json:"createdAt"`
	ModifiedAt      string        `json:"modifiedAt"`
	EntryCount      int           `json:"entryCount"`
	Header          SessionHeader `json:"header"`
	LeafID          string        `json:"leafId,omitempty"`
	Name            string        `json:"name,omitempty"`
	LastEntryOffset int64         `json:"lastEntryOffset"`
	LastTimestampMs *int64        `json:"lastTimestampMs,omitempty"`
	MessageCount    int           `json:"messageCount"`
	FirstMessage    string        `json:"firstMessage"`
}

// SessionListItem pairs a session path with its sidecar index and cache-hit status.
type SessionListItem struct {
	Path              string              `json:"path"`
	Index             SessionSidecarIndex `json:"index"`
	LoadedFromSidecar bool                `json:"loadedFromSidecar"`
}

// SessionSidecarPath returns `<jsonlPath>.idx.json`.
func SessionSidecarPath(jsonlPath string) string {
	return jsonlPath + ".idx.json"
}

func fileSizeAndModifiedMs(path string) (int64, int64, error) {
	info, err := os.Stat(path)
	if err != nil {
		return 0, 0, err
	}
	return info.Size(), info.ModTime().UnixMilli(), nil
}

func writeSidecarAtomic(jsonlPath string, index *SessionSidecarIndex) error {
	sidecarPath := SessionSidecarPath(jsonlPath)
	tmpPath := fmt.Sprintf("%s.idx.%s.tmp", jsonlPath, newSimpleHex(8))

	payload, err := json.Marshal(index)
	if err != nil {
		return err
	}

	f, err := os.OpenFile(tmpPath, os.O_CREATE|os.O_WRONLY|os.O_TRUNC, 0o600)
	if err != nil {
		return err
	}
	_, writeErr := f.Write(payload)
	closeErr := f.Close()
	if writeErr != nil {
		_ = os.Remove(tmpPath)
		return writeErr
	}
	if closeErr != nil {
		_ = os.Remove(tmpPath)
		return closeErr
	}

	if err := os.Rename(tmpPath, sidecarPath); err != nil {
		// Fallback if target replacement had a transient conflict on Windows.
		_ = os.Remove(sidecarPath)
		if retryErr := os.Rename(tmpPath, sidecarPath); retryErr != nil {
			_ = os.Remove(tmpPath)
			return retryErr
		}
	}
	return nil
}

// CreateCompactionSummaryMessage constructs a framed user message representing a compaction summary.
func CreateCompactionSummaryMessage(summary string, tokensBefore int, timestampMs int64) ai.Message {
	return ai.Message{
		Role:      "user",
		Content:   []ai.ContentBlock{ai.TextBlock(CompactionSummaryPrefix + summary + CompactionSummarySuffix)},
		Timestamp: timestampMs,
		Details: map[string]any{
			"kind":         "compactionSummary",
			"summary":      summary,
			"tokensBefore": tokensBefore,
		},
	}
}

// CreateBranchSummaryMessage constructs a framed user message representing a branch summary.
func CreateBranchSummaryMessage(summary, fromID string, timestampMs int64) ai.Message {
	return ai.Message{
		Role:      "user",
		Content:   []ai.ContentBlock{ai.TextBlock(BranchSummaryPrefix + summary + BranchSummarySuffix)},
		Timestamp: timestampMs,
		Details: map[string]any{
			"kind":    "branchSummary",
			"summary": summary,
			"fromId":  fromID,
		},
	}
}

func isCompactionSummaryMessage(m ai.Message) bool {
	if m.Role == "compactionSummary" {
		return true
	}
	if dm, ok := m.Details.(map[string]any); ok {
		if kind, ok := dm["kind"].(string); ok && kind == "compactionSummary" {
			return true
		}
	}
	if m.Role == "user" && strings.HasPrefix(m.PlainText(), CompactionSummaryPrefix) {
		return true
	}
	return false
}

// SessionConvertToLLM normalizes session messages (including legacy Rust custom roles) into wire LLM messages.
func SessionConvertToLLM(messages []ai.Message) []ai.Message {
	out := make([]ai.Message, 0, len(messages))
	for _, msg := range messages {
		switch msg.Role {
		case "user", "assistant", "toolResult", "system":
			out = append(out, *cloneMessage(&msg))
		case "compactionSummary":
			summary := msg.PlainText()
			if dm, ok := msg.Details.(map[string]any); ok {
				if s, ok := dm["summary"].(string); ok && s != "" {
					summary = s
				}
			}
			ts := msg.Timestamp
			if ts == 0 {
				ts = nowMillis()
			}
			out = append(out, ai.Message{
				Role:      "user",
				Content:   []ai.ContentBlock{ai.TextBlock(CompactionSummaryPrefix + summary + CompactionSummarySuffix)},
				Timestamp: ts,
			})
		case "branchSummary":
			summary := msg.PlainText()
			if dm, ok := msg.Details.(map[string]any); ok {
				if s, ok := dm["summary"].(string); ok && s != "" {
					summary = s
				}
			}
			ts := msg.Timestamp
			if ts == 0 {
				ts = nowMillis()
			}
			out = append(out, ai.Message{
				Role:      "user",
				Content:   []ai.ContentBlock{ai.TextBlock(BranchSummaryPrefix + summary + BranchSummarySuffix)},
				Timestamp: ts,
			})
		case "custom":
			if len(msg.Content) > 0 {
				cp := *cloneMessage(&msg)
				cp.Role = "user"
				if cp.Timestamp == 0 {
					cp.Timestamp = nowMillis()
				}
				out = append(out, cp)
			}
		}
	}
	return out
}

func entryToContextMessages(entry SessionEntry) []ai.Message {
	switch entry.Type {
	case EntryTypeMessage:
		if entry.Message == nil {
			return nil
		}
		return []ai.Message{*cloneMessage(entry.Message)}
	case EntryTypeCompaction:
		return []ai.Message{
			CreateCompactionSummaryMessage(entry.Summary, entry.TokensBefore, isoToMillis(entry.Timestamp)),
		}
	case EntryTypeBranchSummary:
		if entry.Summary == "" {
			return nil
		}
		return []ai.Message{
			CreateBranchSummaryMessage(entry.Summary, entry.FromID, isoToMillis(entry.Timestamp)),
		}
	default:
		return nil
	}
}

func isValidEntryType(t string) bool {
	switch t {
	case EntryTypeMessage,
		EntryTypeCompaction,
		EntryTypeBranchSummary,
		EntryTypeModelChange,
		EntryTypeThinkingLevelChange,
		EntryTypeLabel,
		EntryTypeSessionInfo:
		return true
	default:
		return false
	}
}

func parseJSONLLine(line string) (*SessionHeader, *SessionEntry, bool) {
	trimmed := strings.TrimSpace(line)
	if trimmed == "" {
		return nil, nil, false
	}
	var probe struct {
		Type string `json:"type"`
	}
	if err := json.Unmarshal([]byte(trimmed), &probe); err != nil || probe.Type == "" {
		return nil, nil, false
	}
	if probe.Type == EntryTypeSession {
		var h SessionHeader
		if err := json.Unmarshal([]byte(trimmed), &h); err != nil || h.ID == "" {
			return nil, nil, false
		}
		return &h, nil, true
	}
	if !isValidEntryType(probe.Type) {
		return nil, nil, false
	}
	var e SessionEntry
	if err := json.Unmarshal([]byte(trimmed), &e); err != nil || e.ID == "" {
		return nil, nil, false
	}
	if e.Type == EntryTypeMessage && e.Message == nil {
		return nil, nil, false
	}
	return nil, &e, true
}

// ParseSessionEntries parses JSONL content into an optional header and entry slice, skipping malformed lines.
func ParseSessionEntries(content string) (*SessionHeader, []SessionEntry) {
	var header *SessionHeader
	var entries []SessionEntry
	for _, line := range strings.Split(content, "\n") {
		h, e, ok := parseJSONLLine(line)
		if !ok {
			continue
		}
		if h != nil {
			if header == nil {
				header = h
			}
		} else if e != nil {
			entries = append(entries, *e)
		}
	}
	return header, entries
}

func buildPath(entries []SessionEntry, leafID string) []SessionEntry {
	if len(entries) == 0 {
		return nil
	}
	byID := make(map[string]int, len(entries))
	for i := range entries {
		byID[entries[i].ID] = i
	}

	var curIdx int
	if leafID != "" {
		idx, ok := byID[leafID]
		if !ok {
			return nil
		}
		curIdx = idx
	} else {
		curIdx = len(entries) - 1
	}

	var rev []SessionEntry
	visited := make(map[string]struct{})
	for {
		cur := entries[curIdx]
		if _, seen := visited[cur.ID]; seen {
			break
		}
		visited[cur.ID] = struct{}{}
		rev = append(rev, cur)
		pid := cur.ParentIDValue()
		if pid == "" {
			break
		}
		nextIdx, ok := byID[pid]
		if !ok {
			break
		}
		curIdx = nextIdx
	}

	for i, j := 0, len(rev)-1; i < j; i, j = i+1, j-1 {
		rev[i], rev[j] = rev[j], rev[i]
	}
	return rev
}

// BuildContextEntries returns the compaction-aware active entry slice ending at leafID (or latest entry if empty).
func BuildContextEntries(entries []SessionEntry, leafID string) []SessionEntry {
	path := buildPath(entries, leafID)
	if len(path) == 0 {
		return nil
	}

	latestCompIdx := -1
	for i := range path {
		if path[i].Type == EntryTypeCompaction {
			latestCompIdx = i
		}
	}
	if latestCompIdx < 0 {
		out := make([]SessionEntry, len(path))
		for i := range path {
			out[i] = cloneEntry(path[i])
		}
		return out
	}

	comp := path[latestCompIdx]
	firstKeptID := comp.FirstKeptEntryID

	result := make([]SessionEntry, 0, len(path))
	result = append(result, cloneEntry(comp))

	foundFirstKept := false
	for i := 0; i < latestCompIdx; i++ {
		if path[i].ID == firstKeptID {
			foundFirstKept = true
		}
		if foundFirstKept {
			if path[i].Type == EntryTypeMessage && path[i].Message != nil && path[i].Message.Role == "system" {
				continue
			}
			result = append(result, cloneEntry(path[i]))
		}
	}
	for i := latestCompIdx + 1; i < len(path); i++ {
		result = append(result, cloneEntry(path[i]))
	}
	return result
}

// BuildSessionContext walks the branch ending at leafID (or latest entry if empty) and builds SessionContext.
func BuildSessionContext(entries []SessionEntry, leafID string) SessionContext {
	path := buildPath(entries, leafID)
	thinkingLevel := ai.ThinkingOff
	var model *ModelRef

	for i := range path {
		switch path[i].Type {
		case EntryTypeThinkingLevelChange:
			thinkingLevel = path[i].ThinkingLevel
		case EntryTypeModelChange:
			model = &ModelRef{Provider: path[i].Provider, ModelID: path[i].ModelID}
		case EntryTypeMessage:
			if path[i].Message != nil && path[i].Message.Role == "assistant" {
				if path[i].Message.Provider != "" || path[i].Message.Model != "" {
					model = &ModelRef{Provider: path[i].Message.Provider, ModelID: path[i].Message.Model}
				}
			}
		}
	}

	ctxEntries := BuildContextEntries(entries, leafID)
	messages := make([]ai.Message, 0, len(ctxEntries))
	for idx, entry := range ctxEntries {
		// Only the newest compaction at index 0 emits a compaction summary;
		// older compaction entries retained in the kept range are skipped.
		if entry.Type == EntryTypeCompaction && idx > 0 {
			continue
		}
		messages = append(messages, entryToContextMessages(entry)...)
	}

	return SessionContext{
		Messages:      messages,
		ThinkingLevel: thinkingLevel,
		Model:         model,
	}
}

func extractMessageText(msg *ai.Message) string {
	if msg == nil {
		return ""
	}
	var parts []string
	for _, b := range msg.Content {
		if b.Type == "text" && b.Text != "" {
			parts = append(parts, b.Text)
		}
	}
	return strings.Join(parts, " ")
}

func rebuildSidecarFromJSONL(jsonlPath string) (SessionSidecarIndex, error) {
	fileSize, modifiedMs, err := fileSizeAndModifiedMs(jsonlPath)
	if err != nil {
		return SessionSidecarIndex{}, err
	}

	f, err := os.Open(jsonlPath)
	if err != nil {
		return SessionSidecarIndex{}, err
	}
	defer f.Close()

	reader := bufio.NewReader(f)
	var header *SessionHeader
	var entryCount int
	var leafID string
	var name string
	var lastEntryOffset int64
	var lastTimestampMs *int64
	var messageCount int
	var firstMessage string

	var offset int64
	for {
		line, readErr := reader.ReadString('\n')
		if len(line) == 0 && readErr != nil {
			break
		}
		lineStart := offset
		offset += int64(len(line))

		if strings.TrimSpace(line) != "" {
			h, e, ok := parseJSONLLine(line)
			if ok {
				if h != nil {
					if header == nil {
						if lastTimestampMs == nil {
							if ms, ok := parseISOMillis(h.Timestamp); ok {
								v := ms
								lastTimestampMs = &v
							}
						}
						header = h
					}
				} else if e != nil {
					entryCount++
					lastEntryOffset = lineStart
					leafID = e.ID
					if ms, ok := parseISOMillis(e.Timestamp); ok {
						if lastTimestampMs == nil || ms > *lastTimestampMs {
							v := ms
							lastTimestampMs = &v
						}
					}
					switch e.Type {
					case EntryTypeSessionInfo:
						name = strings.TrimSpace(derefStr(e.Name))
					case EntryTypeMessage:
						messageCount++
						if firstMessage == "" && e.Message != nil && e.Message.Role == "user" {
							if txt := extractMessageText(e.Message); txt != "" {
								firstMessage = txt
							}
						}
					}
				}
			}
		}

		if readErr != nil {
			if errors.Is(readErr, io.EOF) {
				break
			}
			break
		}
	}

	if header == nil {
		return SessionSidecarIndex{}, fmt.Errorf("%w: missing valid session header in %s", ErrInvalidSessionFile, jsonlPath)
	}
	if firstMessage == "" {
		firstMessage = "(no messages)"
	}
	modifiedAt := header.Timestamp
	if lastTimestampMs != nil {
		modifiedAt = millisToISO(*lastTimestampMs)
	}

	return SessionSidecarIndex{
		Version:         SessionSidecarVersion,
		ID:              header.ID,
		FileSize:        fileSize,
		ModifiedMs:      modifiedMs,
		CreatedAt:       header.Timestamp,
		ModifiedAt:      modifiedAt,
		EntryCount:      entryCount,
		Header:          *header,
		LeafID:          leafID,
		Name:            name,
		LastEntryOffset: lastEntryOffset,
		LastTimestampMs: lastTimestampMs,
		MessageCount:    messageCount,
		FirstMessage:    firstMessage,
	}, nil
}

// SessionManager manages a Pi v3 append-only tree session (in-memory or JSONL file-backed).
// All methods are goroutine-safe. File handles are always closed immediately after each operation
// so files can be renamed or deleted cleanly on Windows.
type SessionManager struct {
	mu               sync.RWMutex
	persistenceError string
	header           SessionHeader
	sessionFile      string
	db               *store.Store
	entries          []SessionEntry
	byID             map[string]int
	labelsByID       map[string]string
	leafID           string
	lastEntryOffset  int64
	messageCount     int
	firstMessage     string
}

// InMemory creates a non-persisted in-memory SessionManager.
func InMemory(cwd string) *SessionManager {
	return &SessionManager{
		header: SessionHeader{
			Type:      EntryTypeSession,
			Version:   CurrentSessionVersion,
			ID:        newUUIDv4(),
			Timestamp: nowISO(),
			Cwd:       cwd,
		},
		byID:       make(map[string]int),
		labelsByID: make(map[string]string),
	}
}

// Create initializes a new JSONL v3 session file in sessionsDir and writes its sidecar index.
func Create(cwd, sessionsDir string, requiresRunLog bool) (*SessionManager, error) {
	return CreateWithBinding(cwd, sessionsDir, requiresRunLog, TimelineBinding{})
}

// CreateWithBinding writes the association in the original header. It survives
// branches, compaction and index rebuilds without a second metadata store.
func CreateWithBinding(cwd, sessionsDir string, requiresRunLog bool, binding TimelineBinding) (*SessionManager, error) {
	if err := os.MkdirAll(sessionsDir, 0o755); err != nil {
		return nil, err
	}

	id := newUUIDv4()
	timestamp := nowISO()
	fileName := fmt.Sprintf("%s_%s.jsonl", safeFileTimestamp(timestamp), id)
	filePath := filepath.Join(sessionsDir, fileName)

	header := SessionHeader{
		TimelineBinding: binding,
		RequiresRunLog:  requiresRunLog,
		Type:            EntryTypeSession,
		Version:         CurrentSessionVersion,
		ID:              id,
		Timestamp:       timestamp,
		Cwd:             cwd,
	}

	raw, err := json.Marshal(&header)
	if err != nil {
		return nil, err
	}
	f, err := os.OpenFile(filePath, os.O_CREATE|os.O_WRONLY|os.O_TRUNC, 0o600)
	if err != nil {
		return nil, err
	}
	_, writeErr := f.Write(append(raw, '\n'))
	closeErr := f.Close()
	if writeErr != nil {
		return nil, writeErr
	}
	if closeErr != nil {
		return nil, closeErr
	}

	sm := &SessionManager{
		header:      header,
		sessionFile: filePath,
		byID:        make(map[string]int),
		labelsByID:  make(map[string]string),
	}
	sm.syncSidecarBestEffortLocked()
	return sm, nil
}

// Open opens an existing Pi v3 JSONL session file, skipping any blank or corrupt/truncated lines.
func Open(path string) (*SessionManager, error) {
	f, err := os.Open(path)
	if err != nil {
		return nil, err
	}

	reader := bufio.NewReader(f)
	var header *SessionHeader
	var entries []SessionEntry
	var hadTrailingIncomplete bool
	var lastEntryOffset int64
	var offset int64

	for {
		line, readErr := reader.ReadString('\n')
		if len(line) == 0 && readErr != nil {
			if !errors.Is(readErr, io.EOF) {
				hadTrailingIncomplete = true
			}
			break
		}
		lineStart := offset
		offset += int64(len(line))

		if strings.TrimSpace(line) != "" {
			h, e, ok := parseJSONLLine(line)
			if ok {
				if h != nil {
					if header == nil {
						header = h
					}
				} else if e != nil {
					lastEntryOffset = lineStart
					entries = append(entries, *e)
				}
			} else {
				hadTrailingIncomplete = true
			}
		}

		if readErr != nil {
			if !errors.Is(readErr, io.EOF) {
				hadTrailingIncomplete = true
			}
			break
		}
	}
	_ = f.Close()

	if header == nil {
		return nil, fmt.Errorf("%w: missing valid session header in %s", ErrInvalidSessionFile, path)
	}

	if hadTrailingIncomplete {
		// Ensure subsequent appends start on a fresh line without disturbing existing bytes.
		if raw, err := os.ReadFile(path); err == nil && len(raw) > 0 && raw[len(raw)-1] != '\n' {
			if af, err := os.OpenFile(path, os.O_WRONLY|os.O_APPEND, 0o600); err == nil {
				_, _ = af.Write([]byte{'\n'})
				_ = af.Close()
			}
		}
	}

	sm := &SessionManager{
		header:          *header,
		sessionFile:     path,
		entries:         entries,
		byID:            make(map[string]int, len(entries)),
		labelsByID:      make(map[string]string),
		lastEntryOffset: lastEntryOffset,
	}
	sm.rebuildIndexLocked()
	return sm, nil
}

// ContinueRecent opens the most recently modified session matching cwd, or creates a new one.
func ContinueRecent(cwd, sessionsDir string) (*SessionManager, error) {
	if _, err := os.Stat(sessionsDir); err == nil {
		summaries, err := ListSessions(sessionsDir)
		if err != nil {
			return nil, err
		}
		for _, s := range summaries {
			if s.Cwd == cwd {
				return Open(s.Path)
			}
		}
	}
	return Create(cwd, sessionsDir, false)
}

// Delete removes a session JSONL file and its `.idx.json` sidecar cleanly (Windows-safe).
func Delete(path string) error {
	if err := os.Remove(path); err != nil {
		return err
	}
	sidecar := SessionSidecarPath(path)
	if err := os.Remove(sidecar); err != nil && !errors.Is(err, os.ErrNotExist) {
		return err
	}
	return nil
}

// ReadSessionIndex reads metadata in O(1) from `<jsonlPath>.idx.json` when valid and fresh,
// or self-heals by rebuilding and atomically writing the sidecar when missing, corrupt,
// version-mismatched, or stale (`fileSize` / `modifiedMs` mismatch).
// Returns (index, loadedFromSidecar, error).
func ReadSessionIndex(jsonlPath string) (SessionSidecarIndex, bool, error) {
	fileSize, modifiedMs, err := fileSizeAndModifiedMs(jsonlPath)
	if err != nil {
		return SessionSidecarIndex{}, false, err
	}
	sidecarPath := SessionSidecarPath(jsonlPath)
	if raw, err := os.ReadFile(sidecarPath); err == nil {
		var idx SessionSidecarIndex
		if err := json.Unmarshal(raw, &idx); err == nil {
			if idx.Version == SessionSidecarVersion &&
				idx.FileSize == fileSize &&
				idx.ModifiedMs == modifiedMs &&
				idx.Header.ID != "" {
				if idx.ID == "" {
					idx.ID = idx.Header.ID
				}
				if idx.CreatedAt == "" {
					idx.CreatedAt = idx.Header.Timestamp
				}
				if idx.ModifiedAt == "" {
					if idx.LastTimestampMs != nil {
						idx.ModifiedAt = millisToISO(*idx.LastTimestampMs)
					} else {
						idx.ModifiedAt = idx.Header.Timestamp
					}
				}
				return idx, true, nil
			}
		}
	}

	rebuilt, err := rebuildSidecarFromJSONL(jsonlPath)
	if err != nil {
		return SessionSidecarIndex{}, false, err
	}
	_ = writeSidecarAtomic(jsonlPath, &rebuilt)
	return rebuilt, false, nil
}

// ListSessionsIndexed lists all valid `*.jsonl` sessions in sessionsDir using O(1) sidecar indexes,
// ignoring `*.idx.json` and `*.run.jsonl`, sorted newest-first.
func ListSessionsIndexed(sessionsDir string) ([]SessionListItem, error) {
	entries, err := os.ReadDir(sessionsDir)
	if err != nil {
		if errors.Is(err, os.ErrNotExist) {
			return nil, nil
		}
		return nil, err
	}

	var items []SessionListItem
	for _, de := range entries {
		if de.IsDir() {
			continue
		}
		name := de.Name()
		if !strings.HasSuffix(name, ".jsonl") || strings.HasSuffix(name, ".run.jsonl") {
			continue
		}
		fullPath := filepath.Join(sessionsDir, name)
		idx, fromSidecar, err := ReadSessionIndex(fullPath)
		if err != nil {
			continue
		}
		items = append(items, SessionListItem{
			Path:              fullPath,
			Index:             idx,
			LoadedFromSidecar: fromSidecar,
		})
	}

	sort.Slice(items, func(i, j int) bool {
		aTs := items[i].Index.ModifiedMs
		if items[i].Index.LastTimestampMs != nil {
			aTs = *items[i].Index.LastTimestampMs
		}
		bTs := items[j].Index.ModifiedMs
		if items[j].Index.LastTimestampMs != nil {
			bTs = *items[j].Index.LastTimestampMs
		}
		if aTs != bTs {
			return aTs > bTs
		}
		return items[i].Index.ModifiedMs > items[j].Index.ModifiedMs
	})

	return items, nil
}

// ListSessions lists all valid sessions in sessionsDir sorted newest-first.
func ListSessions(sessionsDir string) ([]SessionSummary, error) {
	items, err := ListSessionsIndexed(sessionsDir)
	if err != nil {
		return nil, err
	}
	summaries := make([]SessionSummary, 0, len(items))
	for _, item := range items {
		idx := item.Index
		modified := idx.Header.Timestamp
		if idx.LastTimestampMs != nil {
			modified = millisToISO(*idx.LastTimestampMs)
		}
		firstMsg := idx.FirstMessage
		if firstMsg == "" {
			firstMsg = "(no messages)"
		}
		summaries = append(summaries, SessionSummary{
			TimelineBinding: idx.Header.TimelineBinding,
			ID:              idx.Header.ID,
			Path:            item.Path,
			Cwd:             idx.Header.Cwd,
			Name:            idx.Name,
			ParentSession:   idx.Header.ParentSession,
			Created:         idx.Header.Timestamp,
			Modified:        modified,
			MessageCount:    idx.MessageCount,
			FirstMessage:    firstMsg,
			FileSize:        idx.FileSize,
		})
	}
	return summaries, nil
}

func (sm *SessionManager) rebuildIndexLocked() {
	sm.byID = make(map[string]int, len(sm.entries))
	sm.labelsByID = make(map[string]string)
	sm.leafID = ""
	sm.messageCount = 0
	sm.firstMessage = ""

	for i := range sm.entries {
		e := &sm.entries[i]
		sm.byID[e.ID] = i
		sm.leafID = e.ID
		switch e.Type {
		case EntryTypeLabel:
			if lbl := derefStr(e.Label); lbl != "" {
				sm.labelsByID[e.TargetID] = lbl
			} else {
				delete(sm.labelsByID, e.TargetID)
			}
		case EntryTypeMessage:
			sm.messageCount++
			if sm.firstMessage == "" && e.Message != nil && e.Message.Role == "user" {
				if txt := extractMessageText(e.Message); txt != "" {
					sm.firstMessage = txt
				}
			}
		}
	}
}

func (sm *SessionManager) sessionNameLocked() string {
	for i := len(sm.entries) - 1; i >= 0; i-- {
		if sm.entries[i].Type == EntryTypeSessionInfo {
			return strings.TrimSpace(derefStr(sm.entries[i].Name))
		}
	}
	return ""
}

func (sm *SessionManager) syncSidecarBestEffortLocked() {
	if sm.sessionFile == "" {
		return
	}
	fileSize, modifiedMs, err := fileSizeAndModifiedMs(sm.sessionFile)
	if err != nil {
		return
	}
	var lastTimestampMs *int64
	if ms, ok := parseISOMillis(sm.header.Timestamp); ok {
		v := ms
		lastTimestampMs = &v
	}
	for i := range sm.entries {
		if ms, ok := parseISOMillis(sm.entries[i].Timestamp); ok {
			if lastTimestampMs == nil || ms > *lastTimestampMs {
				v := ms
				lastTimestampMs = &v
			}
		}
	}
	firstMsg := sm.firstMessage
	if firstMsg == "" {
		firstMsg = "(no messages)"
	}
	modifiedAt := sm.header.Timestamp
	if lastTimestampMs != nil {
		modifiedAt = millisToISO(*lastTimestampMs)
	}
	idx := &SessionSidecarIndex{
		Version:         SessionSidecarVersion,
		ID:              sm.header.ID,
		FileSize:        fileSize,
		ModifiedMs:      modifiedMs,
		CreatedAt:       sm.header.Timestamp,
		ModifiedAt:      modifiedAt,
		EntryCount:      len(sm.entries),
		Header:          sm.header,
		LeafID:          sm.leafID,
		Name:            sm.sessionNameLocked(),
		LastEntryOffset: sm.lastEntryOffset,
		LastTimestampMs: lastTimestampMs,
		MessageCount:    sm.messageCount,
		FirstMessage:    firstMsg,
	}
	_ = writeSidecarAtomic(sm.sessionFile, idx)
}

// Checkpoint flushes persisted session data to disk before its branch anchor is referenced by a run log.
func (sm *SessionManager) Checkpoint() error {
	sm.mu.Lock()
	defer sm.mu.Unlock()
	if sm.persistenceError != "" {
		return fmt.Errorf("%w: %s", ErrInvalidSessionFile, sm.persistenceError)
	}
	if sm.db != nil || sm.sessionFile == "" {
		return nil
	}
	f, err := os.OpenFile(sm.sessionFile, os.O_WRONLY, 0o600)
	if err != nil {
		return err
	}
	syncErr := f.Sync()
	closeErr := f.Close()
	if syncErr != nil {
		return syncErr
	}
	return closeErr
}

func (sm *SessionManager) appendEntryLocked(entry SessionEntry) (string, error) {
	id, err := sm.tryAppendEntryLocked(entry, nil)
	if err != nil && sm.persistenceError == "" {
		sm.persistenceError = err.Error()
	}
	return id, err
}

func (sm *SessionManager) tryAppendEntryLocked(entry SessionEntry, journal *store.JournalRecordRow) (string, error) {
	if sm.persistenceError != "" {
		return "", fmt.Errorf("%w: %s", ErrInvalidSessionFile, sm.persistenceError)
	}
	var entryOffset int64
	if sm.db != nil {
		if err := sm.appendEntryToStoreLocked(entry, journal); err != nil {
			return "", err
		}
	} else if sm.sessionFile != "" {
		if info, err := os.Stat(sm.sessionFile); err == nil {
			entryOffset = info.Size()
		}
		raw, err := json.Marshal(entry)
		if err != nil {
			return "", err
		}
		f, err := os.OpenFile(sm.sessionFile, os.O_CREATE|os.O_WRONLY|os.O_APPEND, 0o600)
		if err != nil {
			return "", err
		}
		_, writeErr := f.Write(append(raw, '\n'))
		closeErr := f.Close()
		if writeErr != nil {
			return "", writeErr
		}
		if closeErr != nil {
			return "", closeErr
		}
	}

	if entry.Type == EntryTypeMessage && entry.Message != nil {
		sm.messageCount++
		if sm.firstMessage == "" && entry.Message.Role == "user" {
			if txt := extractMessageText(entry.Message); txt != "" {
				sm.firstMessage = txt
			}
		}
	}

	idx := len(sm.entries)
	sm.entries = append(sm.entries, entry)
	sm.byID[entry.ID] = idx
	sm.leafID = entry.ID
	sm.lastEntryOffset = entryOffset
	sm.syncSidecarBestEffortLocked()
	return entry.ID, nil
}

// SessionID returns the session UUID.
func (sm *SessionManager) SessionID() string {
	sm.mu.RLock()
	defer sm.mu.RUnlock()
	return sm.header.ID
}

// Cwd returns the session's recorded working directory.
func (sm *SessionManager) Cwd() string {
	sm.mu.RLock()
	defer sm.mu.RUnlock()
	return sm.header.Cwd
}

// Header returns a copy of the session header.
func (sm *SessionManager) Header() SessionHeader {
	sm.mu.RLock()
	defer sm.mu.RUnlock()
	return sm.header
}

// SessionFile returns the JSONL file path or empty string for in-memory sessions.
func (sm *SessionManager) SessionFile() string {
	sm.mu.RLock()
	defer sm.mu.RUnlock()
	return sm.sessionFile
}

// IsPersisted reports whether this session is backed by a JSONL file on disk.
func (sm *SessionManager) IsPersisted() bool {
	sm.mu.RLock()
	defer sm.mu.RUnlock()
	return sm.sessionFile != ""
}

// SessionName returns the latest non-empty session_info name, or empty string if unset.
func (sm *SessionManager) SessionName() string {
	sm.mu.RLock()
	defer sm.mu.RUnlock()
	return sm.sessionNameLocked()
}

// LeafID returns the current active leaf entry ID, or empty string if none.
func (sm *SessionManager) LeafID() string {
	sm.mu.RLock()
	defer sm.mu.RUnlock()
	return sm.leafID
}

// GetEntry returns a copy of the entry with the given ID, if present.
func (sm *SessionManager) GetEntry(id string) (SessionEntry, bool) {
	sm.mu.RLock()
	defer sm.mu.RUnlock()
	idx, ok := sm.byID[id]
	if !ok {
		return SessionEntry{}, false
	}
	return cloneEntry(sm.entries[idx]), true
}

// GetEntries returns a shallow-cloned copy of all entries in append order.
func (sm *SessionManager) GetEntries() []SessionEntry {
	sm.mu.RLock()
	defer sm.mu.RUnlock()
	out := make([]SessionEntry, len(sm.entries))
	for i := range sm.entries {
		out[i] = cloneEntry(sm.entries[i])
	}
	return out
}

// GetLabel returns the resolved label for targetID, if any.
func (sm *SessionManager) GetLabel(targetID string) (string, bool) {
	sm.mu.RLock()
	defer sm.mu.RUnlock()
	v, ok := sm.labelsByID[targetID]
	return v, ok
}

// AppendMessage appends a message entry as a child of the current leaf.
func (sm *SessionManager) AppendMessage(message ai.Message) (string, error) {
	sm.mu.Lock()
	defer sm.mu.Unlock()
	return sm.appendEntryLocked(sm.messageEntryLocked(message))
}

func (sm *SessionManager) messageEntryLocked(message ai.Message) SessionEntry {
	msgCopy := cloneMessage(&message)
	if msgCopy.Timestamp == 0 {
		msgCopy.Timestamp = nowMillis()
	}
	if msgCopy.Content == nil {
		msgCopy.Content = []ai.ContentBlock{}
	}
	return SessionEntry{
		Type:      EntryTypeMessage,
		ID:        generateShortID(sm.byID),
		ParentID:  strPtr(sm.leafID),
		Timestamp: nowISO(),
		Message:   msgCopy,
	}
}

// AppendCompaction appends a compaction entry summarizing entries prior to firstKeptEntryID.
func (sm *SessionManager) AppendCompaction(summary, firstKeptEntryID string, tokensBefore int, details any) (string, error) {
	sm.mu.Lock()
	defer sm.mu.Unlock()
	entry := SessionEntry{
		Type:             EntryTypeCompaction,
		ID:               generateShortID(sm.byID),
		ParentID:         strPtr(sm.leafID),
		Timestamp:        nowISO(),
		Summary:          summary,
		FirstKeptEntryID: firstKeptEntryID,
		TokensBefore:     tokensBefore,
		Details:          details,
	}
	return sm.appendEntryLocked(entry)
}

// AppendBranchSummary appends a branch_summary entry describing an abandoned branch.
func (sm *SessionManager) AppendBranchSummary(fromID, summary string, details any) (string, error) {
	sm.mu.Lock()
	defer sm.mu.Unlock()
	entry := SessionEntry{
		Type:      EntryTypeBranchSummary,
		ID:        generateShortID(sm.byID),
		ParentID:  strPtr(sm.leafID),
		Timestamp: nowISO(),
		FromID:    fromID,
		Summary:   summary,
		Details:   details,
	}
	return sm.appendEntryLocked(entry)
}

// AppendModelChange appends a model_change entry.
func (sm *SessionManager) AppendModelChange(provider, modelID string) (string, error) {
	sm.mu.Lock()
	defer sm.mu.Unlock()
	entry := SessionEntry{
		Type:      EntryTypeModelChange,
		ID:        generateShortID(sm.byID),
		ParentID:  strPtr(sm.leafID),
		Timestamp: nowISO(),
		Provider:  provider,
		ModelID:   modelID,
	}
	return sm.appendEntryLocked(entry)
}

// AppendThinkingLevelChange appends a thinking_level_change entry.
func (sm *SessionManager) AppendThinkingLevelChange(level ai.ThinkingLevel) (string, error) {
	sm.mu.Lock()
	defer sm.mu.Unlock()
	entry := SessionEntry{
		Type:          EntryTypeThinkingLevelChange,
		ID:            generateShortID(sm.byID),
		ParentID:      strPtr(sm.leafID),
		Timestamp:     nowISO(),
		ThinkingLevel: level,
	}
	return sm.appendEntryLocked(entry)
}

// AppendLabel appends a label entry targeting targetID. Passing empty label clears the label.
func (sm *SessionManager) AppendLabel(targetID, label string) (string, error) {
	sm.mu.Lock()
	defer sm.mu.Unlock()
	if _, ok := sm.byID[targetID]; !ok {
		return "", fmt.Errorf("%w: %s", ErrEntryNotFound, targetID)
	}
	var lblPtr *string
	if label != "" {
		cp := label
		lblPtr = &cp
	}
	entry := SessionEntry{
		Type:      EntryTypeLabel,
		ID:        generateShortID(sm.byID),
		ParentID:  strPtr(sm.leafID),
		Timestamp: nowISO(),
		TargetID:  targetID,
		Label:     lblPtr,
	}
	id, err := sm.appendEntryLocked(entry)
	if err != nil {
		return "", err
	}
	if lblPtr != nil {
		sm.labelsByID[targetID] = *lblPtr
	} else {
		delete(sm.labelsByID, targetID)
	}
	return id, nil
}

// AppendSessionInfo appends a session_info entry setting or clearing the session name.
func (sm *SessionManager) AppendSessionInfo(name string) (string, error) {
	sm.mu.Lock()
	defer sm.mu.Unlock()
	cleaned := strings.TrimSpace(strings.NewReplacer("\r", " ", "\n", " ").Replace(name))
	var namePtr *string
	if cleaned != "" {
		namePtr = &cleaned
	}
	entry := SessionEntry{
		Type:      EntryTypeSessionInfo,
		ID:        generateShortID(sm.byID),
		ParentID:  strPtr(sm.leafID),
		Timestamp: nowISO(),
		Name:      namePtr,
	}
	return sm.appendEntryLocked(entry)
}

// Branch moves the active leaf pointer to entryID so subsequent appends fork from entryID.
func (sm *SessionManager) Branch(entryID string) error {
	sm.mu.Lock()
	defer sm.mu.Unlock()
	if _, ok := sm.byID[entryID]; !ok {
		return fmt.Errorf("%w: %s", ErrEntryNotFound, entryID)
	}
	sm.leafID = entryID
	return nil
}

// ResetLeaf clears the active leaf pointer (next append becomes a new root entry).
func (sm *SessionManager) ResetLeaf() {
	sm.mu.Lock()
	defer sm.mu.Unlock()
	sm.leafID = ""
}

// GetBranch returns the root-to-leaf entry slice. Pass an optional entryID to inspect a specific leaf.
func (sm *SessionManager) GetBranch(fromID ...string) []SessionEntry {
	sm.mu.RLock()
	defer sm.mu.RUnlock()
	start := sm.leafID
	if len(fromID) > 0 && fromID[0] != "" {
		start = fromID[0]
	}
	if start == "" {
		return nil
	}
	var rev []SessionEntry
	visited := make(map[string]struct{})
	curID := start
	for {
		idx, ok := sm.byID[curID]
		if !ok {
			break
		}
		if _, seen := visited[curID]; seen {
			break
		}
		visited[curID] = struct{}{}
		entry := cloneEntry(sm.entries[idx])
		rev = append(rev, entry)
		pid := entry.ParentIDValue()
		if pid == "" {
			break
		}
		curID = pid
	}
	for i, j := 0, len(rev)-1; i < j; i, j = i+1, j-1 {
		rev[i], rev[j] = rev[j], rev[i]
	}
	return rev
}

// GetTree builds the full forest of SessionTreeNodes with children sorted chronologically by timestamp.
func (sm *SessionManager) GetTree() []SessionTreeNode {
	sm.mu.RLock()
	defer sm.mu.RUnlock()
	if len(sm.entries) == 0 {
		return nil
	}

	childrenMap := make(map[string][]int)
	var rootIndices []int

	for i := range sm.entries {
		e := &sm.entries[i]
		pid := e.ParentIDValue()
		if pid == "" || pid == e.ID {
			rootIndices = append(rootIndices, i)
		} else if _, ok := sm.byID[pid]; ok {
			childrenMap[pid] = append(childrenMap[pid], i)
		} else {
			rootIndices = append(rootIndices, i)
		}
	}

	var buildNode func(idx int) SessionTreeNode
	buildNode = func(idx int) SessionTreeNode {
		entry := cloneEntry(sm.entries[idx])
		childIndices := childrenMap[entry.ID]
		children := make([]SessionTreeNode, 0, len(childIndices))
		for _, ci := range childIndices {
			children = append(children, buildNode(ci))
		}
		sort.SliceStable(children, func(i, j int) bool {
			return children[i].Entry.Timestamp < children[j].Entry.Timestamp
		})
		return SessionTreeNode{
			Entry:    entry,
			Children: children,
			Label:    sm.labelsByID[entry.ID],
		}
	}

	roots := make([]SessionTreeNode, 0, len(rootIndices))
	for _, idx := range rootIndices {
		roots = append(roots, buildNode(idx))
	}
	return roots
}

// CreateBranchedSession writes a new standalone JSONL session containing the branch ending at leafID.
func (sm *SessionManager) CreateBranchedSession(leafID, targetDir string) (string, error) {
	sm.mu.RLock()
	path := sm.getBranchLocked(leafID)
	labelsCopy := make(map[string]string, len(sm.labelsByID))
	for k, v := range sm.labelsByID {
		labelsCopy[k] = v
	}
	cwd := sm.header.Cwd
	parentSession := sm.sessionFile
	sm.mu.RUnlock()

	if len(path) == 0 {
		return "", fmt.Errorf("%w: %s", ErrEntryNotFound, leafID)
	}

	var pathWithoutLabels []SessionEntry
	replacementByLabelID := make(map[string]string)
	var pendingLabelIDs []string
	var parentID string

	for _, entry := range path {
		if entry.Type == EntryTypeLabel {
			pendingLabelIDs = append(pendingLabelIDs, entry.ID)
			continue
		}
		for _, lid := range pendingLabelIDs {
			replacementByLabelID[lid] = entry.ID
		}
		pendingLabelIDs = pendingLabelIDs[:0]

		cloned := cloneEntry(entry)
		cloned.ParentID = strPtr(parentID)
		if cloned.Type == EntryTypeCompaction && cloned.FirstKeptEntryID != cloned.ID {
			if rep, ok := replacementByLabelID[cloned.FirstKeptEntryID]; ok {
				cloned.FirstKeptEntryID = rep
			}
		}
		parentID = cloned.ID
		pathWithoutLabels = append(pathWithoutLabels, cloned)
	}

	usedIDs := make(map[string]struct{}, len(pathWithoutLabels))
	for _, e := range pathWithoutLabels {
		usedIDs[e.ID] = struct{}{}
	}

	var labelEntries []SessionEntry
	curParent := ""
	if len(pathWithoutLabels) > 0 {
		curParent = pathWithoutLabels[len(pathWithoutLabels)-1].ID
	}
	for _, e := range pathWithoutLabels {
		if lbl, ok := labelsCopy[e.ID]; ok && lbl != "" {
			newID := generateShortIDSet(usedIDs)
			usedIDs[newID] = struct{}{}
			lblCopy := lbl
			labelEntries = append(labelEntries, SessionEntry{
				Type:      EntryTypeLabel,
				ID:        newID,
				ParentID:  strPtr(curParent),
				Timestamp: nowISO(),
				TargetID:  e.ID,
				Label:     &lblCopy,
			})
			curParent = newID
		}
	}

	if err := os.MkdirAll(targetDir, 0o755); err != nil {
		return "", err
	}
	newID := newUUIDv4()
	ts := nowISO()
	newPath := filepath.Join(targetDir, fmt.Sprintf("%s_%s.jsonl", safeFileTimestamp(ts), newID))

	header := SessionHeader{
		Type:          EntryTypeSession,
		Version:       CurrentSessionVersion,
		ID:            newID,
		Timestamp:     ts,
		Cwd:           cwd,
		ParentSession: parentSession,
	}

	f, err := os.OpenFile(newPath, os.O_CREATE|os.O_WRONLY|os.O_TRUNC, 0o600)
	if err != nil {
		return "", err
	}
	writeLine := func(v any) error {
		b, err := json.Marshal(v)
		if err != nil {
			return err
		}
		_, err = f.Write(append(b, '\n'))
		return err
	}
	if err := writeLine(&header); err != nil {
		_ = f.Close()
		return "", err
	}
	for _, e := range pathWithoutLabels {
		if err := writeLine(e); err != nil {
			_ = f.Close()
			return "", err
		}
	}
	for _, e := range labelEntries {
		if err := writeLine(e); err != nil {
			_ = f.Close()
			return "", err
		}
	}
	if err := f.Close(); err != nil {
		return "", err
	}

	_, _, _ = ReadSessionIndex(newPath)
	return newPath, nil
}

func (sm *SessionManager) getBranchLocked(fromID string) []SessionEntry {
	start := sm.leafID
	if fromID != "" {
		start = fromID
	}
	if start == "" {
		return nil
	}
	var rev []SessionEntry
	visited := make(map[string]struct{})
	curID := start
	for {
		idx, ok := sm.byID[curID]
		if !ok {
			break
		}
		if _, seen := visited[curID]; seen {
			break
		}
		visited[curID] = struct{}{}
		entry := cloneEntry(sm.entries[idx])
		rev = append(rev, entry)
		pid := entry.ParentIDValue()
		if pid == "" {
			break
		}
		curID = pid
	}
	for i, j := 0, len(rev)-1; i < j; i, j = i+1, j-1 {
		rev[i], rev[j] = rev[j], rev[i]
	}
	return rev
}

// BuildContextEntries returns the compaction-aware active entries for the current leaf.
func (sm *SessionManager) BuildContextEntries() []SessionEntry {
	sm.mu.RLock()
	defer sm.mu.RUnlock()
	return BuildContextEntries(sm.entries, sm.leafID)
}

// BuildSessionContext resolves messages, thinking level, and model for the current leaf.
func (sm *SessionManager) BuildSessionContext() SessionContext {
	sm.mu.RLock()
	defer sm.mu.RUnlock()
	return BuildSessionContext(sm.entries, sm.leafID)
}

// BuildContext returns the compaction-aware LLM-ready message slice for the current leaf.
func (sm *SessionManager) BuildContext() []ai.Message {
	return sm.BuildSessionContext().Messages
}
