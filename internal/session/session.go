package session

import (
	"context"
	"encoding/json"
	"fmt"
	"sort"
	"strings"
	"sync"
	"time"

	"github.com/wuonhai/XGbot/internal/agent"
	"github.com/wuonhai/XGbot/internal/ai"
)

const (
	DefaultMaxOverflowRetries = 1
)

// DefaultRepeatToolThresholds defines the consecutive-identical-call thresholds for RepeatToolReminder.
var DefaultRepeatToolThresholds = []int{3, 5, 8}

var (
	repeatExcludedTools = map[string]struct{}{
		"todo_write":       {},
		"team_task_update": {},
		"update_goal":      {},
	}
	repeatResetTools = map[string]struct{}{
		"wait_agent":        {},
		"job_output":        {},
		"ask_user":          {},
		"ask_user_question": {},
	}
)

// CanonicalJSONString serializes v to deterministic canonical JSON (Go's encoding/json sorts map keys).
func CanonicalJSONString(v any) string {
	b, err := json.Marshal(v)
	if err != nil {
		return ""
	}
	return string(b)
}

// FormatCwdReminder formats the DSH-style runtime working directory line:
// `Current working directory: "<escaped>".`
func FormatCwdReminder(cwd string) string {
	escaped, err := json.Marshal(cwd)
	if err != nil {
		return fmt.Sprintf("Current working directory: %q.", cwd)
	}
	return fmt.Sprintf("Current working directory: %s.", string(escaped))
}

// FormatSkillsReminder wraps visible skills in a `<system-reminder>` block for diff-gated tail injection.
func FormatSkillsReminder(skills []Skill) string {
	body := strings.TrimSpace(FormatSkillsForPrompt(skills))
	if body == "" {
		return ""
	}
	return "<system-reminder>\n" + body + "\n</system-reminder>"
}

// BuildEffectiveSystemPrompt appends `<available_skills>` XML to basePrompt when visible skills exist.
// Note: AgentSession keeps its static system prompt byte-stable and delivers `<available_skills>`
// via diff-gated tail `<system-reminder>` blocks instead.
func BuildEffectiveSystemPrompt(basePrompt string, skills []Skill) string {
	skillsBlock := FormatSkillsForPrompt(skills)
	if skillsBlock == "" {
		return basePrompt
	}
	if basePrompt == "" {
		return strings.TrimLeft(skillsBlock, "\n")
	}
	return basePrompt + skillsBlock
}

// RepeatToolReminder is an advisory loop guard tracking consecutive identical (toolName, canonicalArgs) calls.
type RepeatToolReminder struct {
	Thresholds       []int
	excludedTools    map[string]struct{}
	resetTools       map[string]struct{}
	lastToolName     string
	lastArgsCanon    string
	hasLast          bool
	consecutiveCount int
}

// NewRepeatToolReminder creates a RepeatToolReminder with custom thresholds (or defaults if empty).
func NewRepeatToolReminder(thresholds []int) *RepeatToolReminder {
	if len(thresholds) == 0 {
		thresholds = append([]int(nil), DefaultRepeatToolThresholds...)
	} else {
		thresholds = append([]int(nil), thresholds...)
	}
	return &RepeatToolReminder{
		Thresholds:    thresholds,
		excludedTools: repeatExcludedTools,
		resetTools:    repeatResetTools,
	}
}

// Record updates consecutive repeat counts and returns an advisory `<system-reminder>` when a threshold hits.
func (r *RepeatToolReminder) Record(toolName string, args map[string]any) string {
	if _, isReset := r.resetTools[toolName]; isReset {
		r.Reset()
		return ""
	}
	if _, isExcl := r.excludedTools[toolName]; isExcl {
		return ""
	}

	canon := CanonicalJSONString(args)
	if r.hasLast && r.lastToolName == toolName && r.lastArgsCanon == canon {
		r.consecutiveCount++
	} else {
		r.lastToolName = toolName
		r.lastArgsCanon = canon
		r.hasLast = true
		r.consecutiveCount = 1
	}

	pos := -1
	for i, th := range r.Thresholds {
		if th == r.consecutiveCount {
			pos = i
			break
		}
	}
	if pos < 0 {
		return ""
	}

	count := r.consecutiveCount
	switch pos {
	case 0:
		return fmt.Sprintf("<system-reminder>\nNotice: You have called `%s` with identical arguments %d times in a row. Check whether you already have the needed information or should try a different approach.\n</system-reminder>", toolName, count)
	case 1:
		return fmt.Sprintf("<system-reminder>\nWarning: You have repeated the exact same `%s` call %d consecutive times. Stop repeating this call and adjust your parameters, inspect a different artifact, or move on to the next step.\n</system-reminder>", toolName, count)
	default:
		return fmt.Sprintf("<system-reminder>\nURGENT: Stuck loop detected — `%s` has been invoked with identical arguments %d consecutive times. Do NOT call `%s` again with these arguments; synthesize what you have or change strategy immediately.\n</system-reminder>", toolName, count, toolName)
	}
}

// Reset clears the repeat tracker state.
func (r *RepeatToolReminder) Reset() {
	r.hasLast = false
	r.lastToolName = ""
	r.lastArgsCanon = ""
	r.consecutiveCount = 0
}

// ConsecutiveCount returns the current consecutive identical call count.
func (r *RepeatToolReminder) ConsecutiveCount() int {
	return r.consecutiveCount
}

// AgentSessionConfig configures an AgentSession orchestrator.
type AgentSessionConfig struct {
	Model          ai.Model
	SystemPrompt   string
	ThinkingLevel  ai.ThinkingLevel
	Tools          []agent.Tool
	SessionManager *SessionManager
	Compaction     *CompactionSettings // nil defaults to DefaultCompactionSettings()
	Skills         []Skill
	StreamFn       ai.StreamFunc
	PullInput      func(allowFollowUp bool) *agent.StepInput
	// A host replay already has the post-compaction request for this dispatch.
	HasPreparedInput   func() bool
	CompactionStreamFn ai.StreamFunc // optional host accounting for internal summaries
	CompactHistory     HistoryCompactor
	APIKey             string
	GetAPIKey          agent.GetAPIKeyFunc
	StreamOptions      *ai.StreamOptions
	BeforeToolCall     agent.BeforeToolCallHook
	AfterToolCall      agent.AfterToolCallHook
	MaxTurns           int
}

func sortedToolsCopy(tools []agent.Tool) []agent.Tool {
	out := make([]agent.Tool, len(tools))
	copy(out, tools)
	sort.Slice(out, func(i, j int) bool {
		return out[i].Name() < out[j].Name()
	})
	return out
}

func sortedToolDeclarations(tools []agent.Tool) []ai.Tool {
	decls := make([]ai.Tool, len(tools))
	for i, t := range tools {
		decls[i] = ai.Tool{
			Name:        t.Name(),
			Description: t.Description(),
			Parameters:  t.Parameters(),
		}
	}
	sort.Slice(decls, func(i, j int) bool {
		return decls[i].Name < decls[j].Name
	})
	return decls
}

func rawMessagesTokens(messages []ai.Message) int {
	total := 0
	for _, m := range messages {
		total += EstimateMessageTokens(m)
	}
	return total
}

func isAssistantContextOverflow(msg ai.Message, contextWindow uint64) bool {
	if msg.Role != "assistant" {
		return false
	}
	if msg.StopReason == ai.StopReasonError && ai.IsContextOverflow(msg.ErrorMessage, 0) {
		return true
	}
	// Silent overflow detection when provider returns stop despite input > contextWindow
	if contextWindow > 0 && msg.StopReason == ai.StopReasonStop && msg.Usage != nil {
		if msg.Usage.Input+msg.Usage.CacheRead > contextWindow {
			return true
		}
	}
	return false
}

func findLastEmittedSkillsBody(messages []ai.Message, currentSkillsBody string) bool {
	if currentSkillsBody == "" {
		return false
	}
	for i := len(messages) - 1; i >= 0; i-- {
		if messages[i].Role == "user" && strings.Contains(messages[i].PlainText(), currentSkillsBody) {
			return true
		}
	}
	return false
}

func findLastReportedCwd(messages []ai.Message) string {
	const prefix = "Current working directory: "
	for i := len(messages) - 1; i >= 0; i-- {
		if messages[i].Role != "user" {
			continue
		}
		lines := strings.Split(messages[i].PlainText(), "\n")
		for j := len(lines) - 1; j >= 0; j-- {
			line := strings.TrimSpace(lines[j])
			if strings.HasPrefix(line, prefix) {
				rest := strings.TrimSpace(strings.TrimSuffix(strings.TrimPrefix(line, prefix), "."))
				var parsed string
				if err := json.Unmarshal([]byte(rest), &parsed); err == nil {
					return parsed
				}
			}
		}
	}
	return ""
}

func appendReminderToMessage(msg *ai.Message, reminder string) {
	if msg == nil || reminder == "" {
		return
	}
	if len(msg.Content) == 0 {
		msg.Content = []ai.ContentBlock{ai.TextBlock(reminder)}
		return
	}
	lastIdx := len(msg.Content) - 1
	if msg.Content[lastIdx].Type == "text" {
		if msg.Content[lastIdx].Text == "" {
			msg.Content[lastIdx].Text = reminder
		} else {
			msg.Content[lastIdx].Text += "\n\n" + reminder
		}
		return
	}
	msg.Content = append(msg.Content, ai.TextBlock("\n\n"+reminder))
}

type midLoopState struct {
	l2PrunedMessages  []ai.Message
	l3CompactedInRun  bool
	lastOverflowError *ai.Message
}

// AgentSession unifies agent.Agent, SessionManager, L2/L3 Compaction, diff-gated tail
// `<system-reminder>` injection (cwd + available_skills), and reactive overflow recovery.
type AgentSession struct {
	agent              *agent.Agent
	sessionManager     *SessionManager
	compaction         CompactionSettings
	staticSystemPrompt string
	streamFn           ai.StreamFunc
	compactHistory     HistoryCompactor
	apiKey             string
	getAPIKey          agent.GetAPIKeyFunc
	streamOptions      *ai.StreamOptions

	mu                    sync.Mutex
	skills                []Skill
	lastEmittedSkillsBody string
	cwd                   string
	lastReportedCwd       string
	stats                 CompactionStats
	antiThrash            CompactionAntiThrash
	toolClearedThrough    string
	repeatReminder        *RepeatToolReminder
	midLoop               midLoopState
	unsubAgent            func()
}

// NewAgentSession creates an AgentSession with local RepeatToolReminder enabled.
func NewAgentSession(cfg AgentSessionConfig) (*AgentSession, error) {
	return buildAgentSession(cfg, true)
}

// NewAgentSessionWithExternalLoopGuard creates an AgentSession delegating loop-guard reminders to the host.
func NewAgentSessionWithExternalLoopGuard(cfg AgentSessionConfig) (*AgentSession, error) {
	return buildAgentSession(cfg, false)
}

func buildAgentSession(cfg AgentSessionConfig, localReminders bool) (*AgentSession, error) {
	sm := cfg.SessionManager
	if sm == nil {
		sm = InMemory("")
	}

	compaction := DefaultCompactionSettings()
	if cfg.Compaction != nil {
		compaction = *cfg.Compaction
	}

	initialCtx := sm.BuildSessionContext()
	initialThinking := cfg.ThinkingLevel
	if initialCtx.ThinkingLevel != "" && initialCtx.ThinkingLevel != ai.ThinkingOff {
		initialThinking = initialCtx.ThinkingLevel
	}
	if initialThinking == "" {
		initialThinking = ai.ThinkingOff
	}

	skillsCopy := make([]Skill, len(cfg.Skills))
	copy(skillsCopy, cfg.Skills)

	initialSkillsBody := strings.TrimSpace(FormatSkillsForPrompt(skillsCopy))
	initialEmittedSkills := ""
	if findLastEmittedSkillsBody(initialCtx.Messages, initialSkillsBody) {
		initialEmittedSkills = initialSkillsBody
	}
	initialCwd := sm.Cwd()
	initialReportedCwd := findLastReportedCwd(initialCtx.Messages)

	sortedTools := sortedToolsCopy(cfg.Tools)
	sessionID := sm.SessionID()

	var streamOptsCopy *ai.StreamOptions
	if cfg.StreamOptions != nil {
		cp := *cfg.StreamOptions
		streamOptsCopy = &cp
	}

	summaryStream := cfg.CompactionStreamFn
	if summaryStream == nil {
		summaryStream = cfg.StreamFn
	}
	s := &AgentSession{
		sessionManager:        sm,
		compaction:            compaction,
		staticSystemPrompt:    cfg.SystemPrompt,
		streamFn:              summaryStream,
		compactHistory:        cfg.CompactHistory,
		apiKey:                cfg.APIKey,
		getAPIKey:             cfg.GetAPIKey,
		streamOptions:         streamOptsCopy,
		skills:                skillsCopy,
		lastEmittedSkillsBody: initialEmittedSkills,
		cwd:                   initialCwd,
		lastReportedCwd:       initialReportedCwd,
		antiThrash:            NewCompactionAntiThrash(),
		repeatReminder:        NewRepeatToolReminder(nil),
	}

	// Compose external AfterToolCall (e.g. L1 SpillPolicy) FIRST, then RepeatToolReminder SECOND.
	extAfter := cfg.AfterToolCall
	var afterHook agent.AfterToolCallHook
	if localReminders {
		afterHook = func(ctx context.Context, toolCallID, toolName string, args map[string]any, res agent.ToolResult, durationMs int64) (agent.AfterToolCallResult, error) {
			var combined agent.AfterToolCallResult
			effectiveContent := make([]ai.ContentBlock, len(res.Content))
			copy(effectiveContent, res.Content)

			if extAfter != nil {
				extRes, err := extAfter(ctx, toolCallID, toolName, args, res, durationMs)
				if err != nil {
					return agent.AfterToolCallResult{}, err
				}
				combined = extRes
				if extRes.Content != nil {
					effectiveContent = make([]ai.ContentBlock, len(extRes.Content))
					copy(effectiveContent, extRes.Content)
				}
			}

			s.mu.Lock()
			reminder := s.repeatReminder.Record(toolName, args)
			s.mu.Unlock()

			if reminder != "" {
				effectiveContent = append(effectiveContent, ai.TextBlock("\n\n"+reminder))
				combined.Content = effectiveContent
			}
			return combined, nil
		}
	} else {
		afterHook = extAfter
	}

	// Mid-loop proactive pressure check (L2 batch prune -> L3 warm-prefix compaction).
	transformHook := func(ctx context.Context, systemPrompt string, messages []ai.Message) (string, []ai.Message, error) {
		if cfg.HasPreparedInput != nil && cfg.HasPreparedInput() {
			return systemPrompt, messages, nil
		}
		model := s.agent.Model()
		if !s.compaction.Enabled || model.ContextWindow == 0 {
			return systemPrompt, messages, nil
		}

		ctxWindow := int(model.ContextWindow)
		maxOut := int(model.MaxTokens)
		budget := s.compaction.EffectiveBudget(ctxWindow, maxOut)

		s.mu.Lock()
		hasL2Prune := len(s.midLoop.l2PrunedMessages) > 0
		prevCleared := s.toolClearedThrough
		s.mu.Unlock()

		var measured int
		if hasL2Prune {
			measured = rawMessagesTokens(messages)
		} else {
			measured = EstimateSessionContextTokens(messages)
		}

		if !ShouldCompactForBudget(measured, ctxWindow, maxOut, s.compaction) {
			s.mu.Lock()
			if s.antiThrash.Phase != AntiThrashArmed {
				s.antiThrash.ShouldCompact(measured, ctxWindow, s.compaction.ThresholdRatio)
			}
			s.mu.Unlock()
			return systemPrompt, messages, nil
		}

		// Anti-thrash circuit breaker: suppress repeated unproductive compactions unless hard ceiling or growth re-arms.
		s.mu.Lock()
		thrashBlocked := s.antiThrash.Phase != AntiThrashArmed && !s.antiThrash.ShouldCompact(measured, ctxWindow, s.compaction.ThresholdRatio)
		s.mu.Unlock()
		if thrashBlocked {
			return systemPrompt, messages, nil
		}

		// Warm-cache guard: avoid premature prefix-busting pruning while
		// provider KV cache is warm and headroom remains safely below the hard ceiling.
		if ShouldDeferCompactionForWarmCache(measured, ctxWindow, maxOut, s.compaction, messages, time.Now().UnixMilli()) {
			s.mu.Lock()
			s.stats.WarmCacheDefers++
			s.mu.Unlock()
			return systemPrompt, messages, nil
		}

		// syncAfterRun merges this prefix with live history. Only the latter
		// knows if the staged input was committed, and retains its raw text.
		prunedPrefix := func(working []ai.Message) []ai.Message {
			if agent.InputFromContext(ctx) != nil {
				n := len(working) - 1
				return working[:n:n]
			}
			return working
		}

		// Stage 0: Cache-stable bulk tool output clearing (>=8k saved tokens before moving boundary).
		working := messages
		clearedMsgs, nextCleared, clearedCnt, _ := ClearOldToolOutputsCacheStable(working, prevCleared, ctxWindow)
		if clearedCnt > 0 {
			working = clearedMsgs
			s.mu.Lock()
			s.toolClearedThrough = nextCleared
			s.mu.Unlock()
			if !ShouldCompactForBudget(rawMessagesTokens(working), ctxWindow, maxOut, s.compaction) {
				s.mu.Lock()
				s.stats.L2Prunes++
				s.stats.L3SkippedAfterL2++
				s.midLoop.l2PrunedMessages = prunedPrefix(working)
				s.mu.Unlock()
				return systemPrompt, working, nil
			}
		}

		// Stage 1: L2 pressure-gated batch tool-result pruning
		pruned := PruneOversizedToolResults(working, DefaultPruneThresholdChars, DefaultPruneHeadChars, DefaultPruneTailChars)
		if pruned.Stats.PrunedCount > 0 {
			working = pruned.Messages
			remeasured := rawMessagesTokens(working)
			s.mu.Lock()
			s.stats.L2Prunes++
			s.mu.Unlock()
			if !ShouldCompactForBudget(remeasured, ctxWindow, maxOut, s.compaction) {
				s.mu.Lock()
				s.stats.L3SkippedAfterL2++
				s.midLoop.l2PrunedMessages = prunedPrefix(working)
				s.mu.Unlock()
				return systemPrompt, working, nil
			}
		}

		// Stage 2: L3 history compaction
		pathEntries := s.sessionManager.GetBranch()
		prep := PrepareCompactionWithKeepRecent(pathEntries, s.compaction, budget.RetainTokens)
		if prep == nil {
			if pruned.Stats.PrunedCount > 0 || clearedCnt > 0 {
				s.mu.Lock()
				s.midLoop.l2PrunedMessages = prunedPrefix(working)
				s.mu.Unlock()
				return systemPrompt, working, nil
			}
			return systemPrompt, messages, nil
		}

		if pruned.Stats.PrunedCount > 0 {
			prep.MessagesToSummarize = PruneOversizedToolResults(
				prep.MessagesToSummarize,
				DefaultPruneThresholdChars,
				DefaultPruneHeadChars,
				DefaultPruneTailChars,
			).Messages
		}

		res, err := s.compact(ctx, pathEntries, prep, "")
		s.mu.Lock()
		s.antiThrash.RecordCompactionOutcome(err)
		s.mu.Unlock()
		if err != nil {
			if pruned.Stats.PrunedCount > 0 || clearedCnt > 0 {
				s.mu.Lock()
				s.midLoop.l2PrunedMessages = prunedPrefix(working)
				s.mu.Unlock()
				return systemPrompt, working, nil
			}
			return systemPrompt, messages, nil
		}

		if _, err := s.sessionManager.AppendCompaction(res.Summary, res.FirstKeptEntryID, res.TokensBefore, res.Details); err != nil {
			return systemPrompt, messages, nil
		}
		newMsgs := s.sessionManager.BuildContext()
		// The branch only contains committed entries. Keep this step's input
		// in the request even when L3 replaces the entire history.
		if in := agent.InputFromContext(ctx); in != nil {
			newMsgs = append(newMsgs, in.Message)
		}
		s.mu.Lock()
		s.stats.L3Compactions++
		s.midLoop.l2PrunedMessages = nil
		s.midLoop.l3CompactedInRun = true
		s.mu.Unlock()

		return systemPrompt, newMsgs, nil
	}

	resolvedStreamFn := cfg.StreamFn
	if resolvedStreamFn == nil {
		resolvedStreamFn = agent.DefaultStreamFunc()
	}
	if resolvedStreamFn == nil {
		resolvedStreamFn = ai.Stream
	}

	agentCfg := agent.AgentConfig{
		Model:            cfg.Model,
		SystemPrompt:     cfg.SystemPrompt,
		ThinkingLevel:    initialThinking,
		Tools:            sortedTools,
		Messages:         initialCtx.Messages,
		APIKey:           cfg.APIKey,
		SessionID:        sessionID,
		StreamFn:         resolvedStreamFn,
		GetAPIKey:        cfg.GetAPIKey,
		TransformContext: transformHook,
		PullInput:        cfg.PullInput,
		BeforeToolCall:   cfg.BeforeToolCall,
		AfterToolCall:    afterHook,
		MaxTurns:         cfg.MaxTurns,
	}
	if cfg.StreamOptions != nil {
		agentCfg.MaxTokens = cfg.StreamOptions.MaxTokens
		agentCfg.Temperature = cfg.StreamOptions.Temperature
		agentCfg.CacheRetention = cfg.StreamOptions.CacheRetention
		agentCfg.ToolChoice = cfg.StreamOptions.ToolChoice
		agentCfg.Headers = cfg.StreamOptions.Headers
		agentCfg.SSEIdleTimeout = cfg.StreamOptions.SSEIdleTimeout
		agentCfg.MaxRetries = cfg.StreamOptions.MaxRetries
		agentCfg.OnRetryWait = cfg.StreamOptions.OnRetryWait
		agentCfg.OnAttemptStart = cfg.StreamOptions.OnAttemptStart
		agentCfg.OnPayload = cfg.StreamOptions.OnPayload
	}

	s.agent = agent.New(agentCfg)

	// Persist finalized non-system messages into SessionManager.
	// Overflow assistant error messages are held aside so reactive overflow recovery can compact & retry cleanly.
	s.unsubAgent = s.agent.Subscribe(func(ev agent.Event) {
		// Inbox events already committed the original message with Prepared.
		if ev.Type != agent.EventMessageEnd || ev.Message == nil || ev.InboxID != 0 {
			return
		}
		if ev.Message.Role == "system" {
			return
		}
		if ev.Message.Role == "assistant" {
			win := s.agent.Model().ContextWindow
			if isAssistantContextOverflow(*ev.Message, win) {
				cp := *cloneMessage(ev.Message)
				s.mu.Lock()
				s.midLoop.lastOverflowError = &cp
				s.mu.Unlock()
				return
			}
		}
		_, _ = s.sessionManager.AppendMessage(*ev.Message)
	})

	return s, nil
}

// HistoryCompactor lets a host index a prefix without copying its contents
// into a shared summary. The session still owns cut selection and persistence.
type HistoryCompactor func(context.Context, []SessionEntry, *CompactionPreparation) (CompactionResult, error)

func (s *AgentSession) compact(ctx context.Context, path []SessionEntry, prep *CompactionPreparation, instructions string) (CompactionResult, error) {
	if s.compactHistory != nil {
		return s.compactHistory(ctx, path, prep)
	}
	model := s.agent.Model()
	return CompactWarmPrefix(ctx, prep, s.buildWarmPrefixContext(), model, s.resolveStreamFunc(), s.buildCompactionStreamOptions(ctx, model), instructions)
}

func (s *AgentSession) resolveStreamFunc() ai.StreamFunc {
	if s.streamFn != nil {
		return s.streamFn
	}
	if def := agent.DefaultStreamFunc(); def != nil {
		return def
	}
	return ai.Stream
}

func (s *AgentSession) buildCompactionStreamOptions(ctx context.Context, model ai.Model) *ai.StreamOptions {
	opts := ai.StreamOptions{}
	if s.streamOptions != nil {
		opts = *s.streamOptions
	}
	if opts.APIKey == "" {
		if s.getAPIKey != nil {
			if resolved := s.getAPIKey(ctx, model.Provider); resolved != "" {
				opts.APIKey = resolved
			}
		}
		if opts.APIKey == "" {
			opts.APIKey = s.apiKey
		}
	}
	return &opts
}

// Agent returns the underlying agent.Agent instance.
func (s *AgentSession) Agent() *agent.Agent { return s.agent }

// SessionManager returns the underlying SessionManager.
func (s *AgentSession) SessionManager() *SessionManager { return s.sessionManager }

// Skills returns a snapshot copy of the session's active skills.
func (s *AgentSession) Skills() []Skill {
	s.mu.Lock()
	defer s.mu.Unlock()
	out := make([]Skill, len(s.skills))
	copy(out, s.skills)
	return out
}

// FindSkill searches the session's skills by exact name.
func (s *AgentSession) FindSkill(name string) (Skill, bool) {
	s.mu.Lock()
	defer s.mu.Unlock()
	return FindSkill(s.skills, name)
}

// UpdateSkills updates the active skills list; changes are emitted lazily via diff-gated `<system-reminder>`.
func (s *AgentSession) UpdateSkills(newSkills []Skill) {
	cp := make([]Skill, len(newSkills))
	copy(cp, newSkills)
	s.mu.Lock()
	s.skills = cp
	s.mu.Unlock()
}

// Cwd returns the session's current working directory.
func (s *AgentSession) Cwd() string {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.cwd
}

// SetCwd updates the working directory; changes are emitted lazily via diff-gated `<system-reminder>`.
func (s *AgentSession) SetCwd(cwd string) {
	s.mu.Lock()
	s.cwd = cwd
	s.mu.Unlock()
}

// CompactionSettings returns the session's compaction configuration.
func (s *AgentSession) CompactionSettings() CompactionSettings { return s.compaction }

// CompactionStats returns a snapshot of L2/L3 compaction and overflow recovery counters.
func (s *AgentSession) CompactionStats() CompactionStats {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.stats
}

// EffectiveSystemPrompt returns the byte-static leading system prompt.
func (s *AgentSession) EffectiveSystemPrompt() string { return s.staticSystemPrompt }

// SessionID returns the session UUID.
func (s *AgentSession) SessionID() string { return s.sessionManager.SessionID() }

// SessionFile returns the JSONL file path or empty string for in-memory sessions.
func (s *AgentSession) SessionFile() string { return s.sessionManager.SessionFile() }

// LeafID returns the current active leaf entry ID.
func (s *AgentSession) LeafID() string { return s.sessionManager.LeafID() }

// GetTree returns the full session entry tree.
func (s *AgentSession) GetTree() []SessionTreeNode { return s.sessionManager.GetTree() }

// GetEntries returns all session entries in append order.
func (s *AgentSession) GetEntries() []SessionEntry { return s.sessionManager.GetEntries() }

// State returns an immutable snapshot of the underlying AgentState.
func (s *AgentSession) State() agent.AgentState { return s.agent.State() }

// Messages returns a cloned snapshot of the active conversation messages.
func (s *AgentSession) Messages() []ai.Message { return s.agent.Messages() }

// IsStreaming reports whether a run is currently active.
func (s *AgentSession) IsStreaming() bool { return s.agent.IsStreaming() }

// WaitForIdle blocks until any active run completes or ctx is cancelled.
func (s *AgentSession) WaitForIdle(ctx context.Context) error { return s.agent.WaitForIdle(ctx) }

// SetModel updates the active model and records a model_change entry in the session.
func (s *AgentSession) SetModel(model ai.Model) (string, error) {
	s.agent.SetModel(model)
	return s.sessionManager.AppendModelChange(model.Provider, model.ID)
}

// SetThinkingLevel updates the active thinking level and records a thinking_level_change entry.
func (s *AgentSession) SetThinkingLevel(level ai.ThinkingLevel) (string, error) {
	s.agent.SetThinkingLevel(level)
	return s.sessionManager.AppendThinkingLevelChange(level)
}

// Abort cancels the currently active run.
func (s *AgentSession) Abort() { s.agent.Abort() }

// Subscribe registers an agent event listener and returns an idempotent unsubscribe function.
func (s *AgentSession) Subscribe(fn func(agent.Event)) func() {
	return s.agent.Subscribe(fn)
}

func (s *AgentSession) syncAgentFromContext(ctx SessionContext) {
	s.agent.ReplaceMessages(ctx.Messages)
	if ctx.ThinkingLevel != "" {
		s.agent.SetThinkingLevel(ctx.ThinkingLevel)
	}
}

func (s *AgentSession) syncAfterRun() {
	s.mu.Lock()
	l2Pruned := s.midLoop.l2PrunedMessages
	s.midLoop.l2PrunedMessages = nil
	l3Compacted := s.midLoop.l3CompactedInRun
	s.midLoop.l3CompactedInRun = false
	s.mu.Unlock()

	if l3Compacted {
		ctx := s.sessionManager.BuildSessionContext()
		s.syncAgentFromContext(ctx)
	} else if len(l2Pruned) > 0 {
		live := s.agent.Messages()
		if len(live) > len(l2Pruned) {
			merged := make([]ai.Message, 0, len(live))
			merged = append(merged, l2Pruned...)
			merged = append(merged, live[len(l2Pruned):]...)
			s.agent.ReplaceMessages(merged)
		} else {
			s.agent.ReplaceMessages(l2Pruned)
		}
	}
}

func (s *AgentSession) buildWarmPrefixContext() WarmPrefixContext {
	return WarmPrefixContext{
		SystemPrompt: s.staticSystemPrompt,
		Tools:        sortedToolDeclarations(s.agent.Tools()),
		SessionID:    s.SessionID(),
	}
}

func (s *AgentSession) runOverflowRecovery(ctx context.Context) (bool, error) {
	currentCtx := s.sessionManager.BuildSessionContext()
	liveMsgs := currentCtx.Messages
	shrunk := false

	// 1. Try L2 batch tool-result pruning first
	pruned := PruneOversizedToolResults(liveMsgs, DefaultPruneThresholdChars, DefaultPruneHeadChars, DefaultPruneTailChars)
	if pruned.Stats.PrunedCount > 0 {
		liveMsgs = pruned.Messages
		s.mu.Lock()
		s.stats.L2Prunes++
		s.mu.Unlock()
		shrunk = true
	}

	// 2. Run maximal L3 warm-prefix compaction (`keepRecentTokens = 0`)
	pathEntries := s.sessionManager.GetBranch()
	if prep := PrepareCompactionWithKeepRecent(pathEntries, s.compaction, 0); prep != nil {
		if pruned.Stats.PrunedCount > 0 {
			prep.MessagesToSummarize = PruneOversizedToolResults(
				prep.MessagesToSummarize,
				DefaultPruneThresholdChars,
				DefaultPruneHeadChars,
				DefaultPruneTailChars,
			).Messages
		}
		if res, err := s.compact(ctx, pathEntries, prep, ""); err == nil {
			if _, appendErr := s.sessionManager.AppendCompaction(res.Summary, res.FirstKeptEntryID, res.TokensBefore, res.Details); appendErr != nil {
				return false, appendErr
			}
			newCtx := s.sessionManager.BuildSessionContext()
			s.mu.Lock()
			s.stats.L3Compactions++
			s.mu.Unlock()
			s.syncAgentFromContext(newCtx)
			return true, nil
		}
	}

	if shrunk {
		s.agent.ReplaceMessages(liveMsgs)
		return true, nil
	}
	return false, nil
}

func (s *AgentSession) handlePostRunAndOverflow(ctx context.Context) error {
	overflowRetries := 0
	for {
		s.mu.Lock()
		overflowErr := s.midLoop.lastOverflowError
		s.midLoop.lastOverflowError = nil
		s.mu.Unlock()

		if overflowErr == nil {
			s.syncAfterRun()
			return nil
		}

		if overflowRetries < DefaultMaxOverflowRetries {
			recovered, err := s.runOverflowRecovery(ctx)
			if err != nil {
				return err
			}
			if recovered {
				overflowRetries++
				s.mu.Lock()
				s.stats.OverflowRecoveries++
				s.mu.Unlock()
				if err := s.agent.Continue(ctx); err != nil {
					return err
				}
				continue
			}
		}

		// Recovery exhausted or could not shrink -> persist the overflow error assistant message
		if _, err := s.sessionManager.AppendMessage(*overflowErr); err != nil {
			return err
		}
		s.syncAfterRun()
		return nil
	}
}

func (s *AgentSession) applyDiffGatedRuntimeReminders(msgs []ai.Message) []ai.Message {
	var sections []string

	s.mu.Lock()
	currentCwd := strings.TrimSpace(s.cwd)
	if currentCwd != "" && s.lastReportedCwd != currentCwd {
		sections = append(sections, FormatCwdReminder(currentCwd))
		s.lastReportedCwd = currentCwd
	}

	currentSkillsBody := strings.TrimSpace(FormatSkillsForPrompt(s.skills))
	if currentSkillsBody != "" && s.lastEmittedSkillsBody != currentSkillsBody {
		sections = append(sections, currentSkillsBody)
		s.lastEmittedSkillsBody = currentSkillsBody
	}
	s.mu.Unlock()

	out := make([]ai.Message, len(msgs))
	for i := range msgs {
		out[i] = *cloneMessage(&msgs[i])
	}
	if len(sections) == 0 {
		return out
	}

	block := "<system-reminder>\n" + strings.Join(sections, "\n\n") + "\n</system-reminder>"
	if len(out) == 0 {
		out = append(out, ai.Message{
			Role:      "user",
			Content:   []ai.ContentBlock{ai.TextBlock(block)},
			Timestamp: nowMillis(),
		})
		return out
	}

	// Inject into the last user message so the static system prompt remains untouched.
	for i := len(out) - 1; i >= 0; i-- {
		if out[i].Role == "user" {
			appendReminderToMessage(&out[i], block)
			return out
		}
	}
	appendReminderToMessage(&out[len(out)-1], block)
	return out
}

// Prompt sends a user text prompt through the session, injecting diff-gated runtime reminders
// (cwd + available_skills) into the tail user message while keeping the static system prompt byte-stable.
func (s *AgentSession) Prompt(ctx context.Context, text string) error {
	msg := ai.Message{
		Role:      "user",
		Content:   []ai.ContentBlock{ai.TextBlock(text)},
		Timestamp: nowMillis(),
	}
	return s.PromptMessages(ctx, msg)
}

// PromptMessages sends one or more messages through the session with diff-gated runtime reminders.
func (s *AgentSession) PromptMessages(ctx context.Context, msgs ...ai.Message) error {
	if ctx == nil {
		ctx = context.Background()
	}
	s.mu.Lock()
	s.repeatReminder.Reset()
	s.mu.Unlock()

	prepared := s.applyDiffGatedRuntimeReminders(msgs)
	if err := s.agent.Prompt(ctx, prepared...); err != nil {
		return err
	}
	return s.handlePostRunAndOverflow(ctx)
}

// Continue resumes execution from the current session context (with reactive overflow recovery).
func (s *AgentSession) Continue(ctx context.Context) error {
	if ctx == nil {
		ctx = context.Background()
	}
	if err := s.agent.Continue(ctx); err != nil {
		return err
	}
	return s.handlePostRunAndOverflow(ctx)
}

// Branch switches the active leaf to entryID and syncs Agent messages from the resolved branch context.
func (s *AgentSession) Branch(entryID string) error {
	if err := s.sessionManager.Branch(entryID); err != nil {
		return err
	}
	ctx := s.sessionManager.BuildSessionContext()
	s.syncAgentFromContext(ctx)
	return nil
}

// BranchWithSummary switches to entryID, appends a branch_summary entry, and syncs Agent context.
func (s *AgentSession) BranchWithSummary(entryID, summary string, details any) (string, error) {
	fromID := s.sessionManager.LeafID()
	if fromID == "" {
		fromID = "root"
	}
	if err := s.sessionManager.Branch(entryID); err != nil {
		return "", err
	}
	summaryID, err := s.sessionManager.AppendBranchSummary(fromID, summary, details)
	if err != nil {
		return "", err
	}
	ctx := s.sessionManager.BuildSessionContext()
	s.syncAgentFromContext(ctx)
	return summaryID, nil
}

// CompactNow manually triggers L3 warm-prefix compaction on the current branch, persists the
// compaction entry, and updates the active Agent context. Returns (nil, nil) if nothing to compact.
func (s *AgentSession) CompactNow(ctx context.Context, customInstructions string) (*CompactionResult, error) {
	if ctx == nil {
		ctx = context.Background()
	}
	pathEntries := s.sessionManager.GetBranch()
	prep := PrepareCompaction(pathEntries, s.compaction)
	if prep == nil {
		return nil, nil
	}

	res, err := s.compact(ctx, pathEntries, prep, customInstructions)
	if err != nil {
		return nil, err
	}

	if _, err := s.sessionManager.AppendCompaction(res.Summary, res.FirstKeptEntryID, res.TokensBefore, res.Details); err != nil {
		return nil, err
	}
	newCtx := s.sessionManager.BuildSessionContext()
	s.mu.Lock()
	s.stats.L3Compactions++
	s.mu.Unlock()
	s.syncAgentFromContext(newCtx)

	return &res, nil
}
