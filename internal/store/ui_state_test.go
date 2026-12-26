package store

import (
	"database/sql"
	"errors"
	"path/filepath"
	"strings"
	"testing"
)

func TestUIStateAtomicUpdatesAndDeletion(t *testing.T) {
	path := filepath.Join(t.TempDir(), "xgbot.db")
	open := func() *Store {
		st, err := Open(path)
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { _ = st.Close() })
		return st
	}
	a, b := open(), open()
	const id = "session"
	if err := a.UpsertSession(SessionMeta{ID: id}); err != nil {
		t.Fatal(err)
	}
	// Independent connections must serialize the read and merge, even
	// when the session has no prior UI row.
	start := make(chan struct{})
	done := make(chan error, 2)
	for key, st := range map[string]*Store{"first": a, "second": b} {
		go func() {
			<-start
			_, err := st.UpdateUIState(id, func(s UIState) error {
				s[key] = map[string]any{"v": true}
				return nil
			})
			done <- err
		}()
	}
	close(start)
	for range 2 {
		if err := <-done; err != nil {
			t.Fatal(err)
		}
	}
	_, err := a.UpdateUIState(id, func(s UIState) error {
		s["oversized"] = map[string]any{"v": strings.Repeat("x", MaxUIStateBytes)}
		return nil
	})
	if !errors.Is(err, ErrUIStateTooLarge) {
		t.Fatalf("oversized update: %v", err)
	}
	if got, err := b.LoadUIState(id); err != nil || len(got) != 2 || got["first"]["v"] != true || got["second"]["v"] != true {
		t.Fatalf("expected both edits and no oversized write, got %d scopes: %v", len(got), err)
	}
	if err := a.DeleteSession(id); err != nil {
		t.Fatal(err)
	}
	if _, err := b.UpdateUIState(id, func(s UIState) error { return nil }); !errors.Is(err, sql.ErrNoRows) {
		t.Fatalf("late write after deletion: %v", err)
	}
	var n int
	if err := b.DB().QueryRow("SELECT count(*) FROM session_ui_state").Scan(&n); err != nil || n != 0 {
		t.Fatalf("orphaned state after deletion: count=%d, err=%v", n, err)
	}
}
