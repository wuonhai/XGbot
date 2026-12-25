package server

import (
	"context"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"sort"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/wuonhai/XGbot/internal/agent"
	"github.com/wuonhai/XGbot/internal/ai"
	"github.com/wuonhai/XGbot/internal/session"
	"github.com/wuonhai/XGbot/internal/store"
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
	brief          *TaskBrief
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
	app             *AppState
	classifyTopics  func(context.Context, ai.Context) ai.Message
	WorkspaceNotes  string
	Journal         *Journal
	EnableUI        bool
	EnableWebTools  bool
	Broker          *EventBroker
	Session         *session.AgentSession
	ApprovalGate    *ApprovalGate
	TaintGuard      *SessionTaintGuard
	ConfirmTools    []string
	SpillDir        string
	SubagentReports *session.SubagentReportCollector
	AuditLedger     *AuditLedger

	opMu    sync.Mutex
	opBusy  bool
	endMu   sync.Mutex
	lastEnd *agent.Event
	unsub   func()
	replay  atomic.Pointer[StepRecovery]
}

// GetPermissionMode returns the current session's active permission mode safely.
func (m *ManagedSession) GetPermissionMode() PermissionMode {
	return m.Journal.Settings().PermissionMode
}

// SetPermissionMode updates the active permission mode for this session at runtime.
func (m *ManagedSession) SetPermissionMode(mode PermissionMode) error {
	j := m.Journal
	j.mu.Lock()
	defer j.mu.Unlock()
	if j.h.settings.PermissionMode == mode {
		return nil
	}
	if err := j.appendLocked(journalRecord{Event: "permission_mode", PermissionMode: mode}, true); err != nil {
		return err
	}
	m.ApprovalGate.mu.Lock()
	clear(m.ApprovalGate.allowedScopes)
	m.ApprovalGate.mu.Unlock()
	return nil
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
// Returns ctx.Err() without taking ownership if ctx is canceled before the session becomes idle.
func (m *ManagedSession) WaitReserve(ctx context.Context) (func(), error) {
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
			}, nil
		}
		m.opMu.Unlock()
		select {
		case <-ctx.Done():
			return nil, ctx.Err()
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
	config         ServerConfig
	memoryNotes    *MemoryNoteStore
	providers      *ProviderStore
	extensions     []ExtensionInfo
	skillsResult   session.LoadSkillsResult
	auditLedger    *AuditLedger
	dreamMu        sync.Mutex
	dreamRunning   atomic.Bool
	lastActivityMs atomic.Int64

	sessionsMu sync.RWMutex
	sessions   map[string]*ManagedSession
	timelineMu sync.Mutex
	scheduler  scheduleRunner
	mcp        []*mcpHub

	lazyStore   *store.LazyStore
	bgGate      *BackgroundGate
	connectors  *ConnectorRegistry
	rules       *CustomRuleStore
	healthCache atomic.Pointer[[]byte]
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

	var hubs []*mcpHub
	if cfg.MCPConfig != "" && cfg.ToolsMode != ToolsModeNone {
		var err error
		hubs, err = loadMCP(cfg.MCPConfig, cfg.Cwd)
		if err != nil {
			return nil, err
		}
	}

	dbPath := cfg.DBPath
	if strings.TrimSpace(dbPath) == "" {
		dbPath = filepath.Join(filepath.Dir(cfg.SessionsDir), "xgbot.db")
	}
	lazyStore := store.NewLazyStore(dbPath)

	var memNotes *MemoryNoteStore
	var exts []ExtensionInfo
	if cfg.MemoryEnabled {
		mn, err := OpenMemoryNoteStore(cfg.SessionsDir)
		if err != nil {
			return nil, err
		}
		mn.SetStore(lazyStore)
		if len(mn.ListTopics()) > 0 {
			mn.SyncFTS()
		}
		memNotes = mn
		exts = append(exts, ExtensionInfo{
			Name:         "learned-memory",
			Version:      "2",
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

	app := &AppState{
		mcp:          hubs,
		config:       cfg,
		memoryNotes:  memNotes,
		providers:    providers,
		extensions:   exts,
		skillsResult: skillsRes,
		auditLedger:  auditLedger,
		sessions:     make(map[string]*ManagedSession),
		lazyStore:    lazyStore,
		connectors:   NewConnectorRegistry(cfg.SessionsDir),
		rules:        NewCustomRuleStore(cfg.SessionsDir),
	}
	app.bgGate = NewBackgroundGate(MaxConcurrentBackgroundTasks, DefaultNotifyCoalesceWindow, app.flushBackgroundNotices)
	return app, nil
}

func (a *AppState) flushBackgroundNotices(batch []BackgroundNotice) {
	if len(batch) == 0 {
		return
	}
	ev := NewLifecycleEvent("background_notices", map[string]any{
		"notices": batch,
		"count":   len(batch),
	})
	a.sessionsMu.RLock()
	for _, m := range a.sessions {
		if m != nil && m.Broker != nil {
			h := m.Session.SessionManager().Header()
			if h.TimelineID != "" && h.TaskID == "" {
				m.Broker.Publish(ev)
			}
		}
	}
	a.sessionsMu.RUnlock()
}

// Close releases all open session journals, background gate timers, and the SQLite WAL store.
func (a *AppState) Close() {
	a.scheduler.stop()
	if a.bgGate != nil {
		a.bgGate.Close()
	}
	a.sessionsMu.Lock()
	for id, m := range a.sessions {
		m.Close()
		delete(a.sessions, id)
	}
	a.sessionsMu.Unlock()
	if a.lazyStore != nil {
		_ = a.lazyStore.Close()
	}
}

func (a *AppState) Config() ServerConfig                   { return a.config }
func (a *AppState) Providers() *ProviderStore              { return a.providers }
func (a *AppState) Connectors() *ConnectorRegistry         { return a.connectors }
func (a *AppState) Rules() *CustomRuleStore                { return a.rules }
func (a *AppState) ActiveModel() ai.Model                  { return a.providers.ActiveModel() }
func (a *AppState) SkillsResult() session.LoadSkillsResult { return a.skillsResult }
func (a *AppState) AuditLedger() *AuditLedger              { return a.auditLedger }
func (a *AppState) Extensions() []ExtensionInfo            { return a.extensions }
func (a *AppState) Store() *store.LazyStore                { return a.lazyStore }
func (a *AppState) BackgroundGate() *BackgroundGate        { return a.bgGate }

// CachedHealthJSON returns pre-serialized /health JSON bytes (built once and invalidated on provider mutation).
func (a *AppState) CachedHealthJSON() []byte {
	if p := a.healthCache.Load(); p != nil {
		return *p
	}
	b := buildHealthJSON(a)
	a.healthCache.Store(&b)
	return b
}

// InvalidateHealthCache clears the cached /health JSON payload after provider/config updates.
func (a *AppState) InvalidateHealthCache() {
	a.healthCache.Store(nil)
}

func (a *AppState) MemoryNotes() (*MemoryNoteStore, error) {
	if a.memoryNotes == nil {
		return nil, ErrNotFound("Learned memory disabled")
	}
	return a.memoryNotes, nil
}

// ResolveAPIKey delegates to ProviderStore for dynamic runtime resolution.
func (a *AppState) ResolveAPIKey(provider, baseURL string) (string, bool) {
	return a.providers.ResolveAPIKey(provider, baseURL)
}

// ResolveModelForRole resolves (model, thinking, apiKey) for one of the 3 model orchestration tiers:
//   - main:   session's primary model (preserves prompt cache)
//   - fast:   optional cheap/fast slot (falls back strictly to parent/main + ThinkingLow, never cross-provider leaks)
//   - strong: optional advisor/heavy specialist slot (falls back strictly to parent/main + ThinkingHigh)
func (a *AppState) ResolveModelForRole(role ModelRole, parentModel ai.Model, parentThinking ai.ThinkingLevel) ResolvedModelRoute {
	if parentModel.ID == "" {
		parentModel = a.ActiveModel()
	}
	if parentThinking == "" {
		parentThinking = a.config.ResolveThinkingLevel(parentModel, nil)
	}
	clampThinking := func(m ai.Model, lvl ai.ThinkingLevel) ai.ThinkingLevel {
		if !m.Reasoning {
			return ai.ThinkingOff
		}
		return lvl
	}

	switch role {
	case ModelRoleFast:
		if m, key, ok := a.providers.RoleModel(ModelRoleFast); ok {
			if key == "" {
				key, _ = a.ResolveAPIKey(m.Provider, m.BaseURL)
			}
			return ResolvedModelRoute{
				Role:     ModelRoleFast,
				Model:    m,
				Thinking: clampThinking(m, ai.ThinkingLow),
				APIKey:   key,
			}
		}
		key, _ := a.ResolveAPIKey(parentModel.Provider, parentModel.BaseURL)
		lvl := ai.ThinkingLow
		if parentThinking == ai.ThinkingOff {
			lvl = ai.ThinkingOff
		}
		return ResolvedModelRoute{
			Role:     ModelRoleFast,
			Model:    parentModel,
			Thinking: clampThinking(parentModel, lvl),
			APIKey:   key,
		}

	case ModelRoleStrong:
		if m, key, ok := a.providers.RoleModel(ModelRoleStrong); ok {
			if key == "" {
				key, _ = a.ResolveAPIKey(m.Provider, m.BaseURL)
			}
			return ResolvedModelRoute{
				Role:     ModelRoleStrong,
				Model:    m,
				Thinking: clampThinking(m, ai.ThinkingHigh),
				APIKey:   key,
			}
		}
		key, _ := a.ResolveAPIKey(parentModel.Provider, parentModel.BaseURL)
		lvl := ai.ThinkingHigh
		if parentThinking == ai.ThinkingMax || parentThinking == ai.ThinkingXhigh {
			lvl = parentThinking
		}
		return ResolvedModelRoute{
			Role:     ModelRoleStrong,
			Model:    parentModel,
			Thinking: clampThinking(parentModel, lvl),
			APIKey:   key,
		}

	default:
		key, _ := a.ResolveAPIKey(parentModel.Provider, parentModel.BaseURL)
		return ResolvedModelRoute{
			Role:     ModelRoleMain,
			Model:    parentModel,
			Thinking: clampThinking(parentModel, parentThinking),
			APIKey:   key,
		}
	}
}

// ResolveBackgroundFastModel returns the configured fast model (or fallback) with ThinkingOff
// for ultra-cheap background utility tasks (compaction, dreaming, topic classification).
func (a *AppState) ResolveBackgroundFastModel(fallback ai.Model) (ai.Model, ai.ThinkingLevel, string) {
	route := a.ResolveModelForRole(ModelRoleFast, fallback, ai.ThinkingOff)
	return route.Model, ai.ThinkingOff, route.APIKey
}

func (a *AppState) subagentModelResolver(mode session.SubagentMode, parentModel ai.Model) ai.Model {
	switch mode {
	case session.SubagentModeFast:
		return a.ResolveModelForRole(ModelRoleFast, parentModel, a.config.DefaultThinkingLevel).Model
	case session.SubagentModeStrong, session.SubagentModeDeep:
		return a.ResolveModelForRole(ModelRoleStrong, parentModel, a.config.DefaultThinkingLevel).Model
	default:
		return parentModel
	}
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

// BuildBaseTools returns sorted parent tools (including subagent & advisor when registered) using runtime web credentials.
func (a *AppState) BuildBaseTools() []agent.Tool {
	webCfg := a.ResolveWebToolsConfig()
	list := a.config.BuildChildBaseToolsWithWeb(nil, webCfg)
	if a.config.SubagentRegistry != nil && len(a.config.SubagentRegistry.Names()) > 0 {
		activeModel := a.ActiveModel()
		thinking := a.config.ResolveThinkingLevel(activeModel, nil)
		apiKey, _ := a.ResolveAPIKey(activeModel.Provider, activeModel.BaseURL)
		comp := a.config.Compaction
		resolver := a.config.SubagentModelResolver
		if resolver == nil {
			resolver = a.subagentModelResolver
		}
		sub := session.NewSubagentTool(session.SubagentToolConfig{
			Cwd:                 a.config.Cwd,
			ParentModel:         activeModel,
			ParentThinkingLevel: thinking,
			Registry:            a.config.SubagentRegistry,
			BaseTools:           list,
			Compaction:          &comp,
			StreamFn:            a.config.StreamFn,
			APIKey:              apiKey,
			ModelResolver:       resolver,
			CurrentDepth:        0,
			MaxDepth:            session.DefaultSubagentMaxDepth,
		})
		list = tools.SortTools(append(list, sub))
	}
	if a.config.ToolsMode != ToolsModeNone {
		list = append(list, tools.CreateAskUserTool())
		list = append(list, tools.CreateSearchTranscriptsToolWithStore(a.config.SessionsDir, a.lazyStore))
		list = append(list, session.NewAdvisorTool(session.AdvisorToolConfig{
			ParentModel:         a.ActiveModel(),
			ParentThinkingLevel: a.config.DefaultThinkingLevel,
			StreamFn:            a.config.StreamFn,
		}))
		if a.memoryNotes != nil {
			list = append(list, CreateMemoryReadTool(a.memoryNotes), CreateMemoryRememberTool(a.memoryNotes, ""))
		}
		list = tools.SortTools(list)
	}
	return list
}

// ListSessions returns all persisted session summaries directly from SQLite WAL.
func (a *AppState) ListSessions() ([]session.SessionSummary, error) {
	st, err := a.lazyStore.Get()
	if err != nil {
		return nil, ErrInternal(fmt.Sprintf("store: %v", err))
	}
	items, err := session.ListSessionsInStore(st)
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
	brief *TaskBrief,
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
	h := sm.Header()
	broker.timelineID, broker.taskID, broker.sessionID = h.TimelineID, h.TaskID, sessionID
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
		if a.memoryNotes != nil && !strings.Contains(systemPrompt, "<workspace_memory>") {
			if memBlock := a.memoryNotes.FormatSessionMemoryBlock(); memBlock != "" {
				if strings.TrimSpace(systemPrompt) == "" {
					systemPrompt = memBlock
				} else {
					systemPrompt = systemPrompt + "\n\n" + memBlock
				}
			}
		}
		if err := sm.Checkpoint(); err != nil {
			return nil, mapSessionError(err)
		}
		if err := journal.Initialize(JournalSettings{
			Brief:          brief,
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

	// Session-scoped L1 spill directory strictly inside OS temp dir, composed with secret output redaction.
	spillDir := filepath.Join(os.TempDir(), "xgbot-spill", sessionID)
	baseSpillHook := a.afterToolRedactHook(session.NewSpillPolicy(spillDir).AfterToolCallHook())

	allSkills := a.skillsResult.Skills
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
	managed := &ManagedSession{
		app:             a,
		WorkspaceNotes:  a.config.WorkspaceNotes,
		Journal:         journal,
		EnableUI:        enableUI,
		EnableWebTools:  webEnabled,
		Broker:          broker,
		ApprovalGate:    approvalGate,
		TaintGuard:      NewSessionTaintGuard(),
		ConfirmTools:    mergedConfirm,
		SpillDir:        spillDir,
		SubagentReports: subagentReports,
		AuditLedger:     a.auditLedger,
	}
	spillHook := func(ctx context.Context, toolCallID, toolName string, args map[string]any, res agent.ToolResult, durationMs int64) (agent.AfterToolCallResult, error) {
		if managed.TaintGuard != nil {
			connectors, _ := a.ListConnectors()
			capRes := ResolveToolCapability(connectors, toolName)
			managed.TaintGuard.ObserveToolRead(toolName, capRes, args)
		}
		return baseSpillHook(ctx, toolCallID, toolName, args, res, durationMs)
	}
	baseStream := a.config.StreamFn
	if baseStream == nil {
		baseStream = ai.Stream
	}
	if a.config.SubagentRegistry != nil && len(a.config.SubagentRegistry.Names()) > 0 {
		comp := a.config.Compaction
		resolver := a.config.SubagentModelResolver
		if resolver == nil {
			resolver = a.subagentModelResolver
		}
		sub := session.NewSubagentTool(session.SubagentToolConfig{
			Cwd:                 a.config.Cwd,
			ParentModel:         model,
			ParentThinkingLevel: effectiveThinking,
			Registry:            a.config.SubagentRegistry,
			BaseTools:           parentTools,
			SkillPool:           allSkills,
			BeforeToolCall:      managed.childGate(hostConfirmSet, confirmSet),
			Compaction:          &comp,
			AfterToolCall:       spillHook,
			StreamFn:            managed.childStream(baseStream),
			APIKey:              initialAPIKey,
			GetAPIKey: func(_ context.Context, provider string) string {
				if k, ok := a.providers.ResolveAPIKey(provider, ""); ok {
					return k
				}
				return dynamicGetAPIKey(context.Background(), provider)
			},
			StreamOptions: &ai.StreamOptions{
				CacheRetention: a.config.CacheRetention,
				Reasoning:      effectiveThinking,
			},
			ModelResolver: resolver,
			Reports:       subagentReports,
			CurrentDepth:  0,
			MaxDepth:      session.DefaultSubagentMaxDepth,
		})
		parentTools = tools.SortTools(append(parentTools, sub))
	}
	if a.config.ToolsMode != ToolsModeNone {
		parentTools = append(parentTools, tools.CreateAskUserTool())
		parentTools = append(parentTools, tools.CreateSearchTranscriptsToolWithStore(a.config.SessionsDir, a.lazyStore))
		parentTools = append(parentTools, session.NewAdvisorTool(session.AdvisorToolConfig{
			ParentModel:         model,
			ParentThinkingLevel: effectiveThinking,
			StreamFn:            baseStream,
			CacheRetention:      a.config.CacheRetention,
			ResolveModel: func(_ context.Context, pm ai.Model, pt ai.ThinkingLevel) (ai.Model, ai.ThinkingLevel, string) {
				r := a.ResolveModelForRole(ModelRoleStrong, pm, pt)
				return r.Model, r.Thinking, r.APIKey
			},
		}))
		if a.memoryNotes != nil {
			parentTools = append(parentTools, CreateMemoryReadTool(a.memoryNotes), CreateMemoryRememberTool(a.memoryNotes, sessionID))
		}
		parentTools = tools.SortTools(parentTools)
	}

	for _, h := range a.mcp {
		parentTools = append(parentTools, h)
	}
	// Wrap tools with budget timeout enforcement.
	wrappedTools := make([]agent.Tool, len(parentTools))
	for i, t := range parentTools {
		wrappedTools[i] = &budgetTimeoutTool{inner: t, journal: journal}
	}

	var compactHistory session.HistoryCompactor
	if h.TimelineID != "" && h.TaskID == "" {
		compactHistory = managed.compactTopics
		managed.classifyTopics = func(ctx context.Context, input ai.Context) ai.Message {
			fastModel, fastThink, fastKey := a.ResolveBackgroundFastModel(model)
			opts := &ai.StreamOptions{APIKey: fastKey, SessionID: sessionID, Reasoning: fastThink}
			return baseStream(ctx, fastModel, input, opts).Result()
		}
	}
	streamFn := managed.wrapStreamFunc(baseStream, sm)
	beforeToolCall := managed.buildBeforeToolCallHook(hostConfirmSet, confirmSet, a.config.Cwd)

	comp := a.config.Compaction
	agentSession, err := session.NewAgentSessionWithExternalLoopGuard(session.AgentSessionConfig{
		Model:            model,
		SystemPrompt:     systemPrompt,
		ThinkingLevel:    effectiveThinking,
		Tools:            wrappedTools,
		SessionManager:   sm,
		Compaction:       &comp,
		StreamFn:         streamFn,
		HasPreparedInput: func() bool { return managed.replay.Load() != nil },
		CompactHistory:   compactHistory,
		CompactionStreamFn: func(ctx context.Context, curModel ai.Model, input ai.Context, opts *ai.StreamOptions) *ai.EventStream {
			if _, err := managed.applyBot(&input); err != nil {
				return stoppedStream(err)
			}
			if ok, err := journal.chargeCompaction(); err != nil || !ok {
				return stoppedStream(err)
			}
			fastModel, fastThink, fastKey := a.ResolveBackgroundFastModel(curModel)
			var cOpts ai.StreamOptions
			if opts != nil {
				cOpts = *opts
			}
			cOpts.Reasoning = fastThink
			if fastKey != "" {
				cOpts.APIKey = fastKey
			}
			return baseStream(ctx, fastModel, input, &cOpts)
		},
		APIKey:    initialAPIKey,
		GetAPIKey: dynamicGetAPIKey,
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
			userPrompt, latest := journal.CurrentUserPrompt()
			q := userPrompt
			if latest != "" {
				q = latest
			}
			var assistText string
			for i := len(ev.Messages) - 1; i >= 0; i-- {
				if ev.Messages[i].Role == "assistant" {
					if txt := strings.TrimSpace(ev.Messages[i].PlainText()); txt != "" {
						assistText = txt
						break
					}
				}
			}
			a.ScheduleTurnCapture(sessionID, q, assistText)
			return
		}
		if ev.Type == agent.EventTurnEnd {
			a.lastActivityMs.Store(nowMillis())
			journal.Emit(broker, "step_end")
		}
		broker.Publish(NewAgentEvent(ev))
	})

	return managed, nil
}

func (m *ManagedSession) wrapStreamFunc(base ai.StreamFunc, sm *session.SessionManager) ai.StreamFunc {
	return func(ctx context.Context, model ai.Model, llmCtx ai.Context, opts *ai.StreamOptions) *ai.EventStream {
		replay := m.replay.Swap(nil)
		if replay != nil && replay.Answer != nil {
			// Feed the original calls through the normal receipt and permission
			// hooks. There is no new provider dispatch or model budget charge.
			out := ai.NewEventStream(1)
			msg := replay.Answer.Clone()
			out.Push(ai.StreamEvent{Type: ai.EventDone, Reason: msg.StopReason, Message: &msg})
			out.End(&msg)
			return out
		}

		allowed, err := m.Journal.ModelAllowed(replay == nil)
		if err != nil || !allowed {
			return stoppedStream(err)
		}

		if replay != nil {
			llmCtx.Messages = replay.Messages
			if env := replay.environment; env != nil {
				llmCtx.SystemPrompt, llmCtx.Tools = env.SystemPrompt, env.Tools
			}
			if opts != nil {
				opts.Reasoning = replay.Thinking
			}
		} else {
			var skillNames []string
			if skillNames, err = m.applyBot(&llmCtx); err != nil {
				return stoppedStream(err)
			}
			var note *TaskBrief
			report := make(map[string]any)
			if m.classifyTopics != nil {
				note, err = m.recallTopic(ctx, &llmCtx, report)
				if err != nil {
					return stoppedStream(err)
				}
			} else if cfg := m.Journal.Settings(); cfg != nil {
				note = cfg.Brief
			}
			var presNote *ContextNote
			if m.EnableUI {
				userPrompt, latest := m.Journal.CurrentUserPrompt()
				q := userPrompt
				if latest != "" {
					q = latest
				}
				if plan := ClassifyPresentation(q, true); plan.Renderer != "text" {
					report["presentation"] = map[string]any{
						"renderer":      plan.Renderer,
						"visualization": plan.Visualization,
					}
					if plan.Note != "" {
						presNote = &ContextNote{Priority: 5, Text: plan.Note}
					}
				}
			}
			m.addContextNotes(&llmCtx, note, presNote)
			if note != nil {
				report["topicId"], report["topicRevision"], report["chatSessionId"] = note.TopicID, note.Revision, note.ChatSessionID
			}
			if len(report) == 0 {
				report = nil
			}
			leaf := sm.LeafID()
			var inboxID *uint64
			if claimed, ok := m.Journal.ClaimInbox(InboxSteer); ok {
				id := claimed.ID
				inboxID = &id
				wrapMidTurnSteer(&llmCtx, claimed)
			}
			thinking := ai.ThinkingOff
			if opts != nil && opts.Reasoning != "" {
				thinking = opts.Reasoning
			}
			err := sm.Checkpoint()
			if err == nil {
				err = m.Journal.RecordPrepared(leaf, llmCtx, thinking, nil, inboxID, report, skillNames...)
			}
			if err != nil {
				return stoppedStream(err)
			}
			m.Journal.Emit(m.Broker, "step_start")
		}

		return m.dispatch(ctx, model, llmCtx, opts, base)
	}
}

// wrapMidTurnSteer wraps an in-flight steer/interrupt user message in a transient
// <system-reminder> for the model only, keeping the persisted user transcript clean.
func wrapMidTurnSteer(llmCtx *ai.Context, claimed *InboxItem) {
	if claimed == nil || strings.TrimSpace(claimed.Message) == "" {
		return
	}
	const openTag = "<system-reminder>\nThe user sent a new message while you were working:\n"
	const closeTag = "\n\nAddress the message above as you continue this turn.\n</system-reminder>"
	for i := len(llmCtx.Messages) - 1; i >= 0; i-- {
		msg := llmCtx.Messages[i]
		if msg.Role != "user" {
			continue
		}
		text := msg.PlainText()
		if text != claimed.Message || strings.HasPrefix(text, openTag) {
			continue
		}
		msgs := slices.Clone(llmCtx.Messages)
		cp := msg.Clone()
		cp.Content = []ai.ContentBlock{ai.TextBlock(openTag + text + closeTag)}
		msgs[i] = cp
		llmCtx.Messages = msgs
		return
	}
}

func (m *ManagedSession) addContextNotes(llmCtx *ai.Context, brief *TaskBrief, extra ...*ContextNote) {
	var notes []ContextNote
	if brief != nil {
		notes = append(notes, brief.note())
	}
	for _, n := range extra {
		if n != nil && strings.TrimSpace(n.Text) != "" {
			notes = append(notes, *n)
		}
	}
	if lgNote, ok := m.Journal.CurrentLoopGuardNote(); ok {
		notes = append(notes, lgNote)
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
}

func stoppedStream(err error) *ai.EventStream {
	out := ai.NewEventStream(1)
	msg := ai.Message{Role: "assistant", StopReason: ai.StopReasonAborted, Timestamp: nowMillis()}
	if err != nil {
		msg.StopReason = ai.StopReasonError
		msg.ErrorMessage = err.Error()
	}
	out.Push(ai.StreamEvent{Type: ai.EventError, Reason: msg.StopReason, Message: &msg})
	out.End(&msg)
	return out
}

func (m *ManagedSession) dispatch(ctx context.Context, model ai.Model, llmCtx ai.Context, opts *ai.StreamOptions, base ai.StreamFunc) *ai.EventStream {
	dispatched, err := m.Journal.ChargeModelDispatch()
	if err != nil || !dispatched {
		return stoppedStream(err)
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

		// 3b. Hard storage fence: never allow Bot tools to access XGbot credential/config files.
		if p, ok := args["path"].(string); ok && IsProtectedStoragePath(cwd, m.app.config.SessionsDir, p) {
			return agent.BeforeToolCallResult{Block: true, Reason: "Access to protected XGbot credential/config storage is blocked"}, nil
		}
		if cmd := extractCommandArg(args); cmd != "" && CommandTargetsProtectedStorage(cmd) {
			return agent.BeforeToolCallResult{Block: true, Reason: "Shell access to protected XGbot credential/config storage is blocked"}, nil
		}

		// 4. Capability-based connector isolation + smooth-by-default high-risk/taint/rule HITL gate.
		policy, err := m.policy()
		if err != nil || policy.denied(toolName) {
			return agent.BeforeToolCallResult{Block: true, Reason: botRevoked}, nil
		}
		connectors, _ := m.app.ListConnectors()
		dec := policy.approvalWithGuard(hostConfirmSet, confirmSet, cwd, toolName, args, m.ApprovalGate.IsScopeAllowed, connectors, m.TaintGuard, m.app.rules)
		if dec.Blocked {
			return agent.BeforeToolCallResult{Block: true, Reason: dec.BlockReason}, nil
		}
		requiresConfirm := dec.NeedsApproval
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
				dec.ScopeKey,
				dec.Risk,
				dec.Reason,
				dec.ConnectorName,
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

		// 5. Record durable Intent before executing tool (re-verify no mid-flight policy tightening).
		policy, err = m.policy()
		connectors, _ = m.app.ListConnectors()
		recheck := policy.approvalWithGuard(hostConfirmSet, confirmSet, cwd, toolName, args, m.ApprovalGate.IsScopeAllowed, connectors, m.TaintGuard, m.app.rules)
		if err != nil || policy.denied(toolName) || recheck.Blocked || (recheck.NeedsApproval && !requiresConfirm) {
			reason := botRevoked
			if recheck.Blocked && recheck.BlockReason != "" {
				reason = recheck.BlockReason
			}
			return agent.BeforeToolCallResult{Block: true, Reason: reason}, nil
		}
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
	case "read", "ls", "find", "grep", "current_time", "web_search", "web_fetch", "ask_user", "search_transcripts", "memory_read":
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

func (t *budgetTimeoutTool) Name() string                           { return t.inner.Name() }
func (t *budgetTimeoutTool) Label() string                          { return t.inner.Label() }
func (t *budgetTimeoutTool) Description() string                    { return t.inner.Description() }
func (t *budgetTimeoutTool) Parameters() map[string]any             { return t.inner.Parameters() }
func (t *budgetTimeoutTool) ExecutionMode() agent.ToolExecutionMode { return t.inner.ExecutionMode() }

func (t *budgetTimeoutTool) Execute(ctx context.Context, toolCallID string, args map[string]any, onUpdate agent.ToolUpdateCallback) (agent.ToolResult, error) {
	if limitMs := t.journal.ToolTimeoutMs(nil, false); limitMs != nil && *limitMs > 0 {
		var cancel context.CancelFunc
		ctx, cancel = context.WithTimeout(ctx, time.Duration(*limitMs)*time.Millisecond)
		defer cancel()
	}
	res, err := t.inner.Execute(ctx, toolCallID, args, onUpdate)
	if errors.Is(err, errMCPUncertain) || err != nil && !isSafeReplayTool(t.inner.Name()) && ctx.Err() != nil {
		_ = t.journal.RecordUncertain(toolCallID, err.Error())
	}
	return res, err
}

// CreateSession creates a new persisted session, initializes its journal, and caches it.
func (a *AppState) CreateSession(req CreateSessionRequest) (*ManagedSession, error) {
	return a.createSession(req, session.TimelineBinding{})
}

func (a *AppState) createSession(req CreateSessionRequest, binding session.TimelineBinding) (*ManagedSession, error) {
	st, err := a.lazyStore.Get()
	if err != nil {
		return nil, ErrInternal(fmt.Sprintf("store: %v", err))
	}
	sm, err := session.CreateInStore(st, a.config.Cwd, true, binding)
	if err != nil {
		return nil, mapSessionError(err)
	}
	if name := strings.TrimSpace(req.Name); name != "" {
		if _, err := sm.AppendSessionInfo(name); err != nil {
			_ = session.DeleteInStore(st, sm.SessionID())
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
			_ = session.DeleteInStore(st, sm.SessionID())
			return nil, mapSessionError(err)
		}
	}
	thinkingOverride := req.effectiveThinkingLevel()
	if _, err := sm.AppendThinkingLevelChange(a.config.ResolveThinkingLevel(model, thinkingOverride)); err != nil {
		_ = session.DeleteInStore(st, sm.SessionID())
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

	journal, err := OpenJournalInStore(st, sm.SessionID())
	if err != nil {
		_ = session.DeleteInStore(st, sm.SessionID())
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
		req.brief,
	)
	if err != nil {
		_ = journal.Close()
		_ = session.DeleteInStore(st, sm.SessionID())
		return nil, err
	}

	id := managed.Session.SessionID()
	a.sessionsMu.Lock()
	a.sessions[id] = managed
	a.sessionsMu.Unlock()

	_, _ = a.auditLedger.Record(id, "session_created", "", "created", managed.Name(), "api")
	if binding.TaskID == "" {
		a.MaybeStartConsolidation("startup")
	}
	return managed, nil
}

// GetOrOpenSession retrieves a cached session or reopens it cleanly from SQLite WAL.
func (a *AppState) GetOrOpenSession(id string) (*ManagedSession, error) {
	a.sessionsMu.RLock()
	if existing, ok := a.sessions[id]; ok {
		a.sessionsMu.RUnlock()
		return existing, nil
	}
	a.sessionsMu.RUnlock()

	st, err := a.lazyStore.Get()
	if err != nil {
		return nil, ErrInternal(fmt.Sprintf("store: %v", err))
	}
	meta, err := st.GetSession(id)
	if err != nil {
		return nil, ErrInternal(fmt.Sprintf("store: %v", err))
	}
	if meta == nil {
		return nil, ErrNotFound(fmt.Sprintf("Session '%s' not found", id))
	}

	a.sessionsMu.Lock()
	defer a.sessionsMu.Unlock()
	if existing, ok := a.sessions[id]; ok {
		return existing, nil
	}

	journal, err := OpenJournalInStore(st, id)
	if err != nil {
		return nil, err
	}
	sm, err := session.OpenInStore(st, id)
	if err != nil {
		_ = journal.Close()
		return nil, mapSessionError(err)
	}
	if sm.Header().RequiresRunLog && journal.Settings() == nil {
		_ = journal.Close()
		return nil, ErrConflict("Missing execution journal records for this session.")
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
		nil,
	)
	if err != nil {
		_ = journal.Close()
		return nil, err
	}
	a.sessions[id] = managed
	return managed, nil
}

// DeleteSession aborts any running turn, releases resources cleanly,
// and atomically deletes the session, its entries, journal records, FTS index, and spill directory.
func (a *AppState) DeleteSession(ctx context.Context, id string) error {
	unlock, err := a.lockTimeline()
	if err != nil {
		return err
	}
	view, err := a.readTimeline()
	if err != nil {
		unlock()
		return err
	}
	if id == view.ChatSessionID && len(view.Tasks) > 0 {
		unlock()
		return ErrConflict("Cannot delete timeline chat while it still has tasks")
	}
	if view.ID != "" {
		file, err := a.readSchedules()
		if err != nil {
			unlock()
			return err
		}
		for _, job := range file.Jobs {
			if id == view.ChatSessionID {
				unlock()
				return ErrConflict("Remove the timeline schedules before deleting the main chat")
			}
			if job.PendingAt != 0 {
				if task, ok := view.task(job.binding().TaskID); ok && task.SessionID == id {
					unlock()
					return ErrConflict("Schedule occurrence is being dispatched")
				}
			}
		}
	}
	a.sessionsMu.Lock()
	managed, cached := a.sessions[id]
	if cached {
		delete(a.sessions, id)
	}
	a.sessionsMu.Unlock()

	if cached {
		// Release the workspace-wide timeline lock BEFORE waiting for a slow tool
		// or provider abort, so deleting one session never stalls unrelated requests.
		unlock()
		managed.ApprovalGate.CancelAll()
		managed.Session.Abort()
		release, err := managed.WaitReserve(ctx)
		if err != nil {
			a.sessionsMu.Lock()
			if _, exists := a.sessions[id]; !exists {
				a.sessions[id] = managed
			}
			a.sessionsMu.Unlock()
			return ErrConflict("Session is busy; delete canceled before active run finished")
		}
		if err := managed.Session.WaitForIdle(ctx); err != nil {
			release()
			a.sessionsMu.Lock()
			if _, exists := a.sessions[id]; !exists {
				a.sessions[id] = managed
			}
			a.sessionsMu.Unlock()
			return ErrConflict("Session is busy; delete canceled before active run finished")
		}
		spillDir := managed.SpillDir
		managed.Close()
		release()

		st, err := a.lazyStore.Get()
		if err != nil {
			return ErrInternal(fmt.Sprintf("store: %v", err))
		}
		if err := session.DeleteInStore(st, id); err != nil {
			return mapSessionError(err)
		}
		if spillDir != "" {
			_ = os.RemoveAll(spillDir)
		}
		_, _ = a.auditLedger.Record(id, "session_deleted", "", "deleted", "", "api")
		return nil
	}
	defer unlock()

	st, err := a.lazyStore.Get()
	if err != nil {
		return ErrInternal(fmt.Sprintf("store: %v", err))
	}
	meta, err := st.GetSession(id)
	if err != nil {
		return ErrInternal(fmt.Sprintf("store: %v", err))
	}
	if meta == nil {
		return ErrNotFound(fmt.Sprintf("Session '%s' not found", id))
	}

	if err := session.DeleteInStore(st, id); err != nil {
		return mapSessionError(err)
	}
	_ = os.RemoveAll(filepath.Join(os.TempDir(), "xgbot-spill", id))
	_, _ = a.auditLedger.Record(id, "session_deleted", "", "deleted", "", "api")
	return nil
}
