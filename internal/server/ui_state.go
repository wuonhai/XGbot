package server

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"strings"
	"sync"

	"github.com/google/uuid"
)

const (
	// MaxUIStateBytes is the maximum serialized .ui.json payload size per session (128 KiB).
	MaxUIStateBytes = 128 * 1024
	// MaxUIScopes is the maximum number of distinct scoped components stored per session.
	MaxUIScopes = 256
	// MaxKeysPerScope is the maximum keys allowed inside a single component's state map.
	MaxKeysPerScope = 64
	// MaxValueDepth is the maximum nesting depth allowed inside component state JSON values.
	MaxValueDepth = 8
)

// UpdateUIStateRequest is the payload for PUT /sessions/{id}/ui-state.
type UpdateUIStateRequest struct {
	ScopeKey    string          `json:"scopeKey"`
	State       json.RawMessage `json:"state"`
	Expected    json.RawMessage `json:"expected"`
	HasState    bool            `json:"-"`
	HasExpected bool            `json:"-"`
}

// ParseUpdateUIStateRequest strictly decodes PUT /sessions/{id}/ui-state,
// rejecting unknown fields and distinguishing absent fields from explicit null.
func ParseUpdateUIStateRequest(body []byte) (UpdateUIStateRequest, error) {
	dec := json.NewDecoder(bytes.NewReader(body))
	dec.UseNumber()
	var raw map[string]json.RawMessage
	if err := dec.Decode(&raw); err != nil {
		return UpdateUIStateRequest{}, ErrBadRequest(fmt.Sprintf("Invalid JSON body: %v", err))
	}
	if err := dec.Decode(&struct{}{}); err != io.EOF {
		return UpdateUIStateRequest{}, ErrBadRequest("Trailing data in JSON body")
	}
	if raw == nil {
		return UpdateUIStateRequest{}, ErrBadRequest("Request body must be a JSON object")
	}

	var req UpdateUIStateRequest
	hasScope := false
	for k, v := range raw {
		switch k {
		case "scopeKey":
			if err := json.Unmarshal(v, &req.ScopeKey); err != nil {
				return UpdateUIStateRequest{}, ErrBadRequest("scopeKey must be a string")
			}
			hasScope = true
		case "state":
			req.State = bytes.TrimSpace(v)
			req.HasState = true
		case "expected":
			req.Expected = bytes.TrimSpace(v)
			req.HasExpected = true
		default:
			return UpdateUIStateRequest{}, ErrBadRequest(fmt.Sprintf("Unknown field '%s'", k))
		}
	}
	if !hasScope {
		return UpdateUIStateRequest{}, ErrBadRequest("Missing required field 'scopeKey'")
	}
	return req, nil
}

// UIStatePath derives the .ui.json sidecar path from a .jsonl session file path.
func UIStatePath(sessionFile string) string {
	ext := filepath.Ext(sessionFile)
	if ext == "" {
		return sessionFile + ".ui.json"
	}
	return strings.TrimSuffix(sessionFile, ext) + ".ui.json"
}

func isForbiddenUIKey(key string) bool {
	return key == "__proto__" || key == "constructor" || key == "prototype"
}

// ValidateScopeKey validates `<turn>:<step>:<attempt>:<componentId>` scope keys.
func ValidateScopeKey(scopeKey string) error {
	if len(scopeKey) == 0 || len(scopeKey) > 160 {
		return ErrBadRequest("scopeKey must be 1..=160 bytes in '<turn>:<step>:<attempt>:<componentId>' format")
	}
	parts := strings.SplitN(scopeKey, ":", 4)
	if len(parts) != 4 {
		return ErrBadRequest("scopeKey must have 4 colon-separated parts: '<turn>:<step>:<attempt>:<componentId>'")
	}
	for _, num := range parts[:3] {
		if len(num) == 0 {
			return ErrBadRequest("scopeKey turn/step/attempt must be non-negative integers")
		}
		for i := 0; i < len(num); i++ {
			if num[i] < '0' || num[i] > '9' {
				return ErrBadRequest("scopeKey turn/step/attempt must be non-negative integers")
			}
		}
	}
	componentID := parts[3]
	if len(componentID) == 0 || len(componentID) > 96 || isForbiddenUIKey(componentID) || strings.Contains(componentID, "..") {
		return ErrBadRequest("Invalid componentId in scopeKey")
	}
	for _, r := range componentID {
		isASCIIAlphaNum := (r >= 'a' && r <= 'z') || (r >= 'A' && r <= 'Z') || (r >= '0' && r <= '9')
		if !isASCIIAlphaNum && r != '_' && r != '-' && r != '.' {
			return ErrBadRequest("Invalid componentId in scopeKey")
		}
	}
	return nil
}

func validateUIValue(val any, depth int) error {
	if depth > MaxValueDepth {
		return ErrBadRequest("UI state value exceeds maximum nesting depth")
	}
	switch v := val.(type) {
	case nil, bool, float64, json.Number, int, int64, uint64:
		return nil
	case string:
		if len(v) > 16*1024 {
			return ErrBadRequest("UI state string value exceeds 16 KiB limit")
		}
		return nil
	case []any:
		if len(v) > 256 {
			return ErrBadRequest("UI state array exceeds 256 items")
		}
		for _, item := range v {
			if err := validateUIValue(item, depth+1); err != nil {
				return err
			}
		}
		return nil
	case map[string]any:
		if len(v) > MaxKeysPerScope {
			return ErrBadRequest("UI state object exceeds key limit")
		}
		for k, elem := range v {
			if len(k) == 0 || len(k) > 96 || isForbiddenUIKey(k) {
				return ErrBadRequest(fmt.Sprintf("Invalid UI state key '%s'", k))
			}
			if err := validateUIValue(elem, depth+1); err != nil {
				return err
			}
		}
		return nil
	default:
		return ErrBadRequest("Unsupported UI state value type")
	}
}

func decodeJSONValue(raw json.RawMessage) (any, error) {
	dec := json.NewDecoder(bytes.NewReader(raw))
	dec.UseNumber()
	var v any
	if err := dec.Decode(&v); err != nil {
		return nil, ErrBadRequest(fmt.Sprintf("Invalid JSON value: %v", err))
	}
	return v, nil
}

func validateStateObject(val any) (map[string]any, error) {
	obj, ok := val.(map[string]any)
	if !ok || obj == nil {
		return nil, ErrBadRequest("UI state must be a JSON object or null")
	}
	if err := validateUIValue(obj, 0); err != nil {
		return nil, err
	}
	return obj, nil
}

func canonicalJSONEqual(a any, aOk bool, b any, bOk bool) bool {
	if aOk != bOk {
		return false
	}
	if !aOk {
		return true
	}
	ba, errA := json.Marshal(a)
	bb, errB := json.Marshal(b)
	if errA != nil || errB != nil {
		return false
	}
	return bytes.Equal(ba, bb)
}

func cloneMap(src map[string]any) map[string]any {
	if src == nil {
		return make(map[string]any)
	}
	b, err := json.Marshal(src)
	if err != nil {
		return make(map[string]any)
	}
	dec := json.NewDecoder(bytes.NewReader(b))
	dec.UseNumber()
	var out map[string]any
	if err := dec.Decode(&out); err != nil || out == nil {
		return make(map[string]any)
	}
	return out
}

func cloneScopes(src map[string]map[string]any) map[string]map[string]any {
	out := make(map[string]map[string]any, len(src))
	for k, v := range src {
		out[k] = cloneMap(v)
	}
	return out
}

// UIStateStore is a thread-safe, atomically persisted UI interaction state sidecar for one session.
type UIStateStore struct {
	mu          sync.Mutex
	path        string
	unavailable bool
	scopes      map[string]map[string]any
}

// NewMemoryUIStateStore creates an in-memory UIStateStore (no backing file).
func NewMemoryUIStateStore() *UIStateStore {
	return &UIStateStore{
		scopes: make(map[string]map[string]any),
	}
}

// UnavailableUIStateStore preserves a broken/corrupt .ui.json file without overwriting it.
func UnavailableUIStateStore(sessionFile string) *UIStateStore {
	var p string
	if sessionFile != "" {
		p = UIStatePath(sessionFile)
	}
	return &UIStateStore{
		path:        p,
		unavailable: true,
		scopes:      make(map[string]map[string]any),
	}
}

// OpenUIStateStore loads or initializes a .ui.json sidecar for sessionFile.
func OpenUIStateStore(sessionFile string) (*UIStateStore, error) {
	if sessionFile == "" {
		return NewMemoryUIStateStore(), nil
	}
	path := UIStatePath(sessionFile)
	info, err := os.Stat(path)
	if err != nil {
		if errors.Is(err, os.ErrNotExist) {
			return &UIStateStore{
				path:   path,
				scopes: make(map[string]map[string]any),
			}, nil
		}
		return nil, ErrInternal(fmt.Sprintf("ui_state: %v", err))
	}
	if info.Size() > MaxUIStateBytes {
		return nil, ErrBadRequest("UI preferences exceed size limit")
	}
	data, err := os.ReadFile(path)
	if err != nil {
		return nil, ErrInternal(fmt.Sprintf("ui_state: %v", err))
	}
	dec := json.NewDecoder(bytes.NewReader(data))
	dec.UseNumber()
	var raw map[string]any
	if err := dec.Decode(&raw); err != nil {
		return nil, ErrInternal(fmt.Sprintf("ui_state: %v", err))
	}
	if len(raw) > MaxUIScopes {
		return nil, ErrBadRequest("Too many UI scopes")
	}
	scopes := make(map[string]map[string]any, len(raw))
	for k, v := range raw {
		if err := ValidateScopeKey(k); err != nil {
			return nil, err
		}
		obj, err := validateStateObject(v)
		if err != nil {
			return nil, err
		}
		scopes[k] = obj
	}
	return &UIStateStore{
		path:   path,
		scopes: scopes,
	}, nil
}

// IsUnavailable reports whether the sidecar was opened in broken/preserved mode.
func (s *UIStateStore) IsUnavailable() bool {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.unavailable
}

// ResetUnavailable moves a broken .ui.json sidecar to a .<uuid>.bak backup and unlocks the store.
func (s *UIStateStore) ResetUnavailable() error {
	s.mu.Lock()
	defer s.mu.Unlock()
	if !s.unavailable || s.path == "" {
		return ErrConflict("No broken UI preferences to reset")
	}
	info, err := os.Stat(s.path)
	if err != nil || info.IsDir() {
		return ErrConflict("Cannot back up UI preferences")
	}
	ext := filepath.Ext(s.path)
	base := strings.TrimSuffix(s.path, ext)
	backup := fmt.Sprintf("%s.%s.bak", base, uuid.NewString())
	if err := os.Rename(s.path, backup); err != nil {
		return ErrInternal(err.Error())
	}
	s.unavailable = false
	s.scopes = make(map[string]map[string]any)
	return nil
}

// Snapshot returns a cloned map of all stored UI scopes.
func (s *UIStateStore) Snapshot() map[string]map[string]any {
	s.mu.Lock()
	defer s.mu.Unlock()
	return cloneScopes(s.scopes)
}

// Update validates and applies a state update (or CAS field merge when Expected is provided).
func (s *UIStateStore) Update(req UpdateUIStateRequest) (map[string]map[string]any, error) {
	if err := ValidateScopeKey(req.ScopeKey); err != nil {
		return nil, err
	}

	s.mu.Lock()
	defer s.mu.Unlock()

	if s.unavailable {
		return nil, ErrConflict("UI preferences unavailable, original file preserved")
	}

	var cleanState map[string]any

	hasExpectedObj := req.HasExpected && len(req.Expected) > 0 && !bytes.Equal(req.Expected, []byte("null"))
	if hasExpectedObj {
		expVal, err := decodeJSONValue(req.Expected)
		if err != nil {
			return nil, err
		}
		expectedObj, err := validateStateObject(expVal)
		if err != nil {
			return nil, err
		}
		if !req.HasState || len(req.State) == 0 || bytes.Equal(req.State, []byte("null")) {
			return nil, ErrBadRequest("Missing field patch")
		}
		patchVal, err := decodeJSONValue(req.State)
		if err != nil {
			return nil, err
		}
		patchObj, err := validateStateObject(patchVal)
		if err != nil {
			return nil, err
		}

		merged := cloneMap(s.scopes[req.ScopeKey])
		// Check union of keys in expected ∪ patch, distinguishing absent vs null!
		keys := make(map[string]struct{}, len(expectedObj)+len(patchObj))
		for k := range expectedObj {
			keys[k] = struct{}{}
		}
		for k := range patchObj {
			keys[k] = struct{}{}
		}
		for k := range keys {
			curVal, curOk := merged[k]
			expVal, expOk := expectedObj[k]
			patVal, patOk := patchObj[k]
			if !canonicalJSONEqual(curVal, curOk, expVal, expOk) && !canonicalJSONEqual(curVal, curOk, patVal, patOk) {
				return nil, ErrConflict("UI field changed in another view")
			}
			if patOk {
				merged[k] = patVal
			} else {
				delete(merged, k)
			}
		}

		if cur, exists := s.scopes[req.ScopeKey]; exists && canonicalJSONEqual(cur, true, merged, true) {
			return cloneScopes(s.scopes), nil
		}
		if len(merged) > 0 {
			if _, err := validateStateObject(merged); err != nil {
				return nil, err
			}
			cleanState = merged
		}
	} else {
		if req.HasState && len(req.State) > 0 && !bytes.Equal(req.State, []byte("null")) {
			val, err := decodeJSONValue(req.State)
			if err != nil {
				return nil, err
			}
			obj, err := validateStateObject(val)
			if err != nil {
				return nil, err
			}
			if len(obj) > 0 {
				cleanState = obj
			}
		}
	}

	next := cloneScopes(s.scopes)
	if cleanState == nil {
		delete(next, req.ScopeKey)
	} else {
		if _, exists := next[req.ScopeKey]; !exists && len(next) >= MaxUIScopes {
			return nil, ErrBadRequest(fmt.Sprintf("UI state exceeds maximum of %d component scopes", MaxUIScopes))
		}
		next[req.ScopeKey] = cleanState
	}

	serialized, err := json.Marshal(next)
	if err != nil {
		return nil, ErrInternal(fmt.Sprintf("ui_state serialize: %v", err))
	}
	if len(serialized) > MaxUIStateBytes {
		return nil, ErrBadRequest(fmt.Sprintf("UI state exceeds maximum size of %d bytes", MaxUIStateBytes))
	}

	if s.path != "" {
		if len(next) == 0 {
			if err := os.Remove(s.path); err != nil && !errors.Is(err, os.ErrNotExist) {
				return nil, ErrInternal(err.Error())
			}
		} else {
			if err := atomicWriteFile(s.path, serialized, 0o600); err != nil {
				return nil, ErrInternal(fmt.Sprintf("ui_state persist: %v", err))
			}
		}
	}
	s.scopes = next
	return cloneScopes(s.scopes), nil
}
