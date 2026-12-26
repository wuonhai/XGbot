package server

import (
	"context"
	"encoding/json"
	"io"
	"net/http"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/wuonhai/XGbot/internal/ai"
	"github.com/wuonhai/XGbot/internal/store"
)

func TestJournalPreparedEnvironmentOwnership(t *testing.T) {
	j := OpenJournalInMemory("prepared")
	if _, err := j.Begin("test", RunBudget{}, "", ""); err != nil {
		t.Fatal(err)
	}
	tools := []ai.Tool{{Name: "read", Parameters: map[string]any{"required": []string{"path"}}}}
	for _, skill := range []string{"first", "second"} {
		names := []string{skill}
		if err := j.RecordPrepared("leaf", ai.Context{Tools: tools}, ai.ThinkingOff, nil, nil, nil, names...); err != nil {
			t.Fatal(err)
		}
		names[0] = "changed"
	}
	tools[0].Parameters["required"].([]string)[0] = "changed"
	env := j.h.environment
	if env.Skills[0] != "second" || env.Tools[0].Parameters["required"].([]string)[0] != "path" {
		t.Fatalf("stale or mutable environment: %+v", env)
	}
}

func TestJournalMessageOwnership(t *testing.T) {
	j := OpenJournalInMemory("ownership")
	if _, err := j.Begin("test", RunBudget{}, "", ""); err != nil {
		t.Fatal(err)
	}
	check := func(err error) {
		t.Helper()
		if err != nil {
			t.Fatal(err)
		}
	}
	snapshot := func() map[string]any {
		s, err := j.StepSnapshot(1, 1)
		check(err)
		return s
	}
	const id = json.Number("9007199254740993")
	input := ai.Message{Role: "user", Content: []ai.ContentBlock{ai.TextBlock("original")}}
	check(j.RecordPrepared("leaf", ai.Context{Messages: []ai.Message{input}}, ai.ThinkingOff, nil, nil, nil))
	input.Content[0].Text = "provider edit"
	args := map[string]any{"id": id}
	answer := ai.Message{Role: "assistant", StopReason: ai.StopReasonToolUse, Content: []ai.ContentBlock{ai.ToolCallBlock("c", "read", args)}}
	check(j.RecordAnswer(t.Context(), answer))
	before := snapshot()["calls"].(map[string]*journalCall)["c"]
	_, ok, err := j.RecordIntent("c", "read", args, true)
	check(err)
	if !ok {
		t.Fatal("intent rejected")
	}
	if before.Started {
		t.Error("an existing inspection snapshot changed when a tool started")
	}
	if saved, _ := j.SavedArgs("c"); saved["id"] != id {
		t.Errorf("lost numeric ID precision: %v", saved["id"])
	}
	args["id"] = "tool edit"
	result := ai.Message{Role: "toolResult", ToolCallID: "c", Details: map[string]any{"hits": []any{"saved"}}}
	check(j.RecordResult(result, false))
	result.Details.(map[string]any)["hits"].([]any)[0] = "caller edit"
	assertStored := func(phase string) {
		t.Helper()
		s := snapshot()
		msg := s["messages"].([]ai.Message)[0]
		reply := s["answer"].(*ai.Message)
		saved, _ := j.SavedArgs("c")
		res, _ := j.SavedResult("c")
		if msg.PlainText() != "original" || reply.Content[0].Arguments["id"] != id || saved["id"] != id ||
			res.Details.(map[string]any)["hits"].([]any)[0] != "saved" {
			t.Errorf("%s changed frozen messages: %s, %v, %v, %v", phase, msg.PlainText(), reply.Content[0].Arguments, saved, res.Details)
		}
	}
	assertStored("caller")
	s := snapshot()
	s["messages"].([]ai.Message)[0].Content[0].Text = "inspection edit"
	s["answer"].(*ai.Message).Content[0].Arguments["id"] = "inspection edit"
	s["calls"].(map[string]*journalCall)["c"].Args["id"] = "inspection edit"
	res, _ := j.SavedResult("c")
	res.Details.(map[string]any)["hits"].([]any)[0] = "replay edit"
	assertStored("inspection")
	check(j.Finish(true, false))
	act, err := j.Resume(ResumeRequest{Turn: 1, Step: 1, Attempt: 1}, nil)
	check(err)
	act.Recovery.Messages[0].Content[0].Text = "resume edit"
	act.Recovery.Answer.Content[0].Arguments["id"] = "resume edit"
	act.Recovery.Results["c"].Details.(map[string]any)["hits"].([]any)[0] = "resume edit"
	assertStored("resume")
}

func TestJournalStreamingRecoveryAndAnswerScopes(t *testing.T) {
	dir := t.TempDir()
	dbPath := filepath.Join(dir, "xgbot.db")
	st, err := store.Open(dbPath)
	if err != nil {
		t.Fatalf("store.Open: %v", err)
	}
	defer st.Close()

	j, err := OpenJournalInStore(st, "s1")
	if err != nil {
		t.Fatalf("OpenJournalInStore: %v", err)
	}
	if err := j.Initialize(JournalSettings{
		SessionID: "s1",
		Model:     DefaultDeepSeekAnthropicModel(),
		Thinking:  ai.ThinkingOff,
		EnableUI:  true,
	}); err != nil {
		t.Fatalf("Initialize: %v", err)
	}

	if _, err := j.Begin("hello", RunBudget{}, "", "idem-1"); err != nil {
		t.Fatalf("Begin: %v", err)
	}
	if err := j.RecordPrepared("leaf-1", ai.Context{Messages: []ai.Message{{Role: "user", Content: []ai.ContentBlock{ai.TextBlock("hello")}, Timestamp: 1}}}, ai.ThinkingOff, nil, nil, nil); err != nil {
		t.Fatalf("RecordPrepared: %v", err)
	}

	// Rapid small streaming updates persist atomically to SQLite WAL and survive reopen.
	var acc strings.Builder
	for i := 0; i < 40; i++ {
		if i%2 == 0 {
			acc.WriteString("你")
		} else {
			acc.WriteString("好")
		}
		if err := j.RecordOutput(ai.Message{
			Role:      "assistant",
			Content:   []ai.ContentBlock{ai.TextBlock(acc.String())},
			Timestamp: 100,
		}); err != nil {
			t.Fatalf("RecordOutput: %v", err)
		}
	}
	if err := j.Close(); err != nil {
		t.Fatalf("Close: %v", err)
	}

	// Simulate crash + reopen: running turn becomes interrupted and streamed output is preserved!
	j2, err := OpenJournalInStore(st, "s1")
	if err != nil {
		t.Fatalf("reopen OpenJournalInStore: %v", err)
	}
	defer j2.Close()

	cur := j2.Cursor()
	if cur["status"] != StatusInterrupted {
		t.Fatalf("expected interrupted status after crash reopen, got %v", cur["status"])
	}
	outputs := j2.Outputs(nil)
	if len(outputs) != 1 || outputs[0]["status"] != "interrupted" {
		t.Fatalf("unexpected outputs after reopen: %+v", outputs)
	}
	blocks, _ := outputs[0]["blocks"].([]string)
	if len(blocks) != 1 || blocks[0] != acc.String() {
		t.Fatalf("recovered blocks = %#v, want %q", blocks, acc.String())
	}

	// Resume interrupted turn, commit a truncated answer, test continue vs regenerate!
	action, err := j2.Resume(ResumeRequest{Turn: 1, Step: 1, Attempt: 1}, nil)
	if err != nil || action.Kind != StartResume {
		t.Fatalf("Resume: (%+v, %v)", action, err)
	}
	if err := j2.RecordAnswer(t.Context(), ai.Message{
		Role:       "assistant",
		Content:    []ai.ContentBlock{ai.TextBlock("partial answer")},
		StopReason: ai.StopReasonLength,
		Timestamp:  200,
	}); err != nil {
		t.Fatalf("RecordAnswer length: %v", err)
	}
	if err := j2.Finish(false, false); err != nil {
		t.Fatalf("Finish incomplete: %v", err)
	}
	if j2.Cursor()["status"] != StatusIncomplete {
		t.Fatalf("expected incomplete status, got %v", j2.Cursor()["status"])
	}

	// AnswerScopes has attempt 2 (the resumed attempt that committed the answer).
	scopes := j2.AnswerScopes()
	if len(scopes) != 1 || scopes[0]["attempt"] != uint32(2) || scopes[0]["timestamp"] != int64(200) {
		t.Fatalf("unexpected answerScopes: %+v", scopes)
	}

	// Regenerate archives attempt 2 and advances to attempt 3.
	regen := ActionRegenerate
	actRegen, err := j2.Resume(ResumeRequest{Turn: 1, Step: 1, Attempt: 2, Action: &regen}, nil)
	if err != nil || !actRegen.Recovery.Regenerate {
		t.Fatalf("Resume regenerate failed: %+v %v", actRegen, err)
	}
	if err := j2.RecordAnswer(t.Context(), ai.Message{
		Role:       "assistant",
		Content:    []ai.ContentBlock{ai.TextBlock("fresh complete answer")},
		StopReason: ai.StopReasonStop,
		Timestamp:  300,
	}); err != nil {
		t.Fatalf("RecordAnswer complete: %v", err)
	}
	if err := j2.Finish(false, false); err != nil {
		t.Fatalf("Finish completed: %v", err)
	}
	if j2.Cursor()["status"] != StatusCompleted {
		t.Fatalf("expected completed, got %v", j2.Cursor()["status"])
	}
	scopes = j2.AnswerScopes()
	if len(scopes) != 1 || scopes[0]["attempt"] != uint32(3) {
		t.Fatalf("expected regenerated answerScope attempt=3, got %+v", scopes)
	}
}

func TestJournalNeedsReviewReconciliationAndInboxIdempotency(t *testing.T) {
	dir := t.TempDir()
	st, err := store.Open(filepath.Join(dir, "xgbot.db"))
	if err != nil {
		t.Fatalf("store.Open: %v", err)
	}
	defer st.Close()
	j, err := OpenJournalInStore(st, "s2")
	if err != nil {
		t.Fatalf("OpenJournalInStore: %v", err)
	}
	defer j.Close()
	_ = j.Initialize(JournalSettings{SessionID: "s2", Model: DefaultDeepSeekAnthropicModel(), Thinking: ai.ThinkingOff})

	_, err = j.Begin("run tool", RunBudget{}, "", "")
	if err != nil {
		t.Fatalf("Begin: %v", err)
	}
	_ = j.RecordPrepared("l1", ai.Context{}, ai.ThinkingOff, nil, nil, nil)
	_ = j.RecordAnswer(t.Context(), ai.Message{
		Role:       "assistant",
		Content:    []ai.ContentBlock{ai.ToolCallBlock("tc-1", "write", map[string]any{"path": "a.txt"})},
		StopReason: ai.StopReasonToolUse,
		Timestamp:  10,
	})
	_, admitted, err := j.RecordIntent("tc-1", "write", map[string]any{"path": "a.txt"}, false)
	if err != nil || !admitted {
		t.Fatalf("RecordIntent: admitted=%v err=%v", admitted, err)
	}
	_ = j.RecordUncertain("tc-1", "process crashed mid-write")
	_ = j.Finish(true, false)

	cur := j.Cursor()
	review, _ := cur["needsReview"].([]string)
	if cur["status"] != StatusFailed || len(review) != 1 || review[0] != "tc-1" {
		t.Fatalf("expected needsReview=[tc-1], got %+v", cur)
	}

	// Resume without resolution MUST fail with 409 Conflict.
	if _, err := j.Resume(ResumeRequest{Turn: 1, Step: 1, Attempt: 1}, nil); err == nil {
		t.Fatal("expected conflict without resolution")
	}

	// Resume with completed resolution succeeds and injects reconciled toolResult!
	verified := "file written cleanly"
	act, err := j.Resume(ResumeRequest{
		Turn:    1,
		Step:    1,
		Attempt: 1,
		Resolutions: []Resolution{{
			ToolCallID: "tc-1",
			Outcome:    OutcomeCompleted,
			Result:     &verified,
		}},
	}, nil)
	if err != nil || act.Recovery == nil {
		t.Fatalf("Resume reconciled failed: %+v %v", act, err)
	}
	if res, ok := act.Recovery.Results["tc-1"]; !ok || res.PlainText() != verified || res.IsError {
		t.Fatalf("unexpected reconciled result: %+v %v", res, ok)
	}

	// Persistent Inbox idempotency deduplication & conflict check.
	turn := uint64(1)
	r1, err := j.Enqueue(InboxSteer, "change plan", "key-steer-1", &turn)
	if err != nil {
		t.Fatalf("Enqueue 1: %v", err)
	}
	r2, err := j.Enqueue(InboxSteer, "change plan", "key-steer-1", &turn)
	if err != nil || r1["id"] != r2["id"] {
		t.Fatalf("Idempotent Enqueue mismatch: r1=%+v r2=%+v err=%v", r1, r2, err)
	}
	if _, err := j.Enqueue(InboxSteer, "different text", "key-steer-1", &turn); err == nil {
		t.Fatal("expected 409 conflict on reused Idempotency-Key with different payload")
	}
}

func TestApprovalGateApproveRejectWithdraw(t *testing.T) {
	dir := t.TempDir()
	broker := NewEventBroker()
	ledger := NewAuditLedger(filepath.Join(dir, "audit.jsonl"))
	gate := NewApprovalGate(broker, ledger, nil)

	ch, unsub := broker.Subscribe()
	defer unsub()

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	done := make(chan struct{})
	var gotUpdated map[string]any
	var blocked bool
	go func() {
		res, _ := gate.Ask(ctx, "app-1", "s1", "tc-1", "bash", map[string]any{"cmd": "ls"}, nil, nil)
		blocked = res.Block
		gotUpdated = res.UpdatedArgs
		close(done)
	}()

	// Wait for approval_required event.
	select {
	case ev := <-ch:
		if ev.EventType != "approval_required" {
			t.Fatalf("expected approval_required, got %s", ev.EventType)
		}
	case <-ctx.Done():
		t.Fatal("timed out waiting for approval_required")
	}

	// Wrong approval_id fails cleanly without resolving.
	if gate.Resolve("tc-1", "wrong-id", ApprovalDecision{Approve: true}) {
		t.Fatal("expected stale approval_id to fail")
	}
	// Correct approval_id resolves with updatedArgs.
	if !gate.Resolve("tc-1", "app-1", ApprovalDecision{Approve: true, UpdatedArgs: map[string]any{"cmd": "pwd"}}) {
		t.Fatal("expected matching Resolve to succeed")
	}
	<-done
	if blocked || gotUpdated["cmd"] != "pwd" {
		t.Fatalf("unexpected approval result: blocked=%v updated=%+v", blocked, gotUpdated)
	}

	// Audit chain recorded request + approval cleanly.
	rep := ledger.VerifyChain()
	if !rep.Valid || rep.EntriesChecked != 2 {
		t.Fatalf("unexpected audit report: %+v", rep)
	}
}

func TestMidTurnSteerWrappedForModelNotUserTranscript(t *testing.T) {
	state, ts, f := newTestServer(t, nil)
	s, err := state.CreateSession(CreateSessionRequest{Name: "steer-wrap"})
	if err != nil {
		t.Fatal(err)
	}
	sid := s.Session.SessionID()
	step1Dispatched := make(chan struct{})
	releaseStep1 := make(chan struct{})
	f.QueueFunc(func(_ context.Context, _ ai.Model, _ ai.Context, _ *ai.StreamOptions) (ai.Message, error) {
		close(step1Dispatched)
		<-releaseStep1
		return ai.Message{
			Role:       "assistant",
			Content:    []ai.ContentBlock{ai.ToolCallBlock("c1", "current_time", map[string]any{})},
			StopReason: ai.StopReasonToolUse,
		}, nil
	}).QueueText("adjusted answer")

	done := make(chan struct{})
	go func() {
		defer close(done)
		resp, err := http.Post(ts.URL+"/sessions/"+sid+"/prompt", "application/json", strings.NewReader(`{"message":"initial request"}`))
		if err == nil {
			_, _ = io.Copy(io.Discard, resp.Body)
			resp.Body.Close()
		}
	}()
	<-step1Dispatched
	timelineAPI(t, "POST", ts.URL+"/sessions/"+sid+"/steer", map[string]any{"message": "顺便也核对一下税率", "turn": 1}, "steer-1", 200)
	close(releaseStep1)
	<-done

	if f.CallCount() != 2 {
		t.Fatalf("expected 2 model calls, got %d", f.CallCount())
	}
	// Model request on step 2 must wrap the mid-turn steer message in a system-reminder.
	step2Msgs := f.Requests()[1].Context.Messages
	foundWrapped := false
	for _, msg := range step2Msgs {
		if msg.Role == "user" && strings.Contains(msg.PlainText(), "The user sent a new message while you were working:") &&
			strings.Contains(msg.PlainText(), "顺便也核对一下税率") {
			foundWrapped = true
		}
	}
	if !foundWrapped {
		raw, _ := json.Marshal(step2Msgs)
		t.Fatalf("step 2 model input did not wrap mid-turn steer message: %s", raw)
	}
	// User-visible transcript must keep the clean original text without the wrapper!
	info := timelineAPI(t, "GET", ts.URL+"/sessions/"+sid, nil, "", 200)
	rawTranscript, _ := json.Marshal(info["messages"])
	if strings.Contains(string(rawTranscript), "The user sent a new message while you were working:") {
		t.Fatalf("mid-turn wrapper leaked into persisted user transcript: %s", rawTranscript)
	}
	if !strings.Contains(string(rawTranscript), "顺便也核对一下税率") {
		t.Fatalf("persisted user transcript missing steer message: %s", rawTranscript)
	}
}
