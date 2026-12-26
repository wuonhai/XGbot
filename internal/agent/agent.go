package agent

import (
	"context"
	"maps"
	"sort"
	"sync"
	"sync/atomic"

	"github.com/wuonhai/XGbot/internal/ai"
)

// AgentConfig configures a stateful Agent instance.
type AgentConfig struct {
	Model                 ai.Model
	SystemPrompt          string
	ThinkingLevel         ai.ThinkingLevel
	Tools                 []Tool
	Messages              []ai.Message
	APIKey                string
	SessionID             string
	MaxTokens             *uint64
	Temperature           *float64
	CacheRetention        ai.CacheRetention
	ToolChoice            ai.ToolChoice
	Headers               map[string]string
	SSEIdleTimeout        int64
	MaxRetries            int
	OnRetryWait           func(attempt int, status int, delayMs int64, errMsg string)
	OnAttemptStart        func(attempt int)
	OnPayload             func(payload any)
	StreamFn              ai.StreamFunc
	GetAPIKey             GetAPIKeyFunc
	TransformContext      TransformContextHook
	BeforeToolCall        BeforeToolCallHook
	AfterToolCall         AfterToolCallHook
	PullInput             func(allowFollowUp bool) *StepInput
	ToolExecutionOverride ToolExecutionMode
	MaxTurns              int
}

// AgentState is a thread-safe snapshot of Agent's runtime state.
type AgentState struct {
	SystemPrompt     string
	Model            ai.Model
	ThinkingLevel    ai.ThinkingLevel
	Tools            []Tool
	Messages         []ai.Message
	IsStreaming      bool
	StreamingMessage *ai.Message
	PendingToolCalls []string
	ErrorMessage     string
}

type subscriberEntry struct {
	id uint64
	fn func(Event)
}

// Agent is a thread-safe stateful wrapper around RunLoop and ContinueLoop.
type Agent struct {
	mu sync.Mutex

	model                 ai.Model
	systemPrompt          string
	thinkingLevel         ai.ThinkingLevel
	tools                 []Tool
	messages              []ai.Message
	apiKey                string
	sessionID             string
	maxTokens             *uint64
	temperature           *float64
	cacheRetention        ai.CacheRetention
	toolChoice            ai.ToolChoice
	headers               map[string]string
	sseIdleTimeout        int64
	maxRetries            int
	onRetryWait           func(attempt int, status int, delayMs int64, errMsg string)
	onAttemptStart        func(attempt int)
	onPayload             func(payload any)
	streamFn              ai.StreamFunc
	getAPIKey             GetAPIKeyFunc
	transformContext      TransformContextHook
	beforeToolCall        BeforeToolCallHook
	afterToolCall         AfterToolCallHook
	pullInput             func(allowFollowUp bool) *StepInput
	toolExecutionOverride ToolExecutionMode
	maxTurns              int

	isStreaming      bool
	streamingMessage *ai.Message
	pendingToolCalls map[string]struct{}
	errorMessage     string

	cancel context.CancelFunc
	doneCh chan struct{}

	subscribers      []subscriberEntry
	nextSubscriberID uint64
}

// New constructs a new thread-safe Agent with the given configuration.
func New(cfg AgentConfig) *Agent {
	thinking := cfg.ThinkingLevel
	if thinking == "" {
		thinking = ai.ThinkingOff
	}

	msgs := ai.CloneMessages(cfg.Messages)
	if msgs == nil {
		msgs = []ai.Message{}
	}
	tools := make([]Tool, len(cfg.Tools))
	copy(tools, cfg.Tools)

	var maxTok *uint64
	if cfg.MaxTokens != nil {
		v := *cfg.MaxTokens
		maxTok = &v
	}
	var temp *float64
	if cfg.Temperature != nil {
		v := *cfg.Temperature
		temp = &v
	}

	return &Agent{
		model:                 cfg.Model,
		systemPrompt:          cfg.SystemPrompt,
		thinkingLevel:         thinking,
		tools:                 tools,
		messages:              msgs,
		apiKey:                cfg.APIKey,
		sessionID:             cfg.SessionID,
		maxTokens:             maxTok,
		temperature:           temp,
		cacheRetention:        cfg.CacheRetention,
		toolChoice:            cfg.ToolChoice,
		headers:               maps.Clone(cfg.Headers),
		sseIdleTimeout:        cfg.SSEIdleTimeout,
		maxRetries:            cfg.MaxRetries,
		onRetryWait:           cfg.OnRetryWait,
		onAttemptStart:        cfg.OnAttemptStart,
		onPayload:             cfg.OnPayload,
		streamFn:              cfg.StreamFn,
		getAPIKey:             cfg.GetAPIKey,
		transformContext:      cfg.TransformContext,
		beforeToolCall:        cfg.BeforeToolCall,
		afterToolCall:         cfg.AfterToolCall,
		pullInput:             cfg.PullInput,
		toolExecutionOverride: cfg.ToolExecutionOverride,
		maxTurns:              cfg.MaxTurns,
		pendingToolCalls:      make(map[string]struct{}),
	}
}

// State returns an immutable snapshot of the agent's current state.
func (a *Agent) State() AgentState {
	a.mu.Lock()
	defer a.mu.Unlock()

	tools := make([]Tool, len(a.tools))
	copy(tools, a.tools)

	var streamMsg *ai.Message
	if a.streamingMessage != nil {
		cp := a.streamingMessage.Clone()
		streamMsg = &cp
	}

	pending := make([]string, 0, len(a.pendingToolCalls))
	for id := range a.pendingToolCalls {
		pending = append(pending, id)
	}
	sort.Strings(pending)

	return AgentState{
		SystemPrompt:     a.systemPrompt,
		Model:            a.model,
		ThinkingLevel:    a.thinkingLevel,
		Tools:            tools,
		Messages:         ai.CloneMessages(a.messages),
		IsStreaming:      a.isStreaming,
		StreamingMessage: streamMsg,
		PendingToolCalls: pending,
		ErrorMessage:     a.errorMessage,
	}
}

// Messages returns a cloned snapshot of the conversation messages.
func (a *Agent) Messages() []ai.Message {
	a.mu.Lock()
	defer a.mu.Unlock()
	return ai.CloneMessages(a.messages)
}

// Model returns the currently configured model.
func (a *Agent) Model() ai.Model {
	a.mu.Lock()
	defer a.mu.Unlock()
	return a.model
}

// SystemPrompt returns the currently configured system prompt.
func (a *Agent) SystemPrompt() string {
	a.mu.Lock()
	defer a.mu.Unlock()
	return a.systemPrompt
}

// ThinkingLevel returns the currently configured thinking level.
func (a *Agent) ThinkingLevel() ai.ThinkingLevel {
	a.mu.Lock()
	defer a.mu.Unlock()
	return a.thinkingLevel
}

// Tools returns a copy of the currently configured tools slice.
func (a *Agent) Tools() []Tool {
	a.mu.Lock()
	defer a.mu.Unlock()
	out := make([]Tool, len(a.tools))
	copy(out, a.tools)
	return out
}

// IsStreaming reports whether the agent currently has an active run in progress.
func (a *Agent) IsStreaming() bool {
	a.mu.Lock()
	defer a.mu.Unlock()
	return a.isStreaming
}

// SetModel updates the agent's model.
func (a *Agent) SetModel(model ai.Model) {
	a.mu.Lock()
	a.model = model
	a.mu.Unlock()
}

// SetSystemPrompt updates the agent's system prompt.
func (a *Agent) SetSystemPrompt(prompt string) {
	a.mu.Lock()
	a.systemPrompt = prompt
	a.mu.Unlock()
}

// SetThinkingLevel updates the agent's thinking/reasoning level.
func (a *Agent) SetThinkingLevel(level ai.ThinkingLevel) {
	a.mu.Lock()
	a.thinkingLevel = level
	a.mu.Unlock()
}

// SetTools replaces the agent's tool list.
func (a *Agent) SetTools(tools []Tool) {
	cp := make([]Tool, len(tools))
	copy(cp, tools)
	a.mu.Lock()
	a.tools = cp
	a.mu.Unlock()
}

// SetStreamFunc updates the agent's LLM streaming function.
func (a *Agent) SetStreamFunc(fn ai.StreamFunc) {
	a.mu.Lock()
	a.streamFn = fn
	a.mu.Unlock()
}

// SetGetAPIKey updates the dynamic API key resolver hook.
func (a *Agent) SetGetAPIKey(fn GetAPIKeyFunc) {
	a.mu.Lock()
	a.getAPIKey = fn
	a.mu.Unlock()
}

// SetBeforeToolCall updates the BeforeToolCall hook.
func (a *Agent) SetBeforeToolCall(hook BeforeToolCallHook) {
	a.mu.Lock()
	a.beforeToolCall = hook
	a.mu.Unlock()
}

// SetAfterToolCall updates the AfterToolCall hook.
func (a *Agent) SetAfterToolCall(hook AfterToolCallHook) {
	a.mu.Lock()
	a.afterToolCall = hook
	a.mu.Unlock()
}

// SetTransformContext updates the TransformContext hook.
func (a *Agent) SetTransformContext(hook TransformContextHook) {
	a.mu.Lock()
	a.transformContext = hook
	a.mu.Unlock()
}

// SetSessionID updates the session ID forwarded in StreamOptions.
func (a *Agent) SetSessionID(id string) {
	a.mu.Lock()
	a.sessionID = id
	a.mu.Unlock()
}

// SetToolExecutionOverride sets an execution mode override for tool batches.
func (a *Agent) SetToolExecutionOverride(mode ToolExecutionMode) {
	a.mu.Lock()
	a.toolExecutionOverride = mode
	a.mu.Unlock()
}

// ReplaceMessages replaces the conversation history with a cloned copy of messages.
func (a *Agent) ReplaceMessages(messages []ai.Message) {
	cp := ai.CloneMessages(messages)
	if cp == nil {
		cp = []ai.Message{}
	}
	a.mu.Lock()
	a.messages = cp
	a.mu.Unlock()
}

// AppendMessage appends a single message to the conversation history.
func (a *Agent) AppendMessage(msg ai.Message) {
	a.mu.Lock()
	a.messages = append(a.messages, msg.Clone())
	a.mu.Unlock()
}

// Reset clears conversation messages and error state.
// Returns ErrAlreadyStreaming if a run is currently active.
func (a *Agent) Reset() error {
	a.mu.Lock()
	defer a.mu.Unlock()
	if a.isStreaming {
		return ErrAlreadyStreaming
	}
	a.messages = []ai.Message{}
	a.streamingMessage = nil
	a.pendingToolCalls = make(map[string]struct{})
	a.errorMessage = ""
	return nil
}

// Subscribe registers an event listener and returns an idempotent unsubscribe function.
// Safe to call concurrently and from within event callbacks.
func (a *Agent) Subscribe(fn func(Event)) (unsubscribe func()) {
	if fn == nil {
		return func() {}
	}
	a.mu.Lock()
	a.nextSubscriberID++
	id := a.nextSubscriberID
	a.subscribers = append(a.subscribers, subscriberEntry{id: id, fn: fn})
	a.mu.Unlock()

	var once sync.Once
	return func() {
		once.Do(func() {
			a.mu.Lock()
			for i, entry := range a.subscribers {
				if entry.id == id {
					a.subscribers = append(a.subscribers[:i], a.subscribers[i+1:]...)
					break
				}
			}
			a.mu.Unlock()
		})
	}
}

// Prompt runs the agent loop with one or more prompt messages.
// Returns ErrAlreadyStreaming if a run is already in progress.
func (a *Agent) Prompt(ctx context.Context, msgs ...ai.Message) error {
	if ctx == nil {
		ctx = context.Background()
	}
	runCtx, doneCh, cfg, err := a.beginRun(ctx, false)
	if err != nil {
		return err
	}
	return a.executeRun(runCtx, doneCh, func(emit func(Event)) error {
		_, runErr := RunLoop(runCtx, cfg, msgs, emit)
		return runErr
	})
}

// Continue resumes from history. An assistant tail requires fresh input.
func (a *Agent) Continue(ctx context.Context) error {
	if ctx == nil {
		ctx = context.Background()
	}
	runCtx, doneCh, cfg, err := a.beginRun(ctx, true)
	if err != nil {
		return err
	}
	return a.executeRun(runCtx, doneCh, func(emit func(Event)) error {
		_, runErr := ContinueLoop(runCtx, cfg, emit)
		return runErr
	})
}

// Abort cancels the currently active run, if any.
func (a *Agent) Abort() {
	a.mu.Lock()
	cancel := a.cancel
	a.mu.Unlock()
	if cancel != nil {
		cancel()
	}
}

// WaitForIdle blocks until any active run finishes or ctx is cancelled.
func (a *Agent) WaitForIdle(ctx context.Context) error {
	a.mu.Lock()
	doneCh := a.doneCh
	a.mu.Unlock()
	if doneCh == nil {
		return nil
	}
	if ctx == nil {
		<-doneCh
		return nil
	}
	select {
	case <-doneCh:
		return nil
	case <-ctx.Done():
		return ctx.Err()
	}
}

func (a *Agent) beginRun(ctx context.Context, continuing bool) (context.Context, chan struct{}, LoopConfig, error) {
	a.mu.Lock()
	defer a.mu.Unlock()

	if a.isStreaming {
		return nil, nil, LoopConfig{}, ErrAlreadyStreaming
	}
	if continuing {
		if len(a.messages) == 0 || allSystemMessages(a.messages) {
			return nil, nil, LoopConfig{}, ErrEmptyContext
		}
		if a.messages[len(a.messages)-1].Role == "assistant" && a.pullInput == nil {
			return nil, nil, LoopConfig{}, ErrCannotContinueFromAssistant
		}
	}
	if _, err := resolveStreamFunc(a.streamFn); err != nil {
		return nil, nil, LoopConfig{}, err
	}

	runCtx, cancel := context.WithCancel(ctx)
	doneCh := make(chan struct{})
	a.isStreaming = true
	a.streamingMessage = nil
	a.pendingToolCalls = make(map[string]struct{})
	a.errorMessage = ""
	a.cancel = cancel
	a.doneCh = doneCh

	cfg := a.buildLoopConfigLocked()
	return runCtx, doneCh, cfg, nil
}

func (a *Agent) buildLoopConfigLocked() LoopConfig {
	tools := make([]Tool, len(a.tools))
	copy(tools, a.tools)

	var maxTok *uint64
	if a.maxTokens != nil {
		v := *a.maxTokens
		maxTok = &v
	}
	var temp *float64
	if a.temperature != nil {
		v := *a.temperature
		temp = &v
	}

	return LoopConfig{
		Model:        a.model,
		SystemPrompt: a.systemPrompt,
		// Entries are immutable after insertion. RunLoop and ContinueLoop
		// take the working copy before giving history to any callbacks.
		Messages:              a.messages[:len(a.messages):len(a.messages)],
		Tools:                 tools,
		ThinkingLevel:         a.thinkingLevel,
		APIKey:                a.apiKey,
		SessionID:             a.sessionID,
		MaxTokens:             maxTok,
		Temperature:           temp,
		CacheRetention:        a.cacheRetention,
		ToolChoice:            a.toolChoice,
		Headers:               maps.Clone(a.headers),
		SSEIdleTimeout:        a.sseIdleTimeout,
		MaxRetries:            a.maxRetries,
		OnRetryWait:           a.onRetryWait,
		OnAttemptStart:        a.onAttemptStart,
		OnPayload:             a.onPayload,
		StreamFn:              a.streamFn,
		GetAPIKey:             a.getAPIKey,
		TransformContext:      a.transformContext,
		BeforeToolCall:        a.beforeToolCall,
		AfterToolCall:         a.afterToolCall,
		PullInput:             a.pullInput,
		ToolExecutionOverride: a.toolExecutionOverride,
		MaxTurns:              a.maxTurns,
	}
}

func (a *Agent) executeRun(runCtx context.Context, doneCh chan struct{}, fn func(emit func(Event)) error) error {
	var started, ended atomic.Bool
	emit := func(ev Event) {
		if ev.Type == EventAgentStart {
			started.Store(true)
		} else if ev.Type == EventAgentEnd {
			ended.Store(true)
		}
		a.processEvent(ev)
	}

	err := fn(emit)
	if err != nil && started.Load() && !ended.Load() {
		a.handleRunFailure(err.Error(), runCtx.Err() != nil)
	}
	a.finishRun(doneCh)
	return err
}

func (a *Agent) handleRunFailure(errMsg string, aborted bool) {
	a.mu.Lock()
	model := a.model
	thinking := a.thinkingLevel
	a.mu.Unlock()

	stopReason := ai.StopReasonError
	if aborted {
		stopReason = ai.StopReasonAborted
	}
	failMsg := ai.Message{
		Role:          "assistant",
		Content:       []ai.ContentBlock{},
		Timestamp:     nowMillis(),
		API:           model.API,
		Provider:      model.Provider,
		Model:         model.ID,
		ThinkingLevel: thinking,
		StopReason:    stopReason,
		ErrorMessage:  errMsg,
	}
	startCopy := failMsg.Clone()
	endCopy := failMsg.Clone()
	turnCopy := failMsg.Clone()
	a.processEvent(Event{Type: EventMessageStart, Message: &startCopy})
	a.processEvent(Event{Type: EventMessageEnd, Message: &endCopy})
	a.processEvent(Event{Type: EventTurnEnd, Message: &turnCopy})
	a.processEvent(Event{Type: EventAgentEnd, Messages: []ai.Message{failMsg.Clone()}})
}

func (a *Agent) finishRun(doneCh chan struct{}) {
	a.mu.Lock()
	cancel := a.cancel
	a.isStreaming = false
	a.streamingMessage = nil
	a.pendingToolCalls = make(map[string]struct{})
	a.cancel = nil
	a.doneCh = nil
	a.mu.Unlock()

	if cancel != nil {
		cancel()
	}
	close(doneCh)
}

func (a *Agent) processEvent(ev Event) {
	a.mu.Lock()
	switch ev.Type {
	case EventMessageStart, EventMessageUpdate:
		if ev.Message != nil {
			cp := ev.Message.Clone()
			a.streamingMessage = &cp
		}
	case EventMessageEnd:
		a.streamingMessage = nil
		if ev.Message != nil {
			a.messages = append(a.messages, ev.Message.Clone())
		}
	case EventToolExecutionStart:
		if ev.ToolCallID != "" {
			a.pendingToolCalls[ev.ToolCallID] = struct{}{}
		}
	case EventToolExecutionEnd:
		delete(a.pendingToolCalls, ev.ToolCallID)
	case EventTurnEnd:
		if ev.Message != nil && ev.Message.Role == "assistant" && ev.Message.ErrorMessage != "" {
			a.errorMessage = ev.Message.ErrorMessage
		}
	case EventAgentEnd:
		a.streamingMessage = nil
	}

	subs := make([]func(Event), len(a.subscribers))
	for i, s := range a.subscribers {
		subs[i] = s.fn
	}
	a.mu.Unlock()

	for _, fn := range subs {
		fn(cloneEvent(ev))
	}
}
