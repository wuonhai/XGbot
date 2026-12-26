package session

import (
	"encoding/json"
	"fmt"
	"strings"
	"time"

	"github.com/wuonhai/XGbot/internal/ai"
	"github.com/wuonhai/XGbot/internal/store"
)

// CreateInStore creates a new session persisted exclusively in SQLite WAL (zero .jsonl files).
func CreateInStore(st *store.Store, cwd string, requiresRunLog bool, binding TimelineBinding) (*SessionManager, error) {
	if st == nil {
		return nil, fmt.Errorf("session: sqlite store is nil")
	}
	id := newUUIDv4()
	timestamp := nowISO()
	header := SessionHeader{
		TimelineBinding: binding,
		RequiresRunLog:  requiresRunLog,
		Type:            EntryTypeSession,
		Version:         CurrentSessionVersion,
		ID:              id,
		Timestamp:       timestamp,
		Cwd:             cwd,
	}
	hdrJSON, err := json.Marshal(&header)
	if err != nil {
		return nil, err
	}
	now := time.Now().UnixMilli()
	if err := st.UpsertSession(store.SessionMeta{
		ID:            id,
		Cwd:           cwd,
		TimelineID:    binding.TimelineID,
		TaskID:        binding.TaskID,
		ParentSession: header.ParentSession,
		CreatedMs:     now,
		UpdatedMs:     now,
		HeaderJSON:    string(hdrJSON),
	}); err != nil {
		return nil, err
	}
	return &SessionManager{
		header:     header,
		db:         st,
		byID:       make(map[string]int),
		labelsByID: make(map[string]string),
	}, nil
}

// OpenInStore loads an existing session and its branch entry tree from SQLite WAL.
func OpenInStore(st *store.Store, sessionID string) (*SessionManager, error) {
	if st == nil {
		return nil, fmt.Errorf("session: sqlite store is nil")
	}
	meta, err := st.GetSession(sessionID)
	if err != nil {
		return nil, err
	}
	if meta == nil {
		return nil, fmt.Errorf("%w: session %q not found in sqlite store", ErrInvalidSessionFile, sessionID)
	}
	var header SessionHeader
	if err := json.Unmarshal([]byte(meta.HeaderJSON), &header); err != nil || header.ID == "" {
		header = SessionHeader{
			Type:      EntryTypeSession,
			Version:   CurrentSessionVersion,
			ID:        meta.ID,
			Timestamp: millisToISO(meta.CreatedMs),
			Cwd:       meta.Cwd,
			TimelineBinding: TimelineBinding{
				TimelineID: meta.TimelineID,
				TaskID:     meta.TaskID,
			},
			ParentSession: meta.ParentSession,
		}
	}

	rows, err := st.LoadSessionEntries(sessionID)
	if err != nil {
		return nil, err
	}
	entries := make([]SessionEntry, 0, len(rows))
	for _, r := range rows {
		var entry SessionEntry
		if err := json.Unmarshal([]byte(r.PayloadJSON), &entry); err != nil {
			continue
		}
		entries = append(entries, entry)
	}
	sm := &SessionManager{
		header:     header,
		db:         st,
		entries:    entries,
		byID:       make(map[string]int, len(entries)),
		labelsByID: make(map[string]string),
	}
	sm.rebuildIndexLocked()
	if meta.LeafID != "" {
		if _, ok := sm.byID[meta.LeafID]; ok {
			sm.leafID = meta.LeafID
		}
	}
	return sm, nil
}

// ListSessionsInStore lists all sessions directly from the indexed SQLite sessions table.
func ListSessionsInStore(st *store.Store) ([]SessionSummary, error) {
	if st == nil {
		return nil, nil
	}
	metas, err := st.ListSessions()
	if err != nil {
		return nil, err
	}
	out := make([]SessionSummary, 0, len(metas))
	for _, m := range metas {
		var hdr SessionHeader
		_ = json.Unmarshal([]byte(m.HeaderJSON), &hdr)
		if hdr.ID == "" {
			hdr.ID = m.ID
			hdr.Cwd = m.Cwd
			hdr.TimelineID = m.TimelineID
			hdr.TaskID = m.TaskID
			hdr.Timestamp = millisToISO(m.CreatedMs)
		}
		firstMsg := m.FirstMessage
		if firstMsg == "" {
			firstMsg = "(no messages)"
		}
		out = append(out, SessionSummary{
			TimelineBinding: hdr.TimelineBinding,
			ID:              m.ID,
			Path:            "sqlite://" + m.ID,
			Cwd:             m.Cwd,
			Name:            m.Name,
			ParentSession:   m.ParentSession,
			Created:         millisToISO(m.CreatedMs),
			Modified:        millisToISO(m.UpdatedMs),
			MessageCount:    m.MessageCount,
			FirstMessage:    firstMsg,
		})
	}
	return out, nil
}

// DeleteInStore atomically removes a session, its entries, journal records, and FTS index rows.
func DeleteInStore(st *store.Store, sessionID string) error {
	if st == nil {
		return nil
	}
	return st.DeleteSession(sessionID)
}

// AppendMessageWithJournal commits the message and its journal record together.
// build receives the proposed leaf under the session lock and must not reenter sm.
func (sm *SessionManager) AppendMessageWithJournal(message ai.Message, seq uint64, build func(leaf string) any) (string, error) {
	sm.mu.Lock()
	defer sm.mu.Unlock()
	if sm.db == nil || build == nil {
		return "", fmt.Errorf("session: journal append requires a SQLite store and a record builder")
	}
	entry := sm.messageEntryLocked(message)
	raw, err := json.Marshal(build(entry.ID))
	if err != nil {
		return "", err
	}
	// A failed transaction leaves the transcript untouched and can be retried.
	return sm.tryAppendEntryLocked(entry, &store.JournalRecordRow{
		SessionID:   sm.header.ID,
		RecordSeq:   seq,
		PayloadJSON: string(raw),
	})
}

func (sm *SessionManager) appendEntryToStoreLocked(entry SessionEntry, journal *store.JournalRecordRow) error {
	raw, err := json.Marshal(entry)
	if err != nil {
		return err
	}
	hdrJSON, _ := json.Marshal(&sm.header)
	var ftsText string
	if entry.Type == EntryTypeMessage && entry.Message != nil &&
		(entry.Message.Role == "user" || entry.Message.Role == "assistant") {
		ftsText = strings.TrimSpace(extractMessageText(entry.Message))
	}
	name := sm.sessionNameLocked()
	if entry.Type == EntryTypeSessionInfo && strings.TrimSpace(derefStr(entry.Name)) != "" {
		name = strings.TrimSpace(derefStr(entry.Name))
	}
	firstMsg := sm.firstMessage
	msgCnt := sm.messageCount
	if entry.Type == EntryTypeMessage && entry.Message != nil {
		msgCnt++
		if firstMsg == "" && entry.Message.Role == "user" {
			if txt := extractMessageText(entry.Message); txt != "" {
				firstMsg = txt
			}
		}
	}
	meta := store.SessionMeta{
		ID:            sm.header.ID,
		Cwd:           sm.header.Cwd,
		Name:          name,
		TimelineID:    sm.header.TimelineID,
		TaskID:        sm.header.TaskID,
		ParentSession: sm.header.ParentSession,
		LeafID:        entry.ID,
		FirstMessage:  firstMsg,
		MessageCount:  msgCnt,
		CreatedMs:     isoToMillis(sm.header.Timestamp),
		HeaderJSON:    string(hdrJSON),
	}
	row := store.SessionEntryRow{
		SessionID:   sm.header.ID,
		EntryID:     entry.ID,
		ParentID:    derefStr(entry.ParentID),
		EntryType:   entry.Type,
		TimestampMs: isoToMillis(entry.Timestamp),
		PayloadJSON: string(raw),
	}
	return sm.db.AppendSessionEntryWithJournal(meta, row, name, ftsText, journal)
}
