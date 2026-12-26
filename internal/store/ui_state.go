package store

import (
	"database/sql"
	"encoding/json"
	"errors"
)

// UIState is independent of transcript entries, search and the run journal.
type UIState map[string]map[string]any

const MaxUIStateBytes = 128 * 1024

var ErrUIStateTooLarge = errors.New("UI state exceeds 128 KiB per session")

// A deleted session must not be recreated by a delayed browser write.
const selectUIState = `SELECT coalesce(u.payload_json, '{}') FROM sessions s
	LEFT JOIN session_ui_state u ON u.session_id = s.id WHERE s.id = ?`

func readUIState(row *sql.Row) (UIState, error) {
	var raw []byte
	if err := row.Scan(&raw); err != nil {
		return nil, err
	}
	var state UIState
	if err := json.Unmarshal(raw, &state); err != nil {
		return nil, err
	}
	return state, nil
}

// LoadUIState returns an empty snapshot for a session without edits.
func (s *Store) LoadUIState(sessionID string) (UIState, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	return readUIState(s.db.QueryRow(selectUIState, sessionID))
}

// UpdateUIState runs the field comparison and merge in the same SQLite
// transaction. Returning an error from update discards the entire patch.
func (s *Store) UpdateUIState(sessionID string, update func(UIState) error) (UIState, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	tx, err := s.db.Begin()
	if err != nil {
		return nil, err
	}
	defer tx.Rollback()
	state, err := readUIState(tx.QueryRow(selectUIState, sessionID))
	if err != nil {
		return nil, err
	}
	if err := update(state); err != nil {
		return nil, err
	}
	if len(state) == 0 {
		_, err = tx.Exec(`DELETE FROM session_ui_state WHERE session_id = ?`, sessionID)
	} else {
		raw, marshalErr := json.Marshal(state)
		if marshalErr != nil {
			return nil, marshalErr
		}
		if len(raw) > MaxUIStateBytes {
			return nil, ErrUIStateTooLarge
		}
		_, err = tx.Exec(`INSERT INTO session_ui_state(session_id, payload_json) VALUES (?, ?)
			ON CONFLICT(session_id) DO UPDATE SET payload_json = excluded.payload_json`, sessionID, string(raw))
	}
	if err != nil {
		return nil, err
	}
	return state, tx.Commit()
}
