package session

import (
	"testing"

	"github.com/wuonhai/XGbot/internal/store"
)

func TestAppendMessageWithJournalRollsBackConflictingSequence(t *testing.T) {
	st, err := store.Open(":memory:")
	if err != nil {
		t.Fatal(err)
	}
	defer st.Close()
	sm, err := CreateInStore(st, "/workspace", true, TimelineBinding{})
	if err != nil {
		t.Fatal(err)
	}
	id := sm.SessionID()
	prepared := func(leaf string) any { return map[string]string{"leaf": leaf} }
	first, err := sm.AppendMessageWithJournal(userMsg("accepted"), 1, prepared)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := sm.AppendMessageWithJournal(userMsg("rejected"), 1, prepared); err == nil {
		t.Fatal("accepted a conflicting prepared record")
	}

	reloaded, err := OpenInStore(st, id)
	if err != nil {
		t.Fatal(err)
	}
	for _, session := range []*SessionManager{sm, reloaded} {
		entries := session.GetEntries()
		if session.LeafID() != first || len(entries) != 1 || entries[0].ID != first || entries[0].Message.PlainText() != "accepted" {
			t.Fatalf("conflict changed transcript: leaf=%q entries=%+v", session.LeafID(), entries)
		}
	}
	meta, err := st.GetSession(id)
	if err != nil || meta == nil || meta.LeafID != first || meta.MessageCount != 1 {
		t.Fatalf("unexpected metadata after rollback: %+v err=%v", meta, err)
	}
	rows, err := st.LoadJournalRecords(id)
	if err != nil || len(rows) != 1 || rows[0].PayloadJSON != `{"leaf":"`+first+`"}` {
		t.Fatalf("expected the first prepared record, got %+v err=%v", rows, err)
	}
	for query, want := range map[string]int{"accepted": 1, "rejected": 0} {
		hits, err := st.SearchFTS(query, "session", 10)
		if err != nil || len(hits) != want {
			t.Fatalf("FTS %q after rollback: %+v err=%v", query, hits, err)
		}
	}
	if _, err := sm.AppendMessage(assistantMsg("next")); err != nil {
		t.Fatalf("ordinary append after rollback: %v", err)
	}
}
