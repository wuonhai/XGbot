package session

import (
	"context"
	"strings"
	"sync"
	"sync/atomic"
	"testing"

	"github.com/wuonhai/XGbot/internal/agent"
	"github.com/wuonhai/XGbot/internal/ai"
)

func makeTextStream(reply string, usage *ai.Usage) *ai.EventStream {
	es := ai.NewEventStream(4)
	msg := ai.Message{
		Role:       "assistant",
		Content:    []ai.ContentBlock{ai.TextBlock(reply)},
		StopReason: ai.StopReasonStop,
		Usage:      usage,
	}
	es.Push(ai.StreamEvent{Type: ai.EventDone, Message: &msg, Reason: ai.StopReasonStop})
	es.End(&msg)
	return es
}

func TestAgentSession_MultiTurnPersistenceReloadAndDiffGatedReminders(t *testing.T) {
	sessionsDir := t.TempDir()
	sm, err := Create("/workspace/alpha", sessionsDir, true)
	if err != nil {
		t.Fatalf("Create session: %v", err)
	}

	var mu sync.Mutex
	var seenContexts []ai.Context

	streamFn := func(_ context.Context, _ ai.Model, llmCtx ai.Context, _ *ai.StreamOptions) *ai.EventStream {
		mu.Lock()
		seenContexts = append(seenContexts, llmCtx)
		callNum := len(seenContexts)
		mu.Unlock()
		return makeTextStream("Reply #"+string(rune('0'+callNum)), &ai.Usage{Input: 100, Output: 20})
	}

	skills := []Skill{{
		Name:        "code-review",
		Description: "Reviews Go code",
		FilePath:    "/workspace/alpha/skills/code-review/SKILL.md",
	}}

	sess, err := NewAgentSession(AgentSessionConfig{
		Model:          ai.DefaultDeepSeekAnthropicModel(),
		SystemPrompt:   "BYTE_STATIC_SYSTEM_PROMPT",
		ThinkingLevel:  ai.ThinkingMedium,
		Tools:          []agent.Tool{&stubTool{name: "write"}, &stubTool{name: "bash"}},
		SessionManager: sm,
		Skills:         skills,
		StreamFn:       streamFn,
	})
	if err != nil {
		t.Fatalf("NewAgentSession: %v", err)
	}

	// Track events via Subscribe
	var eventCount atomic.Int32
	unsub := sess.Subscribe(func(_ agent.Event) {
		eventCount.Add(1)
	})
	defer unsub()

	// Turn 1: emits cwd + skills in tail <system-reminder>, static system prompt stays untouched!
	if err := sess.Prompt(context.Background(), "First question"); err != nil {
		t.Fatalf("Turn 1 Prompt: %v", err)
	}
	// Turn 2: unchanged cwd & skills -> NO duplicate <system-reminder> emitted!
	if err := sess.Prompt(context.Background(), "Second question"); err != nil {
		t.Fatalf("Turn 2 Prompt: %v", err)
	}

	mu.Lock()
	if len(seenContexts) != 2 {
		t.Fatalf("expected 2 LLM calls, got %d", len(seenContexts))
	}
	// Static system prompt MUST be byte-identical across turns and NEVER contain cwd or skills
	for i, c := range seenContexts {
		if c.SystemPrompt != "BYTE_STATIC_SYSTEM_PROMPT" {
			t.Fatalf("call %d mutated static system prompt: %q", i, c.SystemPrompt)
		}
		// Tools must be sorted lexicographically (bash before write)
		if len(c.Tools) != 2 || c.Tools[0].Name != "bash" || c.Tools[1].Name != "write" {
			t.Fatalf("call %d tools not sorted: %+v", i, c.Tools)
		}
	}
	turn1User := seenContexts[0].Messages[0].PlainText()
	turn2User := seenContexts[1].Messages[2].PlainText()
	mu.Unlock()

	if !strings.Contains(turn1User, `Current working directory: "/workspace/alpha".`) || !strings.Contains(turn1User, "<available_skills>") {
		t.Fatalf("expected turn 1 tail reminder with cwd+skills, got:\n%s", turn1User)
	}
	if strings.Contains(turn2User, "<system-reminder>") {
		t.Fatalf("turn 2 should NOT re-emit unchanged reminders, got:\n%s", turn2User)
	}
	if eventCount.Load() == 0 {
		t.Fatalf("expected subscriber to receive events")
	}

	// Reload from JSONL on disk into a brand-new AgentSession
	reopenedSM, err := Open(sm.SessionFile())
	if err != nil {
		t.Fatalf("Open reloaded session: %v", err)
	}
	sess2, err := NewAgentSession(AgentSessionConfig{
		Model:          ai.DefaultDeepSeekAnthropicModel(),
		SystemPrompt:   "BYTE_STATIC_SYSTEM_PROMPT",
		ThinkingLevel:  ai.ThinkingMedium,
		SessionManager: reopenedSM,
		Skills:         skills,
		StreamFn:       streamFn,
	})
	if err != nil {
		t.Fatalf("NewAgentSession reloaded: %v", err)
	}
	if len(sess2.Messages()) != 4 {
		t.Fatalf("expected 4 persisted messages after reload, got %d", len(sess2.Messages()))
	}

	// Turn 3 after reload with same cwd/skills -> STILL no duplicate reminder
	if err := sess2.Prompt(context.Background(), "Third question after reload"); err != nil {
		t.Fatalf("Turn 3 Prompt: %v", err)
	}
	// Turn 4 after SetCwd -> DOES emit updated cwd reminder!
	sess2.SetCwd("/workspace/beta")
	if err := sess2.Prompt(context.Background(), "Fourth question in new cwd"); err != nil {
		t.Fatalf("Turn 4 Prompt: %v", err)
	}

	mu.Lock()
	turn3User := seenContexts[2].Messages[4].PlainText()
	turn4User := seenContexts[3].Messages[6].PlainText()
	mu.Unlock()

	if strings.Contains(turn3User, "<system-reminder>") {
		t.Fatalf("reloaded turn 3 should NOT re-emit unchanged cwd/skills, got:\n%s", turn3User)
	}
	if !strings.Contains(turn4User, `Current working directory: "/workspace/beta".`) {
		t.Fatalf("turn 4 should emit updated cwd reminder, got:\n%s", turn4User)
	}
	if strings.Contains(turn4User, "<available_skills>") {
		t.Fatalf("turn 4 should NOT re-emit unchanged skills, got:\n%s", turn4User)
	}
}

func TestAgentSession_ReactiveOverflowRecoveryCompactsAndRetriesOnce(t *testing.T) {
	sm := InMemory("/proj")
	// Seed prior conversation large enough to shrink cleanly on compaction
	_, _ = sm.AppendMessage(userMsg(strings.Repeat("Prior context detail. ", 120)))
	_, _ = sm.AppendMessage(assistantMsg(strings.Repeat("Prior detailed analysis. ", 120)))

	var callCount atomic.Int32
	streamFn := func(_ context.Context, _ ai.Model, llmCtx ai.Context, _ *ai.StreamOptions) *ai.EventStream {
		n := callCount.Add(1)
		// Call 1: Main turn hits context overflow error!
		if n == 1 {
			es := ai.NewEventStream(4)
			errMsg := ai.Message{
				Role:         "assistant",
				Content:      []ai.ContentBlock{},
				StopReason:   ai.StopReasonError,
				ErrorMessage: "prompt is too long: 410000 tokens > 400000 maximum",
			}
			es.Push(ai.StreamEvent{Type: ai.EventError, Message: &errMsg, Reason: ai.StopReasonError})
			es.End(&errMsg)
			return es
		}
		// Call 2: L3 warm-prefix compaction summary call!
		if n == 2 {
			lastTxt := llmCtx.Messages[len(llmCtx.Messages)-1].PlainText()
			if !strings.Contains(lastTxt, "CONTEXT CHECKPOINT COMPACTION") {
				t.Errorf("expected call 2 to be warm-prefix compaction, got:\n%s", lastTxt)
			}
			return makeTextStream("## Goal\nCompacted prior turns.", &ai.Usage{Input: 300, Output: 15})
		}
		// Call 3: Retried main turn succeeds!
		return makeTextStream("Recovered successfully after compaction!", &ai.Usage{Input: 200, Output: 20})
	}

	compCfg := DefaultCompactionSettings()
	compCfg.Enabled = false // Disable proactive mid-loop compaction so we specifically exercise reactive overflow recovery

	sess, err := NewAgentSession(AgentSessionConfig{
		Model:          ai.DefaultDeepSeekAnthropicModel(),
		SystemPrompt:   "STATIC",
		SessionManager: sm,
		Compaction:     &compCfg,
		StreamFn:       streamFn,
	})
	if err != nil {
		t.Fatalf("NewAgentSession: %v", err)
	}

	if err := sess.Prompt(context.Background(), "Trigger overflow please"); err != nil {
		t.Fatalf("Prompt failed: %v", err)
	}
	if callCount.Load() != 3 {
		t.Fatalf("expected 3 LLM calls (overflow -> compact -> retry), got %d", callCount.Load())
	}
	stats := sess.CompactionStats()
	if stats.OverflowRecoveries != 1 || stats.L3Compactions != 1 {
		t.Fatalf("unexpected compaction stats: %+v", stats)
	}
	msgs := sess.Messages()
	if len(msgs) == 0 || msgs[len(msgs)-1].PlainText() != "Recovered successfully after compaction!" {
		t.Fatalf("expected recovered final assistant message, got %+v", msgs)
	}
}

func TestAgentSession_CompactNowBranchAndRepeatToolReminder(t *testing.T) {
	sm := InMemory("/proj")
	_, _ = sm.AppendMessage(userMsg(strings.Repeat("Large turn 1 context. ", 120)))
	_, _ = sm.AppendMessage(assistantMsg(strings.Repeat("Large turn 1 reply. ", 120)))
	t2User, _ := sm.AppendMessage(userMsg("Turn 2 concise"))
	_, _ = sm.AppendMessage(assistantMsg("Turn 2 reply"))

	var calls atomic.Int32
	streamFn := func(_ context.Context, _ ai.Model, _ ai.Context, _ *ai.StreamOptions) *ai.EventStream {
		calls.Add(1)
		return makeTextStream("## Goal\nShort summary.", &ai.Usage{Input: 100, Output: 10})
	}

	compCfg := DefaultCompactionSettings()
	compCfg.KeepRecentTokens = 20

	sess, err := NewAgentSession(AgentSessionConfig{
		Model:          ai.DefaultDeepSeekAnthropicModel(),
		SystemPrompt:   "STATIC",
		SessionManager: sm,
		Compaction:     &compCfg,
		StreamFn:       streamFn,
	})
	if err != nil {
		t.Fatalf("NewAgentSession: %v", err)
	}

	res, err := sess.CompactNow(context.Background(), "preserve metrics")
	if err != nil || res == nil {
		t.Fatalf("CompactNow failed: res=%+v err=%v", res, err)
	}
	if !strings.Contains(res.Summary, "Short summary.") {
		t.Fatalf("unexpected summary: %s", res.Summary)
	}
	if sess.CompactionStats().L3Compactions != 1 {
		t.Fatalf("expected L3Compactions=1, got %+v", sess.CompactionStats())
	}

	// Branch back to t2User
	if err := sess.Branch(t2User); err != nil {
		t.Fatalf("Branch failed: %v", err)
	}
	if sess.LeafID() != t2User || len(sess.Messages()) != 3 {
		t.Fatalf("expected leaf=%s and 3 messages, got leaf=%s len=%d", t2User, sess.LeafID(), len(sess.Messages()))
	}

	// RepeatToolReminder thresholds [3, 5, 8]
	r := NewRepeatToolReminder(nil)
	for i := 1; i <= 8; i++ {
		msg := r.Record("grep", map[string]any{"b": 2, "a": 1})
		switch i {
		case 3:
			if !strings.Contains(msg, "Notice:") {
				t.Fatalf("expected Notice at 3, got %q", msg)
			}
		case 5:
			if !strings.Contains(msg, "Warning:") {
				t.Fatalf("expected Warning at 5, got %q", msg)
			}
		case 8:
			if !strings.Contains(msg, "URGENT:") {
				t.Fatalf("expected URGENT at 8, got %q", msg)
			}
		default:
			if msg != "" {
				t.Fatalf("unexpected reminder at count %d: %q", i, msg)
			}
		}
	}
	// Reset tool clears counter
	if msg := r.Record("wait_agent", map[string]any{}); msg != "" || r.ConsecutiveCount() != 0 {
		t.Fatalf("expected reset tool to clear count")
	}
}

func TestAgentSession_L2PruneExcludesUncommittedInput(t *testing.T) {
	model := ai.DefaultDeepSeekAnthropicModel()
	model.ContextWindow, model.MaxTokens = 4000, 1000
	cfg := DefaultCompactionSettings()
	cfg.ReserveTokens = 1000
	input := &agent.StepInput{ID: 7, Message: userMsg("pending")}
	sess, err := NewAgentSession(AgentSessionConfig{
		Model:      model,
		Compaction: &cfg,
		PullInput:  func(bool) *agent.StepInput { return input },
		StreamFn: func(ctx context.Context, _ ai.Model, req ai.Context, _ *ai.StreamOptions) *ai.EventStream {
			if agent.InputFromContext(ctx) != input || len(req.Messages) != 4 || req.Messages[3].PlainText() != "pending" {
				t.Fatal("expected staged input at the end of the model request")
			}
			return nil // Preparation failed before input.Commit().
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	call := ai.Message{Role: "assistant", Content: []ai.ContentBlock{ai.ToolCallBlock("c1", "dump", nil)}}
	result := ai.Message{Role: "toolResult", ToolCallID: "c1", ToolName: "dump", Content: []ai.ContentBlock{ai.TextBlock(strings.Repeat("A", 14_000))}}
	if err := sess.PromptMessages(context.Background(), userMsg("dump"), call, result); err != nil {
		t.Fatal(err)
	}
	live := sess.Messages()
	if len(live) != 4 || !strings.Contains(live[2].PlainText(), ToolResultPruneMarker) {
		t.Fatalf("expected four live messages including the L2-pruned result, got %d messages, stats %+v", len(live), sess.CompactionStats())
	}
	if live[3].Role != "assistant" || live[3].StopReason != ai.StopReasonError {
		t.Fatalf("expected assistant error after the tool result, got %+v", live[3])
	}
}

func TestAgentSession_MidLoopL2PruneSkipsL3AndComposesSpillHook(t *testing.T) {
	// Small test window (4000 tokens, reserve 1000 -> threshold 3000) so a single 16K-char tool result
	// triggers mid-loop pressure, and L2 pruning (4096+1024 = ~1300 tokens) brings it back below 3000!
	smallModel := ai.Model{
		ID:            "test-small",
		API:           ai.APIAnthropicMessages,
		Provider:      ai.ProviderDeepSeek,
		ContextWindow: 4000,
		MaxTokens:     1000,
	}
	compCfg := DefaultCompactionSettings()
	compCfg.ReserveTokens = 1000
	compCfg.KeepRecentTokens = 500

	hugeOutput := strings.Repeat("A", 14_000) // ~3500 tokens -> exceeds 3000 threshold, prunes to ~1300 tokens
	bigTool := &stubTool{
		name: "dump",
		exec: func(_ context.Context, _ map[string]any) (agent.ToolResult, error) {
			return agent.TextToolResult(hugeOutput, false), nil
		},
	}

	var turn atomic.Int32
	var secondCallSawPruned atomic.Bool
	streamFn := func(_ context.Context, _ ai.Model, llmCtx ai.Context, _ *ai.StreamOptions) *ai.EventStream {
		n := turn.Add(1)
		if n == 1 {
			es := ai.NewEventStream(4)
			msg := ai.Message{
				Role:       "assistant",
				Content:    []ai.ContentBlock{ai.ToolCallBlock("c1", "dump", map[string]any{"k": "v"})},
				StopReason: ai.StopReasonToolUse,
				Usage:      &ai.Usage{Input: 100, Output: 20},
			}
			es.Push(ai.StreamEvent{Type: ai.EventDone, Message: &msg, Reason: ai.StopReasonToolUse})
			es.End(&msg)
			return es
		}
		for _, m := range llmCtx.Messages {
			if m.Role == "toolResult" && strings.Contains(m.PlainText(), ToolResultPruneMarker) {
				secondCallSawPruned.Store(true)
			}
		}
		return makeTextStream("Done after L2 prune", &ai.Usage{Input: 1400, Output: 20})
	}

	sess, err := NewAgentSession(AgentSessionConfig{
		Model:          smallModel,
		SystemPrompt:   "STATIC",
		Tools:          []agent.Tool{bigTool},
		SessionManager: InMemory("/proj"),
		Compaction:     &compCfg,
		StreamFn:       streamFn,
	})
	if err != nil {
		t.Fatalf("NewAgentSession: %v", err)
	}
	if err := sess.Prompt(context.Background(), "Run dump"); err != nil {
		t.Fatalf("Prompt: %v", err)
	}
	if !secondCallSawPruned.Load() {
		t.Fatalf("expected second LLM call to see L2-pruned toolResult")
	}
	stats := sess.CompactionStats()
	if stats.L2Prunes != 1 || stats.L3SkippedAfterL2 != 1 || stats.L3Compactions != 0 {
		t.Fatalf("expected L2Prunes=1 L3SkippedAfterL2=1 L3Compactions=0, got %+v", stats)
	}

	// Verify SpillPolicy composes BEFORE RepeatToolReminder (on 3rd identical call both spill & notice present)
	spillDir := t.TempDir()
	spillHook := NewSpillPolicy(spillDir).WithMaxInlineTokens(100).AfterToolCallHook()
	var callIdx atomic.Int32
	var thirdResultText string
	var mu sync.Mutex
	streamFn2 := func(_ context.Context, _ ai.Model, llmCtx ai.Context, _ *ai.StreamOptions) *ai.EventStream {
		n := callIdx.Add(1)
		if n <= 3 {
			es := ai.NewEventStream(4)
			msg := ai.Message{
				Role:       "assistant",
				Content:    []ai.ContentBlock{ai.ToolCallBlock("id-"+string(rune('0'+n)), "dump", map[string]any{"same": true})},
				StopReason: ai.StopReasonToolUse,
			}
			es.Push(ai.StreamEvent{Type: ai.EventDone, Message: &msg, Reason: ai.StopReasonToolUse})
			es.End(&msg)
			return es
		}
		mu.Lock()
		for i := len(llmCtx.Messages) - 1; i >= 0; i-- {
			if llmCtx.Messages[i].Role == "toolResult" {
				thirdResultText = llmCtx.Messages[i].PlainText()
				break
			}
		}
		mu.Unlock()
		return makeTextStream("Stopped repeating", nil)
	}

	sess2, err := NewAgentSession(AgentSessionConfig{
		Model:          ai.DefaultDeepSeekAnthropicModel(),
		SystemPrompt:   "STATIC",
		Tools:          []agent.Tool{bigTool},
		SessionManager: InMemory("/proj"),
		StreamFn:       streamFn2,
		AfterToolCall:  spillHook,
	})
	if err != nil {
		t.Fatalf("NewAgentSession 2: %v", err)
	}
	if err := sess2.Prompt(context.Background(), "Repeat dump 3 times"); err != nil {
		t.Fatalf("Prompt 2: %v", err)
	}
	mu.Lock()
	gotThird := thirdResultText
	mu.Unlock()
	if !strings.Contains(gotThird, SpillGap) || !strings.Contains(gotThird, "Notice: You have called `dump`") {
		t.Fatalf("expected both L1 spill preview and RepeatToolReminder Notice in 3rd toolResult, got:\n%s", gotThird)
	}
}
