package agent

import (
	"context"
	"fmt"
	"sync"
	"sync/atomic"
	"time"

	"github.com/wuonhai/XGbot/internal/ai"
)

var (
	defaultStreamMu sync.RWMutex
	defaultStreamFn ai.StreamFunc
)

// SetDefaultStreamFunc configures the package-wide fallback StreamFunc used when
// LoopConfig.StreamFn or AgentConfig.StreamFn is nil.
func SetDefaultStreamFunc(fn ai.StreamFunc) {
	defaultStreamMu.Lock()
	defaultStreamFn = fn
	defaultStreamMu.Unlock()
}

// DefaultStreamFunc returns the currently configured package-wide fallback StreamFunc, or nil.
func DefaultStreamFunc() ai.StreamFunc {
	defaultStreamMu.RLock()
	fn := defaultStreamFn
	defaultStreamMu.RUnlock()
	return fn
}

// LoopConfig configures a single RunLoop or ContinueLoop execution.
type LoopConfig struct {
	Model          ai.Model
	SystemPrompt   string
	Messages       []ai.Message
	Tools          []Tool
	ThinkingLevel  ai.ThinkingLevel
	APIKey         string
	SessionID      string
	MaxTokens      *uint64
	Temperature    *float64
	CacheRetention ai.CacheRetention
	ToolChoice     ai.ToolChoice
	Headers        map[string]string
	SSEIdleTimeout int64
	MaxRetries     int
	OnRetryWait    func(attempt int, status int, delayMs int64, errMsg string)
	OnAttemptStart func(attempt int)
	OnPayload      func(payload any)

	StreamFn         ai.StreamFunc
	GetAPIKey        GetAPIKeyFunc
	TransformContext TransformContextHook
	BeforeToolCall   BeforeToolCallHook
	AfterToolCall    AfterToolCallHook

	// Optional queue polling hooks. Steering is polled ahead of follow-up.
	GetSteeringMessages func() []ai.Message
	GetFollowUpMessages func() []ai.Message

	// Optional execution mode override (e.g., ToolExecSequential forces sequential tool batches).
	ToolExecutionOverride ToolExecutionMode

	// Optional safety cap on LLM turns (<= 0 means unlimited).
	MaxTurns int
}

// RunLoop runs the core agent turn loop starting with the provided prompt messages.
// It returns all messages newly produced during this run (including prompts, assistant
// messages, toolResult messages, and injected steering/follow-up messages).
func RunLoop(ctx context.Context, cfg LoopConfig, prompts []ai.Message, emit func(Event)) ([]ai.Message, error) {
	streamFn, err := resolveStreamFunc(cfg.StreamFn)
	if err != nil {
		return nil, err
	}
	safeEmit := makeSafeEmit(emit)

	history := cloneMessages(cfg.Messages)
	newMessages := make([]ai.Message, 0, len(prompts)+4)

	safeEmit(Event{Type: EventAgentStart})
	safeEmit(Event{Type: EventTurnStart})

	for _, prompt := range prompts {
		cp := cloneMessage(prompt)
		history = append(history, cp)
		newMessages = append(newMessages, cp)
		startCopy := cloneMessage(cp)
		endCopy := cloneMessage(cp)
		safeEmit(Event{Type: EventMessageStart, Message: &startCopy})
		safeEmit(Event{Type: EventMessageEnd, Message: &endCopy})
	}

	if err := runLoop(ctx, &history, &newMessages, cfg, streamFn, safeEmit); err != nil {
		return newMessages, err
	}
	return newMessages, nil
}

// ContinueLoop resumes the agent turn loop from existing messages in cfg.Messages
// without injecting new prompt messages.
func ContinueLoop(ctx context.Context, cfg LoopConfig, emit func(Event)) ([]ai.Message, error) {
	if len(cfg.Messages) == 0 || allSystemMessages(cfg.Messages) {
		return nil, ErrEmptyContext
	}
	if cfg.Messages[len(cfg.Messages)-1].Role == "assistant" {
		return nil, ErrCannotContinueFromAssistant
	}

	streamFn, err := resolveStreamFunc(cfg.StreamFn)
	if err != nil {
		return nil, err
	}
	safeEmit := makeSafeEmit(emit)

	history := cloneMessages(cfg.Messages)
	newMessages := make([]ai.Message, 0, 4)

	safeEmit(Event{Type: EventAgentStart})
	safeEmit(Event{Type: EventTurnStart})

	if err := runLoop(ctx, &history, &newMessages, cfg, streamFn, safeEmit); err != nil {
		return newMessages, err
	}
	return newMessages, nil
}

func resolveStreamFunc(fn ai.StreamFunc) (ai.StreamFunc, error) {
	if fn != nil {
		return fn, nil
	}
	if def := DefaultStreamFunc(); def != nil {
		return def, nil
	}
	return nil, ErrNoStreamFunc
}

func makeSafeEmit(emit func(Event)) func(Event) {
	if emit == nil {
		return func(Event) {}
	}
	var mu sync.Mutex
	return func(ev Event) {
		mu.Lock()
		defer mu.Unlock()
		emit(ev)
	}
}

func allSystemMessages(msgs []ai.Message) bool {
	for _, m := range msgs {
		if m.Role != "system" {
			return false
		}
	}
	return true
}

func runLoop(
	ctx context.Context,
	history *[]ai.Message,
	newMessages *[]ai.Message,
	cfg LoopConfig,
	streamFn ai.StreamFunc,
	emit func(Event),
) error {
	firstTurn := true
	turnsCompleted := 0

	var pendingMessages []ai.Message
	if cfg.GetSteeringMessages != nil {
		pendingMessages = cloneMessages(cfg.GetSteeringMessages())
	}

	for {
		hasMoreToolCalls := true

		for hasMoreToolCalls || len(pendingMessages) > 0 {
			if cfg.MaxTurns > 0 && turnsCompleted >= cfg.MaxTurns {
				emit(Event{Type: EventAgentEnd, Messages: cloneMessages(*newMessages)})
				return nil
			}

			if !firstTurn {
				emit(Event{Type: EventTurnStart})
			}
			firstTurn = false

			if len(pendingMessages) > 0 {
				for _, msg := range pendingMessages {
					cp := cloneMessage(msg)
					*history = append(*history, cp)
					*newMessages = append(*newMessages, cp)
					startCopy := cloneMessage(cp)
					endCopy := cloneMessage(cp)
					emit(Event{Type: EventMessageStart, Message: &startCopy})
					emit(Event{Type: EventMessageEnd, Message: &endCopy})
				}
				pendingMessages = nil
			}

			assistantMsg, err := streamAssistantResponse(ctx, *history, cfg, streamFn, emit)
			if err != nil {
				return err
			}
			turnsCompleted++

			*history = append(*history, cloneMessage(assistantMsg))
			*newMessages = append(*newMessages, cloneMessage(assistantMsg))

			// Never execute tool calls on StopReasonLength, StopReasonError, or StopReasonAborted.
			if assistantMsg.StopReason == ai.StopReasonError ||
				assistantMsg.StopReason == ai.StopReasonAborted ||
				assistantMsg.StopReason == ai.StopReasonLength {
				endMsg := cloneMessage(assistantMsg)
				emit(Event{
					Type:        EventTurnEnd,
					Message:     &endMsg,
					ToolResults: nil,
				})
				emit(Event{
					Type:     EventAgentEnd,
					Messages: cloneMessages(*newMessages),
				})
				return nil
			}

			toolCalls := assistantMsg.ToolCalls()
			var turnToolResults []ai.Message
			hasMoreToolCalls = false
			terminate := false

			if len(toolCalls) > 0 {
				var results []ai.Message
				results, terminate = executeToolBatch(ctx, toolCalls, cfg, emit)
				for _, tr := range results {
					cp := cloneMessage(tr)
					*history = append(*history, cp)
					*newMessages = append(*newMessages, cp)
					turnToolResults = append(turnToolResults, cp)
				}
				hasMoreToolCalls = !terminate && ctx.Err() == nil
			}

			endMsg := cloneMessage(assistantMsg)
			emit(Event{
				Type:        EventTurnEnd,
				Message:     &endMsg,
				ToolResults: cloneMessages(turnToolResults),
			})

			if terminate || ctx.Err() != nil {
				emit(Event{
					Type:     EventAgentEnd,
					Messages: cloneMessages(*newMessages),
				})
				return nil
			}

			// Poll steering queue ahead of follow-up.
			if cfg.GetSteeringMessages != nil {
				pendingMessages = cloneMessages(cfg.GetSteeringMessages())
			}
		}

		// No pending tool calls or steering messages: poll follow-up queue.
		if cfg.GetFollowUpMessages != nil {
			followUps := cloneMessages(cfg.GetFollowUpMessages())
			if len(followUps) > 0 {
				pendingMessages = followUps
				continue
			}
		}

		break
	}

	emit(Event{
		Type:     EventAgentEnd,
		Messages: cloneMessages(*newMessages),
	})
	return nil
}

func streamAssistantResponse(
	ctx context.Context,
	history []ai.Message,
	cfg LoopConfig,
	streamFn ai.StreamFunc,
	emit func(Event),
) (ai.Message, error) {
	if ctx.Err() != nil {
		msg := abortedAssistantMessage(cfg, nil, ctx.Err())
		startCopy := cloneMessage(msg)
		endCopy := cloneMessage(msg)
		emit(Event{Type: EventMessageStart, Message: &startCopy})
		emit(Event{Type: EventMessageEnd, Message: &endCopy})
		return msg, nil
	}

	sysPrompt := cfg.SystemPrompt
	reqMsgs := cloneMessages(history)
	if cfg.TransformContext != nil {
		txSys, txMsgs, err := cfg.TransformContext(ctx, sysPrompt, reqMsgs)
		if err != nil {
			return ai.Message{}, err
		}
		sysPrompt = txSys
		reqMsgs = txMsgs
	}

	toolDecls := make([]ai.Tool, len(cfg.Tools))
	for i, t := range cfg.Tools {
		toolDecls[i] = ai.Tool{
			Name:        t.Name(),
			Description: t.Description(),
			Parameters:  cloneMap(t.Parameters()),
		}
	}

	llmCtx := ai.Context{
		SystemPrompt: sysPrompt,
		Messages:     reqMsgs,
		Tools:        toolDecls,
	}

	apiKey := cfg.APIKey
	if cfg.GetAPIKey != nil {
		if resolved := cfg.GetAPIKey(ctx, cfg.Model.Provider); resolved != "" {
			apiKey = resolved
		}
	}

	opts := &ai.StreamOptions{
		APIKey:         apiKey,
		SessionID:      cfg.SessionID,
		MaxTokens:      cfg.MaxTokens,
		Temperature:    cfg.Temperature,
		Reasoning:      cfg.ThinkingLevel,
		CacheRetention: cfg.CacheRetention,
		ToolChoice:     cfg.ToolChoice,
		Headers:        cloneStringMap(cfg.Headers),
		SSEIdleTimeout: cfg.SSEIdleTimeout,
		MaxRetries:     cfg.MaxRetries,
		OnRetryWait:    cfg.OnRetryWait,
		OnAttemptStart: cfg.OnAttemptStart,
		OnPayload:      cfg.OnPayload,
	}

	if ctx.Err() != nil {
		msg := abortedAssistantMessage(cfg, nil, ctx.Err())
		startCopy := cloneMessage(msg)
		endCopy := cloneMessage(msg)
		emit(Event{Type: EventMessageStart, Message: &startCopy})
		emit(Event{Type: EventMessageEnd, Message: &endCopy})
		return msg, nil
	}

	streamCtx, streamCancel := context.WithCancel(ctx)
	defer streamCancel()

	es := streamFn(streamCtx, cfg.Model, llmCtx, opts)
	if es == nil {
		msg := errorAssistantMessage(cfg, "stream function returned nil event stream")
		startCopy := cloneMessage(msg)
		endCopy := cloneMessage(msg)
		emit(Event{Type: EventMessageStart, Message: &startCopy})
		emit(Event{Type: EventMessageEnd, Message: &endCopy})
		return msg, nil
	}

	var (
		started        bool
		aborted        bool
		lastPartial    *ai.Message
		finalMsg       *ai.Message
		reasonLoop     ReasoningLoopDetector
		runawayTool    RunawayToolInputDetector
		degeneracyStop string
	)

readLoop:
	for {
		select {
		case <-ctx.Done():
			aborted = true
			break readLoop
		case ev, ok := <-es.Events():
			if !ok {
				break readLoop
			}
			switch ev.Type {
			case ai.EventStart:
				started = true
				if ev.Partial != nil {
					cp := cloneMessage(*ev.Partial)
					normalizeAssistantDefaults(&cp, cfg)
					lastPartial = &cp
					emitCopy := cloneMessage(cp)
					emit(Event{Type: EventMessageStart, Message: &emitCopy})
				}
			case ai.EventTextStart, ai.EventTextDelta, ai.EventTextEnd,
				ai.EventThinkingStart, ai.EventThinkingDelta, ai.EventThinkingEnd,
				ai.EventToolCallStart, ai.EventToolCallDelta, ai.EventToolCallEnd:
				if ev.Type == ai.EventThinkingDelta && reasonLoop.Feed(ev.Delta) {
					degeneracyStop = ReasoningLoopAbortMessage
					streamCancel()
					break readLoop
				}
				if ev.Type == ai.EventToolCallStart {
					runawayTool.Reset()
				}
				if ev.Type == ai.EventToolCallDelta {
					if tripped, _ := runawayTool.Feed(ev.Delta); tripped {
						degeneracyStop = RunawayToolInputAbortMsg
						streamCancel()
						break readLoop
					}
				}
				if ev.Partial != nil {
					cp := cloneMessage(*ev.Partial)
					normalizeAssistantDefaults(&cp, cfg)
					lastPartial = &cp
					emitCopy := cloneMessage(cp)
					if !started {
						started = true
						emit(Event{Type: EventMessageStart, Message: &emitCopy})
					} else {
						emit(Event{Type: EventMessageUpdate, Message: &emitCopy})
					}
				}
			case ai.EventDone:
				if ev.Message != nil {
					cp := cloneMessage(*ev.Message)
					finalMsg = &cp
				}
				break readLoop
			case ai.EventError:
				if ev.Message != nil {
					cp := cloneMessage(*ev.Message)
					finalMsg = &cp
				}
				break readLoop
			}
		}
	}

	var result ai.Message
	if degeneracyStop != "" {
		result = errorAssistantMessage(cfg, degeneracyStop)
	} else if aborted {
		// Check non-blockingly if a terminal event was already queued before abort broke out.
		select {
		case ev, ok := <-es.Events():
			if ok && (ev.Type == ai.EventError || ev.Type == ai.EventDone) && ev.Message != nil {
				cp := cloneMessage(*ev.Message)
				finalMsg = &cp
			}
		default:
		}
		if finalMsg != nil && finalMsg.StopReason == ai.StopReasonAborted {
			result = *finalMsg
		} else {
			result = abortedAssistantMessage(cfg, lastPartial, ctx.Err())
		}
	} else if finalMsg != nil {
		result = *finalMsg
	} else {
		result = es.Result()
	}

	normalizeAssistantDefaults(&result, cfg)

	if !started {
		startCopy := cloneMessage(result)
		emit(Event{Type: EventMessageStart, Message: &startCopy})
	}
	endCopy := cloneMessage(result)
	emit(Event{Type: EventMessageEnd, Message: &endCopy})
	return result, nil
}

type toolBatchOutcome struct {
	message   ai.Message
	terminate bool
}

func executeToolBatch(
	ctx context.Context,
	calls []ai.ContentBlock,
	cfg LoopConfig,
	emit func(Event),
) ([]ai.Message, bool) {
	toolMap := make(map[string]Tool, len(cfg.Tools))
	for _, t := range cfg.Tools {
		toolMap[t.Name()] = t
	}

	runParallel := len(calls) > 1 && cfg.ToolExecutionOverride != ToolExecSequential
	if runParallel {
		for _, tc := range calls {
			t, ok := toolMap[tc.Name]
			if !ok || t.ExecutionMode() != ToolExecParallel {
				runParallel = false
				break
			}
		}
	}

	outcomes := make([]toolBatchOutcome, len(calls))

	if runParallel {
		var wg sync.WaitGroup
		wg.Add(len(calls))
		for i, tc := range calls {
			go func(idx int, call ai.ContentBlock) {
				defer wg.Done()
				outcomes[idx] = executeSingleToolCall(ctx, call, toolMap, cfg, emit)
			}(i, tc)
		}
		wg.Wait()
	} else {
		for i, tc := range calls {
			outcomes[i] = executeSingleToolCall(ctx, tc, toolMap, cfg, emit)
		}
	}

	// ALWAYS persist and emit toolResult messages in source call order.
	results := make([]ai.Message, len(outcomes))
	terminate := false
	for i, out := range outcomes {
		results[i] = out.message
		if out.terminate {
			terminate = true
		}
		startCopy := cloneMessage(out.message)
		endCopy := cloneMessage(out.message)
		emit(Event{Type: EventMessageStart, Message: &startCopy})
		emit(Event{Type: EventMessageEnd, Message: &endCopy})
	}
	return results, terminate
}

func executeSingleToolCall(
	ctx context.Context,
	tc ai.ContentBlock,
	toolMap map[string]Tool,
	cfg LoopConfig,
	emit func(Event),
) toolBatchOutcome {
	execArgs := cloneMap(tc.Arguments)
	if execArgs == nil {
		execArgs = map[string]any{}
	}

	emit(Event{
		Type:       EventToolExecutionStart,
		ToolCallID: tc.ID,
		ToolName:   tc.Name,
		Args:       cloneMap(execArgs),
	})

	finish := func(res ToolResult, durationMs int64, terminate bool) toolBatchOutcome {
		if res.Content == nil {
			res.Content = []ai.ContentBlock{}
		}
		resCopy := cloneToolResult(res)
		emit(Event{
			Type:       EventToolExecutionEnd,
			ToolCallID: tc.ID,
			ToolName:   tc.Name,
			Result:     &resCopy,
			IsError:    res.IsError,
			DurationMs: durationMs,
		})
		msg := ai.Message{
			Role:              "toolResult",
			Content:           cloneContentBlocks(res.Content),
			Timestamp:         nowMillis(),
			DurationMs:        durationMs,
			ToolCallID:        tc.ID,
			ToolName:          tc.Name,
			Details:           res.Details,
			StructuredContent: res.StructuredContent,
			IsError:           res.IsError,
		}
		return toolBatchOutcome{
			message:   msg,
			terminate: terminate,
		}
	}

	if ctx.Err() != nil {
		return finish(abortedToolResult(ctx.Err()), 0, false)
	}

	tool, exists := toolMap[tc.Name]
	if !exists {
		return finish(TextToolResult(fmt.Sprintf("Tool %q not found", tc.Name), true), 0, false)
	}

	terminate := false
	if cfg.BeforeToolCall != nil {
		beforeRes, beforeErr := cfg.BeforeToolCall(ctx, tc.ID, tc.Name, cloneMap(execArgs))
		if ctx.Err() != nil {
			return finish(abortedToolResult(ctx.Err()), 0, beforeRes.Terminate)
		}
		if beforeErr != nil {
			return finish(TextToolResult(beforeErr.Error(), true), 0, beforeRes.Terminate)
		}
		if beforeRes.Block {
			reason := beforeRes.Reason
			if reason == "" {
				reason = "Tool execution was blocked"
			}
			return finish(TextToolResult(reason, true), 0, beforeRes.Terminate)
		}
		if beforeRes.SkipExecution {
			var replay ToolResult
			if beforeRes.ReplayResult != nil {
				replay = cloneToolResult(*beforeRes.ReplayResult)
			} else {
				replay = ToolResult{Content: []ai.ContentBlock{}}
			}
			return finish(replay, 0, beforeRes.Terminate)
		}
		if beforeRes.UpdatedArgs != nil {
			execArgs = cloneMap(beforeRes.UpdatedArgs)
		}
		if beforeRes.Terminate {
			terminate = true
		}
	}

	if ctx.Err() != nil {
		return finish(abortedToolResult(ctx.Err()), 0, terminate)
	}

	var updateClosed atomic.Bool
	onUpdate := func(partial ToolResult) {
		if updateClosed.Load() {
			return
		}
		cp := cloneToolResult(partial)
		emit(Event{
			Type:          EventToolExecutionUpd,
			ToolCallID:    tc.ID,
			ToolName:      tc.Name,
			Args:          cloneMap(execArgs),
			PartialResult: &cp,
		})
	}

	// Measure strictly tool execution time (excluding BeforeToolCall and AfterToolCall hooks).
	start := time.Now()
	res, execErr := tool.Execute(ctx, tc.ID, cloneMap(execArgs), onUpdate)
	durationMs := time.Since(start).Milliseconds()
	updateClosed.Store(true)

	if execErr != nil {
		if ctx.Err() != nil {
			abortedRes := ToolResult{
				Content: []ai.ContentBlock{ai.TextBlock(execErr.Error())},
				Details: map[string]any{"skipped": "abort"},
				IsError: true,
			}
			return finish(abortedRes, durationMs, terminate)
		}
		res = TextToolResult(execErr.Error(), true)
	}
	if res.Content == nil {
		res.Content = []ai.ContentBlock{}
	}

	if cfg.AfterToolCall != nil {
		afterRes, afterErr := cfg.AfterToolCall(ctx, tc.ID, tc.Name, cloneMap(execArgs), cloneToolResult(res), durationMs)
		if afterErr != nil {
			res = TextToolResult(afterErr.Error(), true)
		} else {
			if afterRes.Content != nil {
				res.Content = cloneContentBlocks(afterRes.Content)
			}
			if afterRes.Details != nil {
				res.Details = afterRes.Details
			}
			if afterRes.ReplaceStructured || afterRes.StructuredContent != nil {
				res.StructuredContent = afterRes.StructuredContent
			}
			if afterRes.IsError != nil {
				res.IsError = *afterRes.IsError
			}
			if afterRes.Terminate {
				terminate = true
			}
		}
	}

	return finish(res, durationMs, terminate)
}

func abortedToolResult(err error) ToolResult {
	msg := "Operation aborted"
	if err != nil {
		msg = "Operation aborted: " + err.Error()
	}
	return ToolResult{
		Content: []ai.ContentBlock{ai.TextBlock(msg)},
		Details: map[string]any{"skipped": "abort"},
		IsError: true,
	}
}

func abortedAssistantMessage(cfg LoopConfig, partial *ai.Message, err error) ai.Message {
	var msg ai.Message
	if partial != nil {
		msg = cloneMessage(*partial)
	}
	normalizeAssistantDefaults(&msg, cfg)
	msg.StopReason = ai.StopReasonAborted
	if err != nil {
		msg.ErrorMessage = err.Error()
	} else if msg.ErrorMessage == "" {
		msg.ErrorMessage = "operation aborted"
	}
	return msg
}

func errorAssistantMessage(cfg LoopConfig, errMsg string) ai.Message {
	msg := ai.Message{
		Role:          "assistant",
		Content:       []ai.ContentBlock{},
		Timestamp:     nowMillis(),
		API:           cfg.Model.API,
		Provider:      cfg.Model.Provider,
		Model:         cfg.Model.ID,
		ThinkingLevel: cfg.ThinkingLevel,
		StopReason:    ai.StopReasonError,
		ErrorMessage:  errMsg,
	}
	return msg
}

func normalizeAssistantDefaults(msg *ai.Message, cfg LoopConfig) {
	if msg.Role == "" {
		msg.Role = "assistant"
	}
	if msg.Content == nil {
		msg.Content = []ai.ContentBlock{}
	}
	if msg.Timestamp == 0 {
		msg.Timestamp = nowMillis()
	}
	if msg.API == "" {
		msg.API = cfg.Model.API
	}
	if msg.Provider == "" {
		msg.Provider = cfg.Model.Provider
	}
	if msg.Model == "" {
		msg.Model = cfg.Model.ID
	}
	if msg.ThinkingLevel == "" {
		msg.ThinkingLevel = cfg.ThinkingLevel
	}
}

func nowMillis() int64 {
	return time.Now().UnixMilli()
}

// Deep-cloning helpers to guarantee race-free snapshots across goroutines and subscribers.

func cloneMap(m map[string]any) map[string]any {
	if m == nil {
		return nil
	}
	out := make(map[string]any, len(m))
	for k, v := range m {
		out[k] = cloneValue(v)
	}
	return out
}

func cloneSlice(s []any) []any {
	if s == nil {
		return nil
	}
	out := make([]any, len(s))
	for i, v := range s {
		out[i] = cloneValue(v)
	}
	return out
}

func cloneValue(v any) any {
	switch tv := v.(type) {
	case map[string]any:
		return cloneMap(tv)
	case []any:
		return cloneSlice(tv)
	default:
		return v
	}
}

func cloneStringMap(m map[string]string) map[string]string {
	if m == nil {
		return nil
	}
	out := make(map[string]string, len(m))
	for k, v := range m {
		out[k] = v
	}
	return out
}

func cloneContentBlocks(blocks []ai.ContentBlock) []ai.ContentBlock {
	if blocks == nil {
		return nil
	}
	out := make([]ai.ContentBlock, len(blocks))
	for i, b := range blocks {
		cp := b
		if b.Arguments != nil {
			cp.Arguments = cloneMap(b.Arguments)
		}
		out[i] = cp
	}
	return out
}

func cloneUsage(u *ai.Usage) *ai.Usage {
	if u == nil {
		return nil
	}
	cp := *u
	if u.Cost.TotalFromProvider != nil {
		b := *u.Cost.TotalFromProvider
		cp.Cost.TotalFromProvider = &b
	}
	return &cp
}

func cloneMessage(m ai.Message) ai.Message {
	cp := m
	cp.Content = cloneContentBlocks(m.Content)
	cp.Usage = cloneUsage(m.Usage)
	cp.Details = cloneValue(m.Details)
	cp.StructuredContent = cloneValue(m.StructuredContent)
	return cp
}

func cloneMessages(msgs []ai.Message) []ai.Message {
	if msgs == nil {
		return nil
	}
	out := make([]ai.Message, len(msgs))
	for i, m := range msgs {
		out[i] = cloneMessage(m)
	}
	return out
}

func cloneToolResult(r ToolResult) ToolResult {
	return ToolResult{
		Content:           cloneContentBlocks(r.Content),
		Details:           cloneValue(r.Details),
		StructuredContent: cloneValue(r.StructuredContent),
		IsError:           r.IsError,
	}
}

func cloneEvent(ev Event) Event {
	cp := ev
	if ev.Message != nil {
		m := cloneMessage(*ev.Message)
		cp.Message = &m
	}
	if ev.Messages != nil {
		cp.Messages = cloneMessages(ev.Messages)
	}
	if ev.Args != nil {
		cp.Args = cloneMap(ev.Args)
	}
	if ev.PartialResult != nil {
		pr := cloneToolResult(*ev.PartialResult)
		cp.PartialResult = &pr
	}
	if ev.Result != nil {
		r := cloneToolResult(*ev.Result)
		cp.Result = &r
	}
	if ev.ToolResults != nil {
		cp.ToolResults = cloneMessages(ev.ToolResults)
	}
	return cp
}
