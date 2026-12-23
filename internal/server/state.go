package server

import (
	"context"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/wuonhai/XGbot/internal/agent"
	"github.com/wuonhai/XGbot/internal/ai"
	"github.com/wuonhai/XGbot/internal/session"
	"github.com/wuonhai/XGbot/internal/tools"
)

// SubagentTotals aggregates telemetry across all subagent runs in a session.
type SubagentTotals struct {
	Runs             int     `json:"runs"`
	Turns            int     `json:"turns"`
	ToolCalls        int     `json:"toolCalls"`
	InputTokens      uint64  `json:"inputTokens"`
	OutputTokens     uint64  `json:"outputTokens"`
	CacheReadTokens  uint64  `json:"cacheReadTokens"`
	CacheWriteTokens uint64  `json:"cacheWriteTokens"`
	CostUSD          float64 `json:"costUsd"`
}

func computeSubagentTotals(reports []session.SubagentRunReport) SubagentTotals {
	t := SubagentTotals{Runs: len(reports)}
	for _, r := range reports {
		t.Turns += r.Turns
		t.ToolCalls += r.ToolCalls
		t.InputTokens += r.InputTokens
		t.OutputTokens += r.OutputTokens
		t.CacheReadTokens += r.CacheReadTokens
		t.CacheWriteTokens += r.CacheWriteTokens
		t.CostUSD += r.CostUSD
	}
	return t
}

// CreateSessionRequest is the request body for POST /sessions.
type CreateSessionRequest struct {
	Name           string            `json:"name,omitempty"`
	SystemPrompt   *string           `json:"system_prompt,omitempty"`
	Model          string            `json:"model,omitempty"`
	Provider       string            `json:"provider,omitempty"`
	API            string            `json:"api,omitempty"`
	BaseURL        string            `json:"base_url,omitempty"`
	ContextWindow  *uint64           `json:"context_window,omitempty"`
	MaxTokens      *uint64           `json:"max_tokens,omitempty"`
	ConfirmTools   []string          `json:"confirm_tools,omitempty"`
	PermissionMode string            `json:"permission_mode,omitempty"`
	PermModeCamel  string            `json:"permissionMode,omitempty"`
	EnableWebTools *bool             `json:"enable_web_tools,omitempty"`
	EnableWebCamel *bool             `json:"enableWebTools,omitempty"`
	EnableUI       *bool             `json:"enable_ui,omitempty"`
	EnableUICamel  *bool             `json:"enableUi,omitempty"`
	ThinkingLevel  *ai.ThinkingLevel `json:"thinking_level,omitempty"`
	ThinkingCamel  *ai.ThinkingLevel `json:"thinkingLevel,omitempty"`
}

func (r CreateSessionRequest) effectiveEnableWebTools() *bool {
	if r.EnableWebTools != nil {
		return r.EnableWebTools
	}
	return r.EnableWebCamel
}

func (r CreateSessionRequest) effectiveEnableUI() bool {
	if r.EnableUI != nil {
		return *r.EnableUI
	}
	if r.EnableUICamel != nil {
		return *r.EnableUICamel
	}
	return false
}

func (r CreateSessionRequest) effectivePermissionMode() PermissionMode {
	if strings.TrimSpace(r.PermissionMode) != "" {
		return NormalizePermissionMode(r.PermissionMode)
	}
	if strings.TrimSpace(r.PermModeCamel) != "" {
		return NormalizePermissionMode(r.PermModeCamel)
	}
	return PermissionLegacy
}

func (r CreateSessionRequest) effectiveThinkingLevel() *ai.ThinkingLevel {
	if r.ThinkingLevel != nil {
		return r.ThinkingLevel
	}
	return r.ThinkingCamel
}

// ManagedSession holds runtime state for an active or reopened session.
type ManagedSession struct {
	Memory          *MemoryStore
	WorkspaceNotes  string
	Journal         *Journal
	UIState         *UIStateStore
	EnableUI        bool
	EnableWebTools  bool
	Broker          *EventBroker
	Session         *session.AgentSession
	ApprovalGate    *ApprovalGate
	ConfirmTools    []string
	PermissionMode  PermissionMode
	SpillDir        string
	SubagentReports *session.SubagentReportCollector
	AuditLedger     *AuditLedger

	opMu      sync.Mutex
	opBusy    bool
	permMu    sync.RWMutex
	endMu     sync.Mutex
	lastEnd   *agent.Event
	unsub     func()
	reuseStep atomic.Bool
}

// GetPermissionMode returns the current session's active permission mode safely.
func (m *ManagedSession) GetPermissionMode() PermissionMode {
	m.permMu.RLock()
	mode := m.PermissionMode
	m.permMu.RUnlock()
	return mode
}

// SetPermissionMode updates the active permission mode for this session at runtime.
func (m *ManagedSession) SetPermissionMode(mode PermissionMode) {
	m.permMu.Lock()
	m.PermissionMode = mode
	m.permMu.Unlock()
}

// TryReserve acquires exclusive turn/mutation ownership on this session.
func (m *ManagedSession) TryReserve() (release func(), err error) {
	m.opMu.Lock()
	if m.opBusy {
		m.opMu.Unlock()
		return nil, ErrConflict("Session is busy")
	}
	m.opBusy = true
	m.opMu.Unlock()
	var once sync.Once
	return func() {
		once.Do(func() {
			m.opMu.Lock()
			m.opBusy = false
			m.opMu.Unlock()
		})
	}, nil
}

// WaitReserve waits until any active operation finishes, then acquires ownership.
func (m *ManagedSession) WaitReserve(ctx context.Context) func() {
	for {
		m.opMu.Lock()
		if !m.opBusy {
			m.opBusy = true
			m.opMu.Unlock()
			var once sync.Once
			return func() {
				once.Do(func() {
					m.opMu.Lock()
					m.opBusy = false
					m.opMu.Unlock()
				})
			}
		}
		m.opMu.Unlock()
		select {
		case <-ctx.Done():
			return func() {}
		case <-time.After(10 * time.Millisecond):
		}
	}
}

// Name returns the optional display name of this session.
func (m *ManagedSession) Name() string {
	return m.Session.SessionManager().SessionName()
}

// SubagentRuns returns recorded subagent run reports.
func (m *ManagedSession) SubagentRuns() []session.SubagentRunReport {
	if m.SubagentReports == nil {
		return []session.SubagentRunReport{}
	}
	r := m.SubagentReports.Reports()
	if r == nil {
		return []session.SubagentRunReport{}
	}
	return r
}

// SubagentTotals returns aggregated subagent telemetry.
func (m *ManagedSession) SubagentTotals() SubagentTotals {
	return computeSubagentTotals(m.SubagentRuns())
}

// Close releases open file handles and event subscriptions cleanly.
func (m *ManagedSession) Close() {
	if m.unsub != nil {
		m.unsub()
	}
	m.ApprovalGate.CancelAll()
	_ = m.Journal.Close()
}

// AppState is the shared application state for the HTTP/SSE server.
type AppState struct {
	config       ServerConfig
	memory       *MemoryStore
	providers    *ProviderStore
	extensions   []ExtensionInfo
	skillsResult session.LoadSkillsResult
	auditLedger  *AuditLedger

	sessionsMu sync.RWMutex
	sessions   map[string]*ManagedSession
}

// NewAppState constructs an AppState from ServerConfig.
func NewAppState(cfg ServerConfig) (*AppState, error) {
	if cfg.SubagentRegistry == nil {
		cfg.SubagentRegistry = session.WithDefaultDocumentPreset()
	}
	if cfg.DiscoverableTools == nil {
		cfg.DiscoverableTools = tools.NewDiscoverableToolRegistry()
	}
	if cfg.SessionsDir == "" {
		cfg.SessionsDir = filepath.Join(cfg.Cwd, ConfigDirName, "sessions")
	}

	var memStore *MemoryStore
	var exts []ExtensionInfo
	if cfg.MemoryEnabled {
		ms, err := OpenMemoryStore(cfg.Cwd, cfg.SessionsDir)
		if err != nil {
			return nil, err
		}
		memStore = ms
		exts = append(exts, ExtensionInfo{
			Name:         "learned-memory",
			Version:      "1-" + ms.StoreID(),
			Tools:        []string{},
			Discoverable: []string{},
		})
	}
	if strings.TrimSpace(cfg.WorkspaceNotes) != "" {
		exts = append(exts, ExtensionInfo{
			Name:         "workspace-memory",
			Version:      "1",
			Tools:        []string{},
			Discoverable: []string{},
		})
	}

	skillsRes := session.LoadSkills(session.LoadSkillsOptions{
		Cwd:             cfg.Cwd,
		SkillPaths:      cfg.SkillDirs,
		IncludeDefaults: true,
	})
	auditLedger := NewAuditLedger(filepath.Join(cfg.SessionsDir, "audit_ledger.jsonl"))
	providers := NewProviderStore(cfg.ConfigPath, cfg.ProvidersFile, cfg.DefaultModel, cfg.APIKey)

	return &AppState{
		config:       cfg,
		memory:       memStore,
		providers:    providers,
		extensions:   exts,
		skillsResult: skillsRes,
		auditLedger:  auditLedger,
		sessions:     make(map[string]*ManagedSession),
	}, nil
}

// Close releases all open session journals and the optional workspace memory lock (crucial on Windows).
func (a *AppState) Close() {
	a.sessionsMu.Lock()
	for id, m := range a.sessions {
		m.Close()
		delete(a.sessions, id)
	}
	a.sessionsMu.Unlock()
	if a.memory != nil {
		_ = a.memory.Close()
	}
}

func (a *AppState) Config() ServerConfig             { return a.config }
func (a *AppState) Providers() *ProviderStore        { return a.providers }
func (a *AppState) ActiveModel() ai.Model            { return a.providers.ActiveModel() }
func (a *AppState) SkillsResult() session.LoadSkillsResult { return a.skillsResult }
func (a *AppState) AuditLedger() *AuditLedger        { return a.auditLedger }
func (a *AppState) Extensions() []ExtensionInfo      { return a.extensions }

func (a *AppState) Memory() (*MemoryStore, error) {
	if a.memory == nil {
		return nil, ErrNotFound("Learned memory disabled")
	}
	return a.memory, nil
}

// ResolveAPIKey delegates to ProviderStore for dynamic runtime resolution.
func (a *AppState) ResolveAPIKey(provider, baseURL string) (string, bool) {
	return a.providers.ResolveAPIKey(provider, baseURL)
}

// ResolveWebToolsConfig resolves effective WebToolsConfig honoring ProviderStore DeepSeek credentials.
func (a *AppState) ResolveWebToolsConfig() tools.WebToolsConfig {
	cfg := tools.DefaultWebToolsConfig()
	if a.config.WebToolsConfig != nil {
		cfg = *a.config.WebToolsConfig
	}
	if strings.TrimSpace(cfg.APIKey) == "" {
		if k, ok := a.providers.ResolveAPIKey(ai.ProviderDeepSeek, ""); ok {
			cfg.APIKey = k
		} else if k := a.config.ResolveAPIKey(ai.ProviderDeepSeek); k != "" {
			cfg.APIKey = k
		}
	}
	return cfg
}

// WebToolsReady reports whether tools are enabled and DeepSeek web tools credentials are ready.
func (a *AppState) WebToolsReady() bool {
	return a.config.ToolsMode != ToolsModeNone && a.ResolveWebToolsConfig().IsReady()
}

// WebToolsActive reports effective readiness-gated web tools status.
func (a *AppState) WebToolsActive(enableOverride *bool) bool {
	enabled := a.config.EnableWebTools
	if enableOverride != nil {
		enabled = *enableOverride
	}
	return enabled && a.WebToolsReady()
}

// BuildBaseTools returns sorted parent tools (including subagent when registered) using runtime web credentials.
func (a *AppState) BuildBaseTools() []agent.Tool {
	webCfg := a.ResolveWebToolsConfig()
	list := a.config.BuildChildBaseToolsWithWeb(nil, webCfg)
	if a.config.SubagentRegistry != nil && len(a.config.SubagentRegistry.Names()) > 0 {
		activeModel := a.ActiveModel()
		thinking := a.config.ResolveThinkingLevel(activeModel, nil)
		apiKey, _ := a.ResolveAPIKey(activeModel.Provider, activeModel.BaseURL)
		comp := a.config.Compaction
		sub := session.NewSubagentTool(session.SubagentToolConfig{
			Cwd:                 a.config.Cwd,
			ParentModel:         activeModel,
			ParentThinkingLevel: thinking,
			Registry:            a.config.SubagentRegistry,
			BaseTools:           list,
			Compaction:          &comp,
			StreamFn:            a.config.StreamFn,
			APIKey:              apiKey,
			ModelResolver:       a.config.SubagentModelResolver,
			CurrentDepth:        0,
			MaxDepth:            session.DefaultSubagentMaxDepth,
		})
		list = tools.SortTools(append(list, sub))
	}
	return list
}

// ListSessions returns all persisted session summaries in sessions_dir.
func (a *AppState) ListSessions() ([]session.SessionSummary, error) {
	items, err := session.ListSessions(a.config.SessionsDir)
	if err != nil {
		return nil, mapSessionError(err)
	}
	if items == nil {
		items = []session.SessionSummary{}
	}
	return items, nil
}

func mapSessionError(err error) error {
	if err == nil {
		return nil
	}
	var se *ServerError
	if errors.As(err, &se) {
		return se
	}
	switch {
	case errors.Is(err, session.ErrEntryNotFound):
		return ErrNotFound(err.Error())
	case errors.Is(err, session.ErrInvalidSessionID), errors.Is(err, session.ErrInvalidSessionFile):
		return ErrBadRequest(err.Error())
	case errors.Is(err, agent.ErrAlreadyStreaming):
		return ErrConflict(err.Error())
	default:
		return ErrInternal(err.Error())
	}
}

func (a *AppState) buildManagedSession(
	sm *session.SessionManager,
	journal *Journal,
	model ai.Model,
	systemPrompt string,
	confirmTools []string,
	permissionMode PermissionMode,
	enableWebOverride *bool,
	enableUI bool,
	thinkingOverride *ai.ThinkingLevel,
) (*ManagedSession, error) {
	sessionID := sm.SessionID()
	saved := journal.Settings()
	if saved != nil {
		if saved.SessionID != sessionID || filepath.Clean(sm.Cwd()) != filepath.Clean(a.config.Cwd) {
			return nil, ErrConflict("Checkpoint session or working directory mismatch")
		}
		model = saved.Model
		systemPrompt = saved.SystemPrompt
		confirmTools = append([]string(nil), saved.ConfirmTools...)
		permissionMode = saved.PermissionMode
		w := saved.Web
		enableWebOverride = &w
		enableUI = saved.EnableUI
		th := saved.Thinking
		thinkingOverride = &th
	}

	// Host confirm_tools are sticky: a session can require more approvals, never drop a host requirement.
	hostConfirmSet := make(map[string]struct{})
	for _, n := range a.config.ConfirmTools {
		if t := strings.TrimSpace(n); t != "" {
			hostConfirmSet[t] = struct{}{}
		}
	}
	confirmSet := make(map[string]struct{})
	for _, n := range confirmTools {
		if t := strings.TrimSpace(n); t != "" {
			confirmSet[t] = struct{}{}
		}
	}
	for n := range hostConfirmSet {
		confirmSet[n] = struct{}{}
	}
	mergedConfirm := make([]string, 0, len(confirmSet))
	for n := range confirmSet {
		mergedConfirm = append(mergedConfirm, n)
	}
	sort.Strings(mergedConfirm)

	broker := NewEventBroker()
	approvalGate := NewApprovalGate(broker, a.auditLedger, nil)

	effectiveThinking := a.config.ResolveThinkingLevel(model, thinkingOverride)
	webEnabled := a.WebToolsActive(enableWebOverride)

	if saved == nil {
		if a.config.SubagentRegistry != nil && len(a.config.SubagentRegistry.Names()) > 0 && a.config.ToolsMode != ToolsModeNone {
			systemPrompt = session.AppendSubagentDelegationGuidance(systemPrompt, a.config.SubagentRegistry)
		}
		if enableUI {
			systemPrompt = AppendIntelligentUIGuidance(systemPrompt)
		}
		if !strings.Contains(systemPrompt, "Current date:") {
			dateNote := session.FormatStaticDateContext(tools.CurrentDateUTC())
			if strings.TrimSpace(systemPrompt) == "" {
				systemPrompt = dateNote
			} else {
				systemPrompt = systemPrompt + "\n\n" + dateNote
			}
		}
		if err := sm.Checkpoint(); err != nil {
			return nil, mapSessionError(err)
		}
		if err := journal.Initialize(JournalSettings{
			SessionID:      sessionID,
			Model:          model,
			Thinking:       effectiveThinking,
			SystemPrompt:   systemPrompt,
			ConfirmTools:   mergedConfirm,
			PermissionMode: permissionMode,
			Web:            webEnabled,
			EnableUI:       enableUI,
			Extensions:     a.extensions,
		}); err != nil {
			return nil, err
		}
	}

	var uiState *UIStateStore
	if enableUI {
		st, err := OpenUIStateStore(sm.SessionFile())
		if err != nil {
			uiState = UnavailableUIStateStore(sm.SessionFile())
		} else {
			uiState = st
		}
	} else {
		uiState = NewMemoryUIStateStore()
	}

	// Session-scoped L1 spill directory strictly inside OS temp dir.
	spillDir := filepath.Join(os.TempDir(), "xgbot-spill", sessionID)
	spillHook := session.NewSpillPolicy(spillDir).AfterToolCallHook()

	allSkills := a.skillsResult.Skills
	parentSkills := session.FilterParentSkills(allSkills, a.config.SubagentRegistry)
	subagentReports := session.NewSubagentReportCollector()

	sessionBaseURL := model.BaseURL
	providersRef := a.providers
	dynamicGetAPIKey := func(_ context.Context, provider string) string {
		k, _ := providersRef.ResolveAPIKey(provider, sessionBaseURL)
		return k
	}
	initialAPIKey := dynamicGetAPIKey(context.Background(), model.Provider)

	webCfg := a.ResolveWebToolsConfig()
	parentTools := a.config.BuildChildBaseToolsWithWeb(&webEnabled, webCfg)
	if a.config.SubagentRegistry != nil && len(a.config.SubagentRegistry.Names()) > 0 {
		comp := a.config.Compaction
		sub := session.NewSubagentTool(session.SubagentToolConfig{
			Cwd:                 a.config.Cwd,
			ParentModel:         model,
			ParentThinkingLevel: effectiveThinking,
			Registry:            a.config.SubagentRegistry,
			BaseTools:           parentTools,
			SkillPool:           allSkills,
			Compaction:          &comp,
			AfterToolCall:       spillHook,
			StreamFn:            a.config.StreamFn,
			APIKey:              initialAPIKey,
			GetAPIKey:           dynamicGetAPIKey,
			StreamOptions: &ai.StreamOptions{
				CacheRetention: a.config.CacheRetention,
				Reasoning:      effectiveThinking,
			},
			ModelResolver: a.config.SubagentModelResolver,
			Reports:       subagentReports,
			CurrentDepth:  0,
			MaxDepth:      session.DefaultSubagentMaxDepth,
		})
		parentTools = tools.SortTools(append(parentTools, sub))
	}

	// Wrap tools with budget timeout enforcement.
	wrappedTools := make([]agent.Tool, len(parentTools))
	for i, t := range parentTools {
		wrappedTools[i] = &budgetTimeoutTool{inner: t, journal: journal}
	}

	managed := &ManagedSession{
		Memory:          a.memory,
		WorkspaceNotes:  a.config.WorkspaceNotes,
		Journal:         journal,
		UIState:         uiState,
		EnableUI:        enableUI,
		EnableWebTools:  webEnabled,
		Broker:          broker,
		ApprovalGate:    approvalGate,
		ConfirmTools:    mergedConfirm,
		PermissionMode:  permissionMode,
		SpillDir:        spillDir,
		SubagentReports: subagentReports,
		AuditLedger:     a.auditLedger,
	}

	baseStream := a.config.StreamFn
	if baseStream == nil {
		baseStream = ai.Stream
	}
	streamFn := managed.wrapStreamFunc(baseStream, sm)
	beforeToolCall := managed.buildBeforeToolCallHook(hostConfirmSet, confirmSet, a.config.Cwd)

	comp := a.config.Compaction
	agentSession, err := session.NewAgentSessionWithExternalLoopGuard(session.AgentSessionConfig{
		Model:          model,
		SystemPrompt:   systemPrompt,
		ThinkingLevel:  effectiveThinking,
		Tools:          wrappedTools,
		SessionManager: sm,
		Compaction:     &comp,
		Skills:         parentSkills,
		StreamFn:       streamFn,
		APIKey:         initialAPIKey,
		GetAPIKey:      dynamicGetAPIKey,
		StreamOptions: &ai.StreamOptions{
			CacheRetention: a.config.CacheRetention,
			Reasoning:      effectiveThinking,
		},
		BeforeToolCall: beforeToolCall,
		AfterToolCall:  spillHook,
	})
	if err != nil {
		return nil, mapSessionError(err)
	}
	managed.Session = agentSession

	managed.unsub = agentSession.Subscribe(func(ev agent.Event) {
		if err := journal.ObserveEvent(ev); err != nil {
			return
		}
		if ev.Type == agent.EventToolExecutionEnd && ev.IsError && ev.Result != nil {
			txt := textFromBlocks(ev.Result.Content)
			if strings.Contains(txt, "[shell_guard:") && a.auditLedger != nil {
				_, _ = a.auditLedger.Record(sessionID, "shell_guard_blocked", ev.ToolName, "blocked", txt, "shell_guard")
			}
		}
		if ev.Type == agent.EventAgentEnd {
			cp := ev
			managed.endMu.Lock()
			managed.lastEnd = &cp
			managed.endMu.Unlock()
			return
		}
		if ev.Type == agent.EventTurnEnd {
			journal.Emit(broker, "step_end")
		}
		broker.Publish(NewAgentEvent(ev))
	})

	return managed, nil
}

func (m *ManagedSession) wrapStreamFunc(base ai.StreamFunc, sm *session.SessionManager) ai.StreamFunc {
	return func(ctx context.Context, model ai.Model, llmCtx ai.Context, opts *ai.StreamOptions) *ai.EventStream {
		reusing := m.reuseStep.Swap(false)

		allowed, err := m.Journal.ModelAllowed(!reusing)
		if err != nil || !allowed {
			out := ai.NewEventStream(4)
			msg := ai.Message{
				Role:       "assistant",
				Content:    []ai.ContentBlock{},
				StopReason: ai.StopReasonAborted,
				Timestamp:  nowMillis(),
			}
			if err != nil {
				msg.StopReason = ai.StopReasonError
				msg.ErrorMessage = err.Error()
			}
			out.Push(ai.StreamEvent{Type: ai.EventError, Reason: msg.StopReason, Message: &msg})
			out.End(&msg)
			return out
		}

		// Collect bounded optional notes (loop guard, workspace memory, learned memory).
		var notes []ContextNote
		if lgNote, ok := m.Journal.CurrentLoopGuardNote(); ok {
			notes = append(notes, lgNote)
		}
		if m.Memory != nil {
			userPrompt, latest := m.Journal.CurrentUserPrompt()
			q := userPrompt
			if latest != "" {
				q = latest
			}
			if memNote, ok := m.Memory.ContextNote(q, 1024); ok {
				notes = append(notes, memNote)
			}
		}
		if strings.TrimSpace(m.WorkspaceNotes) != "" {
			notes = append(notes, ContextNote{
				Priority: 0,
				Text:     "Workspace notes:\n" + m.WorkspaceNotes,
			})
		}

		if len(notes) > 0 {
			sort.SliceStable(notes, func(i, j int) bool { return notes[i].Priority > notes[j].Priority })
			var blocks []string
			for _, n := range notes {
				if t := strings.TrimSpace(n.Text); t != "" {
					blocks = append(blocks, "<system-reminder>\n"+t+"\n</system-reminder>")
				}
			}
			if len(blocks) > 0 {
				msgs := make([]ai.Message, len(llmCtx.Messages)+1)
				insertAt := len(llmCtx.Messages)
				for i := len(llmCtx.Messages) - 1; i >= 0; i-- {
					if llmCtx.Messages[i].Role == "user" {
						insertAt = i + 1
						break
					}
				}
				copy(msgs[:insertAt], llmCtx.Messages[:insertAt])
				msgs[insertAt] = ai.Message{
					Role:      "user",
					Content:   []ai.ContentBlock{ai.TextBlock(strings.Join(blocks, "\n\n"))},
					Timestamp: nowMillis(),
				}
				copy(msgs[insertAt+1:], llmCtx.Messages[insertAt:])
				llmCtx.Messages = msgs
			}
		}

		if !reusing {
			leaf := sm.LeafID()
			var inboxID *uint64
			var revisedMem *MemoryPlan
			if claimed, rev, ok := m.Journal.ClaimInbox(InboxSteer); ok {
				id := claimed.ID
				inboxID = &id
				revisedMem = rev
			}
			thinking := ai.ThinkingOff
			if opts != nil && opts.Reasoning != "" {
				thinking = opts.Reasoning
			}
			_ = sm.Checkpoint()
			if err := m.Journal.RecordPrepared(leaf, llmCtx.Messages, thinking, nil, inboxID, revisedMem, nil); err != nil {
				out := ai.NewEventStream(4)
				msg := ai.Message{Role: "assistant", StopReason: ai.StopReasonError, ErrorMessage: err.Error(), Timestamp: nowMillis()}
				out.Push(ai.StreamEvent{Type: ai.EventError, Reason: ai.StopReasonError, Message: &msg})
				out.End(&msg)
				return out
			}
			m.Journal.Emit(m.Broker, "step_start")
		}

		dispatched, err := m.Journal.ChargeModelDispatch()
		if err != nil || !dispatched {
			out := ai.NewEventStream(4)
			msg := ai.Message{Role: "assistant", StopReason: ai.StopReasonAborted, Timestamp: nowMillis()}
			if err != nil {
				msg.StopReason = ai.StopReasonError
				msg.ErrorMessage = err.Error()
			}
			out.Push(ai.StreamEvent{Type: ai.EventError, Reason: msg.StopReason, Message: &msg})
			out.End(&msg)
			return out
		}
		m.Journal.Emit(m.Broker, "budget_update")

		inner := base(ctx, model, llmCtx, opts)
		out := ai.NewEventStream(64)
		go func() {
			var finalMsg *ai.Message
			for ev := range inner.Events() {
				if (ev.Type == ai.EventDone || ev.Type == ai.EventError) && ev.Message != nil {
					cp := *ev.Message
					if cp.Timestamp == 0 {
						cp.Timestamp = nowMillis()
					}
					_ = m.Journal.RecordAnswer(cp)
					finalMsg = &cp
					ev.Message = &cp
				}
				out.Push(ev)
			}
			if finalMsg == nil {
				res := inner.Result()
				if res.Timestamp == 0 {
					res.Timestamp = nowMillis()
				}
				_ = m.Journal.RecordAnswer(res)
				finalMsg = &res
			}
			out.End(finalMsg)
		}()
		return out
	}
}

func (m *ManagedSession) buildBeforeToolCallHook(
	hostConfirmSet map[string]struct{},
	confirmSet map[string]struct{},
	cwd string,
) agent.BeforeToolCallHook {
	return func(ctx context.Context, toolCallID, toolName string, args map[string]any) (agent.BeforeToolCallResult, error) {
		// 1. Replay recorded or reconciled receipt without re-executing side effects.
		if saved, ok := m.Journal.SavedResult(toolCallID); ok {
			res := agent.ToolResult{
				Content:           saved.Content,
				Details:           saved.Details,
				StructuredContent: saved.StructuredContent,
				IsError:           saved.IsError,
			}
			return agent.BeforeToolCallResult{
				SkipExecution: true,
				ReplayResult:  &res,
			}, nil
		}

		// 2. Skip if aborted or interrupted.
		if skipRes, ok := m.Journal.SkipToolResult(); ok {
			return agent.BeforeToolCallResult{
				SkipExecution: true,
				ReplayResult:  skipRes,
			}, nil
		}

		// 3. Apply previously saved args if resuming.
		if prevArgs, ok := m.Journal.SavedArgs(toolCallID); ok {
			args = prevArgs
		}

		// 4. Smart / preset-aware HITL approval gate.
		requiresConfirm, scopeKey, risk := EvaluateToolApproval(
			m.GetPermissionMode(),
			hostConfirmSet,
			confirmSet,
			cwd,
			toolName,
			args,
			m.ApprovalGate.IsScopeAllowed,
		)
		if requiresConfirm {
			res, deferred := m.ApprovalGate.Ask(
				ctx,
				"",
				m.Session.SessionID(),
				toolCallID,
				toolName,
				args,
				m.Journal.PauseCh(),
				m.Journal.InterruptCh(),
				scopeKey,
				risk,
			)
			if deferred != "" {
				m.Journal.Defer(toolCallID)
				return agent.BeforeToolCallResult{
					Block:     true,
					Reason:    res.Reason,
					Terminate: true,
				}, nil
			}
			if res.Block {
				return res, nil
			}
			if res.UpdatedArgs != nil {
				args = res.UpdatedArgs
			}
		}

		// 5. Record durable Intent before executing tool.
		isSafe := isSafeReplayTool(toolName)
		_, admitted, err := m.Journal.RecordIntent(toolCallID, toolName, args, isSafe)
		if err != nil {
			return agent.BeforeToolCallResult{
				Block:     true,
				Reason:    err.Error(),
				Terminate: true,
			}, nil
		}
		if !admitted {
			return agent.BeforeToolCallResult{
				Block:     true,
				Reason:    "Tool call deferred by pause, interrupt, or budget ceiling",
				Terminate: true,
			}, nil
		}
		m.Journal.Emit(m.Broker, "budget_update")

		return agent.BeforeToolCallResult{UpdatedArgs: args}, nil
	}
}

func isSafeReplayTool(name string) bool {
	switch name {
	case "read", "ls", "find", "grep", "current_time", "web_search", "web_fetch":
		return true
	default:
		return false
	}
}

// budgetTimeoutTool wraps an agent.Tool to honor per-turn RunBudget.ToolTimeoutMs.
type budgetTimeoutTool struct {
	inner   agent.Tool
	journal *Journal
}

func (t *budgetTimeoutTool) Name() string                      { return t.inner.Name() }
func (t *budgetTimeoutTool) Label() string                     { return t.inner.Label() }
func (t *budgetTimeoutTool) Description() string               { return t.inner.Description() }
func (t *budgetTimeoutTool) Parameters() map[string]any        { return t.inner.Parameters() }
func (t *budgetTimeoutTool) ExecutionMode() agent.ToolExecutionMode { return t.inner.ExecutionMode() }

func (t *budgetTimeoutTool) Execute(ctx context.Context, toolCallID string, args map[string]any, onUpdate agent.ToolUpdateCallback) (agent.ToolResult, error) {
	if limitMs := t.journal.ToolTimeoutMs(nil, false); limitMs != nil && *limitMs > 0 {
		var cancel context.CancelFunc
		ctx, cancel = context.WithTimeout(ctx, time.Duration(*limitMs)*time.Millisecond)
		defer cancel()
	}
	res, err := t.inner.Execute(ctx, toolCallID, args, onUpdate)
	if err != nil && !isSafeReplayTool(t.inner.Name()) && ctx.Err() != nil {
		_ = t.journal.RecordUncertain(toolCallID, err.Error())
	}
	return res, err
}

// CreateSession creates a new persisted session, initializes its journal, and caches it.
func (a *AppState) CreateSession(req CreateSessionRequest) (*ManagedSession, error) {
	sm, err := session.Create(a.config.Cwd, a.config.SessionsDir, true)
	if err != nil {
		return nil, mapSessionError(err)
	}
	if name := strings.TrimSpace(req.Name); name != "" {
		if _, err := sm.AppendSessionInfo(name); err != nil {
			return nil, mapSessionError(err)
		}
	}

	modelOverridden := req.Provider != "" || req.Model != "" || req.API != "" || req.BaseURL != "" ||
		req.ContextWindow != nil || req.MaxTokens != nil
	activeDefault := a.ActiveModel()
	model := ApplyModelOverrides(
		activeDefault,
		req.Provider,
		req.Model,
		req.API,
		req.BaseURL,
		req.ContextWindow,
		req.MaxTokens,
	)
	if modelOverridden {
		if _, err := sm.AppendModelChange(model.Provider, model.ID); err != nil {
			return nil, mapSessionError(err)
		}
	}
	thinkingOverride := req.effectiveThinkingLevel()
	if _, err := sm.AppendThinkingLevelChange(a.config.ResolveThinkingLevel(model, thinkingOverride)); err != nil {
		return nil, mapSessionError(err)
	}

	systemPrompt := a.config.DefaultSystemPrompt
	if req.SystemPrompt != nil {
		systemPrompt = *req.SystemPrompt
	}
	confirmTools := a.config.ConfirmTools
	if req.ConfirmTools != nil {
		confirmTools = req.ConfirmTools
	}

	sessPath := sm.SessionFile()
	journal, err := OpenJournal(sessPath)
	if err != nil {
		_ = session.Delete(sessPath)
		return nil, err
	}

	managed, err := a.buildManagedSession(
		sm,
		journal,
		model,
		systemPrompt,
		confirmTools,
		req.effectivePermissionMode(),
		req.effectiveEnableWebTools(),
		req.effectiveEnableUI(),
		thinkingOverride,
	)
	if err != nil {
		_ = journal.Close()
		_ = session.Delete(sessPath)
		_ = os.Remove(RunLogPath(sessPath))
		return nil, err
	}

	id := managed.Session.SessionID()
	a.sessionsMu.Lock()
	a.sessions[id] = managed
	a.sessionsMu.Unlock()

	_, _ = a.auditLedger.Record(id, "session_created", "", "created", managed.Name(), "api")
	return managed, nil
}

// GetOrOpenSession retrieves a cached session or reopens it cleanly from disk.
func (a *AppState) GetOrOpenSession(id string) (*ManagedSession, error) {
	a.sessionsMu.RLock()
	if existing, ok := a.sessions[id]; ok {
		a.sessionsMu.RUnlock()
		return existing, nil
	}
	a.sessionsMu.RUnlock()

	summaries, err := session.ListSessions(a.config.SessionsDir)
	if err != nil {
		return nil, mapSessionError(err)
	}
	var target *session.SessionSummary
	for i := range summaries {
		if summaries[i].ID == id {
			target = &summaries[i]
			break
		}
	}
	if target == nil {
		return nil, ErrNotFound(fmt.Sprintf("Session '%s' not found", id))
	}

	a.sessionsMu.Lock()
	defer a.sessionsMu.Unlock()
	if existing, ok := a.sessions[id]; ok {
		return existing, nil
	}

	journal, err := OpenJournal(target.Path)
	if err != nil {
		return nil, err
	}
	sm, err := session.Open(target.Path)
	if err != nil {
		_ = journal.Close()
		return nil, mapSessionError(err)
	}
	if sm.Header().RequiresRunLog && journal.Settings() == nil {
		_ = journal.Close()
		return nil, ErrConflict("Missing execution journal. Restore the matching .run.jsonl file before continuing.")
	}

	ctx := sm.BuildSessionContext()
	model := a.config.DefaultModel
	if ctx.Model != nil {
		if ctx.Model.Provider == a.config.DefaultModel.Provider && ctx.Model.ModelID == a.config.DefaultModel.ID {
			model = a.config.DefaultModel
		} else if ctx.Model.Provider == ai.ProviderDeepSeek && a.config.DefaultModel.API == ai.APIAnthropicMessages {
			model = DeepSeekAnthropicModel(ctx.Model.ModelID)
		} else if builtin, ok := ai.FindModel(ctx.Model.Provider, ctx.Model.ModelID); ok {
			model = builtin
		} else {
			model.Provider = ctx.Model.Provider
			model.ID = ctx.Model.ModelID
			model.Name = ctx.Model.ModelID
		}
	}
	var savedThinking *ai.ThinkingLevel
	if ctx.ThinkingLevel != "" && ctx.ThinkingLevel != ai.ThinkingOff {
		th := ctx.ThinkingLevel
		savedThinking = &th
	}

	managed, err := a.buildManagedSession(
		sm,
		journal,
		model,
		a.config.DefaultSystemPrompt,
		a.config.ConfirmTools,
		PermissionLegacy,
		nil,
		false,
		savedThinking,
	)
	if err != nil {
		_ = journal.Close()
		return nil, err
	}
	a.sessions[id] = managed
	return managed, nil
}

// DeleteSession aborts any running turn, releases all file handles cleanly (Windows-safe!),
// and removes .jsonl, .idx.json, .ui.json, .run.jsonl, and session spill directory.
func (a *AppState) DeleteSession(ctx context.Context, id string) error {
	a.sessionsMu.Lock()
	managed, cached := a.sessions[id]
	if cached {
		delete(a.sessions, id)
	}
	a.sessionsMu.Unlock()

	if cached {
		managed.ApprovalGate.CancelAll()
		managed.Session.Abort()
		release := managed.WaitReserve(ctx)
		_ = managed.Session.WaitForIdle(ctx)
		sessPath := managed.Session.SessionFile()
		spillDir := managed.SpillDir
		managed.Close()
		release()

		if sessPath != "" {
			if err := removeSessionFiles(sessPath); err != nil {
				return err
			}
		}
		if spillDir != "" {
			_ = os.RemoveAll(spillDir)
		}
		_, _ = a.auditLedger.Record(id, "session_deleted", "", "deleted", "", "api")
		return nil
	}

	summaries, err := session.ListSessions(a.config.SessionsDir)
	if err != nil {
		return mapSessionError(err)
	}
	var target *session.SessionSummary
	for i := range summaries {
		if summaries[i].ID == id {
			target = &summaries[i]
			break
		}
	}
	if target == nil {
		return ErrNotFound(fmt.Sprintf("Session '%s' not found", id))
	}

	// Verify no external writer holds the journal lock, then close BEFORE unlinking on Windows.
	if j, err := OpenJournal(target.Path); err != nil {
		return err
	} else {
		_ = j.Close()
	}

	if err := removeSessionFiles(target.Path); err != nil {
		return err
	}
	_ = os.RemoveAll(filepath.Join(os.TempDir(), "xgbot-spill", id))
	_, _ = a.auditLedger.Record(id, "session_deleted", "", "deleted", "", "api")
	return nil
}

func removeSessionFiles(sessPath string) error {
	if _, err := os.Stat(sessPath); err == nil {
		if err := session.Delete(sessPath); err != nil {
			return mapSessionError(err)
		}
	}
	for _, p := range []string{
		session.SessionSidecarPath(sessPath),
		UIStatePath(sessPath),
		RunLogPath(sessPath),
	} {
		if err := os.Remove(p); err != nil && !errors.Is(err, os.ErrNotExist) {
			return ErrInternal(err.Error())
		}
	}
	return nil
}
