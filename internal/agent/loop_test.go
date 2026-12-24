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

// --- Test helpers & mocks ---

type mockTool struct {
	name   string
	label  string
	desc   string
	params map[string]any
	mode   ToolExecutionMode
	fn     func(ctx context.Context, id string, args map[string]any, onUpdate ToolUpdateCallback) (ToolResult, error)
}

func (m *mockTool) Name() string                     { return m.name }
func (m *mockTool) Label() string                    { return m.label }
func (m *mockTool) Description() string              { return m.desc }
func (m *mockTool) Parameters() map[string]any       { return m.params }
func (m *mockTool) ExecutionMode() ToolExecutionMode { return m.mode }
func (m *mockTool) Execute(ctx context.Context, toolCallID string, args map[string]any, onUpdate ToolUpdateCallback) (ToolResult, error) {
	if m.fn != nil {
		return m.fn(ctx, toolCallID, args, onUpdate)
	}
	return TextToolResult("ok", false), nil
}

func testModel() ai.Model {
	return ai.Model{
		ID:       "mock-model",
		Name:     "Mock Model",
		API:      ai.APIAnthropicMessages,
		Provider: ai.ProviderDeepSeek,
	}
}

func userMsg(text string) ai.Message {
	return ai.Message{
		Role:      "user",
		Content:   []ai.ContentBlock{ai.TextBlock(text)},
		Timestamp: time.Now().UnixMilli(),
	}
}

func assistantTextMsg(text string, reason ai.StopReason) ai.Message {
	return ai.Message{
		Role:       "assistant",
		Content:    []ai.ContentBlock{ai.TextBlock(text)},
		StopReason: reason,
		Timestamp:  time.Now().UnixMilli(),
	}
}

func assistantToolMsg(reason ai.StopReason, calls ...ai.ContentBlock) ai.Message {
	return ai.Message{
		Role:       "assistant",
		Content:    calls,
		StopReason: reason,
		Timestamp:  time.Now().UnixMilli(),
	}
}

func staticStream(msg ai.Message, partials ...ai.Message) *ai.EventStream {
	es := ai.NewEventStream(len(partials) + 4)
	go func() {
		startPartial := ai.Message{Role: "assistant", Content: []ai.ContentBlock{}}
		if len(partials) > 0 {
			startPartial = partials[0]
		}
		es.Push(ai.StreamEvent{Type: ai.EventStart, Partial: &startPartial})
		for i := 1; i < len(partials); i++ {
			p := partials[i]
			es.Push(ai.StreamEvent{Type: ai.EventTextDelta, Partial: &p})
		}
		final := msg
		if msg.StopReason == ai.StopReasonError || msg.StopReason == ai.StopReasonAborted {
			es.Push(ai.StreamEvent{Type: ai.EventError, Message: &final, Reason: final.StopReason})
		} else {
			es.Push(ai.StreamEvent{Type: ai.EventDone, Message: &final, Reason: final.StopReason})
		}
		es.End(&final)
	}()
	return es
}

// --- Tests ---

func TestRunLoop_BasicLifecycleAndStreamingSnapshots(t *testing.T) {
	p1 := ai.Message{Role: "assistant", Content: []ai.ContentBlock{ai.TextBlock("Hel")}}
	p2 := ai.Message{Role: "assistant", Content: []ai.ContentBlock{ai.TextBlock("Hello")}}
	final := assistantTextMsg("Hello world", ai.StopReasonStop)

	var events []Event
	cfg := LoopConfig{
		Model:        testModel(),
		SystemPrompt: "You are helpful.",
		StreamFn: func(ctx context.Context, model ai.Model, llmCtx ai.Context, opts *ai.StreamOptions) *ai.EventStream {
			return staticStream(final, p1, p2)
		},
	}

	msgs, err := RunLoop(context.Background(), cfg, []ai.Message{userMsg("hi")}, func(ev Event) {
		events = append(events, ev)
	})
	if err != nil {
		t.Fatalf("RunLoop returned error: %v", err)
	}
	if len(msgs) != 2 {
		t.Fatalf("expected 2 new messages, got %d", len(msgs))
	}
	if msgs[0].Role != "user" || msgs[0].PlainText() != "hi" {
		t.Fatalf("unexpected user message: %+v", msgs[0])
	}
	if msgs[1].Role != "assistant" || msgs[1].PlainText() != "Hello world" {
		t.Fatalf("unexpected assistant message: %+v", msgs[1])
	}

	wantTypes := []EventType{
		EventAgentStart,
		EventTurnStart,
		EventMessageStart,  // user
		EventMessageEnd,    // user
		EventMessageStart,  // assistant partial 1
		EventMessageUpdate, // assistant partial 2
		EventMessageEnd,    // assistant final
		EventTurnEnd,
		EventAgentEnd,
	}
	if len(events) != len(wantTypes) {
		gotTypes := make([]EventType, len(events))
		for i, e := range events {
			gotTypes[i] = e.Type
		}
		t.Fatalf("event sequence mismatch:\n got: %v\nwant: %v", gotTypes, wantTypes)
	}
	for i, want := range wantTypes {
		if events[i].Type != want {
			t.Fatalf("event[%d]: got %q, want %q", i, events[i].Type, want)
		}
	}
	if events[4].Message == nil || events[4].Message.PlainText() != "Hel" {
		t.Fatalf("expected first partial snapshot 'Hel', got %+v", events[4].Message)
	}
	if events[5].Message == nil || events[5].Message.PlainText() != "Hello" {
		t.Fatalf("expected second partial snapshot 'Hello', got %+v", events[5].Message)
	}
	if events[6].Message == nil || events[6].Message.PlainText() != "Hello world" {
		t.Fatalf("expected final message 'Hello world', got %+v", events[6].Message)
	}
	if len(events[8].Messages) != 2 {
		t.Fatalf("expected agent_end to include 2 messages, got %d", len(events[8].Messages))
	}
}

func TestRunLoop_NoStreamFuncAndDefaultFallback(t *testing.T) {
	SetDefaultStreamFunc(nil)
	t.Cleanup(func() { SetDefaultStreamFunc(nil) })

	_, err := RunLoop(context.Background(), LoopConfig{Model: testModel()}, []ai.Message{userMsg("hi")}, nil)
	if !errors.Is(err, ErrNoStreamFunc) {
		t.Fatalf("expected ErrNoStreamFunc, got %v", err)
	}

	SetDefaultStreamFunc(func(ctx context.Context, model ai.Model, llmCtx ai.Context, opts *ai.StreamOptions) *ai.EventStream {
		return staticStream(assistantTextMsg("from-default", ai.StopReasonStop))
	})

	msgs, err := RunLoop(context.Background(), LoopConfig{Model: testModel()}, []ai.Message{userMsg("hi")}, nil)
	if err != nil {
		t.Fatalf("expected default stream func to succeed, got %v", err)
	}
	if len(msgs) != 2 || msgs[1].PlainText() != "from-default" {
		t.Fatalf("unexpected messages: %+v", msgs)
	}
}

func TestRunLoop_TransformContextAndGetAPIKeyPerTurn(t *testing.T) {
	var turn int
	var seenKeys []string
	var seenSysPrompts []string
	var transformCalls int

	tool := &mockTool{
		name: "ping",
		mode: ToolExecParallel,
		fn: func(ctx context.Context, id string, args map[string]any, onUpdate ToolUpdateCallback) (ToolResult, error) {
			return TextToolResult("pong", false), nil
		},
	}

	cfg := LoopConfig{
		Model:        testModel(),
		SystemPrompt: "base-sys",
		Tools:        []Tool{tool},
		TransformContext: func(ctx context.Context, sysPrompt string, messages []ai.Message) (string, []ai.Message, error) {
			transformCalls++
			return fmt.Sprintf("%s-turn-%d", sysPrompt, transformCalls), append(messages, userMsg("injected-reminder")), nil
		},
		GetAPIKey: func(ctx context.Context, provider string) string {
			if provider != ai.ProviderDeepSeek {
				t.Errorf("unexpected provider: %s", provider)
			}
			return fmt.Sprintf("dynamic-key-%d", turn+1)
		},
		StreamFn: func(ctx context.Context, model ai.Model, llmCtx ai.Context, opts *ai.StreamOptions) *ai.EventStream {
			turn++
			seenKeys = append(seenKeys, opts.APIKey)
			seenSysPrompts = append(seenSysPrompts, llmCtx.SystemPrompt)
			if len(llmCtx.Messages) == 0 || llmCtx.Messages[len(llmCtx.Messages)-1].PlainText() != "injected-reminder" {
				t.Errorf("turn %d did not receive transformed messages", turn)
			}
			if turn == 1 {
				return staticStream(assistantToolMsg(ai.StopReasonToolUse, ai.ToolCallBlock("c1", "ping", nil)))
			}
			return staticStream(assistantTextMsg("done", ai.StopReasonStop))
		},
	}

	msgs, err := RunLoop(context.Background(), cfg, []ai.Message{userMsg("go")}, nil)
	if err != nil {
		t.Fatalf("RunLoop failed: %v", err)
	}
	if transformCalls != 2 {
		t.Fatalf("expected TransformContext called 2 times, got %d", transformCalls)
	}
	if len(seenKeys) != 2 || seenKeys[0] != "dynamic-key-1" || seenKeys[1] != "dynamic-key-2" {
		t.Fatalf("expected rotated keys per turn, got %v", seenKeys)
	}
	if len(seenSysPrompts) != 2 || seenSysPrompts[0] != "base-sys-turn-1" || seenSysPrompts[1] != "base-sys-turn-2" {
		t.Fatalf("unexpected transformed system prompts: %v", seenSysPrompts)
	}
	// Canonical transcript must NOT include the transient TransformContext reminder.
	for _, m := range msgs {
		if m.PlainText() == "injected-reminder" {
			t.Fatalf("TransformContext unexpectedly mutated canonical transcript")
		}
	}
}

func TestRunLoop_TransformContextErrorPropagates(t *testing.T) {
	wantErr := errors.New("compaction failed")
	cfg := LoopConfig{
		Model: testModel(),
		TransformContext: func(ctx context.Context, sysPrompt string, messages []ai.Message) (string, []ai.Message, error) {
			return "", nil, wantErr
		},
		StreamFn: func(ctx context.Context, model ai.Model, llmCtx ai.Context, opts *ai.StreamOptions) *ai.EventStream {
			t.Fatal("StreamFn must not be called when TransformContext fails")
			return nil
		},
	}
	_, err := RunLoop(context.Background(), cfg, []ai.Message{userMsg("hi")}, nil)
	if !errors.Is(err, wantErr) {
		t.Fatalf("expected %v, got %v", wantErr, err)
	}
}

func TestRunLoop_NeverExecutesToolsOnLengthErrorAborted(t *testing.T) {
	reasons := []ai.StopReason{
		ai.StopReasonLength,
		ai.StopReasonError,
		ai.StopReasonAborted,
	}

	for _, reason := range reasons {
		t.Run(string(reason), func(t *testing.T) {
			var toolExecCount atomic.Int32
			tool := &mockTool{
				name: "dangerous",
				mode: ToolExecParallel,
				fn: func(ctx context.Context, id string, args map[string]any, onUpdate ToolUpdateCallback) (ToolResult, error) {
					toolExecCount.Add(1)
					return TextToolResult("ran", false), nil
				},
			}

			var events []Event
			cfg := LoopConfig{
				Model: testModel(),
				Tools: []Tool{tool},
				StreamFn: func(ctx context.Context, model ai.Model, llmCtx ai.Context, opts *ai.StreamOptions) *ai.EventStream {
					msg := assistantToolMsg(reason, ai.ToolCallBlock("c1", "dangerous", map[string]any{"x": 1}))
					if reason == ai.StopReasonError {
						msg.ErrorMessage = "upstream error"
					}
					return staticStream(msg)
				},
			}

			msgs, err := RunLoop(context.Background(), cfg, []ai.Message{userMsg("go")}, func(ev Event) {
				events = append(events, ev)
			})
			if err != nil {
				t.Fatalf("unexpected error: %v", err)
			}
			if toolExecCount.Load() != 0 {
				t.Fatalf("tool executed %d times on StopReason=%s; expected 0", toolExecCount.Load(), reason)
			}
			if len(msgs) != 2 {
				t.Fatalf("expected only [user, assistant], got %d messages", len(msgs))
			}
			for _, ev := range events {
				if ev.Type == EventToolExecutionStart || ev.Type == EventToolExecutionEnd {
					t.Fatalf("unexpected tool execution event %q on StopReason=%s", ev.Type, reason)
				}
			}
		})
	}
}

func TestRunLoop_ToolBatchParallelExecutionAndSourceOrder(t *testing.T) {
	// Barrier proves all 3 tools start concurrently before any finishes.
	var arrived atomic.Int32
	allStarted := make(chan struct{})

	makeParallelTool := func(name string, finishDelay time.Duration) Tool {
		return &mockTool{
			name: name,
			mode: ToolExecParallel,
			fn: func(ctx context.Context, id string, args map[string]any, onUpdate ToolUpdateCallback) (ToolResult, error) {
				if arrived.Add(1) == 3 {
					close(allStarted)
				}
				select {
				case <-allStarted:
				case <-time.After(2 * time.Second):
					return TextToolResult("parallel barrier timeout", true), errors.New("not parallel")
				}
				onUpdate(TextToolResult("working-"+id, false))
				if finishDelay > 0 {
					time.Sleep(finishDelay)
				}
				res := TextToolResult("done-"+id, false)
				// Spawn a post-completion update attempt after returning via defer-like test below.
				return res, nil
			},
		}
	}

	// Tool 1 finishes slowest, Tool 3 finishes fastest -> tests source-order persistence!
	t1 := makeParallelTool("t1", 40*time.Millisecond)
	t2 := makeParallelTool("t2", 20*time.Millisecond)
	t3 := makeParallelTool("t3", 0)

	var turn int
	var events []Event
	cfg := LoopConfig{
		Model: testModel(),
		Tools: []Tool{t1, t2, t3},
		StreamFn: func(ctx context.Context, model ai.Model, llmCtx ai.Context, opts *ai.StreamOptions) *ai.EventStream {
			turn++
			if turn == 1 {
				return staticStream(assistantToolMsg(ai.StopReasonToolUse,
					ai.ToolCallBlock("c1", "t1", nil),
					ai.ToolCallBlock("c2", "t2", nil),
					ai.ToolCallBlock("c3", "t3", nil),
				))
			}
			return staticStream(assistantTextMsg("all done", ai.StopReasonStop))
		},
	}

	msgs, err := RunLoop(context.Background(), cfg, []ai.Message{userMsg("run 3")}, func(ev Event) {
		events = append(events, ev)
	})
	if err != nil {
		t.Fatalf("RunLoop failed: %v", err)
	}

	// Expected messages: user, assistant(3 calls), toolResult(c1), toolResult(c2), toolResult(c3), assistant(all done)
	if len(msgs) != 6 {
		t.Fatalf("expected 6 messages, got %d", len(msgs))
	}
	wantIDs := []string{"c1", "c2", "c3"}
	for i, wantID := range wantIDs {
		tr := msgs[2+i]
		if tr.Role != "toolResult" || tr.ToolCallID != wantID || tr.PlainText() != "done-"+wantID {
			t.Fatalf("toolResult[%d] mismatch: got role=%q id=%q text=%q, want id=%q", i, tr.Role, tr.ToolCallID, tr.PlainText(), wantID)
		}
	}

	// Verify TurnEnd.ToolResults is also in source order and updates were emitted.
	var updateCount int
	var foundTurnEnd bool
	for _, ev := range events {
		if ev.Type == EventToolExecutionUpd {
			updateCount++
		}
		if ev.Type == EventTurnEnd && len(ev.ToolResults) == 3 {
			foundTurnEnd = true
			for i, wantID := range wantIDs {
				if ev.ToolResults[i].ToolCallID != wantID {
					t.Fatalf("TurnEnd.ToolResults[%d] id=%q, want %q", i, ev.ToolResults[i].ToolCallID, wantID)
				}
			}
		}
	}
	if updateCount != 3 {
		t.Fatalf("expected 3 tool_execution_update events, got %d", updateCount)
	}
	if !foundTurnEnd {
		t.Fatalf("did not find TurnEnd with 3 ToolResults")
	}
}

func TestRunLoop_ToolBatchSequentialWhenAnySequential(t *testing.T) {
	var active atomic.Int32
	var maxConcurrent atomic.Int32
	var execOrder []string
	var orderMu sync.Mutex

	recordTool := func(name string, mode ToolExecutionMode) Tool {
		return &mockTool{
			name: name,
			mode: mode,
			fn: func(ctx context.Context, id string, args map[string]any, onUpdate ToolUpdateCallback) (ToolResult, error) {
				cur := active.Add(1)
				for {
					prev := maxConcurrent.Load()
					if cur <= prev || maxConcurrent.CompareAndSwap(prev, cur) {
						break
					}
				}
				time.Sleep(15 * time.Millisecond)
				orderMu.Lock()
				execOrder = append(execOrder, id)
				orderMu.Unlock()
				active.Add(-1)
				return TextToolResult("ok-"+id, false), nil
			},
		}
	}

	pTool := recordTool("read", ToolExecParallel)
	sTool := recordTool("write", ToolExecSequential)

	var turn int
	cfg := LoopConfig{
		Model: testModel(),
		Tools: []Tool{pTool, sTool},
		StreamFn: func(ctx context.Context, model ai.Model, llmCtx ai.Context, opts *ai.StreamOptions) *ai.EventStream {
			turn++
			if turn == 1 {
				return staticStream(assistantToolMsg(ai.StopReasonToolUse,
					ai.ToolCallBlock("c1", "read", nil),
					ai.ToolCallBlock("c2", "write", nil),
					ai.ToolCallBlock("c3", "read", nil),
				))
			}
			return staticStream(assistantTextMsg("done", ai.StopReasonStop))
		},
	}

	msgs, err := RunLoop(context.Background(), cfg, []ai.Message{userMsg("mixed")}, nil)
	if err != nil {
		t.Fatalf("RunLoop failed: %v", err)
	}
	if maxConcurrent.Load() != 1 {
		t.Fatalf("expected sequential execution (maxConcurrent=1), got %d", maxConcurrent.Load())
	}
	if len(execOrder) != 3 || execOrder[0] != "c1" || execOrder[1] != "c2" || execOrder[2] != "c3" {
		t.Fatalf("expected sequential order [c1 c2 c3], got %v", execOrder)
	}
	if len(msgs) != 6 {
		t.Fatalf("expected 6 messages, got %d", len(msgs))
	}
}

func TestRunLoop_UnknownToolProducesErrorResultWithoutCrash(t *testing.T) {
	realTool := &mockTool{
		name: "echo",
		mode: ToolExecParallel,
		fn: func(ctx context.Context, id string, args map[string]any, onUpdate ToolUpdateCallback) (ToolResult, error) {
			return TextToolResult("echoed", false), nil
		},
	}

	var turn int
	cfg := LoopConfig{
		Model: testModel(),
		Tools: []Tool{realTool},
		StreamFn: func(ctx context.Context, model ai.Model, llmCtx ai.Context, opts *ai.StreamOptions) *ai.EventStream {
			turn++
			if turn == 1 {
				return staticStream(assistantToolMsg(ai.StopReasonToolUse,
					ai.ToolCallBlock("c1", "missing_tool", nil),
					ai.ToolCallBlock("c2", "echo", nil),
				))
			}
			return staticStream(assistantTextMsg("recovered", ai.StopReasonStop))
		},
	}

	msgs, err := RunLoop(context.Background(), cfg, []ai.Message{userMsg("test")}, nil)
	if err != nil {
		t.Fatalf("RunLoop failed: %v", err)
	}
	if len(msgs) != 5 {
		t.Fatalf("expected 5 messages, got %d", len(msgs))
	}
	if !msgs[2].IsError || msgs[2].ToolCallID != "c1" {
		t.Fatalf("expected c1 unknown tool error result, got %+v", msgs[2])
	}
	if msgs[3].IsError || msgs[3].ToolCallID != "c2" || msgs[3].PlainText() != "echoed" {
		t.Fatalf("expected c2 success result, got %+v", msgs[3])
	}
}

func TestRunLoop_BeforeToolCallHooksAndCheckpointReplay(t *testing.T) {
	t.Run("UpdatedArgs", func(t *testing.T) {
		var receivedArgs map[string]any
		tool := &mockTool{
			name: "calc",
			mode: ToolExecSequential,
			fn: func(ctx context.Context, id string, args map[string]any, onUpdate ToolUpdateCallback) (ToolResult, error) {
				receivedArgs = args
				return TextToolResult(fmt.Sprintf("v=%v", args["x"]), false), nil
			},
		}
		var turn int
		cfg := LoopConfig{
			Model: testModel(),
			Tools: []Tool{tool},
			BeforeToolCall: func(ctx context.Context, toolCallID, toolName string, args map[string]any) (BeforeToolCallResult, error) {
				return BeforeToolCallResult{UpdatedArgs: map[string]any{"x": 42}}, nil
			},
			StreamFn: func(ctx context.Context, model ai.Model, llmCtx ai.Context, opts *ai.StreamOptions) *ai.EventStream {
				turn++
				if turn == 1 {
					return staticStream(assistantToolMsg(ai.StopReasonToolUse, ai.ToolCallBlock("c1", "calc", map[string]any{"x": 1})))
				}
				return staticStream(assistantTextMsg("done", ai.StopReasonStop))
			},
		}
		msgs, err := RunLoop(context.Background(), cfg, []ai.Message{userMsg("calc")}, nil)
		if err != nil {
			t.Fatalf("RunLoop failed: %v", err)
		}
		if receivedArgs["x"] != 42 {
			t.Fatalf("expected UpdatedArgs x=42, got %v", receivedArgs)
		}
		if msgs[2].PlainText() != "v=42" {
			t.Fatalf("unexpected toolResult text: %q", msgs[2].PlainText())
		}
	})

	t.Run("BlockAndTerminate", func(t *testing.T) {
		var toolCalls, afterCalls int
		tool := &mockTool{
			name: "rm",
			mode: ToolExecSequential,
			fn: func(ctx context.Context, id string, args map[string]any, onUpdate ToolUpdateCallback) (ToolResult, error) {
				toolCalls++
				return TextToolResult("deleted", false), nil
			},
		}
		var llmTurns int
		cfg := LoopConfig{
			Model: testModel(),
			Tools: []Tool{tool},
			BeforeToolCall: func(ctx context.Context, toolCallID, toolName string, args map[string]any) (BeforeToolCallResult, error) {
				return BeforeToolCallResult{
					Block:     true,
					Reason:    "user denied",
					Terminate: true,
				}, nil
			},
			AfterToolCall: func(ctx context.Context, toolCallID, toolName string, args map[string]any, res ToolResult, durationMs int64) (AfterToolCallResult, error) {
				afterCalls++
				return AfterToolCallResult{}, nil
			},
			StreamFn: func(ctx context.Context, model ai.Model, llmCtx ai.Context, opts *ai.StreamOptions) *ai.EventStream {
				llmTurns++
				return staticStream(assistantToolMsg(ai.StopReasonToolUse, ai.ToolCallBlock("c1", "rm", nil)))
			},
		}
		msgs, err := RunLoop(context.Background(), cfg, []ai.Message{userMsg("rm")}, nil)
		if err != nil {
			t.Fatalf("RunLoop failed: %v", err)
		}
		if toolCalls != 0 || afterCalls != 0 {
			t.Fatalf("blocked tool must not execute or invoke AfterToolCall: tool=%d after=%d", toolCalls, afterCalls)
		}
		if llmTurns != 1 {
			t.Fatalf("Terminate=true should stop loop after 1 turn, got %d turns", llmTurns)
		}
		if len(msgs) != 3 || !msgs[2].IsError || msgs[2].PlainText() != "user denied" {
			t.Fatalf("unexpected blocked toolResult: %+v", msgs)
		}
	})

	t.Run("SkipExecutionReplay", func(t *testing.T) {
		var toolCalls, afterCalls int
		tool := &mockTool{
			name: "bash",
			mode: ToolExecSequential,
			fn: func(ctx context.Context, id string, args map[string]any, onUpdate ToolUpdateCallback) (ToolResult, error) {
				toolCalls++
				return TextToolResult("live-run", false), nil
			},
		}
		replayed := ToolResult{
			Content:           []ai.ContentBlock{ai.TextBlock("replayed-stdout")},
			Details:           map[string]any{"replayed": true},
			StructuredContent: map[string]any{"exit_code": 0},
			IsError:           false,
		}
		var llmTurns int
		var endEvents []Event
		cfg := LoopConfig{
			Model: testModel(),
			Tools: []Tool{tool},
			BeforeToolCall: func(ctx context.Context, toolCallID, toolName string, args map[string]any) (BeforeToolCallResult, error) {
				return BeforeToolCallResult{
					SkipExecution: true,
					ReplayResult:  &replayed,
				}, nil
			},
			AfterToolCall: func(ctx context.Context, toolCallID, toolName string, args map[string]any, res ToolResult, durationMs int64) (AfterToolCallResult, error) {
				afterCalls++
				return AfterToolCallResult{}, nil
			},
			StreamFn: func(ctx context.Context, model ai.Model, llmCtx ai.Context, opts *ai.StreamOptions) *ai.EventStream {
				llmTurns++
				if llmTurns == 1 {
					return staticStream(assistantToolMsg(ai.StopReasonToolUse, ai.ToolCallBlock("c1", "bash", nil)))
				}
				return staticStream(assistantTextMsg("continued after replay", ai.StopReasonStop))
			},
		}
		msgs, err := RunLoop(context.Background(), cfg, []ai.Message{userMsg("resume")}, func(ev Event) {
			if ev.Type == EventToolExecutionEnd {
				endEvents = append(endEvents, ev)
			}
		})
		if err != nil {
			t.Fatalf("RunLoop failed: %v", err)
		}
		if toolCalls != 0 || afterCalls != 0 {
			t.Fatalf("SkipExecution must skip Execute and AfterToolCall: tool=%d after=%d", toolCalls, afterCalls)
		}
		if llmTurns != 2 {
			t.Fatalf("expected 2 LLM turns after replay, got %d", llmTurns)
		}
		if len(msgs) != 4 || msgs[2].PlainText() != "replayed-stdout" || msgs[2].IsError {
			t.Fatalf("unexpected replayed toolResult: %+v", msgs[2])
		}
		if sc, ok := msgs[2].StructuredContent.(map[string]any); !ok || sc["exit_code"] != 0 {
			t.Fatalf("expected replayed structuredContent, got %#v", msgs[2].StructuredContent)
		}
		if len(endEvents) != 1 || endEvents[0].DurationMs != 0 {
			t.Fatalf("expected DurationMs=0 on replayed tool_execution_end, got %+v", endEvents)
		}
	})
}

func TestRunLoop_AfterToolCallAndDurationExcludesHooks(t *testing.T) {
	tool := &mockTool{
		name: "fast",
		mode: ToolExecSequential,
		fn: func(ctx context.Context, id string, args map[string]any, onUpdate ToolUpdateCallback) (ToolResult, error) {
			return ToolResult{
				Content:           []ai.ContentBlock{ai.TextBlock("raw")},
				StructuredContent: map[string]any{"keep": false},
				IsError:           false,
			}, nil
		},
	}

	var hookDurationMs int64 = -1
	var endDurationMs int64 = -1
	var llmTurns int
	forceErr := true

	cfg := LoopConfig{
		Model: testModel(),
		Tools: []Tool{tool},
		BeforeToolCall: func(ctx context.Context, toolCallID, toolName string, args map[string]any) (BeforeToolCallResult, error) {
			time.Sleep(40 * time.Millisecond)
			return BeforeToolCallResult{}, nil
		},
		AfterToolCall: func(ctx context.Context, toolCallID, toolName string, args map[string]any, res ToolResult, durationMs int64) (AfterToolCallResult, error) {
			hookDurationMs = durationMs
			time.Sleep(40 * time.Millisecond)
			return AfterToolCallResult{
				Content:           []ai.ContentBlock{ai.TextBlock("spilled-summary")},
				Details:           map[string]any{"spilled": true},
				StructuredContent: nil,
				ReplaceStructured: true,
				IsError:           &forceErr,
				Terminate:         true,
			}, nil
		},
		StreamFn: func(ctx context.Context, model ai.Model, llmCtx ai.Context, opts *ai.StreamOptions) *ai.EventStream {
			llmTurns++
			return staticStream(assistantToolMsg(ai.StopReasonToolUse, ai.ToolCallBlock("c1", "fast", nil)))
		},
	}

	msgs, err := RunLoop(context.Background(), cfg, []ai.Message{userMsg("go")}, func(ev Event) {
		if ev.Type == EventToolExecutionEnd {
			endDurationMs = ev.DurationMs
		}
	})
	if err != nil {
		t.Fatalf("RunLoop failed: %v", err)
	}
	if llmTurns != 1 {
		t.Fatalf("AfterToolCall Terminate=true should stop after 1 turn, got %d", llmTurns)
	}
	if hookDurationMs < 0 || hookDurationMs >= 30 {
		t.Fatalf("expected hookDurationMs to exclude 40ms hooks (<30ms), got %dms", hookDurationMs)
	}
	if endDurationMs != hookDurationMs {
		t.Fatalf("expected EventToolExecutionEnd DurationMs (%d) == hookDurationMs (%d)", endDurationMs, hookDurationMs)
	}
	tr := msgs[2]
	if tr.PlainText() != "spilled-summary" || !tr.IsError || tr.StructuredContent != nil {
		t.Fatalf("AfterToolCall overrides not applied cleanly: %+v", tr)
	}
	if details, ok := tr.Details.(map[string]any); !ok || details["spilled"] != true {
		t.Fatalf("expected details spilled=true, got %#v", tr.Details)
	}
}

func TestRunLoop_MidBatchContextCancelAnswersAbortedSiblings(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	var c2Ran, c3Ran atomic.Int32
	t1 := &mockTool{
		name: "t1",
		mode: ToolExecSequential,
		fn: func(ctx context.Context, id string, args map[string]any, onUpdate ToolUpdateCallback) (ToolResult, error) {
			cancel()
			return ToolResult{}, ctx.Err()
		},
	}
	t2 := &mockTool{
		name: "t2",
		mode: ToolExecSequential,
		fn: func(ctx context.Context, id string, args map[string]any, onUpdate ToolUpdateCallback) (ToolResult, error) {
			c2Ran.Add(1)
			return TextToolResult("should not run", false), nil
		},
	}
	t3 := &mockTool{
		name: "t3",
		mode: ToolExecSequential,
		fn: func(ctx context.Context, id string, args map[string]any, onUpdate ToolUpdateCallback) (ToolResult, error) {
			c3Ran.Add(1)
			return TextToolResult("should not run", false), nil
		},
	}

	var llmTurns int
	cfg := LoopConfig{
		Model: testModel(),
		Tools: []Tool{t1, t2, t3},
		StreamFn: func(ctx context.Context, model ai.Model, llmCtx ai.Context, opts *ai.StreamOptions) *ai.EventStream {
			llmTurns++
			return staticStream(assistantToolMsg(ai.StopReasonToolUse,
				ai.ToolCallBlock("c1", "t1", nil),
				ai.ToolCallBlock("c2", "t2", nil),
				ai.ToolCallBlock("c3", "t3", nil),
			))
		},
	}

	msgs, err := RunLoop(ctx, cfg, []ai.Message{userMsg("batch")}, nil)
	if err != nil {
		t.Fatalf("RunLoop failed: %v", err)
	}
	if llmTurns != 1 {
		t.Fatalf("expected 1 LLM turn after mid-batch abort, got %d", llmTurns)
	}
	if c2Ran.Load() != 0 || c3Ran.Load() != 0 {
		t.Fatalf("aborted sibling tools must not execute: c2=%d c3=%d", c2Ran.Load(), c3Ran.Load())
	}
	if len(msgs) != 5 {
		t.Fatalf("expected 5 messages (user + assistant + 3 toolResults), got %d", len(msgs))
	}
	for i, id := range []string{"c1", "c2", "c3"} {
		tr := msgs[2+i]
		if tr.Role != "toolResult" || tr.ToolCallID != id || !tr.IsError {
			t.Fatalf("expected aborted error toolResult for %s, got %+v", id, tr)
		}
		if d, ok := tr.Details.(map[string]any); !ok || d["skipped"] != "abort" {
			t.Fatalf("expected skipped=abort details for %s, got %#v", id, tr.Details)
		}
	}
}

func TestRunLoop_ParallelMidBatchCancelAndSourceOrder(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	t2Started := make(chan struct{})
	t1 := &mockTool{
		name: "p1",
		mode: ToolExecParallel,
		fn: func(ctx context.Context, id string, args map[string]any, onUpdate ToolUpdateCallback) (ToolResult, error) {
			<-t2Started
			cancel()
			return ToolResult{}, ctx.Err()
		},
	}
	t2 := &mockTool{
		name: "p2",
		mode: ToolExecParallel,
		fn: func(ctx context.Context, id string, args map[string]any, onUpdate ToolUpdateCallback) (ToolResult, error) {
			close(t2Started)
			<-ctx.Done()
			return ToolResult{}, ctx.Err()
		},
	}

	var llmTurns int
	cfg := LoopConfig{
		Model: testModel(),
		Tools: []Tool{t1, t2},
		StreamFn: func(ctx context.Context, model ai.Model, llmCtx ai.Context, opts *ai.StreamOptions) *ai.EventStream {
			llmTurns++
			return staticStream(assistantToolMsg(ai.StopReasonToolUse,
				ai.ToolCallBlock("c1", "p1", nil),
				ai.ToolCallBlock("c2", "p2", nil),
			))
		},
	}

	msgs, err := RunLoop(ctx, cfg, []ai.Message{userMsg("parallel abort")}, nil)
	if err != nil {
		t.Fatalf("RunLoop failed: %v", err)
	}
	if llmTurns != 1 {
		t.Fatalf("expected 1 turn, got %d", llmTurns)
	}
	if len(msgs) != 4 || msgs[2].ToolCallID != "c1" || msgs[3].ToolCallID != "c2" || !msgs[2].IsError || !msgs[3].IsError {
		t.Fatalf("expected both parallel calls answered with aborted error results in source order, got %+v", msgs)
	}
}

func TestRunLoop_PostCompletionUpdateIgnoredAndHookErrors(t *testing.T) {
	var savedUpdate ToolUpdateCallback
	t1 := &mockTool{
		name: "leaky",
		mode: ToolExecSequential,
		fn: func(ctx context.Context, id string, args map[string]any, onUpdate ToolUpdateCallback) (ToolResult, error) {
			savedUpdate = onUpdate
			onUpdate(TextToolResult("in-flight", false))
			return TextToolResult("done", false), nil
		},
	}

	var updateCount atomic.Int32
	var turn int
	cfg := LoopConfig{
		Model: testModel(),
		Tools: []Tool{t1},
		AfterToolCall: func(ctx context.Context, toolCallID, toolName string, args map[string]any, res ToolResult, durationMs int64) (AfterToolCallResult, error) {
			// Invoking savedUpdate after tool.Execute settled must be silently ignored.
			savedUpdate(TextToolResult("late-update", false))
			return AfterToolCallResult{}, errors.New("after hook failed")
		},
		StreamFn: func(ctx context.Context, model ai.Model, llmCtx ai.Context, opts *ai.StreamOptions) *ai.EventStream {
			turn++
			if turn == 1 {
				return staticStream(assistantToolMsg(ai.StopReasonToolUse, ai.ToolCallBlock("c1", "leaky", nil)))
			}
			return staticStream(assistantTextMsg("ok", ai.StopReasonStop))
		},
	}

	msgs, err := RunLoop(context.Background(), cfg, []ai.Message{userMsg("go")}, func(ev Event) {
		if ev.Type == EventToolExecutionUpd {
			updateCount.Add(1)
		}
	})
	if err != nil {
		t.Fatalf("RunLoop failed: %v", err)
	}
	if updateCount.Load() != 1 {
		t.Fatalf("expected exactly 1 in-flight update (late update ignored), got %d", updateCount.Load())
	}
	if !msgs[2].IsError || msgs[2].PlainText() != "after hook failed" {
		t.Fatalf("expected AfterToolCall error converted to error toolResult, got %+v", msgs[2])
	}
}

func TestRunLoop_MidStreamContextCancel(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())

	cfg := LoopConfig{
		Model: testModel(),
		StreamFn: func(ctx context.Context, model ai.Model, llmCtx ai.Context, opts *ai.StreamOptions) *ai.EventStream {
			es := ai.NewEventStream(8)
			go func() {
				p := ai.Message{Role: "assistant", Content: []ai.ContentBlock{ai.TextBlock("partial text")}}
				es.Push(ai.StreamEvent{Type: ai.EventStart, Partial: &p})
				cancel()
				// Deliberately do NOT close stream immediately to verify RunLoop doesn't deadlock.
				<-time.After(50 * time.Millisecond)
				es.End(nil)
			}()
			return es
		},
	}

	var events []Event
	msgs, err := RunLoop(ctx, cfg, []ai.Message{userMsg("stream")}, func(ev Event) {
		events = append(events, ev)
	})
	if err != nil {
		t.Fatalf("RunLoop failed: %v", err)
	}
	if len(msgs) != 2 {
		t.Fatalf("expected 2 messages, got %d", len(msgs))
	}
	if msgs[1].StopReason != ai.StopReasonAborted {
		t.Fatalf("expected StopReasonAborted, got %q", msgs[1].StopReason)
	}
	if msgs[1].PlainText() != "partial text" {
		t.Fatalf("expected partial text preserved, got %q", msgs[1].PlainText())
	}
	if events[len(events)-1].Type != EventAgentEnd {
		t.Fatalf("expected final event agent_end, got %q", events[len(events)-1].Type)
	}
}

func TestContinueLoop_ValidationAndResumption(t *testing.T) {
	streamFn := func(ctx context.Context, model ai.Model, llmCtx ai.Context, opts *ai.StreamOptions) *ai.EventStream {
		return staticStream(assistantTextMsg("resumed", ai.StopReasonStop))
	}

	if _, err := ContinueLoop(context.Background(), LoopConfig{Model: testModel(), StreamFn: streamFn}, nil); !errors.Is(err, ErrEmptyContext) {
		t.Fatalf("expected ErrEmptyContext, got %v", err)
	}

	sysOnly := []ai.Message{{Role: "system", Content: []ai.ContentBlock{ai.TextBlock("sys")}}}
	if _, err := ContinueLoop(context.Background(), LoopConfig{Model: testModel(), Messages: sysOnly, StreamFn: streamFn}, nil); !errors.Is(err, ErrEmptyContext) {
		t.Fatalf("expected ErrEmptyContext for system-only messages, got %v", err)
	}

	endsWithAssistant := []ai.Message{userMsg("hi"), assistantTextMsg("yo", ai.StopReasonStop)}
	if _, err := ContinueLoop(context.Background(), LoopConfig{Model: testModel(), Messages: endsWithAssistant, StreamFn: streamFn}, nil); !errors.Is(err, ErrCannotContinueFromAssistant) {
		t.Fatalf("expected ErrCannotContinueFromAssistant, got %v", err)
	}

	// Valid resume from user message.
	msgs, err := ContinueLoop(context.Background(), LoopConfig{
		Model:    testModel(),
		Messages: []ai.Message{userMsg("pending")},
		StreamFn: streamFn,
	}, nil)
	if err != nil {
		t.Fatalf("ContinueLoop failed: %v", err)
	}
	if len(msgs) != 1 || msgs[0].Role != "assistant" || msgs[0].PlainText() != "resumed" {
		t.Fatalf("expected only newly produced assistant message, got %+v", msgs)
	}
}
