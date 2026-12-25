package server

import (
	"context"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/modelcontextprotocol/go-sdk/mcp"
	"github.com/wuonhai/XGbot/internal/ai"
	"github.com/wuonhai/XGbot/internal/session"
)

func botSettings(t *testing.T, url string) map[string]any {
	t.Helper()
	return timelineAPI(t, "GET", url+"/bot", nil, "", 200)["profile"].(map[string]any)
}

func hasTool(ctx ai.Context, name string) bool {
	for _, x := range ctx.Tools {
		if x.Name == name {
			return true
		}
	}
	return false
}

func TestBotProfilePersistsAcrossChatTasksAndRestart(t *testing.T) {
	state, ts, f := newTestServer(t, nil)
	id, chat := topicChat(t, ts)
	profile := botSettings(t, ts.URL)
	profile["name"] = "小星"
	profile["role"] = "项目负责人"
	profile["requirements"] = "每周核对里程碑"
	profile["tone"] = "先说结论，再列依据"
	timelineAPI(t, "PUT", ts.URL+"/bot", profile, "", 200)
	timelineAPI(t, "PUT", ts.URL+"/bot", profile, "", 409)
	f.QueueText("ok").QueueText("done")
	runTestStep(t, ts.URL+"/sessions/"+chat+"/prompt", map[string]string{"message": "进展"})
	_, restarted := reopenTestServer(t, state, ts, nil)
	task := timelineAPI(t, "POST", restarted.URL+"/tasks", map[string]any{"timelineId": id, "title": "项目"}, "", 201)
	runTestStep(t, restarted.URL+"/sessions/"+task["sessionId"].(string)+"/prompt", map[string]string{"message": "检查"})
	for _, r := range f.Requests() {
		for _, key := range []string{"name", "role", "requirements", "tone"} {
			if !strings.Contains(r.Context.SystemPrompt, profile[key].(string)) {
				t.Fatalf("missing %s in model context", key)
			}
		}
	}
	if len(f.Requests()) != 2 || botSettings(t, restarted.URL)["name"] != "小星" {
		t.Fatal("missing role after restart")
	}
	profile = botSettings(t, restarted.URL)
	profile["name"] = "   "
	timelineAPI(t, "PUT", restarted.URL+"/bot", profile, "", 400)
}

func TestBotRecoveryPreservesRoleAndPreventsRevokedReplay(t *testing.T) {
	state, ts, f := newTestServer(t, nil)
	_, chat := topicChat(t, ts)
	p := botSettings(t, ts.URL)
	p["tone"] = "original-tone"
	timelineAPI(t, "PUT", ts.URL+"/bot", p, "", 200)
	f.QueueError("lost")
	path := "/sessions/" + chat
	runTestStep(t, ts.URL+path+"/prompt", map[string]string{"message": "go"})

	p = botSettings(t, ts.URL)
	p["tone"] = "new-tone"
	timelineAPI(t, "PUT", ts.URL+"/bot", p, "", 200)
	timelineAPI(t, "PUT", ts.URL+"/connectors/builtin_memory", map[string]any{"enabled": false}, "", 200)

	_, server := reopenTestServer(t, state, ts, nil)
	req := ResumeRequest{Turn: 1, Step: 1, Attempt: 1}
	timelineAPI(t, "POST", server.URL+path+"/resume", req, "", 409)
	if f.CallCount() != 1 {
		t.Fatal("dispatched forbidden snapshot")
	}

	timelineAPI(t, "PUT", server.URL+"/connectors/builtin_memory", map[string]any{"enabled": true}, "", 200)
	f.QueueToolCalls(ai.ToolCallBlock("t", "current_time", map[string]any{})).QueueText("done").QueueText("new")
	runTestStep(t, server.URL+path+"/resume", req)
	runTestStep(t, server.URL+path+"/prompt", map[string]string{"message": "again"})
	if f.CallCount() != 4 {
		t.Fatal(f.CallCount())
	}
	for i, r := range f.Requests() {
		if strings.Contains(r.Context.SystemPrompt, "original-tone") != (i < 3) || strings.Contains(r.Context.SystemPrompt, "new-tone") != (i == 3) {
			t.Fatalf("wrong profile at request %d", i)
		}
	}
}

func TestBotRevokesApprovalAndKeepsScheduledTurnIdentity(t *testing.T) {
	state, ts, f := newTestServer(t, nil)
	id, _ := topicChat(t, ts)
	p := botSettings(t, ts.URL)
	p["role"] = "original-role"
	timelineAPI(t, "PUT", ts.URL+"/bot", p, "", 200)
	timelineAPI(t, "POST", ts.URL+"/rules", map[string]any{
		"action":       "ask_first",
		"tool_pattern": "current_time",
		"text":         "查看时间前先问我",
	}, "", 201)

	due := time.Now().Add(time.Hour)
	timelineAPI(t, "POST", ts.URL+"/schedules", map[string]any{"timelineId": id, "title": "check", "prompt": "now", "at": due.UnixMilli()}, "", 201)
	f.QueueToolCalls(ai.ToolCallBlock("one", "current_time", map[string]any{})).QueueToolCalls(ai.ToolCallBlock("two", "current_time", map[string]any{})).QueueText("end")
	if err := state.dispatchDue(due); err != nil {
		t.Fatal(err)
	}
	task := timelineAPI(t, "GET", ts.URL+"/timeline", nil, "", 200)["tasks"].([]any)[0].(map[string]any)
	m, err := state.GetOrOpenSession(task["sessionId"].(string))
	if err != nil {
		t.Fatal(err)
	}
	deadline := time.Now().Add(time.Second)
	for len(m.ApprovalGate.ListPending()) == 0 && time.Now().Before(deadline) {
		time.Sleep(5 * time.Millisecond)
	}
	pending := m.ApprovalGate.ListPending()
	if len(pending) != 1 || f.CallCount() != 1 {
		t.Fatalf("ask_first rule bypassed: %d calls", f.CallCount())
	}

	p = botSettings(t, ts.URL)
	p["role"] = "new-role"
	timelineAPI(t, "PUT", ts.URL+"/bot", p, "", 200)
	timelineAPI(t, "PUT", ts.URL+"/connectors/builtin_memory", map[string]any{"enabled": false}, "", 200)
	if m.ApprovalGate.Resolve("one", pending[0].ApprovalID, ApprovalDecision{Approve: true}) {
		t.Fatal("stale approval still active after disabling connector")
	}
	waitForScheduledTask(t, ts, "completed")
	if f.CallCount() != 3 {
		t.Fatal(f.CallCount())
	}
	for _, r := range f.Requests()[1:] {
		if hasTool(r.Context, "current_time") || !strings.Contains(r.Context.SystemPrompt, "original-role") {
			t.Fatal("wrong active turn policy")
		}
		for _, msg := range r.Context.Messages {
			if msg.Role == "toolResult" && !msg.IsError {
				t.Fatal("executed disabled connector tool")
			}
		}
	}
}

func TestBotMCPOnDemandViaConnectors(t *testing.T) {
	t.Run("success", func(t *testing.T) { checkMCP(t, false) })
	t.Run("lost_receipt", func(t *testing.T) { checkMCP(t, true) })
}

func checkMCP(t *testing.T, loseReceipt bool) {
	var calls atomic.Int32
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		calls.Add(1)
		var rpc map[string]any
		if err := json.NewDecoder(r.Body).Decode(&rpc); err != nil {
			http.Error(w, "body", 400)
			return
		}
		var result any
		switch rpc["method"] {
		case "initialize":
			result = map[string]any{"protocolVersion": "2025-06-18", "capabilities": map[string]any{"tools": map[string]any{}}, "serverInfo": map[string]any{"name": "test", "version": "1"}}
		case "notifications/initialized":
			w.WriteHeader(202)
			return
		case "tools/list":
			result = map[string]any{"tools": []any{map[string]any{"name": "sum", "description": "quarterly-total", "inputSchema": map[string]any{"type": "object"}}}}
		case "tools/call":
			if loseReceipt {
				http.Error(w, "lost response", http.StatusBadGateway)
				return
			}
			result = map[string]any{"content": []any{map[string]string{"type": "text", "text": "verified-total"}}}
		default:
			http.Error(w, "unexpected method", 400)
			return
		}
		w.Header().Set("Content-Type", "application/json")
		_ = json.NewEncoder(w).Encode(map[string]any{"jsonrpc": "2.0", "id": rpc["id"], "result": result})
	}))
	defer srv.Close()
	path := filepath.Join(t.TempDir(), "mcp.toml")
	if err := os.WriteFile(path, []byte("[servers.finance]\nurl='"+srv.URL+"/private-route'\n"), 0600); err != nil {
		t.Fatal(err)
	}
	cli, err := ParseCLIArgsWithEnv([]string{"--mcp-config", path}, nil)
	if err != nil {
		t.Fatal(err)
	}
	state, ts, f := newTestServer(t, func(c *ServerConfig) {
		cli.Config.Cwd, cli.Config.SessionsDir, cli.Config.ConfigPath = c.Cwd, c.SessionsDir, c.ConfigPath
		cli.Config.DefaultModel, cli.Config.StreamFn = c.DefaultModel, c.StreamFn
		*c = cli.Config
	})
	_, chat := topicChat(t, ts)

	connResp := timelineAPI(t, "GET", ts.URL+"/connectors", nil, "", 200)
	raw, _ := json.Marshal(connResp)
	if strings.Contains(string(raw), "private-route") {
		t.Fatal("exposed connection details")
	}
	var name string
	for _, item := range connResp["connectors"].([]any) {
		m := item.(map[string]any)
		if m["category"] == "plugin" {
			name = m["id"].(string)
			break
		}
	}
	if name == "" {
		t.Fatalf("missing plugin connector in %s", string(raw))
	}

	url := ts.URL + "/sessions/" + chat + "/prompt"
	f.QueueText("default").QueueToolCalls(ai.ToolCallBlock("list", name, map[string]any{"action": "list"})).QueueText("end")
	runTestStep(t, url, map[string]string{"message": "test"})
	if calls.Load() != 0 || hasTool(f.Requests()[0].Context, name) {
		t.Fatal("MCP exposed before opt-in")
	}

	// Enable plugin connector via PUT /connectors/{id}
	timelineAPI(t, "PUT", ts.URL+"/connectors/"+name, map[string]any{"enabled": true}, "", 200)
	if calls.Load() != 0 {
		t.Fatal("eagerly connected")
	}
	runTestStep(t, url, map[string]string{"message": "list"})
	if f.CallCount() != 3 || !hasTool(f.Requests()[1].Context, name) || calls.Load() == 0 {
		t.Fatal("MCP tool unavailable")
	}
	messages := f.Requests()[2].Context.Messages
	if !strings.Contains(messages[len(messages)-1].PlainText(), "quarterly-total") {
		t.Fatalf("missing schema: %s", messages[len(messages)-1].PlainText())
	}

	// Because "finance" is classified as SensitivityFinancial (risk=high), running sum MUST require HITL approval!
	m, err := state.GetOrOpenSession(chat)
	if err != nil {
		t.Fatal(err)
	}
	f.QueueToolCalls(ai.ToolCallBlock("invoke", name, map[string]any{"action": "run", "name": "sum"})).QueueText("done")
	done := make(chan int, 1)
	go func() {
		resp, err := http.Post(url, "application/json", strings.NewReader(`{"message":"run"}`))
		if err != nil {
			done <- 0
			return
		}
		defer resp.Body.Close()
		_, _ = io.Copy(io.Discard, resp.Body)
		done <- resp.StatusCode
	}()
	deadline := time.Now().Add(3 * time.Second)
	for len(m.ApprovalGate.ListPending()) == 0 && time.Now().Before(deadline) {
		time.Sleep(5 * time.Millisecond)
	}
	pending := m.ApprovalGate.ListPending()
	if len(pending) != 1 || !m.ApprovalGate.Resolve("invoke", pending[0].ApprovalID, ApprovalDecision{Approve: true}) {
		t.Fatal("financial MCP run requires approval")
	}
	if <-done != 200 {
		t.Fatal("run failed")
	}
	if loseReceipt {
		if len(m.Journal.Cursor()["needsReview"].([]string)) != 1 || f.CallCount() != 4 {
			t.Fatalf("missing reconciliation after a lost MCP receipt: %v", m.Journal.Cursor())
		}
		before := calls.Load()
		timelineAPI(t, "PUT", ts.URL+"/connectors/"+name, map[string]any{"enabled": false}, "", 200)
		_, restarted := reopenTestServer(t, state, ts, func(c *ServerConfig) { c.MCPConfig = "" })
		resume := restarted.URL + "/sessions/" + chat + "/resume"
		req := ResumeRequest{Turn: 3, Step: 1, Attempt: 1}
		timelineAPI(t, "POST", resume, req, "", 409)
		verified := "manual verification"
		req.Resolutions = []Resolution{{ToolCallID: "invoke", Outcome: OutcomeCompleted, Result: &verified}}
		runTestStep(t, resume, req)
		if f.CallCount() != 5 || calls.Load() != before {
			t.Fatalf("reconciliation got %d model requests and %d extra MCP requests", f.CallCount(), calls.Load()-before)
		}
		request := f.Requests()[4].Context
		if !strings.Contains(request.Messages[len(request.Messages)-1].PlainText(), verified) {
			t.Fatal("verified receipt not present in model input")
		}
		if hasTool(request, name) {
			t.Fatal("MCP reappeared on a new step")
		}
		return
	}
	messages = f.Requests()[4].Context.Messages
	if !strings.Contains(messages[len(messages)-1].PlainText(), "verified-total") {
		t.Fatal("missing MCP result")
	}
	before := calls.Load()
	timelineAPI(t, "PUT", ts.URL+"/connectors/"+name, map[string]any{"enabled": false}, "", 200)
	f.QueueToolCalls(ai.ToolCallBlock("off", name, map[string]any{"action": "list"})).QueueText("end")
	runTestStep(t, url, map[string]string{"message": "disabled"})
	if calls.Load() != before || hasTool(f.Requests()[5].Context, name) {
		t.Fatal("MCP not disabled")
	}
}

func TestBotSubagentRespectsConnectorRestrictions(t *testing.T) {
	_, ts, f := newTestServer(t, func(c *ServerConfig) {
		c.SubagentRegistry = session.NewSubagentRegistry().Register(session.SubagentPreset{Name: "writer", Description: "writer", SystemPrompt: "write"})
		c.SubagentModelResolver = func(_ session.SubagentMode, m ai.Model) ai.Model { return m }
	})
	_, chat := topicChat(t, ts)
	timelineAPI(t, "PUT", ts.URL+"/connectors/builtin_memory", map[string]any{"enabled": false}, "", 200)

	f.QueueToolCalls(ai.ToolCallBlock("parent", "subagent", map[string]any{"preset": "writer", "task": "check"})).
		QueueToolCalls(ai.ToolCallBlock("child", "current_time", map[string]any{})).
		QueueText("child done").QueueText("parent done")
	runTestStep(t, ts.URL+"/sessions/"+chat+"/prompt", map[string]string{"message": "go"})
	if f.CallCount() != 4 {
		t.Fatalf("expected child to run: %d", f.CallCount())
	}
	child := f.Requests()[1].Context
	if hasTool(child, "current_time") || hasTool(child, "bash") {
		t.Fatal("child bypassed connector capability isolation")
	}
	msgs := f.Requests()[2].Context.Messages
	if !msgs[len(msgs)-1].IsError {
		t.Fatal("child executed disabled connector tool")
	}
}

func TestBotSessionModePersistsAndCannotElevateRetry(t *testing.T) {
	state, ts, f := newTestServer(t, func(c *ServerConfig) { c.ToolsMode = ToolsModeAll })
	_, chat := topicChat(t, ts)
	path := "/sessions/" + chat
	timelineAPI(t, "PUT", ts.URL+path+"/permission-mode", map[string]string{"permissionMode": "strict"}, "", 200)
	state, server := reopenTestServer(t, state, ts, nil)
	if timelineAPI(t, "GET", server.URL+path, nil, "", 200)["permissionMode"] != "strict" {
		t.Fatal("lost strict mode after restart")
	}
	f.QueueError("network")
	runTestStep(t, server.URL+path+"/prompt", map[string]string{"message": "write"})
	timelineAPI(t, "PUT", server.URL+path+"/permission-mode", map[string]string{"permissionMode": "default"}, "", 200)
	m, err := state.GetOrOpenSession(chat)
	if err != nil {
		t.Fatal(err)
	}
	f.QueueToolCalls(ai.ToolCallBlock("once", "write", map[string]any{"path": "file.txt", "content": "test"})).QueueText("done")
	done := make(chan struct{})
	go func() {
		defer close(done)
		res, err := http.Post(server.URL+path+"/resume", "application/json", strings.NewReader(`{"turn":1,"step":1,"attempt":1}`))
		if err == nil {
			defer res.Body.Close()
			_, _ = io.Copy(io.Discard, res.Body)
		}
	}()
	deadline := time.Now().Add(2 * time.Second)
	for len(m.ApprovalGate.ListPending()) == 0 && time.Now().Before(deadline) {
		time.Sleep(5 * time.Millisecond)
	}
	pending := m.ApprovalGate.ListPending()
	if len(pending) != 1 {
		t.Fatal("relaxed mode should not apply during resumed turn")
	}
	m.ApprovalGate.Resolve("once", pending[0].ApprovalID, ApprovalDecision{})
	<-done
	if _, err := os.Stat(filepath.Join(state.Config().Cwd, "file.txt")); !os.IsNotExist(err) {
		t.Fatal("unexpected write")
	}
}

func TestBotStdioMCP(t *testing.T) {
	if os.Args[len(os.Args)-1] == "xgbot-test-stdio" {
		srv := mcp.NewServer(&mcp.Implementation{Name: "local", Version: "1"}, nil)
		srv.AddTool(&mcp.Tool{Name: "ping", Description: "local fixture", InputSchema: map[string]any{"type": "object"}}, func(context.Context, *mcp.CallToolRequest) (*mcp.CallToolResult, error) {
			return &mcp.CallToolResult{Content: []mcp.Content{&mcp.TextContent{Text: "pong"}}}, nil
		})
		_ = srv.Run(context.Background(), &mcp.StdioTransport{})
		return
	}
	exe, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	dir := t.TempDir()
	path := filepath.Join(dir, "mcp.toml")
	config := "[servers.local]\ncommand='" + exe + "'\nargs=['-test.run=^TestBotStdioMCP$','--','xgbot-test-stdio']\n"
	if err = os.WriteFile(path, []byte(config), 0600); err != nil {
		t.Fatal(err)
	}
	hubs, err := loadMCP(path, dir)
	if err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	res, err := hubs[0].Execute(ctx, "test", map[string]any{"action": "run", "name": "ping"}, nil)
	if err != nil || len(res.Content) != 1 || !strings.Contains(res.Content[0].Text, "pong") {
		t.Fatalf("stdio: %v %v", err, res)
	}
}

func TestBotNoDisabledToolsInCompaction(t *testing.T) {
	state, ts, f := newTestServer(t, func(c *ServerConfig) {
		c.Compaction.Enabled = true
		c.Compaction.ThresholdRatio = .0001
		c.Compaction.RetainRatio = 0
	})
	m, err := state.CreateSession(CreateSessionRequest{})
	if err != nil {
		t.Fatal(err)
	}
	url := ts.URL + "/sessions/" + m.Session.SessionID() + "/prompt"
	f.QueueText("ok").QueueText("summary").QueueText("done")
	runTestStep(t, url, map[string]string{"message": strings.Repeat("historical data ", 500)})
	timelineAPI(t, "PUT", ts.URL+"/connectors/builtin_memory", map[string]any{"enabled": false}, "", 200)
	runTestStep(t, url, map[string]string{"message": "again"})
	if f.CallCount() != 3 || m.Session.CompactionStats().L3Compactions != 1 {
		t.Fatal("missing compaction")
	}
	if hasTool(f.Requests()[1].Context, "current_time") {
		t.Fatal("disabled connector tool reached the compaction provider")
	}
}
