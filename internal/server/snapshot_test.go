package server

import (
	"bytes"
	"encoding/json"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/wuonhai/XGbot/internal/ai"
)

func TestLegacyJournalReplaysPreparedMessages(t *testing.T) {
	path := filepath.Join(t.TempDir(), "old.jsonl")
	// A pre-environment journal interrupted immediately after preparation.
	const log = `{"seq":1,"event":"settings","version":1,"config":{"session_id":"old","system_prompt":"saved"}}
{"seq":2,"event":"begin","prompt":"hi"}
{"seq":3,"event":"prepared","leaf":"l1","tail":[{"role":"user","content":"hi","timestamp":1},{"role":"user","content":"old note","timestamp":2}]}
`
	if err := os.WriteFile(RunLogPath(path), []byte(log), 0o600); err != nil {
		t.Fatal(err)
	}
	j, err := OpenJournal(path)
	if err != nil {
		t.Fatal(err)
	}
	defer j.Close()
	a, err := j.Resume(ResumeRequest{Turn: 1, Step: 1, Attempt: 1}, nil)
	if err != nil {
		t.Fatal(err)
	}
	if r := a.Recovery; r == nil || len(r.Messages) != 2 || r.Messages[1].PlainText() != "old note" || j.Settings().SystemPrompt != "saved" {
		t.Fatalf("legacy prepared request was lost: %+v", r)
	}
}

func TestInterruptedSnapshotPreservesNumericToolData(t *testing.T) {
	path := filepath.Join(t.TempDir(), "test.jsonl")
	j, err := OpenJournal(path)
	if err != nil {
		t.Fatal(err)
	}
	if err := j.Initialize(JournalSettings{SessionID: "test", Model: ai.NewFauxProvider().Model()}); err != nil {
		t.Fatal(err)
	}
	if _, err := j.Begin("check invoice", RunBudget{}, "", "", nil); err != nil {
		t.Fatal(err)
	}
	input := ai.Context{Messages: []ai.Message{
		{Role: "user", Content: []ai.ContentBlock{ai.TextBlock("check invoice")}},
		{Role: "assistant", Content: []ai.ContentBlock{ai.ToolCallBlock("c1", "read", map[string]any{"invoice": int64(9007199254740993)})}},
		{Role: "toolResult", ToolCallID: "c1", Content: []ai.ContentBlock{ai.TextBlock("paid")}},
	}}
	if err := j.RecordPrepared("leaf", input, ai.ThinkingHigh, nil, nil, nil, nil); err != nil {
		t.Fatal(err)
	}
	if err := j.Close(); err != nil {
		t.Fatal(err)
	}
	reloaded, err := OpenJournal(path)
	if err != nil {
		t.Fatal(err)
	}
	defer reloaded.Close()
	action, err := reloaded.Resume(ResumeRequest{Turn: 1, Step: 1, Attempt: 1}, nil)
	if err != nil {
		t.Fatal(err)
	}
	before, _ := json.Marshal(input.Messages)
	after, _ := json.Marshal(action.Recovery.Messages)
	if !bytes.Equal(before, after) || action.Recovery.Thinking != ai.ThinkingHigh {
		t.Fatalf("tool data changed after replay: %s", after)
	}
}

// Run through the HTTP boundary, including journal commit and session reopen.
func runTestStep(t *testing.T, url string, body any) {
	t.Helper()
	resp, data := doJSON(t, "POST", url, body, nil)
	if resp.StatusCode != 200 {
		t.Fatalf("POST %s: %d %s", url, resp.StatusCode, data)
	}
}

func TestResumeSkipsNewCompaction(t *testing.T) {
	state, ts, faux := newTestServer(t, func(cfg *ServerConfig) { cfg.Compaction.Enabled = false })
	s, err := state.CreateSession(CreateSessionRequest{})
	if err != nil {
		t.Fatal(err)
	}
	path := "/sessions/" + s.Session.SessionID()
	faux.QueueText("first answer").QueueError("network error")
	runTestStep(t, ts.URL+path+"/prompt", map[string]string{"message": strings.Repeat("history ", 500)})
	runTestStep(t, ts.URL+path+"/prompt", map[string]string{"message": "summarize"})
	_, restarted := reopenTestServer(t, state, ts, func(cfg *ServerConfig) {
		cfg.Compaction.Enabled = true
		cfg.Compaction.ThresholdRatio = 0.0001
		cfg.Compaction.RetainRatio = 0
	})
	faux.QueueText("recovered")
	runTestStep(t, restarted.URL+path+"/resume", ResumeRequest{Turn: 2, Step: 1, Attempt: 1})
	reqs := faux.Requests()
	if len(reqs) != 3 {
		t.Fatalf("expected exactly one retry without re-compaction, got %d dispatches", len(reqs)-2)
	}
	before, _ := json.Marshal(reqs[1].Context)
	after, _ := json.Marshal(reqs[2].Context)
	if !bytes.Equal(before, after) {
		t.Fatal("compaction changed the prepared context")
	}
}

func TestResumeAfterActualCompaction(t *testing.T) {
	state, ts, faux := newTestServer(t, func(cfg *ServerConfig) {
		cfg.Compaction.Enabled = true
		cfg.Compaction.ThresholdRatio = 0.0001
		cfg.Compaction.RetainRatio = 0
		cfg.WorkspaceNotes = "before-restart"
	})
	s, err := state.CreateSession(CreateSessionRequest{})
	if err != nil {
		t.Fatal(err)
	}
	path := "/sessions/" + s.Session.SessionID()
	faux.QueueText("first answer").QueueText("saved historical summary").QueueError("lost")
	runTestStep(t, ts.URL+path+"/prompt", map[string]string{"message": strings.Repeat("historical data ", 500)})
	runTestStep(t, ts.URL+path+"/prompt", map[string]string{"message": "next question"})
	reqs := faux.Requests()
	if len(reqs) != 3 || s.Session.CompactionStats().L3Compactions != 1 {
		t.Fatalf("expected one real L3 summary, calls=%d stats=%+v", len(reqs), s.Session.CompactionStats())
	}
	before, _ := json.Marshal(reqs[2].Context)
	if !bytes.Contains(before, []byte("saved historical summary")) || bytes.Contains(before, []byte("historical data")) {
		t.Fatal("provider did not see the expected compressed history")
	}
	cur := s.Journal.Cursor()
	if cur["step"] != 1 || cur["usage"].(RunUsage).ModelCalls != 2 {
		t.Fatalf("summary must cost a model call without becoming a resumable user step: %v", cur)
	}
	reopened, restarted := reopenTestServer(t, state, ts, func(cfg *ServerConfig) {
		cfg.WorkspaceNotes = "after-restart"
	})
	faux.QueueText("done")
	runTestStep(t, restarted.URL+path+"/resume", ResumeRequest{Turn: 2, Step: 1, Attempt: 1})
	if faux.CallCount() != 4 {
		t.Fatalf("dispatch count after retry: %d", faux.CallCount())
	}
	after, _ := json.Marshal(faux.Requests()[3].Context)
	if !bytes.Equal(before, after) {
		t.Fatal("recomputed a compressed snapshot")
	}
	recovered, err := reopened.GetOrOpenSession(s.Session.SessionID())
	if err != nil {
		t.Fatal(err)
	}
	cur = recovered.Journal.Cursor()
	usage := cur["usage"].(RunUsage)
	if cur["status"] != StatusCompleted || usage.ModelCalls != 3 || usage.Steps != 1 {
		t.Fatalf("recovery reset or double-charged budget: %v", cur)
	}
}

func TestRetrySecondStepKeepsToolReceiptAndOriginalMemory(t *testing.T) {
	state, ts, faux := newTestServer(t, func(cfg *ServerConfig) { cfg.MemoryEnabled = true })
	s, err := state.CreateSession(CreateSessionRequest{})
	if err != nil {
		t.Fatal(err)
	}
	path := "/sessions/" + s.Session.SessionID()
	if _, ok, err := s.Memory.Learn("personal", 1, "My name is Alice"); err != nil || !ok {
		t.Fatalf("seed memory: %v", err)
	}
	faux.QueueToolCalls(ai.ToolCallBlock("clock-1", "current_time", map[string]any{})).QueueError("timeout")
	runTestStep(t, ts.URL+path+"/prompt", map[string]string{"message": "what time is it?"})
	if faux.CallCount() != 2 {
		t.Fatalf("missing tool step: %v", s.Journal.Cursor())
	}
	before, _ := json.Marshal(faux.Requests()[1].Context)
	if !bytes.Contains(before, []byte("Alice")) || !bytes.Contains(before, []byte("toolResult")) {
		t.Fatal("expected memory and clock receipt")
	}
	if _, ok, err := s.Memory.Learn("personal", 2, "My name is Bob"); err != nil || !ok {
		t.Fatalf("revise memory: %v", err)
	}
	reopened, restarted := reopenTestServer(t, state, ts, nil)
	faux.QueueText("done")
	runTestStep(t, restarted.URL+path+"/resume", ResumeRequest{Turn: 1, Step: 2, Attempt: 1})
	if faux.CallCount() != 3 {
		t.Fatalf("unexpected request count: %d", faux.CallCount())
	}
	after, _ := json.Marshal(faux.Requests()[2].Context)
	if !bytes.Equal(before, after) {
		t.Fatal("second step lost tool receipt or used updated memory")
	}
	m, err := reopened.GetOrOpenSession(s.Session.SessionID())
	if err != nil {
		t.Fatal(err)
	}
	cur := m.Journal.Cursor()
	if usage := cur["usage"].(RunUsage); usage.ToolCalls != 1 || usage.Steps != 2 || usage.ModelCalls != 3 {
		t.Fatalf("replayed a previous step: %v", cur)
	}
	faux.QueueText("Bob")
	runTestStep(t, restarted.URL+path+"/prompt", map[string]string{"message": "what is my name?"})
	next, _ := json.Marshal(faux.Requests()[3].Context)
	if bytes.Contains(next, []byte("Alice")) || !bytes.Contains(next, []byte("Bob")) {
		t.Fatal("new turn did not use current memory")
	}
}

func TestResumePreparedToolDeclarations(t *testing.T) {
	for _, mode := range []ToolsMode{ToolsModeNone, ToolsModeAll} {
		t.Run(string(mode), func(t *testing.T) {
			state, ts, faux := newTestServer(t, nil)
			s, err := state.CreateSession(CreateSessionRequest{})
			if err != nil {
				t.Fatal(err)
			}
			path := "/sessions/" + s.Session.SessionID()
			faux.QueueError("interrupted")
			runTestStep(t, ts.URL+path+"/prompt", map[string]string{"message": "inspect directory"})
			_, restarted := reopenTestServer(t, state, ts, func(cfg *ServerConfig) { cfg.ToolsMode = mode })
			faux.QueueText("recovered")
			resp, _ := doJSON(t, "POST", restarted.URL+path+"/resume", ResumeRequest{Turn: 1, Step: 1, Attempt: 1}, nil)
			if mode == ToolsModeNone {
				if resp.StatusCode != 409 || faux.CallCount() != 1 {
					t.Fatalf("removed tools must block replay before dispatch: status=%d calls=%d", resp.StatusCode, faux.CallCount())
				}
				return
			}
			if resp.StatusCode != 200 || faux.CallCount() != 2 {
				t.Fatalf("additive tools prevented replay: status=%d calls=%d", resp.StatusCode, faux.CallCount())
			}
			before, _ := json.Marshal(faux.Requests()[0].Context.Tools)
			after, _ := json.Marshal(faux.Requests()[1].Context.Tools)
			if !bytes.Equal(before, after) {
				t.Fatal("new tools leaked into the prepared context")
			}
		})
	}
}

func reopenTestServer(t *testing.T, state *AppState, ts *httptest.Server, change func(*ServerConfig)) (*AppState, *httptest.Server) {
	t.Helper()
	cfg := state.Config()
	ts.Close()
	state.Close()
	if change != nil {
		change(&cfg)
	}
	next, err := NewAppState(cfg)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(next.Close)
	server := httptest.NewServer(NewHandler(next))
	t.Cleanup(server.Close)
	return next, server
}

func TestResumePreparedContextAfterRestart(t *testing.T) {
	for _, action := range []string{"retry", "regenerate"} {
		t.Run(action, func(t *testing.T) {
			state, ts, faux := newTestServer(t, func(cfg *ServerConfig) {
				cfg.WorkspaceNotes = "original-note"
			})
			s, err := state.CreateSession(CreateSessionRequest{})
			if err != nil {
				t.Fatal(err)
			}
			path := "/sessions/" + s.Session.SessionID()
			resume := map[string]any{"turn": 1, "step": 1, "attempt": 1}
			if action == "retry" {
				faux.QueueError("disconnected")
			} else {
				faux.QueueMessage(ai.Message{Role: "assistant", Content: []ai.ContentBlock{ai.TextBlock("partial")}, StopReason: ai.StopReasonLength})
				resume["action"] = action
			}
			runTestStep(t, ts.URL+path+"/prompt", map[string]string{"message": "make a plan"})
			_, restarted := reopenTestServer(t, state, ts, func(cfg *ServerConfig) {
				cfg.WorkspaceNotes = "changed-note"
			})
			faux.QueueText("finished")
			runTestStep(t, restarted.URL+path+"/resume", resume)
			reqs := faux.Requests()
			if len(reqs) != 2 {
				t.Fatalf("expected one retry, got %d requests", len(reqs))
			}
			before, _ := json.Marshal(reqs[0].Context)
			after, _ := json.Marshal(reqs[1].Context)
			if !bytes.Contains(before, []byte("original-note")) || !bytes.Equal(before, after) {
				t.Fatalf("prepared context changed on %s: %v -> %v", action, reqs[0].Context.Messages, reqs[1].Context.Messages)
			}
			faux.QueueText("next")
			runTestStep(t, restarted.URL+path+"/prompt", map[string]string{"message": "new question"})
			next, _ := json.Marshal(faux.Requests()[2].Context)
			if bytes.Contains(next, []byte("original-note")) || !bytes.Contains(next, []byte("changed-note")) {
				t.Fatal("a replay must not leak ephemeral context into the next turn")
			}
		})
	}
}
