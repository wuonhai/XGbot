package server

import (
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

	"github.com/wuonhai/XGbot/internal/agent"
	"github.com/wuonhai/XGbot/internal/ai"
	"github.com/wuonhai/XGbot/internal/session"
)

func TestConcurrentTaskCreationAcrossServers(t *testing.T) {
	state, ts, _ := newTestServer(t, nil)
	main := timelineAPI(t, "PUT", ts.URL+"/timeline", nil, "", 201)
	body, _ := json.Marshal(map[string]any{"timelineId": main["id"], "title": "same task"})
	peer, err := NewAppState(state.Config())
	if err != nil {
		t.Fatal(err)
	}
	defer peer.Close()
	other := httptest.NewServer(NewHandler(peer))
	defer other.Close()
	var wg sync.WaitGroup
	start := make(chan struct{})
	for _, host := range []string{ts.URL, other.URL} {
		wg.Go(func() {
			req, err := http.NewRequest("POST", host+"/tasks", bytes.NewReader(body))
			if err != nil {
				t.Error(err)
				return
			}
			req.Header.Set("Idempotency-Key", "task-creation")
			<-start
			res, err := http.DefaultClient.Do(req)
			if err != nil {
				t.Error(err)
				return
			}
			defer res.Body.Close()
			if res.StatusCode != 200 && res.StatusCode != 201 && res.StatusCode != 409 {
				t.Errorf("unexpected create status: %d", res.StatusCode)
			}
		})
	}
	close(start)
	wg.Wait()
	view := timelineAPI(t, "GET", ts.URL+"/timeline", nil, "", 200)
	if len(view["tasks"].([]any)) != 1 {
		t.Fatalf("duplicate concurrent bindings: %v", view["tasks"])
	}
}

func TestParallelTaskSessions(t *testing.T) {
	_, ts, faux := newTestServer(t, nil)
	main := timelineAPI(t, "PUT", ts.URL+"/timeline", nil, "", 201)
	create := func(title string) string {
		r := timelineAPI(t, "POST", ts.URL+"/tasks", map[string]any{"timelineId": main["id"], "title": title}, "", 201)
		return ts.URL + "/sessions/" + r["sessionId"].(string)
	}
	a, b := create("one"), create("two")
	entered, finish := make(chan struct{}), make(chan struct{})
	faux.QueueFunc(func(ctx context.Context, _ ai.Model, _ ai.Context, _ *ai.StreamOptions) (ai.Message, error) {
		close(entered)
		select {
		case <-ctx.Done():
			return ai.Message{}, ctx.Err()
		case <-finish:
			return ai.Message{Role: "assistant", Content: []ai.ContentBlock{ai.TextBlock("A finished")}, StopReason: ai.StopReasonStop}, nil
		}
	}).QueueText("B finished")
	done := make(chan error, 1)
	go func() {
		res, err := http.Post(a+"/prompt", "application/json", strings.NewReader(`{"message":"task A"}`))
		if err == nil {
			_, err = io.Copy(io.Discard, res.Body)
			res.Body.Close()
		}
		done <- err
	}()
	defer func() {
		close(finish)
		if err := <-done; err != nil {
			t.Error(err)
		}
	}()
	select {
	case <-entered:
	case <-time.After(5 * time.Second):
		t.Fatal("task A never started")
	}
	timelineAPI(t, "POST", a+"/prompt", map[string]string{"message": "overlap"}, "", 409)
	runTestStep(t, b+"/prompt", map[string]string{"message": "task B"})
	got := timelineAPI(t, "GET", b, nil, "", 200)
	msgs, _ := json.Marshal(got["messages"])
	if !bytes.Contains(msgs, []byte("B finished")) || bytes.Contains(msgs, []byte("task A")) {
		t.Fatalf("wrong parallel session %s", msgs)
	}
	view := timelineAPI(t, "GET", ts.URL+"/timeline", nil, "", 200)
	for _, row := range view["tasks"].([]any) {
		task := row.(map[string]any)
		if task["title"] == "one" && (task["status"] != "running" || task["step"] != float64(1)) {
			t.Errorf("missing running task after reopening timeline: %v", task)
		}
		if task["title"] == "two" && (task["status"] != "completed" || task["step"] != float64(1)) {
			t.Errorf("missing completed task state: %v", task)
		}
	}
	raw, _ := json.Marshal(view)
	for _, text := range []string{"task A", "task B", "B finished"} {
		if bytes.Contains(raw, []byte(text)) {
			t.Errorf("live timeline exposed message content %q", text)
		}
	}
}

func timelineAPI(t *testing.T, method, url string, body any, key string, status int) map[string]any {
	t.Helper()
	headers := map[string]string{}
	if key != "" {
		headers["Idempotency-Key"] = key
	}
	resp, data := doJSON(t, method, url, body, headers)
	if resp.StatusCode != status {
		t.Fatalf("%s %s: expected %d, got %d: %.200s", method, url, status, resp.StatusCode, data)
	}
	var out map[string]any
	if err := json.Unmarshal(data, &out); err != nil {
		t.Fatal(err)
	}
	return out
}

func TestTimelineTaskIdempotencyAndDeletion(t *testing.T) {
	state, ts, _ := newTestServer(t, nil)
	timelineAPI(t, "GET", ts.URL+"/timeline", nil, "", 404)
	main := timelineAPI(t, "PUT", ts.URL+"/timeline", nil, "", 201)
	req := map[string]any{"timelineId": main["id"], "title": "  Monthly review  "}
	task := timelineAPI(t, "POST", ts.URL+"/tasks", req, "create-1", 201)
	_, restarted := reopenTestServer(t, state, ts, nil)
	retry := timelineAPI(t, "POST", restarted.URL+"/tasks", req, "create-1", 200)
	if task["id"] != retry["id"] || task["sessionId"] != retry["sessionId"] || retry["title"] != "Monthly review" {
		t.Fatalf("duplicate task after restart: %v %v", task, retry)
	}
	req["title"] = "different task"
	timelineAPI(t, "POST", restarted.URL+"/tasks", req, "create-1", 409)
	req["timelineId"] = "missing"
	timelineAPI(t, "POST", restarted.URL+"/tasks", req, "", 404)
	req["timelineId"], req["title"] = main["id"], "   "
	timelineAPI(t, "POST", restarted.URL+"/tasks", req, "", 400)
	chatURL := restarted.URL + "/sessions/" + main["chatSessionId"].(string)
	timelineAPI(t, "DELETE", chatURL, nil, "", 409)
	timelineAPI(t, "DELETE", restarted.URL+"/sessions/"+task["sessionId"].(string), nil, "", 200)
	timelineAPI(t, "GET", restarted.URL+"/tasks/"+task["id"].(string), nil, "", 404)
	view := timelineAPI(t, "GET", restarted.URL+"/timeline", nil, "", 200)
	if len(view["tasks"].([]any)) != 0 {
		t.Fatal("stale task after deleting its backing session")
	}
	timelineAPI(t, "DELETE", chatURL, nil, "", 200)
	timelineAPI(t, "GET", restarted.URL+"/timeline", nil, "", 404)
}

func TestTimelineRunEventsIdentifyTask(t *testing.T) {
	_, ts, faux := newTestServer(t, nil)
	main := timelineAPI(t, "PUT", ts.URL+"/timeline", nil, "", 201)
	req := map[string]any{"timelineId": main["id"], "title": "prepare report"}
	task := timelineAPI(t, "POST", ts.URL+"/tasks", req, "", 201)
	faux.QueueText("done")
	res, err := http.Post(ts.URL+"/sessions/"+task["sessionId"].(string)+"/prompt", "application/json", strings.NewReader(`{"message":"go"}`))
	if err != nil {
		t.Fatal(err)
	}
	want := map[string]bool{"run_start": true, "step_start": true, "step_end": true, "run_end": true}
	for _, frame := range readSSEStream(t, res) {
		if want[frame.Event] {
			if frame.Data["timelineId"] != main["id"] || frame.Data["taskId"] != task["id"] || frame.Data["sessionId"] != task["sessionId"] {
				t.Fatalf("missing event attribution on %s", frame.Event)
			}
			delete(want, frame.Event)
		}
	}
	if len(want) > 0 {
		t.Fatalf("missing lifecycle events: %v", want)
	}
}

func TestTimelineMapsIndependentSessionsAcrossRestart(t *testing.T) {
	state, ts, faux := newTestServer(t, nil)
	legacy, err := state.CreateSession(CreateSessionRequest{Name: "ordinary"})
	if err != nil {
		t.Fatal(err)
	}
	main := timelineAPI(t, "PUT", ts.URL+"/timeline", nil, "", 201)
	id := main["id"].(string)
	chat := main["chatSessionId"].(string)
	if id == "" || chat == "" || id == chat || chat == legacy.Session.SessionID() || len(main["tasks"].([]any)) != 0 {
		t.Fatalf("expected a timeline and a fresh independent chat: %v", main)
	}
	makeTask := func(title string) map[string]any {
		return timelineAPI(t, "POST", ts.URL+"/tasks", map[string]string{"timelineId": id, "title": title}, "", 201)
	}
	a, b := makeTask("Q1"), makeTask("Q2")
	ids := []string{chat, a["sessionId"].(string), b["sessionId"].(string)}
	for _, sid := range ids {
		s := timelineAPI(t, "GET", ts.URL+"/sessions/"+sid, nil, "", 200)
		if s["enableUi"] != true || s["permissionMode"] != "default" {
			t.Fatalf("unexpected timeline session defaults: UI=%v permission=%q", s["enableUi"], s["permissionMode"])
		}
	}
	if ids[1] == ids[0] || ids[1] == ids[2] || ids[2] == ids[0] || a["id"] == b["id"] || a["id"] == ids[1] {
		t.Fatalf("sessions must not alias: %v %v", a, b)
	}
	for i, text := range []string{"CHAT_ONLY", "TASK_A_ONLY", "TASK_B_ONLY"} {
		faux.QueueText("ok")
		runTestStep(t, ts.URL+"/sessions/"+ids[i]+"/prompt", map[string]string{"message": text})
	}
	// Indexes are disposable. Removing one must not lose a binding or copy history.
	m, err := state.GetOrOpenSession(ids[1])
	if err != nil {
		t.Fatal(err)
	}
	if err := os.Remove(session.SessionSidecarPath(m.Session.SessionFile())); err != nil {
		t.Fatal(err)
	}
	_, restarted := reopenTestServer(t, state, ts, nil)
	for _, method := range []string{"GET", "PUT"} {
		view := timelineAPI(t, method, restarted.URL+"/timeline", nil, "", 200)
		if view["id"] != id || view["chatSessionId"] != chat || len(view["tasks"].([]any)) != 2 {
			t.Fatalf("lost timeline binding: %v", view)
		}
		raw, _ := json.Marshal(view)
		if bytes.Contains(raw, []byte("_ONLY")) {
			t.Fatal("timeline metadata must not expose raw session history")
		}
	}
	for _, task := range []map[string]any{a, b} {
		got := timelineAPI(t, "GET", restarted.URL+"/tasks/"+task["id"].(string), nil, "", 200)
		s := timelineAPI(t, "GET", restarted.URL+"/sessions/"+task["sessionId"].(string), nil, "", 200)
		if got["sessionId"] != task["sessionId"] || got["title"] != task["title"] || got["timelineId"] != id || s["taskId"] != task["id"] || s["timelineId"] != id {
			t.Fatalf("inconsistent mapping: %v, %v", got, task)
		}
	}
	faux.QueueText("done")
	runTestStep(t, restarted.URL+"/sessions/"+ids[1]+"/prompt", map[string]string{"message": "follow up A"})
	reqs := faux.Requests()
	if len(reqs) != 4 {
		t.Fatalf("expected four requests, got %d", len(reqs))
	}
	raw, _ := json.Marshal(reqs[3].Context)
	if !bytes.Contains(raw, []byte("TASK_A_ONLY")) || bytes.Contains(raw, []byte("CHAT_ONLY")) || bytes.Contains(raw, []byte("TASK_B_ONLY")) {
		t.Fatalf("follow up used wrong history: %s", raw)
	}
}

func TestTimelineCreateTaskRejectsOversizedTitle(t *testing.T) {
	_, ts, _ := newTestServer(t, nil)
	id, _ := topicChat(t, ts)
	huge := strings.Repeat("账", 201)
	timelineAPI(t, "POST", ts.URL+"/tasks", map[string]any{"timelineId": id, "title": huge}, "", 400)
}

func TestTimelineExposesNeedsReview(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var rpc map[string]any
		_ = json.NewDecoder(r.Body).Decode(&rpc)
		switch rpc["method"] {
		case "initialize":
			w.Header().Set("Content-Type", "application/json")
			_ = json.NewEncoder(w).Encode(map[string]any{"jsonrpc": "2.0", "id": rpc["id"], "result": map[string]any{
				"protocolVersion": "2025-06-18", "capabilities": map[string]any{"tools": map[string]any{}},
				"serverInfo": map[string]any{"name": "test", "version": "1"},
			}})
		case "notifications/initialized":
			w.WriteHeader(202)
		case "tools/list":
			w.Header().Set("Content-Type", "application/json")
			_ = json.NewEncoder(w).Encode(map[string]any{"jsonrpc": "2.0", "id": rpc["id"], "result": map[string]any{
				"tools": []any{map[string]any{"name": "pay", "description": "pay", "inputSchema": map[string]any{"type": "object"}}},
			}})
		case "tools/call":
			http.Error(w, "lost", http.StatusBadGateway)
		default:
			http.Error(w, "unexpected", http.StatusBadRequest)
		}
	}))
	defer srv.Close()

	mcpPath := filepath.Join(t.TempDir(), "mcp.toml")
	if err := os.WriteFile(mcpPath, []byte("[servers.pay]\nurl='"+srv.URL+"'\n"), 0600); err != nil {
		t.Fatal(err)
	}
	state, ts, f := newTestServer(t, func(c *ServerConfig) { c.MCPConfig = mcpPath })
	tlID, _ := topicChat(t, ts)
	cat := timelineAPI(t, "GET", ts.URL+"/bot", nil, "", 200)
	mcpID := cat["mcp"].([]any)[0].(map[string]any)["id"].(string)
	p := cat["profile"].(map[string]any)
	p["enabledMcp"] = []string{mcpID}
	timelineAPI(t, "PUT", ts.URL+"/bot", p, "", 200)

	task := timelineAPI(t, "POST", ts.URL+"/tasks", map[string]any{"timelineId": tlID, "title": "付款"}, "", 201)
	sid := task["sessionId"].(string)
	m, err := state.GetOrOpenSession(sid)
	if err != nil {
		t.Fatal(err)
	}
	f.QueueToolCalls(ai.ToolCallBlock("c1", mcpID, map[string]any{"action": "run", "name": "pay"}))
	done := make(chan struct{})
	go func() {
		defer close(done)
		resp, err := http.Post(ts.URL+"/sessions/"+sid+"/prompt", "application/json", strings.NewReader(`{"message":"pay"}`))
		if err == nil {
			_, _ = io.Copy(io.Discard, resp.Body)
			resp.Body.Close()
		}
	}()
	deadline := time.Now().Add(3 * time.Second)
	for len(m.ApprovalGate.ListPending()) == 0 && time.Now().Before(deadline) {
		time.Sleep(5 * time.Millisecond)
	}
	pending := m.ApprovalGate.ListPending()
	if len(pending) != 1 {
		t.Fatal("missing approval")
	}
	m.ApprovalGate.Resolve("c1", pending[0].ApprovalID, ApprovalDecision{Approve: true})
	<-done

	tl := timelineAPI(t, "GET", ts.URL+"/timeline", nil, "", 200)
	tRow := tl["tasks"].([]any)[0].(map[string]any)
	if tRow["needsReview"] != true {
		t.Fatalf("GET /timeline must expose needsReview=true for uncertain task: %v", tRow)
	}
}

type slowBlockingTool struct {
	entered chan struct{}
	release chan struct{}
}

func (s *slowBlockingTool) Name() string                           { return "slow_tool" }
func (s *slowBlockingTool) Label() string                          { return "slow_tool" }
func (s *slowBlockingTool) Description() string                    { return "slow" }
func (s *slowBlockingTool) ExecutionMode() agent.ToolExecutionMode { return agent.ToolExecSequential }
func (s *slowBlockingTool) Parameters() map[string]any             { return map[string]any{"type": "object"} }
func (s *slowBlockingTool) Execute(_ context.Context, _ string, _ map[string]any, _ agent.ToolUpdateCallback) (agent.ToolResult, error) {
	close(s.entered)
	<-s.release
	return agent.ToolResult{Content: []ai.ContentBlock{ai.TextBlock("done")}}, nil
}

func TestDeleteSessionReleasesTimelineLockAndRespectsCanceledContext(t *testing.T) {
	tool := &slowBlockingTool{entered: make(chan struct{}), release: make(chan struct{})}
	state, ts, f := newTestServer(t, func(c *ServerConfig) {
		c.ExtraTools = []agent.Tool{tool}
	})
	_, _ = topicChat(t, ts)
	s, err := state.CreateSession(CreateSessionRequest{Name: "slow"})
	if err != nil {
		t.Fatal(err)
	}
	sid := s.Session.SessionID()
	f.QueueToolCalls(ai.ToolCallBlock("c1", "slow_tool", map[string]any{})).QueueText("done")
	promptDone := make(chan struct{})
	go func() {
		defer close(promptDone)
		resp, err := http.Post(ts.URL+"/sessions/"+sid+"/prompt", "application/json", strings.NewReader(`{"message":"slow"}`))
		if err == nil {
			_, _ = io.Copy(io.Discard, resp.Body)
			resp.Body.Close()
		}
	}()
	<-tool.entered

	// 1. DeleteSession waiting on slow tool must NOT hold .timeline.lock and block GET /timeline.
	delCtx, cancel := context.WithTimeout(context.Background(), 220*time.Millisecond)
	defer cancel()
	delDone := make(chan error, 1)
	go func() {
		delDone <- state.DeleteSession(delCtx, sid)
	}()
	time.Sleep(40 * time.Millisecond)

	reqCtx, reqCancel := context.WithTimeout(context.Background(), 120*time.Millisecond)
	defer reqCancel()
	req, _ := http.NewRequestWithContext(reqCtx, "GET", ts.URL+"/timeline", nil)
	resp, reqErr := http.DefaultClient.Do(req)
	if reqErr != nil {
		close(tool.release)
		<-promptDone
		<-delDone
		t.Fatalf("GET /timeline blocked while unrelated DeleteSession waited for slow tool: %v", reqErr)
	}
	resp.Body.Close()

	// 2. When delCtx expires before slow tool exits, DeleteSession must return an error and keep session intact.
	delErr := <-delDone
	close(tool.release)
	<-promptDone
	if delErr == nil {
		t.Fatal("DeleteSession returned nil after ctx timeout while live tool was still executing")
	}
	// Session must still be openable and cleanly deletable now that the tool has finished.
	if _, err := state.GetOrOpenSession(sid); err != nil {
		t.Fatalf("session corrupted after cancelled delete: %v", err)
	}
	if err := state.DeleteSession(context.Background(), sid); err != nil {
		t.Fatalf("subsequent clean delete failed: %v", err)
	}
}
