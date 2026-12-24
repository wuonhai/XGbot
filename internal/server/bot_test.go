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
	"github.com/wuonhai/XGbot/internal/tools"
)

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
	p["tools"] = map[string]string{"current_time": "deny"}
	timelineAPI(t, "PUT", ts.URL+"/bot", p, "", 200)
	_, server := reopenTestServer(t, state, ts, nil)
	req := ResumeRequest{Turn: 1, Step: 1, Attempt: 1}
	timelineAPI(t, "POST", server.URL+path+"/resume", req, "", 409)
	if f.CallCount() != 1 {
		t.Fatal("dispatched forbidden snapshot")
	}
	p = botSettings(t, server.URL)
	p["tools"] = map[string]string{}
	timelineAPI(t, "PUT", server.URL+"/bot", p, "", 200)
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
	p["tools"] = map[string]string{"current_time": "ask"}
	timelineAPI(t, "PUT", ts.URL+"/bot", p, "", 200)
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
		t.Fatalf("BOT ask bypassed: %d calls", f.CallCount())
	}
	p = botSettings(t, ts.URL)
	p["tools"] = map[string]string{"current_time": "deny"}
	p["role"] = "new-role"
	timelineAPI(t, "PUT", ts.URL+"/bot", p, "", 200)
	if m.ApprovalGate.Resolve("one", pending[0].ApprovalID, ApprovalDecision{Approve: true}) {
		t.Fatal("stale approval still active")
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
				t.Fatal("executed denied tool")
			}
		}
	}
}

func TestBotMCPOnDemand(t *testing.T) {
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
	state, ts, f := newTestServer(t, func(c *ServerConfig) { // Use the same startup configuration as the CLI.
		cli.Config.Cwd, cli.Config.SessionsDir, cli.Config.ConfigPath = c.Cwd, c.SessionsDir, c.ConfigPath
		cli.Config.DefaultModel, cli.Config.StreamFn = c.DefaultModel, c.StreamFn
		*c = cli.Config
	})
	_, chat := topicChat(t, ts)
	catalog := timelineAPI(t, "GET", ts.URL+"/bot", nil, "", 200)
	raw, _ := json.Marshal(catalog)
	if strings.Contains(string(raw), "private-route") {
		t.Fatal("exposed connection details")
	}
	item := catalog["mcp"].([]any)[0].(map[string]any)
	name := item["id"].(string)
	url := ts.URL + "/sessions/" + chat + "/prompt"
	f.QueueText("default").QueueToolCalls(ai.ToolCallBlock("list", name, map[string]any{"action": "list"})).QueueText("end")
	runTestStep(t, url, map[string]string{"message": "test"})
	if calls.Load() != 0 || hasTool(f.Requests()[0].Context, name) {
		t.Fatal("MCP exposed before opt-in")
	}
	p := botSettings(t, ts.URL)
	p["enabledMcp"] = []string{name}
	timelineAPI(t, "PUT", ts.URL+"/bot", p, "", 200)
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
		t.Fatal("run requires approval")
	}
	if <-done != 200 {
		t.Fatal("run failed")
	}
	if loseReceipt {
		if len(m.Journal.Cursor()["needsReview"].([]string)) != 1 || f.CallCount() != 4 {
			t.Fatalf("missing reconciliation after a lost MCP receipt: %v", m.Journal.Cursor())
		}
		before := calls.Load()
		p = botSettings(t, ts.URL)
		p["enabledMcp"] = []string{}
		timelineAPI(t, "PUT", ts.URL+"/bot", p, "", 200)
		_, restarted := reopenTestServer(t, state, ts, func(c *ServerConfig) { c.MCPConfig = "" })
		resume := restarted.URL + "/sessions/" + chat + "/resume"
		req := ResumeRequest{Turn: 3, Step: 1, Attempt: 1}
		timelineAPI(t, "POST", resume, req, "", 409)
		verified := "manual verification"
		req.Resolutions = []Resolution{{ToolCallID: "invoke", Outcome: OutcomeCompleted, Result: &verified}}
		runTestStep(t, resume, req)
		if f.CallCount() != 5 || calls.Load() != before {
			t.Fatalf("reconciliation got %d model requests and %d extra MCP requests, state %v", f.CallCount(), calls.Load()-before, timelineAPI(t, "GET", restarted.URL+"/sessions/"+chat, nil, "", 200)["run"])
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
	p = botSettings(t, ts.URL)
	p["enabledMcp"] = []string{}
	timelineAPI(t, "PUT", ts.URL+"/bot", p, "", 200)
	f.QueueToolCalls(ai.ToolCallBlock("off", name, map[string]any{"action": "list"})).QueueText("end")
	runTestStep(t, url, map[string]string{"message": "disabled"})
	if calls.Load() != before || hasTool(f.Requests()[5].Context, name) {
		t.Fatal("MCP not disabled")
	}
}

func TestBotDisabledSkillBlocksExactRetry(t *testing.T) {
	dir := botSkillDir(t)
	state, ts, f := newTestServer(t, func(c *ServerConfig) { c.SkillDirs = []string{dir} })
	_, chat := topicChat(t, ts)
	f.QueueError("lost")
	runTestStep(t, ts.URL+"/sessions/"+chat+"/prompt", map[string]string{"message": "hello"})
	p := botSettings(t, ts.URL)
	p["disabledSkills"] = []string{"report"}
	timelineAPI(t, "PUT", ts.URL+"/bot", p, "", 200)
	_, restart := reopenTestServer(t, state, ts, nil)
	timelineAPI(t, "POST", restart.URL+"/sessions/"+chat+"/resume", ResumeRequest{Turn: 1, Step: 1, Attempt: 1}, "", 409)
	if f.CallCount() != 1 {
		t.Fatal("disabled skill sent to model")
	}
}

func TestBotLegacySkillReminderNotResent(t *testing.T) {
	dir := botSkillDir(t)
	state, ts, f := newTestServer(t, func(c *ServerConfig) { c.SkillDirs = []string{dir} })
	_, chat := topicChat(t, ts)
	m, err := state.GetOrOpenSession(chat)
	if err != nil {
		t.Fatal(err)
	}
	m.Session.UpdateSkills(state.SkillsResult().Skills)
	f.QueueText("ok").QueueText("ok")
	runTestStep(t, ts.URL+"/sessions/"+chat+"/prompt", map[string]string{"message": "preserve original"})
	p := botSettings(t, ts.URL)
	p["disabledSkills"] = []string{"report"}
	timelineAPI(t, "PUT", ts.URL+"/bot", p, "", 200)
	_, restart := reopenTestServer(t, state, ts, nil)
	runTestStep(t, restart.URL+"/sessions/"+chat+"/prompt", map[string]string{"message": "again"})
	raw, _ := json.Marshal(f.Requests()[1].Context)
	if !strings.Contains(string(raw), "preserve original") || strings.Contains(string(raw), "concise-quarterly-check") {
		t.Fatal("stale catalog in new request or missing user message")
	}
}

func TestBotSubagentRespectsRestrictions(t *testing.T) {
	dir := botSkillDir(t)
	_, ts, f := newTestServer(t, func(c *ServerConfig) {
		c.SkillDirs = []string{dir}
		c.SubagentRegistry = session.NewSubagentRegistry().Register(session.SubagentPreset{Name: "writer", Description: "writer", SystemPrompt: "write", SkillNames: []string{"report"}})
		c.SubagentModelResolver = func(_ session.SubagentMode, m ai.Model) ai.Model { return m }
	})
	_, chat := topicChat(t, ts)
	p := botSettings(t, ts.URL)
	p["disabledSkills"] = []string{"report"}
	p["tools"] = map[string]string{"current_time": "deny", "ls": "ask"}
	timelineAPI(t, "PUT", ts.URL+"/bot", p, "", 200)
	f.QueueToolCalls(ai.ToolCallBlock("parent", "subagent", map[string]any{"preset": "writer", "task": "check"})).
		QueueToolCalls(ai.ToolCallBlock("child", "current_time", map[string]any{})).
		QueueText("child done").QueueText("parent done")
	runTestStep(t, ts.URL+"/sessions/"+chat+"/prompt", map[string]string{"message": "go"})
	if f.CallCount() != 4 {
		t.Fatalf("expected child to run: %d", f.CallCount())
	}
	child := f.Requests()[1].Context
	raw, _ := json.Marshal(child)
	if hasTool(child, "current_time") || hasTool(child, "ls") || strings.Contains(string(raw), "concise-quarterly-check") {
		t.Fatal("child bypassed policy")
	}
	msgs := f.Requests()[2].Context.Messages
	if !msgs[len(msgs)-1].IsError {
		t.Fatal("child executed denied tool")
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
	timelineAPI(t, "PUT", server.URL+path+"/permission-mode", map[string]string{"permissionMode": "yolo"}, "", 200)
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
		t.Fatal("grant should not apply during resumed turn")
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

func TestBotPausedBatchRechecksAccessAndKeepsFirstReceipt(t *testing.T) {
	state, ts, f := newTestServer(t, nil)
	id, _ := topicChat(t, ts)
	p := botSettings(t, ts.URL)
	p["tools"] = map[string]string{"ls": "ask"}
	timelineAPI(t, "PUT", ts.URL+"/bot", p, "", 200)
	due := time.Now().Add(time.Hour)
	timelineAPI(t, "POST", ts.URL+"/schedules", map[string]any{"timelineId": id, "title": "check", "prompt": "check", "at": due.UnixMilli()}, "", 201)
	f.QueueToolCalls(ai.ToolCallBlock("one", "current_time", map[string]any{}), ai.ToolCallBlock("two", "ls", map[string]any{"path": "."})).QueueText("done")
	if err := state.dispatchDue(due); err != nil {
		t.Fatal(err)
	}
	task := waitForScheduledTask(t, ts, "running")
	sid := task["sessionId"].(string)
	m, err := state.GetOrOpenSession(sid)
	if err != nil {
		t.Fatal(err)
	}
	deadline := time.Now().Add(3 * time.Second)
	for time.Now().Before(deadline) {
		if _, ok := m.Journal.SavedResult("one"); ok && len(m.ApprovalGate.ListPending()) == 1 {
			break
		}
		time.Sleep(10 * time.Millisecond)
	}
	first, ok := m.Journal.SavedResult("one")
	if !ok || len(m.ApprovalGate.ListPending()) != 1 {
		t.Fatal("missing first result or pending approval")
	}
	timelineAPI(t, "POST", ts.URL+"/sessions/"+sid+"/pause", map[string]int{"turn": 1}, "", 200)
	waitForScheduledTask(t, ts, "paused")
	p = botSettings(t, ts.URL)
	p["tools"] = map[string]string{"ls": "deny", "current_time": "deny"}
	timelineAPI(t, "PUT", ts.URL+"/bot", p, "", 200)
	_, restart := reopenTestServer(t, state, ts, nil)
	runTestStep(t, restart.URL+"/sessions/"+sid+"/resume", ResumeRequest{Turn: 1, Step: 1, Attempt: 1})
	if f.CallCount() != 2 {
		t.Fatal("duplicate or missing provider dispatch")
	}
	ctx := f.Requests()[1].Context
	seen := 0
	for _, msg := range ctx.Messages {
		if msg.Role != "toolResult" {
			continue
		}
		seen++
		if msg.ToolCallID == "one" && msg.PlainText() != first.PlainText() {
			t.Fatal("first receipt changed")
		}
		if msg.ToolCallID == "two" && (!msg.IsError || !strings.Contains(msg.PlainText(), botRevoked)) {
			t.Fatalf("pending tool did not use latest policy: %v", msg)
		}
	}
	if seen != 2 || hasTool(ctx, "ls") || hasTool(ctx, "current_time") {
		t.Fatal("unexpected recovered batch")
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
	p := botSettings(t, ts.URL)
	p["tools"] = map[string]string{"current_time": "deny"}
	timelineAPI(t, "PUT", ts.URL+"/bot", p, "", 200)
	runTestStep(t, url, map[string]string{"message": "again"})
	if f.CallCount() != 3 || m.Session.CompactionStats().L3Compactions != 1 {
		t.Fatal("missing compaction")
	}
	if hasTool(f.Requests()[1].Context, "current_time") {
		t.Fatal("disabled tool reached the compaction provider")
	}
}

func botSettings(t *testing.T, url string) map[string]any {
	t.Helper()
	return timelineAPI(t, "GET", url+"/bot", nil, "", 200)["profile"].(map[string]any)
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

func botSkillDir(t *testing.T) string {
	t.Helper()
	path := filepath.Join(t.TempDir(), "report")
	if err := os.MkdirAll(path, 0700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(path, "SKILL.md"), []byte("---\nname: report\ndescription: concise-quarterly-check\n---\nreport"), 0600); err != nil {
		t.Fatal(err)
	}
	return filepath.Dir(path)
}

func hasTool(ctx ai.Context, name string) bool {
	for _, x := range ctx.Tools {
		if x.Name == name {
			return true
		}
	}
	return false
}

func TestBotToolAndSkillAreRemovedFromExistingChat(t *testing.T) {
	dir := botSkillDir(t)
	_, ts, f := newTestServer(t, func(c *ServerConfig) { c.SkillDirs = []string{dir} })
	_, chat := topicChat(t, ts)
	url := ts.URL + "/sessions/" + chat + "/prompt"
	f.QueueText("first").QueueText("second")
	runTestStep(t, url, map[string]string{"message": "hello"})
	p := botSettings(t, ts.URL)
	p["tools"] = map[string]string{"current_time": "deny"}
	p["disabledSkills"] = []string{"report"}
	timelineAPI(t, "PUT", ts.URL+"/bot", p, "", 200)
	runTestStep(t, url, map[string]string{"message": "continue"})
	for i, r := range f.Requests() {
		raw, _ := json.Marshal(r.Context)
		if strings.Contains(string(raw), "concise-quarterly-check") != (i == 0) || hasTool(r.Context, "current_time") != (i == 0) {
			t.Fatalf("unexpected capabilities on turn %d", i+1)
		}
	}
	if f.CallCount() != 2 {
		t.Fatal("unexpected calls")
	}
}

func TestBotCatalogIncludesReadyWebTools(t *testing.T) {
	_, ts, f := newTestServer(t, func(c *ServerConfig) {
		c.EnableWebTools = false
		wc := tools.DefaultWebToolsConfig()
		wc.APIKey = "test-key"
		c.WebToolsConfig = &wc
	})
	cat := timelineAPI(t, "GET", ts.URL+"/bot", nil, "", 200)
	var names []string
	for _, raw := range cat["tools"].([]any) {
		names = append(names, raw.(string))
	}
	hasSearch, hasFetch := false, false
	for _, n := range names {
		if n == "web_search" {
			hasSearch = true
		}
		if n == "web_fetch" {
			hasFetch = true
		}
	}
	if !hasSearch || !hasFetch {
		t.Fatalf("GET /bot must include ready web tools even when EnableWebTools=false: %v", names)
	}
	p := cat["profile"].(map[string]any)
	p["tools"] = map[string]any{"web_search": "deny"}
	timelineAPI(t, "PUT", ts.URL+"/bot", p, "", 200)

	sess := timelineAPI(t, "POST", ts.URL+"/sessions", map[string]any{"enableWebTools": true}, "", 201)
	if sess["enableWebTools"] != true {
		t.Fatalf("expected per-session enableWebTools=true: %v", sess)
	}
	f.QueueText("ok")
	runTestStep(t, ts.URL+"/sessions/"+sess["id"].(string)+"/prompt", map[string]string{"message": "search"})
	if hasTool(f.Requests()[0].Context, "web_search") {
		t.Fatal("denied web_search leaked into per-session web-enabled model context")
	}
}

func TestBotDeduplicatesSkillAndMCPLists(t *testing.T) {
	dir := botSkillDir(t)
	mcpPath := filepath.Join(t.TempDir(), "mcp.toml")
	if err := os.WriteFile(mcpPath, []byte("[servers.docs]\nurl='https://example.com/mcp'\n"), 0600); err != nil {
		t.Fatal(err)
	}
	_, ts, _ := newTestServer(t, func(c *ServerConfig) {
		c.SkillDirs = []string{dir}
		c.MCPConfig = mcpPath
	})
	cat := timelineAPI(t, "GET", ts.URL+"/bot", nil, "", 200)
	mcpID := cat["mcp"].([]any)[0].(map[string]any)["id"].(string)
	p := cat["profile"].(map[string]any)
	p["disabledSkills"] = []string{"report", "report"}
	p["enabledMcp"] = []string{mcpID, mcpID}
	updated := timelineAPI(t, "PUT", ts.URL+"/bot", p, "", 200)["profile"].(map[string]any)
	if len(updated["disabledSkills"].([]any)) != 1 || len(updated["enabledMcp"].([]any)) != 1 {
		t.Fatalf("PUT /bot did not deduplicate lists: %v", updated)
	}
}
