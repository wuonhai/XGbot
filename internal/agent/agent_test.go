package agent

import (
	"context"
	"errors"
	"fmt"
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

	a.Steer(userMsg("s1"))
	a.FollowUp(userMsg("f1"))
	if !a.HasQueuedMessages() {
		t.Fatal("expected queued messages")
	}
	if err := a.Reset(); err != nil {
		t.Fatalf("Reset failed: %v", err)
	}
	if len(a.Messages()) != 0 || a.HasQueuedMessages() {
		t.Fatal("Reset did not clear messages and queues")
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

func TestAgent_QueuesPriorityAndModes(t *testing.T) {
	t.Run("OneAtATime_SteeringAheadOfFollowUp", func(t *testing.T) {
		var turn int
		var turnPrompts [][]string

		a := New(AgentConfig{
			Model:        testModel(),
			SteeringMode: QueueOneAtATime,
			FollowUpMode: QueueOneAtATime,
		})
		a.SetStreamFunc(func(ctx context.Context, model ai.Model, llmCtx ai.Context, opts *ai.StreamOptions) *ai.EventStream {
			turn++
			var texts []string
			for _, m := range llmCtx.Messages {
				texts = append(texts, m.Role+":"+m.PlainText())
			}
			turnPrompts = append(turnPrompts, texts)
			if turn == 1 {
				// Enqueue follow-up FIRST and steering SECOND during turn 1 to verify steering STILL wins!
				a.FollowUp(userMsg("follow-1"))
				a.FollowUp(userMsg("follow-2"))
				a.Steer(userMsg("steer-1"))
				a.Steer(userMsg("steer-2"))
			}
			return staticStream(assistantTextMsg(fmt.Sprintf("reply-%d", turn), ai.StopReasonStop))
		})

		if err := a.Prompt(context.Background(), userMsg("start")); err != nil {
			t.Fatalf("Prompt failed: %v", err)
		}
		// Expected 5 turns: start -> steer-1 -> steer-2 -> follow-1 -> follow-2
		if turn != 5 {
			t.Fatalf("expected 5 turns in QueueOneAtATime mode, got %d (prompts=%v)", turn, turnPrompts)
		}
		msgs := a.Messages()
		wantOrder := []string{
			"user:start",
			"assistant:reply-1",
			"user:steer-1",
			"assistant:reply-2",
			"user:steer-2",
			"assistant:reply-3",
			"user:follow-1",
			"assistant:reply-4",
			"user:follow-2",
			"assistant:reply-5",
		}
		if len(msgs) != len(wantOrder) {
			t.Fatalf("message count mismatch: got %d, want %d", len(msgs), len(wantOrder))
		}
		for i, want := range wantOrder {
			got := msgs[i].Role + ":" + msgs[i].PlainText()
			if got != want {
				t.Fatalf("msg[%d]: got %q, want %q", i, got, want)
			}
		}
	})

	t.Run("QueueAll_BatchesSteeringThenFollowUp", func(t *testing.T) {
		var turn int
		a := New(AgentConfig{
			Model:        testModel(),
			SteeringMode: QueueAll,
			FollowUpMode: QueueAll,
		})
		a.SetStreamFunc(func(ctx context.Context, model ai.Model, llmCtx ai.Context, opts *ai.StreamOptions) *ai.EventStream {
			turn++
			if turn == 1 {
				a.FollowUp(userMsg("follow-1"))
				a.FollowUp(userMsg("follow-2"))
				a.Steer(userMsg("steer-1"))
				a.Steer(userMsg("steer-2"))
			}
			return staticStream(assistantTextMsg(fmt.Sprintf("reply-%d", turn), ai.StopReasonStop))
		})

		if err := a.Prompt(context.Background(), userMsg("start")); err != nil {
			t.Fatalf("Prompt failed: %v", err)
		}
		// Expected 3 turns: start -> [steer-1, steer-2] -> [follow-1, follow-2]
		if turn != 3 {
			t.Fatalf("expected 3 turns in QueueAll mode, got %d", turn)
		}
		msgs := a.Messages()
		wantOrder := []string{
			"user:start",
			"assistant:reply-1",
			"user:steer-1",
			"user:steer-2",
			"assistant:reply-2",
			"user:follow-1",
			"user:follow-2",
			"assistant:reply-3",
		}
		if len(msgs) != len(wantOrder) {
			t.Fatalf("message count mismatch: got %d, want %d", len(msgs), len(wantOrder))
		}
		for i, want := range wantOrder {
			got := msgs[i].Role + ":" + msgs[i].PlainText()
			if got != want {
				t.Fatalf("msg[%d]: got %q, want %q", i, got, want)
			}
		}
	})

	t.Run("ClearQueues", func(t *testing.T) {
		var turn int
		a := New(AgentConfig{Model: testModel()})
		a.SetStreamFunc(func(ctx context.Context, model ai.Model, llmCtx ai.Context, opts *ai.StreamOptions) *ai.EventStream {
			turn++
			a.Steer(userMsg("s"))
			a.FollowUp(userMsg("f"))
			a.ClearQueues()
			return staticStream(assistantTextMsg("only-one", ai.StopReasonStop))
		})
		if err := a.Prompt(context.Background(), userMsg("start")); err != nil {
			t.Fatalf("Prompt failed: %v", err)
		}
		if turn != 1 {
			t.Fatalf("expected 1 turn after ClearQueues, got %d", turn)
		}
	})
}

func TestAgent_ContinueBehavior(t *testing.T) {
	var turns int
	a := New(AgentConfig{
		Model: testModel(),
		StreamFn: func(ctx context.Context, model ai.Model, llmCtx ai.Context, opts *ai.StreamOptions) *ai.EventStream {
			turns++
			return staticStream(assistantTextMsg(fmt.Sprintf("resp-%d", turns), ai.StopReasonStop))
		},
	})

	if err := a.Continue(context.Background()); !errors.Is(err, ErrEmptyContext) {
		t.Fatalf("expected ErrEmptyContext, got %v", err)
	}

	if err := a.Prompt(context.Background(), userMsg("hello")); err != nil {
		t.Fatalf("Prompt failed: %v", err)
	}

	// Last message is assistant and queues are empty -> ErrCannotContinueFromAssistant.
	if err := a.Continue(context.Background()); !errors.Is(err, ErrCannotContinueFromAssistant) {
		t.Fatalf("expected ErrCannotContinueFromAssistant, got %v", err)
	}

	// Queue 2 steering messages in QueueOneAtATime mode -> Continue drains 1 for first turn, then loop drains 2nd!
	a.Steer(userMsg("steer-a"))
	a.Steer(userMsg("steer-b"))
	if err := a.Continue(context.Background()); err != nil {
		t.Fatalf("Continue with queued steering failed: %v", err)
	}
	if turns != 3 {
		t.Fatalf("expected 3 total turns (1 prompt + 2 steering), got %d", turns)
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
