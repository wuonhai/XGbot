package server

import (
	"bytes"
	"context"
	"encoding/json"
	"net/http"
	"strings"
	"testing"

	"github.com/wuonhai/XGbot/internal/ai"
)

func checkInboxResume(t *testing.T, state *AppState, id string, calls []ai.FauxRequest, text string, step int) {
	t.Helper()
	s, err := state.GetOrOpenSession(id)
	if err != nil {
		t.Fatal(err)
	}
	cursor := s.Journal.Cursor()
	if cursor["status"] != StatusCompleted || cursor["step"] != step || len(s.Journal.PendingInbox()) != 0 {
		t.Fatalf("expected completed step %d with no pending messages, got %v inbox=%+v", step, cursor, s.Journal.Inbox())
	}
	raw, _ := json.Marshal(calls[len(calls)-1].Context.Messages)
	if bytes.Count(raw, []byte(text)) != 1 {
		t.Fatalf("expected one %q in final model input: %s", text, raw)
	}
	n := 0
	for _, m := range s.Session.Messages() {
		if m.Role == "user" && m.PlainText() == text {
			n++
		}
	}
	if n != 1 {
		t.Fatalf("expected one unwrapped transcript entry for %q, got %d", text, n)
	}
}

func TestInboxResumeAfterLastPoll(t *testing.T) {
	state, ts, f := newTestServer(t, nil)
	s, err := state.CreateSession(CreateSessionRequest{})
	if err != nil {
		t.Fatal(err)
	}
	id := s.Session.SessionID()
	f.QueueText("original answer")
	action, err := s.beginTurn("hello", RunBudget{}, "", "")
	if err != nil {
		t.Fatal(err)
	}
	if err = executeRun(context.Background(), s, action); err != nil {
		t.Fatal(err)
	}
	// The loop has polled for the last time, but Finish has not committed yet.
	turn := uint64(1)
	if _, err = s.Journal.Enqueue(InboxFollowUp, "late-message", "late", &turn); err != nil {
		t.Fatal(err)
	}
	if err = s.Journal.Finish(false, false); err != nil {
		t.Fatal(err)
	}
	if s.Journal.Cursor()["status"] != StatusInterrupted {
		t.Fatal("late input must keep the turn open")
	}
	reopened, next := reopenTestServer(t, state, ts, nil)
	f.QueueText("answer to late message")
	runTestStep(t, next.URL+"/sessions/"+id+"/resume", ResumeRequest{Turn: 1, Step: 1, Attempt: 1})
	if f.CallCount() != 2 {
		t.Fatalf("resume did not start exactly one new step, calls=%d", f.CallCount())
	}
	checkInboxResume(t, reopened, id, f.Requests(), "late-message", 2)
}

func TestInboxPauseBeforePrepared(t *testing.T) {
	state, ts, f := newTestServer(t, nil)
	s, err := state.CreateSession(CreateSessionRequest{})
	if err != nil {
		t.Fatal(err)
	}
	id := s.Session.SessionID()
	path := "/sessions/" + id
	f.QueueFunc(func(context.Context, ai.Model, ai.Context, *ai.StreamOptions) (ai.Message, error) {
		resp, err := http.Post(ts.URL+path+"/steer", "application/json", strings.NewReader(`{"turn":1,"message":"budget-message"}`))
		if err != nil {
			return ai.Message{}, err
		}
		resp.Body.Close()
		return ai.Message{Role: "assistant", Content: []ai.ContentBlock{ai.TextBlock("first")}, StopReason: ai.StopReasonStop}, nil
	})
	limit := uint64(1)
	runTestStep(t, ts.URL+path+"/prompt", PromptRequest{Message: "start", Budget: RunBudget{MaxSteps: &limit}})
	if s.Journal.Cursor()["status"] != StatusPaused || len(s.Journal.PendingInbox()) != 1 || f.CallCount() != 1 {
		t.Fatalf("expected pause with one queued item: %v", s.Journal.Cursor())
	}
	if msgs := s.Session.Messages(); len(msgs) != 2 || msgs[1].PlainText() != "first" {
		t.Errorf("a budget stop before Prepared must leave only the prompt and answer, got %+v", msgs)
	}
	reopened, next := reopenTestServer(t, state, ts, nil)
	f.QueueText("second")
	limit = 2
	runTestStep(t, next.URL+path+"/resume", ResumeRequest{Turn: 1, Step: 1, Attempt: 1, ExtendBudget: &RunBudget{MaxSteps: &limit}})
	checkInboxResume(t, reopened, id, f.Requests(), "budget-message", 2)
}

func TestInboxFrozenRetryThenPending(t *testing.T) {
	state, ts, f := newTestServer(t, nil)
	s, err := state.CreateSession(CreateSessionRequest{})
	if err != nil {
		t.Fatal(err)
	}
	id := s.Session.SessionID()
	path := "/sessions/" + id
	// First input is frozen. The second must wait even though it is pending at restart.
	if _, err = s.Journal.Enqueue(InboxSteer, "frozen-input", "first", nil); err != nil {
		t.Fatal(err)
	}
	f.QueueError("network lost")
	runTestStep(t, ts.URL+path+"/prompt", PromptRequest{Message: "original"})
	if _, err = s.Journal.Enqueue(InboxSteer, "new-input", "second", nil); err != nil {
		t.Fatal(err)
	}
	reopened, next := reopenTestServer(t, state, ts, nil)
	f.QueueText("retried").QueueText("incorporated")
	runTestStep(t, next.URL+path+"/resume", ResumeRequest{Turn: 1, Step: 1, Attempt: 1})
	calls := f.Requests()
	if len(calls) != 3 {
		t.Fatalf("expected original, retry and new step, got %d calls", len(calls))
	}
	before, _ := json.Marshal(calls[0].Context)
	after, _ := json.Marshal(calls[1].Context)
	if !bytes.Equal(before, after) || !bytes.Contains(before, []byte("frozen-input")) || bytes.Contains(before, []byte("new-input")) {
		t.Fatalf("bad retry: %s -> %s", before, after)
	}
	checkInboxResume(t, reopened, id, calls, "new-input", 2)
	checkInboxResume(t, reopened, id, calls, "frozen-input", 2)
}

func TestInboxRestartAtStepBoundary(t *testing.T) {
	for _, phase := range []string{"claimed", "prepared", "answered", "answered_with_followup"} {
		t.Run(phase, func(t *testing.T) {
			state, ts, f := newTestServer(t, nil)
			s, err := state.CreateSession(CreateSessionRequest{})
			if err != nil {
				t.Fatal(err)
			}
			sm := s.Session.SessionManager()
			if _, err := s.beginTurn("original", RunBudget{}, "", ""); err != nil {
				t.Fatal(err)
			}
			if _, err := s.Journal.Enqueue(InboxSteer, "first-update", "key", nil); err != nil {
				t.Fatal(err)
			}
			original := ai.Message{Role: "user", Content: []ai.ContentBlock{ai.TextBlock("original")}}
			if _, err := sm.AppendMessage(original); err != nil {
				t.Fatal(err)
			}
			in := s.Journal.ClaimInbox(false)
			if in == nil || s.Journal.ClaimInbox(true) != nil {
				t.Fatal("expected a single outstanding reservation")
			}
			cursor := ResumeRequest{Turn: 1, Attempt: 1}
			if phase != "claimed" {
				request := ai.Context{Messages: []ai.Message{original, in.Message}}
				if err := s.Journal.RecordPrepared(sm.LeafID(), request, ai.ThinkingOff, nil, &inboxPreparation{sm, in, 1}, nil); err != nil {
					t.Fatal(err)
				}
				cursor.Step = 1
			}
			answered := strings.HasPrefix(phase, "answered")
			if answered {
				if _, err := s.Journal.ChargeModelDispatch(); err != nil {
					t.Fatal(err)
				}
				// The provider answer is durable but EventMessageEnd hasn't appended it yet.
				if err := s.Journal.RecordAnswer(t.Context(), ai.Message{Role: "assistant", Content: []ai.ContentBlock{ai.TextBlock("saved-answer")}, StopReason: ai.StopReasonStop}); err != nil {
					t.Fatal(err)
				}
			}
			if phase == "answered_with_followup" {
				if _, err := s.Journal.Enqueue(InboxFollowUp, "follow-up-update", "next", nil); err != nil {
					t.Fatal(err)
				}
			}
			id := sm.SessionID()
			next, srv := reopenTestServer(t, state, ts, nil)
			f.QueueText("done")
			runTestStep(t, srv.URL+"/sessions/"+id+"/resume", cursor)
			calls := f.Requests()
			if phase == "answered" {
				recovered, err := next.GetOrOpenSession(id)
				if err != nil {
					t.Fatal(err)
				}
				if len(calls) != 0 || recovered.Journal.Cursor()["status"] != StatusCompleted || len(recovered.Session.Messages()) != 3 || recovered.Session.Messages()[2].PlainText() != "saved-answer" {
					t.Fatalf("expected the recorded answer without another dispatch, got calls=%d cursor=%v", len(calls), recovered.Journal.Cursor())
				}
				return
			}
			if len(calls) != 1 {
				t.Fatalf("expected one dispatch after recovery, got %d", len(calls))
			}
			step := 1
			if answered {
				step = 2
				checkInboxResume(t, next, id, calls, "follow-up-update", step)
				raw, _ := json.Marshal(calls[0].Context.Messages)
				if bytes.Count(raw, []byte("saved-answer")) != 1 {
					t.Fatal("follow-up lost the original answer")
				}
			}
			checkInboxResume(t, next, id, calls, "first-update", step)
		})
	}
}

func TestInboxAcrossCompaction(t *testing.T) {
	state, ts, f := newTestServer(t, func(cfg *ServerConfig) {
		cfg.Compaction.Enabled = true
		cfg.Compaction.ThresholdRatio = 0.0001
		cfg.Compaction.RetainRatio = 0
		cfg.WorkspaceNotes = "keep-notes"
	})
	s, err := state.CreateSession(CreateSessionRequest{})
	if err != nil {
		t.Fatal(err)
	}
	id := s.Session.SessionID()
	url := ts.URL + "/sessions/" + id + "/prompt"
	f.QueueText("first").QueueText("saved summary").QueueText("second")
	runTestStep(t, url, PromptRequest{Message: strings.Repeat("historical data ", 500)})
	if _, err := s.Journal.Enqueue(InboxSteer, "delta-marker", "key", nil); err != nil {
		t.Fatal(err)
	}
	runTestStep(t, url, PromptRequest{Message: "next question"})
	calls := f.Requests()
	if len(calls) != 3 || s.Session.CompactionStats().L3Compactions != 1 {
		t.Fatalf("expected one L3 summary, calls=%d stats=%+v", len(calls), s.Session.CompactionStats())
	}
	checkInboxResume(t, state, id, calls, "delta-marker", 1)
}

func TestInboxResumeAfterPauseWithFinalAnswer(t *testing.T) {
	state, ts, f := newTestServer(t, nil)
	s, err := state.CreateSession(CreateSessionRequest{})
	if err != nil {
		t.Fatal(err)
	}
	url := ts.URL + "/sessions/" + s.Session.SessionID()
	f.QueueFunc(func(context.Context, ai.Model, ai.Context, *ai.StreamOptions) (ai.Message, error) {
		_, _, err := s.Journal.Pause(1)
		return ai.Message{Role: "assistant", Content: []ai.ContentBlock{ai.TextBlock("final")}, StopReason: ai.StopReasonStop}, err
	})
	runTestStep(t, url+"/prompt", PromptRequest{Message: "start"})
	if s.Journal.Cursor()["status"] != StatusPaused {
		t.Fatal("expected pause at the end of the answer")
	}
	runTestStep(t, url+"/resume", ResumeRequest{Turn: 1, Step: 1, Attempt: 1})
	if f.CallCount() != 1 || s.Journal.Cursor()["status"] != StatusCompleted {
		t.Fatalf("expected completion without an extra model call: %v", s.Journal.Cursor())
	}
}

func TestInboxLateAnswerCannotSettleRetry(t *testing.T) {
	state, _, _ := newTestServer(t, nil)
	s, err := state.CreateSession(CreateSessionRequest{})
	if err != nil {
		t.Fatal(err)
	}
	if _, err := s.beginTurn("original", RunBudget{}, "", ""); err != nil {
		t.Fatal(err)
	}
	if err := s.Journal.RecordPrepared("", ai.Context{}, ai.ThinkingOff, nil, nil, nil); err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithCancel(t.Context())
	defer cancel()
	provider := ai.NewEventStream(1)
	outer := s.dispatch(ctx, ai.Model{}, ai.Context{}, nil, func(context.Context, ai.Model, ai.Context, *ai.StreamOptions) *ai.EventStream { return provider })
	if _, err := s.Journal.Enqueue(InboxSteer, "still pending", "late", nil); err != nil {
		t.Fatal(err)
	}
	if err := s.Journal.Abort(nil, cancel); err != nil {
		t.Fatal(err)
	}
	if err := s.Journal.Finish(false, true); err != nil {
		t.Fatal(err)
	}
	if _, err := s.Journal.Resume(ResumeRequest{Turn: 1, Step: 1, Attempt: 1}, nil); err != nil {
		t.Fatal(err)
	}
	late := ai.Message{Role: "assistant", Content: []ai.ContentBlock{ai.TextBlock("obsolete")}, StopReason: ai.StopReasonStop}
	provider.Push(ai.StreamEvent{Type: ai.EventDone, Message: &late})
	provider.End(&late)
	_ = outer.Result()
	if s.Journal.Cursor()["stepStatus"] != "requesting" || len(s.Journal.PendingInbox()) != 1 {
		t.Fatalf("late answer settled the retry: %v", s.Journal.Cursor())
	}
}
