package store

import (
	"encoding/json"
	"testing"
)

func TestAppendJournalRecordRejectsConflictingSequence(t *testing.T) {
	st, err := Open(":memory:")
	if err != nil {
		t.Fatal(err)
	}
	defer st.Close()

	original := json.RawMessage(`{"event":"prepared","seq":1,"inboxId":7}`)
	conflict := json.RawMessage(`{"event":"prepared","seq":1,"inboxId":8}`)
	if err := st.AppendJournalRecord("chat", 1, original); err != nil {
		t.Fatal(err)
	}
	if err := st.AppendJournalRecord("chat", 1, conflict); err == nil {
		t.Error("accepted a different journal record at the same sequence")
	}
	rows, err := st.LoadJournalRecords("chat")
	if err != nil {
		t.Fatal(err)
	}
	if len(rows) != 1 || rows[0].RecordSeq != 1 || rows[0].PayloadJSON != string(original) {
		t.Fatalf("expected the original prepared record to remain unchanged, got %+v", rows)
	}
}
