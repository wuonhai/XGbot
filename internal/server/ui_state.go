package server

import (
	"database/sql"
	"errors"
	"net/http"
	"regexp"
	"unicode/utf8"

	"github.com/wuonhai/XGbot/internal/store"
)

var openBlocksScope = regexp.MustCompile(`^[0-9]{1,20}:[0-9]{1,20}:[0-9]{1,20}:openblocks$`)

type uiStatePatch struct {
	ScopeKey string         `json:"scopeKey"`
	Expected map[string]any `json:"expected"`
	State    map[string]any `json:"state"`
}

// Mirror sanitizeChoices in web/ui/openblocks_adapter.mjs. With null
// disallowed, a missing field unambiguously means "unset" in the CAS.
func (p uiStatePatch) validate() error {
	if !openBlocksScope.MatchString(p.ScopeKey) || p.Expected == nil || p.State == nil {
		return ErrBadRequest("Expected an OpenBlocks scopeKey, expected and state")
	}
	for _, fields := range []map[string]any{p.Expected, p.State} {
		if len(fields) > 64 {
			return ErrBadRequest("Too many UI state fields")
		}
		for k, v := range fields {
			if k == "" || utf8.RuneCountInString(k) > 80 || k == "__proto__" || k == "constructor" || k == "prototype" {
				return ErrBadRequest("Invalid UI state field")
			}
			switch v.(type) {
			case float64, bool:
			default:
				return ErrBadRequest("UI state values must be numbers or booleans")
			}
		}
	}
	return nil
}

func (p uiStatePatch) apply(snapshot store.UIState) error {
	values := snapshot[p.ScopeKey]
	if values == nil {
		values = map[string]any{}
	}
	// Compare only edited fields. Repeating a successful write is safe.
	for k, v := range p.State {
		if values[k] != p.Expected[k] && values[k] != v {
			return ErrConflict("UI field changed in another view")
		}
		values[k] = v
	}
	for k, v := range p.Expected {
		if _, keep := p.State[k]; !keep {
			if values[k] != nil && values[k] != v {
				return ErrConflict("UI field changed in another view")
			}
			delete(values, k)
		}
	}
	if len(values) == 0 {
		delete(snapshot, p.ScopeKey)
	} else {
		snapshot[p.ScopeKey] = values
	}
	if len(values) > 64 || len(snapshot) > 256 {
		return ErrBadRequest("UI state exceeds field or scope limit")
	}
	return nil
}

func (a *AppState) loadUIState(id string) (store.UIState, error) {
	st, err := a.lazyStore.Get()
	if err != nil {
		return nil, err
	}
	return st.LoadUIState(id)
}

func registerUIStateRoutes(mux *http.ServeMux, state *AppState) {
	handle := func(w http.ResponseWriter, r *http.Request) {
		id := r.PathValue("id")
		managed, err := state.GetOrOpenSession(id)
		if err != nil {
			writeError(w, err)
			return
		}
		st, err := state.lazyStore.Get()
		if err != nil {
			writeError(w, err)
			return
		}
		var data store.UIState
		switch r.Method {
		case http.MethodPut:
			if !managed.EnableUI {
				writeError(w, ErrBadRequest("Interactive UI is disabled for this session"))
				return
			}
			var patch uiStatePatch
			if err := decodeStrictJSON(http.MaxBytesReader(w, r.Body, store.MaxUIStateBytes), &patch); err != nil {
				writeError(w, err)
				return
			}
			if err := patch.validate(); err != nil {
				writeError(w, err)
				return
			}
			data, err = st.UpdateUIState(id, patch.apply)
		case http.MethodDelete:
			data, err = st.UpdateUIState(id, func(s store.UIState) error { clear(s); return nil })
		default:
			data, err = st.LoadUIState(id)
		}
		if err != nil {
			switch {
			case errors.Is(err, sql.ErrNoRows):
				err = ErrNotFound("Session not found")
			case errors.Is(err, store.ErrUIStateTooLarge):
				err = ErrBadRequest(err.Error())
			}
			writeError(w, err)
			return
		}
		writeJSON(w, http.StatusOK, data)
	}
	for _, method := range []string{"GET", "PUT", "DELETE"} {
		mux.HandleFunc(method+" /sessions/{id}/ui-state", handle)
	}
}
