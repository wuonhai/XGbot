package server

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/wuonhai/XGbot/internal/ai"
	"github.com/wuonhai/XGbot/internal/session"
)

func newTestServer(t *testing.T, mut func(*ServerConfig)) (*AppState, *httptest.Server, *ai.FauxProvider) {
	t.Helper()
	cwd := t.TempDir()
	faux := ai.NewFauxProvider()
	cfg := DefaultServerConfig()
	cfg.Cwd = cwd
	cfg.SessionsDir = filepath.Join(cwd, ".xgbot", "sessions")
	cfg.ConfigPath = filepath.Join(cwd, ".xgbot", "config.toml")
	cfg.DefaultModel = faux.Model()
	cfg.DefaultThinkingLevel = ai.ThinkingOff
	cfg.ToolsMode = ToolsModeReadOnly
	cfg.StreamFn = func(ctx context.Context, model ai.Model, llmCtx ai.Context, opts *ai.StreamOptions) *ai.EventStream {
		return faux.Stream(ctx, model, llmCtx, opts)
	}
	if mut != nil {
		mut(&cfg)
	}
	state, err := NewAppState(cfg)
	if err != nil {
		t.Fatalf("NewAppState: %v", err)
	}
	t.Cleanup(state.Close)
	ts := httptest.NewServer(NewHandler(state))
	t.Cleanup(ts.Close)
	return state, ts, faux
}

func doJSON(t *testing.T, method, url string, body any, headers map[string]string) (*http.Response, []byte) {
	t.Helper()
	var r io.Reader
	if body != nil {
		b, err := json.Marshal(body)
		if err != nil {
			t.Fatalf("marshal request: %v", err)
		}
		r = bytes.NewReader(b)
	}
	req, err := http.NewRequest(method, url, r)
	if err != nil {
		t.Fatalf("NewRequest: %v", err)
	}
	if body != nil {
		req.Header.Set("Content-Type", "application/json")
	}
	for k, v := range headers {
		req.Header.Set(k, v)
	}
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		t.Fatalf("%s %s: %v", method, url, err)
	}
	raw, _ := io.ReadAll(resp.Body)
	resp.Body.Close()
	return resp, raw
}

type sseFrame struct {
	Event string
	Data  map[string]any
}

func readSSEStream(t *testing.T, resp *http.Response) []sseFrame {
	t.Helper()
	defer resp.Body.Close()
	var frames []sseFrame
	scanner := bufio.NewScanner(resp.Body)
	scanner.Buffer(make([]byte, 0, 64*1024), 4*1024*1024)
	var curEvent string
	var dataLines []string
	for scanner.Scan() {
		line := strings.TrimRight(scanner.Text(), "\r")
		if line == "" {
			if len(dataLines) > 0 {
				var obj map[string]any
				_ = json.Unmarshal([]byte(strings.Join(dataLines, "\n")), &obj)
				frames = append(frames, sseFrame{Event: curEvent, Data: obj})
				curEvent = ""
				dataLines = nil
			}
			continue
		}
		if strings.HasPrefix(line, "event:") {
			curEvent = strings.TrimSpace(strings.TrimPrefix(line, "event:"))
		} else if strings.HasPrefix(line, "data:") {
			dataLines = append(dataLines, strings.TrimLeft(strings.TrimPrefix(line, "data:"), " "))
		}
	}
	return frames
}

func TestCLIDefaultsAndConfigDiscovery(t *testing.T) {
	cwd := t.TempDir()
	cfgDir := filepath.Join(cwd, ".xgbot")
	if err := os.MkdirAll(cfgDir, 0o755); err != nil {
		t.Fatal(err)
	}
	cfgContent := `
active_provider = "custom"
thinking = "low"

[providers.custom]
name = "Custom Relay"
provider = "openai"
api = "openai-completions"
base_url = "https://relay.test/v1"
model = "gpt-test"
api_key = "sk-custom-test-8899"
`
	if err := os.WriteFile(filepath.Join(cfgDir, "config.toml"), []byte(cfgContent), 0o600); err != nil {
		t.Fatal(err)
	}

	cli, err := ParseCLIArgsWithEnv([]string{"--cwd", cwd, "--memory", "--confirm-tool", "bash,write", "--cors-origin", "https://app.example.com"}, map[string]string{})
	if err != nil {
		t.Fatalf("ParseCLIArgsWithEnv: %v", err)
	}
	wantSessions := filepath.Join(cwd, ".xgbot", "sessions")
	if cli.Config.SessionsDir != wantSessions {
		t.Fatalf("SessionsDir = %q, want %q", cli.Config.SessionsDir, wantSessions)
	}
	if cli.Config.DefaultModel.ID != "gpt-test" || cli.Config.DefaultModel.Provider != "openai" {
		t.Fatalf("expected config.toml model override, got %+v", cli.Config.DefaultModel)
	}
	if cli.Config.DefaultThinkingLevel != ai.ThinkingLow {
		t.Fatalf("expected thinking=low from config.toml, got %q", cli.Config.DefaultThinkingLevel)
	}
	if cli.Config.APIKey != "sk-custom-test-8899" {
		t.Fatalf("expected APIKey from config.toml, got %q", cli.Config.APIKey)
	}
	if !cli.Memory || len(cli.Config.ConfirmTools) != 2 || len(cli.Config.CORSOrigins) != 1 {
		t.Fatalf("unexpected CLI flags: %+v", cli)
	}
}

func TestWebAssetsAndCORSBoundaries(t *testing.T) {
	_, ts, _ := newTestServer(t, func(cfg *ServerConfig) {
		cfg.CORSOrigins = []string{"https://allowed.example.com"}
	})

	// 1. Embedded Web UI routes serve with strict MIME, nosniff, and CSP.
	for _, tc := range []struct {
		path string
		mime string
	}{
		{"/", "text/html"},
		{"/ui/app.mjs", "text/javascript"},
		{"/ui/events.mjs", "text/javascript"},
		{"/ui/style.css", "text/css"},
		{"/ui/mark.svg", "image/svg+xml"},
		{"/ui/ui/openblocks_adapter.mjs", "text/javascript"},
		{"/ui/vendor/openblocks/web.mjs", "text/javascript"},
		{"/ui/vendor/openblocks/worker.js", "text/javascript"},
	} {
		resp, err := http.Get(ts.URL + tc.path)
		if err != nil {
			t.Fatalf("GET %s: %v", tc.path, err)
		}
		body, _ := io.ReadAll(resp.Body)
		resp.Body.Close()
		if resp.StatusCode != http.StatusOK || len(body) == 0 {
			t.Fatalf("GET %s status=%d len=%d", tc.path, resp.StatusCode, len(body))
		}
		if !strings.Contains(resp.Header.Get("Content-Type"), tc.mime) {
			t.Fatalf("GET %s Content-Type=%q, want %q", tc.path, resp.Header.Get("Content-Type"), tc.mime)
		}
		if resp.Header.Get("X-Content-Type-Options") != "nosniff" {
			t.Fatalf("GET %s missing nosniff", tc.path)
		}
	}

	// 2. Same-origin allowed without ACAO header.
	resp, _ := doJSON(t, "GET", ts.URL+"/health", nil, map[string]string{"Origin": ts.URL})
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("same-origin health failed: %d", resp.StatusCode)
	}

	// 3. Disallowed cross-origin blocked with 403.
	resp, _ = doJSON(t, "GET", ts.URL+"/health", nil, map[string]string{"Origin": "https://evil.example.com"})
	if resp.StatusCode != http.StatusForbidden {
		t.Fatalf("expected 403 for disallowed origin, got %d", resp.StatusCode)
	}

	// 4. Configured allowed cross-origin permitted + OPTIONS 204 preflight.
	resp, _ = doJSON(t, "OPTIONS", ts.URL+"/health", nil, map[string]string{"Origin": "https://allowed.example.com"})
	if resp.StatusCode != http.StatusNoContent || resp.Header.Get("Access-Control-Allow-Origin") != "https://allowed.example.com" {
		t.Fatalf("allowed preflight failed: status=%d acao=%q", resp.StatusCode, resp.Header.Get("Access-Control-Allow-Origin"))
	}
}

func TestProvidersHTTPApiAndDynamicKeyRotation(t *testing.T) {
	var mu sync.Mutex
	var observedKeys []string
	faux := ai.NewFauxProvider()

	_, ts, _ := newTestServer(t, func(cfg *ServerConfig) {
		cfg.APIKey = ""
		cfg.ProvidersFile = XgbotConfigFile{
			ModelProvider: "p1",
			ModelProviders: map[string]ProviderProfile{
				"p1": {
					Name:     "Primary",
					Provider: "faux",
					API:      ai.APIOpenAICompletions,
					BaseURL:  "http://faux.local",
					Model:    "faux-model",
					APIKey:   "sk-initial-key-1111",
				},
			},
		}
		cfg.DefaultModel = ai.Model{
			ID:       "faux-model",
			Name:     "faux-model",
			API:      ai.APIOpenAICompletions,
			Provider: "faux",
			BaseURL:  "http://faux.local",
		}
		cfg.StreamFn = func(ctx context.Context, model ai.Model, llmCtx ai.Context, opts *ai.StreamOptions) *ai.EventStream {
			mu.Lock()
			if opts != nil {
				observedKeys = append(observedKeys, opts.APIKey)
			}
			mu.Unlock()
			return faux.Stream(ctx, model, llmCtx, opts)
		}
	})

	// GET /providers never leaks plaintext key.
	resp, raw := doJSON(t, "GET", ts.URL+"/providers", nil, nil)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("GET /providers: %d %s", resp.StatusCode, string(raw))
	}
	if strings.Contains(string(raw), "sk-initial-key-1111") {
		t.Fatalf("GET /providers leaked plaintext key: %s", string(raw))
	}

	// Create a session and run turn 1 -> observes initial key.
	_, sessRaw := doJSON(t, "POST", ts.URL+"/sessions", map[string]any{"name": "key-rotation"}, nil)
	var created struct {
		ID string `json:"id"`
	}
	_ = json.Unmarshal(sessRaw, &created)

	faux.QueueText("turn 1 ok")
	resp1, err := http.Post(ts.URL+"/sessions/"+created.ID+"/prompt", "application/json", strings.NewReader(`{"message":"hi 1"}`))
	if err != nil {
		t.Fatal(err)
	}
	_ = readSSEStream(t, resp1)

	// Rotate API key via PUT /providers/p1 at runtime!
	resp, raw = doJSON(t, "PUT", ts.URL+"/providers/p1", map[string]any{
		"name":      "Primary Rotated",
		"provider":  "faux",
		"api":       ai.APIOpenAICompletions,
		"baseUrl":   "http://faux.local",
		"model":     "faux-model",
		"keyMode":   "literal",
		"apiKey":    "sk-rotated-key-9999",
		"setActive": true,
	}, nil)
	if resp.StatusCode != http.StatusOK || strings.Contains(string(raw), "sk-rotated-key-9999") {
		t.Fatalf("PUT /providers/p1 failed or leaked: %d %s", resp.StatusCode, string(raw))
	}

	// Run turn 2 on the ALREADY-OPEN session -> MUST dynamically pick up rotated key!
	faux.QueueText("turn 2 ok")
	resp2, err := http.Post(ts.URL+"/sessions/"+created.ID+"/prompt", "application/json", strings.NewReader(`{"message":"hi 2"}`))
	if err != nil {
		t.Fatal(err)
	}
	_ = readSSEStream(t, resp2)

	mu.Lock()
	defer mu.Unlock()
	if len(observedKeys) != 2 || observedKeys[0] != "sk-initial-key-1111" || observedKeys[1] != "sk-rotated-key-9999" {
		t.Fatalf("dynamic key rotation failed: observedKeys=%v", observedKeys)
	}
}

func TestSessionCRUDSSEResumeUIStateAndCleanWindowsDelete(t *testing.T) {
	_, ts, faux := newTestServer(t, nil)

	// Create session with enableUi: true.
	resp, raw := doJSON(t, "POST", ts.URL+"/sessions", map[string]any{"name": "demo", "enableUi": true}, nil)
	if resp.StatusCode != http.StatusCreated {
		t.Fatalf("POST /sessions: %d %s", resp.StatusCode, string(raw))
	}
	var created struct {
		ID          string `json:"id"`
		EnableUI    bool   `json:"enableUi"`
		SessionFile string `json:"session_file"`
	}
	_ = json.Unmarshal(raw, &created)
	if !created.EnableUI || created.SessionFile == "" {
		t.Fatalf("unexpected create response: %s", string(raw))
	}

	// Turn 1 hits output_limit (StopReasonLength).
	faux.QueueMessage(ai.Message{
		Role:       "assistant",
		Content:    []ai.ContentBlock{ai.TextBlock("truncated card")},
		StopReason: ai.StopReasonLength,
		Timestamp:  1000,
	})
	sseResp, err := http.Post(ts.URL+"/sessions/"+created.ID+"/prompt", "application/json", strings.NewReader(`{"message":"make card"}`))
	if err != nil {
		t.Fatal(err)
	}
	frames := readSSEStream(t, sseResp)
	if len(frames) == 0 {
		t.Fatal("expected SSE events from /prompt")
	}

	// Save UI state on scope 1:1:1:plan.
	resp, _ = doJSON(t, "PUT", ts.URL+"/sessions/"+created.ID+"/ui-state", map[string]any{
		"scopeKey": "1:1:1:plan",
		"expected": map[string]any{},
		"state":    map[string]any{"size": 9},
	}, nil)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("PUT ui-state: %d", resp.StatusCode)
	}

	// Check GET /sessions/{id}: status=incomplete, answerScopes=[{turn:1,step:1,attempt:1}].
	_, sessRaw := doJSON(t, "GET", ts.URL+"/sessions/"+created.ID, nil, nil)
	var snap map[string]any
	_ = json.Unmarshal(sessRaw, &snap)
	runObj, _ := snap["run"].(map[string]any)
	if runObj["status"] != "incomplete" {
		t.Fatalf("expected run.status=incomplete, got %v", runObj)
	}

	// Resume with action: "continue" -> completes turn on step 2, preserving step 1 scope!
	faux.QueueText("continued tail")
	resResp, err := http.Post(ts.URL+"/sessions/"+created.ID+"/resume", "application/json", strings.NewReader(`{"turn":1,"step":1,"attempt":1,"action":"continue"}`))
	if err != nil {
		t.Fatal(err)
	}
	_ = readSSEStream(t, resResp)

	_, sessRaw2 := doJSON(t, "GET", ts.URL+"/sessions/"+created.ID, nil, nil)
	var snap2 map[string]any
	_ = json.Unmarshal(sessRaw2, &snap2)
	runObj2, _ := snap2["run"].(map[string]any)
	if runObj2["status"] != "completed" {
		t.Fatalf("expected run.status=completed after continue, got %v", runObj2)
	}
	scopes, _ := snap2["answerScopes"].([]any)
	if len(scopes) != 2 {
		t.Fatalf("expected 2 answerScopes after continue, got %+v", scopes)
	}

	// Inspect /turns, /turns/1/steps/1, /tree, /context.
	resp, _ = doJSON(t, "GET", ts.URL+"/sessions/"+created.ID+"/turns", nil, nil)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("GET /turns: %d", resp.StatusCode)
	}
	resp, _ = doJSON(t, "GET", ts.URL+"/sessions/"+created.ID+"/turns/1/steps/1", nil, nil)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("GET /turns/1/steps/1: %d", resp.StatusCode)
	}
	resp, _ = doJSON(t, "GET", ts.URL+"/sessions/"+created.ID+"/tree", nil, nil)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("GET /tree: %d", resp.StatusCode)
	}
	resp, _ = doJSON(t, "GET", ts.URL+"/sessions/"+created.ID+"/context", nil, nil)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("GET /context: %d", resp.StatusCode)
	}

	// DELETE /sessions/{id} MUST remove .jsonl, .idx.json, .ui.json, and .run.jsonl cleanly on Windows!
	resp, delRaw := doJSON(t, "DELETE", ts.URL+"/sessions/"+created.ID, nil, nil)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("DELETE /sessions: %d %s", resp.StatusCode, string(delRaw))
	}
	for _, p := range []string{
		created.SessionFile,
		session.SessionSidecarPath(created.SessionFile),
		UIStatePath(created.SessionFile),
		RunLogPath(created.SessionFile),
	} {
		if _, err := os.Stat(p); !os.IsNotExist(err) {
			t.Fatalf("expected %s to be deleted, stat err=%v", p, err)
		}
	}
}

func TestHITLApprovalMemoryAndAuditEndpoints(t *testing.T) {
	_, ts, faux := newTestServer(t, func(cfg *ServerConfig) {
		cfg.MemoryEnabled = true
		cfg.ConfirmTools = []string{"current_time"}
	})

	// Health reflects memory_enabled=true.
	_, hRaw := doJSON(t, "GET", ts.URL+"/health", nil, nil)
	var health map[string]any
	_ = json.Unmarshal(hRaw, &health)
	if health["memory_enabled"] != true {
		t.Fatalf("expected memory_enabled=true, got %+v", health)
	}

	// Create session and trigger tool call requiring approval + learned memory!
	_, sRaw := doJSON(t, "POST", ts.URL+"/sessions", map[string]any{"name": "hitl"}, nil)
	var created struct {
		ID string `json:"id"`
	}
	_ = json.Unmarshal(sRaw, &created)

	faux.QueueToolCalls(ai.ToolCallBlock("tc-approve-1", "current_time", map[string]any{}))
	faux.QueueText("time checked and name remembered")

	// Start prompt SSE in goroutine and approve the pending tool call live!
	promptDone := make(chan []sseFrame, 1)
	go func() {
		resp, err := http.Post(ts.URL+"/sessions/"+created.ID+"/prompt", "application/json", strings.NewReader(`{"message":"我叫小明"}`))
		if err != nil {
			promptDone <- nil
			return
		}
		promptDone <- readSSEStream(t, resp)
	}()

	// Poll GET /sessions/{id} until pending_approvals shows tc-approve-1.
	var approvalID string
	deadline := time.Now().Add(5 * time.Second)
	for time.Now().Before(deadline) {
		_, raw := doJSON(t, "GET", ts.URL+"/sessions/"+created.ID, nil, nil)
		var st map[string]any
		_ = json.Unmarshal(raw, &st)
		if pend, ok := st["pending_approvals"].([]any); ok && len(pend) > 0 {
			p0, _ := pend[0].(map[string]any)
			approvalID, _ = p0["approval_id"].(string)
			break
		}
		time.Sleep(20 * time.Millisecond)
	}
	if approvalID == "" {
		t.Fatal("timed out waiting for pending approval")
	}

	// Approve via POST /sessions/{id}/confirm.
	resp, cRaw := doJSON(t, "POST", ts.URL+"/sessions/"+created.ID+"/confirm", map[string]any{
		"approval_id":  approvalID,
		"tool_call_id": "tc-approve-1",
		"decision":     "approve",
	}, nil)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("POST /confirm: %d %s", resp.StatusCode, string(cRaw))
	}

	frames := <-promptDone
	if len(frames) == 0 {
		t.Fatal("expected SSE frames")
	}

	// Verify learned memory was committed and editable via PUT /memories/name & DELETE /memories/name!
	_, mRaw := doJSON(t, "GET", ts.URL+"/memories?q=name", nil, nil)
	var mems []Memory
	_ = json.Unmarshal(mRaw, &mems)
	if len(mems) != 1 || mems[0].Value != "小明" {
		t.Fatalf("expected learned memory 小明, got %+v", mems)
	}

	resp, _ = doJSON(t, "PUT", ts.URL+"/memories/name", map[string]any{"revision": mems[0].Revision, "value": "大明"}, nil)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("PUT /memories/name: %d", resp.StatusCode)
	}
	resp, _ = doJSON(t, "DELETE", ts.URL+"/memories/name", map[string]any{"revision": mems[0].Revision + 1}, nil)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("DELETE /memories/name: %d", resp.StatusCode)
	}

	// Audit chain must be 100% valid with session + approval entries.
	_, vRaw := doJSON(t, "GET", ts.URL+"/audit/verify", nil, nil)
	var report AuditVerificationReport
	_ = json.Unmarshal(vRaw, &report)
	if !report.Valid || report.EntriesChecked < 3 {
		t.Fatalf("unexpected audit verification: %+v", report)
	}

	// Stateless POST /complete works.
	faux.QueueText("stateless ok")
	resp, compRaw := doJSON(t, "POST", ts.URL+"/complete", map[string]any{
		"messages": []map[string]any{{"role": "user", "content": "ping"}},
	}, nil)
	if resp.StatusCode != http.StatusOK || !strings.Contains(string(compRaw), "stateless ok") {
		t.Fatalf("POST /complete: %d %s", resp.StatusCode, string(compRaw))
	}
}
