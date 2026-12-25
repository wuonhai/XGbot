package store

import (
	"path/filepath"
	"strings"
	"sync"
	"testing"
)

func TestStoreSessionsEntriesJournalAndCJKFTS5(t *testing.T) {
	dbPath := filepath.Join(t.TempDir(), "xgbot.db")
	st, err := Open(dbPath)
	if err != nil {
		t.Fatalf("Open: %v", err)
	}
	defer st.Close()

	// 1. Persist session + branch entries + FTS indexing atomically.
	meta := SessionMeta{
		ID:           "sess-1",
		Cwd:          "/workspace",
		Name:         "年度计划",
		FirstMessage: "帮我整理 2026 年度预算方案",
		MessageCount: 1,
		LeafID:       "e1",
	}
	if err := st.AppendSessionEntry(meta, SessionEntryRow{
		SessionID:   "sess-1",
		EntryID:     "e1",
		EntryType:   "message",
		PayloadJSON: `{"role":"user","text":"帮我整理 2026 年度预算方案"}`,
	}, "年度计划", "帮我整理 2026 年度预算方案"); err != nil {
		t.Fatalf("AppendSessionEntry: %v", err)
	}

	gotMeta, err := st.GetSession("sess-1")
	if err != nil || gotMeta == nil || gotMeta.Name != "年度计划" || gotMeta.LeafID != "e1" {
		t.Fatalf("unexpected GetSession: %+v err=%v", gotMeta, err)
	}
	entries, err := st.LoadSessionEntries("sess-1")
	if err != nil || len(entries) != 1 || entries[0].EntryID != "e1" {
		t.Fatalf("unexpected LoadSessionEntries: %+v err=%v", entries, err)
	}

	// 2. Durable journal records survive close/reopen without any .run.jsonl file.
	if err := st.AppendJournalRecord("sess-1", 1, map[string]any{"event": "init", "seq": 1}); err != nil {
		t.Fatalf("AppendJournalRecord 1: %v", err)
	}
	if err := st.AppendJournalRecord("sess-1", 2, map[string]any{"event": "turn_begin", "seq": 2}); err != nil {
		t.Fatalf("AppendJournalRecord 2: %v", err)
	}

	// 3. Index a Markdown memory note and verify CJK + English FTS5 search.
	if err := st.IndexDocument("mem:coffee", "memory", "", "饮品偏好", "用户偏好无糖冰美式咖啡，不要加奶。"); err != nil {
		t.Fatalf("IndexDocument: %v", err)
	}
	hits, err := st.SearchFTS("年度预算", "session", 10)
	if err != nil || len(hits) != 1 || hits[0].SessionID != "sess-1" {
		t.Fatalf("expected CJK session hit, got %+v err=%v", hits, err)
	}
	memHits, err := st.SearchFTS("冰美式", "memory", 10)
	if err != nil || len(memHits) != 1 || !strings.Contains(memHits[0].Snippet, "无糖冰美式") {
		t.Fatalf("expected CJK memory hit, got %+v err=%v", memHits, err)
	}

	// 4. Concurrent writes under single-connection WAL never deadlock (Alma PM-415).
	var wg sync.WaitGroup
	for i := 0; i < 16; i++ {
		i := i
		wg.Add(1)
		go func() {
			defer wg.Done()
			if err := st.AppendJournalRecord("sess-1", uint64(10+i), map[string]any{"event": "step", "i": i}); err != nil {
				t.Errorf("concurrent AppendJournalRecord %d: %v", i, err)
			}
		}()
	}
	wg.Wait()

	// 5. Reopen DB and verify durability.
	if err := st.Close(); err != nil {
		t.Fatalf("Close: %v", err)
	}
	st2, err := Open(dbPath)
	if err != nil {
		t.Fatalf("Reopen: %v", err)
	}
	defer st2.Close()

	jrows, err := st2.LoadJournalRecords("sess-1")
	if err != nil || len(jrows) != 18 {
		t.Fatalf("expected 18 durable journal records after reopen, got %d err=%v", len(jrows), err)
	}

	// 6. Atomic DeleteSession cleans sessions, entries, journal records, and FTS hits.
	if err := st2.DeleteSession("sess-1"); err != nil {
		t.Fatalf("DeleteSession: %v", err)
	}
	if m, _ := st2.GetSession("sess-1"); m != nil {
		t.Fatalf("expected deleted session to be gone, got %+v", m)
	}
	if h, _ := st2.SearchFTS("年度预算", "session", 10); len(h) != 0 {
		t.Fatalf("expected FTS hits deleted with session, got %+v", h)
	}
}
