package agent

import (
	"context"
	"errors"
	"fmt"
	"slices"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/wuonhai/XGbot/internal/ai"
)

func TestAgent_StateAccessorsAndMutators(t *testing.T) {
	m1 := testModel()
	m2 := ai.Model{ID: "deepseek-flash", Name: "DeepSeek Flash", API: ai.APIAnthropicMessages, Provider: ai.ProviderDeepSeek}

	a := New(AgentConfig{
		Model:         m1,
		SystemPrompt:  "sys-1",
		ThinkingLevel: ai.ThinkingLow,
		Messages:      []ai.Message{userMsg("initial")},
	})

	if a.Model().ID != "mock-model" {
		t.Fatalf("unexpected model: %+v", a.Model())
	}
	if a.IsStreaming() {
		t.Fatal("expected IsStreaming() == false initially")
	}
	if len(a.Messages()) != 1 {
		t.Fatalf("expected 1 initial message, got %d", len(a.Messages()))
	}

	// Verify defensive clone on Messages() and State().
	snap := a.Messages()
	snap[0].Content[0].Text = "mutated"
	if a.Messages()[0].PlainText() != "initial" {
		t.Fatal("Messages() did not return a defensive clone")
	}

	a.SetModel(m2)
	a.SetSystemPrompt("sys-2")
	a.SetThinkingLevel(ai.ThinkingHigh)
	a.SetTools([]Tool{&mockTool{name: "t1", mode: ToolExecParallel}})
	a.SetGetAPIKey(func(ctx context.Context, provider string) string { return "k" })
	a.SetBeforeToolCall(func(ctx context.Context, id, name string, args map[string]any) (BeforeToolCallResult, error) {
		return BeforeToolCallResult{}, nil
	})
	a.SetAfterToolCall(func(ctx context.Context, id, name string, args map[string]any, res ToolResult, durationMs int64) (AfterToolCallResult, error) {
		return AfterToolCallResult{}, nil
	})
	a.SetTransformContext(func(ctx context.Context, sys string, msgs []ai.Message) (string, []ai.Message, error) {
		return sys, msgs, nil
	})
	a.SetStreamFunc(func(ctx context.Context, model ai.Model, llmCtx ai.Context, opts *ai.StreamOptions) *ai.EventStream {
		return staticStream(assistantTextMsg("ok", ai.StopReasonStop))
	})
	a.ReplaceMessages([]ai.Message{userMsg("replaced")})

	st := a.State()
	if st.Model.ID != "deepseek-flash" || st.SystemPrompt != "sys-2" || st.ThinkingLevel != ai.ThinkingHigh || len(st.Tools) != 1 {
		t.Fatalf("state mutators not reflected: %+v", st)
	}
	if len(st.Messages) != 1 || st.Messages[0].PlainText() != "replaced" {
		t.Fatalf("ReplaceMessages not reflected: %+v", st.Messages)
	}

	if err := a.Reset(); err != nil {
		t.Fatalf("Reset failed: %v", err)
	}
	if len(a.Messages()) != 0 {
		t.Fatal("Reset did not clear messages")
	}
}

func TestAgent_RejectsPromptContinueResetWhileStreaming(t *testing.T) {
	started := make(chan struct{})
	release := make(chan struct{})

	a := New(AgentConfig{
		Model: testModel(),
		StreamFn: func(ctx context.Context, model ai.Model, llmCtx ai.Context, opts *ai.StreamOptions) *ai.EventStream {
			es := ai.NewEventStream(4)
			go func() {
				p := ai.Message{Role: "assistant", Content: []ai.ContentBlock{ai.TextBlock("thinking...")}}
				es.Push(ai.StreamEvent{Type: ai.EventStart, Partial: &p})
				close(started)
				<-release
				final := assistantTextMsg("done", ai.StopReasonStop)
				es.Push(ai.StreamEvent{Type: ai.EventDone, Message: &final, Reason: ai.StopReasonStop})
				es.End(&final)
			}()
			return es
		},
	})

	done := make(chan error, 1)
	go func() {
		done <- a.Prompt(context.Background(), userMsg("first"))
	}()

	<-started
	if !a.IsStreaming() {
		t.Fatal("expected IsStreaming() == true during active prompt")
	}
	if err := a.Prompt(context.Background(), userMsg("second")); !errors.Is(err, ErrAlreadyStreaming) {
		t.Fatalf("expected ErrAlreadyStreaming from Prompt, got %v", err)
	}
	if err := a.Continue(context.Background()); !errors.Is(err, ErrAlreadyStreaming) {
		t.Fatalf("expected ErrAlreadyStreaming from Continue, got %v", err)
	}
	if err := a.Reset(); !errors.Is(err, ErrAlreadyStreaming) {
		t.Fatalf("expected ErrAlreadyStreaming from Reset, got %v", err)
	}

	shortCtx, cancel := context.WithTimeout(context.Background(), 20*time.Millisecond)
	defer cancel()
	if err := a.WaitForIdle(shortCtx); !errors.Is(err, context.DeadlineExceeded) {
		t.Fatalf("expected WaitForIdle timeout, got %v", err)
	}

	close(release)
	if err := a.WaitForIdle(context.Background()); err != nil {
		t.Fatalf("WaitForIdle failed: %v", err)
	}
	if err := <-done; err != nil {
		t.Fatalf("Prompt failed: %v", err)
	}
	if a.IsStreaming() {
		t.Fatal("expected IsStreaming() == false after completion")
	}
}

func TestAgent_PullInputAtStepBoundaries(t *testing.T) {
	steer := &StepInput{ID: 7, Message: userMsg("steer")}
	follow := &StepInput{ID: 8, Message: userMsg("follow")}
	// One poll per step plus the final empty poll. No follow-up during a tool chain.
	inputs := []*StepInput{steer, nil, follow, nil}
	var a *Agent
	var polls []bool
	var events []string
	var result []ai.Message
	turn := 0
	a = New(AgentConfig{
		Model: testModel(),
		Tools: []Tool{&mockTool{name: "clock"}},
		PullInput: func(allow bool) *StepInput {
			if !a.IsStreaming() { // A host callback must be able to take the agent lock.
				t.Fatal("agent not reserved during input poll")
			}
			polls = append(polls, allow)
			if len(polls) > len(inputs) {
				t.Fatal("extra input poll")
			}
			return inputs[len(polls)-1]
		},
		TransformContext: func(ctx context.Context, sys string, msgs []ai.Message) (string, []ai.Message, error) {
			input := InputFromContext(ctx)
			if input != inputs[turn] {
				t.Fatalf("step %d: wrong transform input", turn+1)
			}
			if input != nil {
				last := msgs[len(msgs)-1]
				if last.PlainText() != input.Message.PlainText() {
					t.Fatalf("transform did not receive the new input last: %v", msgs)
				}
				last.Content[0].Text = "for model: " + last.PlainText()
			}
			return sys, msgs, nil
		},
		StreamFn: func(ctx context.Context, _ ai.Model, req ai.Context, _ *ai.StreamOptions) *ai.EventStream {
			input := InputFromContext(ctx)
			if input != inputs[turn] {
				t.Fatalf("step %d: wrong stream input", turn+1)
			}
			if input != nil {
				before := a.Messages()
				if len(before)+1 != len(req.Messages) || req.Messages[len(before)].PlainText() != "for model: "+input.Message.PlainText() {
					t.Fatalf("step %d: premature history update or missing transformed input", turn+1)
				}
				input.Commit()
				input.Commit()
				if got := a.Messages(); len(got) != len(req.Messages) || got[len(before)].PlainText() != input.Message.PlainText() {
					t.Fatalf("step %d: expected exactly one raw committed message, got %+v", turn+1, got)
				}
			}
			turn++
			if turn == 1 {
				return staticStream(assistantToolMsg(ai.StopReasonToolUse, ai.ToolCallBlock("c1", "clock", nil)))
			}
			return staticStream(assistantTextMsg("done", ai.StopReasonStop))
		},
	})
	a.Subscribe(func(ev Event) {
		if ev.InboxID != 0 {
			events = append(events, fmt.Sprintf("%s:%d:%s", ev.Type, ev.InboxID, ev.Message.PlainText()))
		}
		if ev.Type == EventAgentEnd {
			result = ev.Messages
		}
	})
	if err := a.Prompt(context.Background(), userMsg("start")); err != nil {
		t.Fatal(err)
	}
	if turn != 3 || !slices.Equal(polls, []bool{false, false, true, true}) {
		t.Fatalf("turns = %d, follow-up eligibility = %v", turn, polls)
	}
	wantEvents := []string{"message_start:7:steer", "message_end:7:steer", "message_start:8:follow", "message_end:8:follow"}
	if !slices.Equal(events, wantEvents) {
		t.Fatalf("inbox events = %v", events)
	}
	if len(result) != 7 || result[1].PlainText() != "steer" || result[5].PlainText() != "follow" {
		t.Fatalf("agent end lost committed inputs: %+v", result)
	}
}

func TestAgent_NoCommitNoInboxHistory(t *testing.T) {
	input := &StepInput{ID: 9, Message: userMsg("pending")}
	a := New(AgentConfig{
		Model:     testModel(),
		PullInput: func(bool) *StepInput { return input },
		StreamFn: func(ctx context.Context, _ ai.Model, _ ai.Context, _ *ai.StreamOptions) *ai.EventStream {
			if InputFromContext(ctx) != input {
				t.Fatal("missing input in stream")
			}
			return staticStream(assistantTextMsg("", ai.StopReasonAborted))
		},
	})
	a.Subscribe(func(ev Event) {
		if ev.InboxID != 0 {
			t.Errorf("uncommitted input emitted %s", ev.Type)
		}
	})
	if err := a.Prompt(context.Background(), userMsg("start")); err != nil {
		t.Fatal(err)
	}
	input.Commit() // The abandoned step can no longer publish this input.
	if got := a.Messages(); len(got) != 2 || got[0].PlainText() != "start" || got[1].Role != "assistant" {
		t.Fatalf("uncommitted input leaked into history: %+v", got)
	}
}

func TestAgent_InputScopedToSingleStep(t *testing.T) {
	polls := 0
	inner := New(AgentConfig{
		Model: testModel(),
		StreamFn: func(ctx context.Context, _ ai.Model, req ai.Context, _ *ai.StreamOptions) *ai.EventStream {
			if InputFromContext(ctx) != nil || len(req.Messages) != 1 || req.Messages[0].PlainText() != "inner" {
				t.Error("nested model call inherited the outer input")
			}
			return staticStream(assistantTextMsg("ok", ai.StopReasonStop))
		},
	})
	outer := New(AgentConfig{
		Model:    testModel(),
		MaxTurns: 1,
		PullInput: func(bool) *StepInput {
			polls++
			return &StepInput{ID: 10, Message: userMsg("outer input")}
		},
		StreamFn: func(ctx context.Context, _ ai.Model, _ ai.Context, _ *ai.StreamOptions) *ai.EventStream {
			if err := inner.Prompt(ctx, userMsg("inner")); err != nil {
				t.Fatal(err)
			}
			InputFromContext(ctx).Commit()
			return staticStream(assistantTextMsg("ok", ai.StopReasonStop))
		},
	})
	if err := outer.Prompt(context.Background(), userMsg("outer")); err != nil {
		t.Fatal(err)
	}
	if polls != 1 {
		t.Fatalf("polled %d times with MaxTurns=1", polls)
	}
}

func TestAgent_ContinueBehavior(t *testing.T) {
	var turns int
	var pulls []bool
	var pending []*StepInput
	a := New(AgentConfig{
		Model: testModel(),
		PullInput: func(allow bool) *StepInput {
			pulls = append(pulls, allow)
			if len(pending) == 0 {
				return nil
			}
			input := pending[0]
			pending = pending[1:]
			return input
		},
		StreamFn: func(ctx context.Context, _ ai.Model, _ ai.Context, _ *ai.StreamOptions) *ai.EventStream {
			if turns > 0 && len(pulls) != turns {
				t.Fatalf("more than one pull per continuation step: %v", pulls)
			}
			if input := InputFromContext(ctx); input != nil {
				input.Commit()
			}
			turns++
			return staticStream(assistantTextMsg("response", ai.StopReasonStop))
		},
	})
	if err := a.Continue(context.Background()); !errors.Is(err, ErrEmptyContext) {
		t.Fatalf("expected ErrEmptyContext, got %v", err)
	}
	if err := a.Prompt(context.Background(), userMsg("hello")); err != nil {
		t.Fatal(err)
	}
	pulls = nil
	if err := a.Continue(context.Background()); !errors.Is(err, ErrCannotContinueFromAssistant) {
		t.Fatalf("expected ErrCannotContinueFromAssistant, got %v", err)
	}
	if !slices.Equal(pulls, []bool{true}) {
		t.Fatalf("expected one poll when no input is available, got %v", pulls)
	}
	pulls = nil
	pending = []*StepInput{
		{ID: 3, Message: userMsg("steer")},
		{ID: 4, Message: userMsg("follow")},
	}
	if err := a.Continue(context.Background()); err != nil {
		t.Fatal(err)
	}
	// One pull per continuation step and one final empty poll.
	if turns != 3 || !slices.Equal(pulls, []bool{true, true, true}) {
		t.Fatalf("turns = %d, follow-up eligibility = %v", turns, pulls)
	}
	if got := a.Messages(); len(got) != 6 || got[2].PlainText() != "steer" || got[4].PlainText() != "follow" {
		t.Fatalf("unexpected messages after Continue: %+v", got)
	}
}

func TestAgent_AbortMidRun(t *testing.T) {
	started := make(chan struct{})
	a := New(AgentConfig{
		Model: testModel(),
		StreamFn: func(ctx context.Context, model ai.Model, llmCtx ai.Context, opts *ai.StreamOptions) *ai.EventStream {
			es := ai.NewEventStream(4)
			go func() {
				p := ai.Message{Role: "assistant", Content: []ai.ContentBlock{ai.TextBlock("halfway")}}
				es.Push(ai.StreamEvent{Type: ai.EventStart, Partial: &p})
				close(started)
				<-ctx.Done()
				aborted := assistantTextMsg("halfway", ai.StopReasonAborted)
				aborted.ErrorMessage = ctx.Err().Error()
				es.Push(ai.StreamEvent{Type: ai.EventError, Message: &aborted, Reason: ai.StopReasonAborted})
				es.End(&aborted)
			}()
			return es
		},
	})

	errCh := make(chan error, 1)
	go func() {
		errCh <- a.Prompt(context.Background(), userMsg("long"))
	}()

	<-started
	a.Abort()
	a.Abort() // idempotent

	if err := <-errCh; err != nil {
		t.Fatalf("Prompt returned unexpected error on abort: %v", err)
	}
	st := a.State()
	if st.IsStreaming {
		t.Fatal("agent still streaming after abort")
	}
	if len(st.Messages) != 2 || st.Messages[1].StopReason != ai.StopReasonAborted {
		t.Fatalf("expected aborted assistant message persisted, got %+v", st.Messages)
	}
	if st.ErrorMessage == "" {
		t.Fatal("expected ErrorMessage populated from aborted turn")
	}
}

func TestAgent_ConcurrentSubscribersAndRaceSafety(t *testing.T) {
	t1 := &mockTool{
		name: "p1",
		mode: ToolExecParallel,
		fn: func(ctx context.Context, id string, args map[string]any, onUpdate ToolUpdateCallback) (ToolResult, error) {
			for i := 0; i < 5; i++ {
				onUpdate(TextToolResult(fmt.Sprintf("step-%d", i), false))
				time.Sleep(time.Millisecond)
			}
			return TextToolResult("ok-1", false), nil
		},
	}
	t2 := &mockTool{
		name: "p2",
		mode: ToolExecParallel,
		fn: func(ctx context.Context, id string, args map[string]any, onUpdate ToolUpdateCallback) (ToolResult, error) {
			for i := 0; i < 5; i++ {
				onUpdate(TextToolResult(fmt.Sprintf("step-%d", i), false))
				time.Sleep(time.Millisecond)
			}
			return TextToolResult("ok-2", false), nil
		},
	}

	var turn atomic.Int32
	a := New(AgentConfig{
		Model: testModel(),
		Tools: []Tool{t1, t2},
		StreamFn: func(ctx context.Context, model ai.Model, llmCtx ai.Context, opts *ai.StreamOptions) *ai.EventStream {
			n := turn.Add(1)
			if n == 1 {
				return staticStream(assistantToolMsg(ai.StopReasonToolUse,
					ai.ToolCallBlock("c1", "p1", map[string]any{"k": "v1"}),
					ai.ToolCallBlock("c2", "p2", map[string]any{"k": "v2"}),
				))
			}
			return staticStream(assistantTextMsg("finished", ai.StopReasonStop))
		},
	})

	var totalEvents atomic.Int64
	// Subscriber that reads State() and unsubscribes itself mid-run (deadlock & race test).
	var selfUnsub func()
	var selfCount atomic.Int32
	selfUnsub = a.Subscribe(func(ev Event) {
		_ = a.State()
		if selfCount.Add(1) == 3 {
			selfUnsub()
			selfUnsub() // idempotent
		}
	})

	// Persistent subscriber counting events.
	unsubKeep := a.Subscribe(func(ev Event) {
		totalEvents.Add(1)
		// Mutate received event copy to ensure subscribers receive isolated clones.
		if ev.Message != nil && len(ev.Message.Content) > 0 {
			ev.Message.Content[0].Text = "corrupted-by-subscriber"
		}
	})
	defer unsubKeep()

	// Background goroutines dynamically subscribing/unsubscribing and polling State().
	stopCh := make(chan struct{})
	var wg sync.WaitGroup
	for g := 0; g < 6; g++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			for {
				select {
				case <-stopCh:
					return
				default:
					u := a.Subscribe(func(ev Event) {
						_ = a.IsStreaming()
					})
					_ = a.State()
					_ = a.Messages()
					u()
				}
			}
		}()
	}

	if err := a.Prompt(context.Background(), userMsg("concurrent")); err != nil {
		t.Fatalf("Prompt failed: %v", err)
	}
	close(stopCh)
	wg.Wait()

	if selfCount.Load() != 3 {
		t.Fatalf("expected self-unsubscribing listener to receive exactly 3 events, got %d", selfCount.Load())
	}
	if totalEvents.Load() == 0 {
		t.Fatal("expected persistent subscriber to receive events")
	}
	msgs := a.Messages()
	if len(msgs) != 5 || msgs[4].PlainText() != "finished" {
		t.Fatalf("subscriber mutation leaked or unexpected final messages: %+v", msgs)
	}
}

func TestAgent_TransformContextFailureEmitsFailureLifecycleAndRecovers(t *testing.T) {
	wantErr := errors.New("transform boom")
	a := New(AgentConfig{
		Model: testModel(),
		StreamFn: func(ctx context.Context, model ai.Model, llmCtx ai.Context, opts *ai.StreamOptions) *ai.EventStream {
			return staticStream(assistantTextMsg("ok", ai.StopReasonStop))
		},
		TransformContext: func(ctx context.Context, sys string, msgs []ai.Message) (string, []ai.Message, error) {
			return "", nil, wantErr
		},
	})

	var gotAgentEnd bool
	a.Subscribe(func(ev Event) {
		if ev.Type == EventAgentEnd {
			gotAgentEnd = true
		}
	})

	err := a.Prompt(context.Background(), userMsg("hi"))
	if !errors.Is(err, wantErr) {
		t.Fatalf("expected %v, got %v", wantErr, err)
	}
	if !gotAgentEnd {
		t.Fatal("expected synthetic EventAgentEnd after mid-run TransformContext failure")
	}
	st := a.State()
	if st.IsStreaming {
		t.Fatal("expected IsStreaming == false after error")
	}
	if st.ErrorMessage != wantErr.Error() {
		t.Fatalf("expected ErrorMessage=%q, got %q", wantErr.Error(), st.ErrorMessage)
	}
}

func TestAgentIsolatesToolOptions(t *testing.T) {
	args := map[string]any{"options": []string{"one", "two"}}
	msg := ai.Message{Role: "assistant", Content: []ai.ContentBlock{ai.ToolCallBlock("ask", "ask_user", args)}}
	a := New(AgentConfig{Messages: []ai.Message{msg}})
	args["options"].([]string)[0] = "outside"
	a.Messages()[0].Content[0].Arguments["options"].([]string)[1] = "inside"
	options := a.Messages()[0].Content[0].Arguments["options"].([]string)
	if options[0] != "one" || options[1] != "two" {
		t.Fatalf("agent shared mutable tool options: %v", options)
	}
}

func TestAgentHistoryCopiedAtRunBoundary(t *testing.T) {
	m := ai.Message{Role: "toolResult", Content: []ai.ContentBlock{ai.TextBlock("saved")}, Details: map[string]any{"path": "notes"}}
	a := New(AgentConfig{
		Model: testModel(), Messages: slices.Repeat([]ai.Message{m}, 64),
		TransformContext: func(_ context.Context, sys string, msgs []ai.Message) (string, []ai.Message, error) {
			msgs[0].Details.(map[string]any)["path"] = "temporary"
			return sys, msgs, nil
		},
		StreamFn: func(_ context.Context, _ ai.Model, in ai.Context, _ *ai.StreamOptions) *ai.EventStream {
			in.Messages[0].Content[0].Text = "provider"
			return staticStream(assistantTextMsg("done", ai.StopReasonStop))
		},
	})
	// Constructing internal loop options should cost the same for a large history.
	a.mu.Lock()
	got := testing.AllocsPerRun(10, func() { _ = a.buildLoopConfigLocked() })
	a.mu.Unlock()
	if got > 8 {
		t.Errorf("duplicated history while setting up the run: %.0f allocations", got)
	}
	if err := a.Prompt(t.Context(), userMsg("next")); err != nil {
		t.Fatal(err)
	}
	saved := a.Messages()[0]
	if saved.PlainText() != "saved" || saved.Details.(map[string]any)["path"] != "notes" {
		t.Fatal("an input transform or provider changed agent history")
	}
}

func BenchmarkAgentPrompt(b *testing.B) {
	m := ai.Message{Role: "user", Content: []ai.ContentBlock{ai.TextBlock("summary")}}
	a := New(AgentConfig{
		Model: testModel(), Messages: slices.Repeat([]ai.Message{m}, 256),
		StreamFn: func(context.Context, ai.Model, ai.Context, *ai.StreamOptions) *ai.EventStream {
			return staticStream(assistantTextMsg("done", ai.StopReasonStop))
		},
	})
	history := a.messages
	b.ReportAllocs()
	for b.Loop() {
		a.messages = history
		if err := a.Prompt(b.Context(), m); err != nil {
			b.Fatal(err)
		}
	}
}
