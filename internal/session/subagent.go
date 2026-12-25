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
	SubagentToolName        = "subagent"
	DefaultSubagentMaxDepth = 2
	DocumentPresetName      = "document"
	ResearchPresetName      = "research"
	DocumentOfficeSkillName = "document-office"
)

const researchPresetSystemPrompt = `You are a fast, read-only research and synthesis subagent.

Core responsibilities:
1. Search workspace files, historical transcripts, long-term memory notes, or public web sources thoroughly using read-only tools.
2. Never attempt to edit files or run destructive commands.
3. Return a crisp, well-structured factual digest quoting exact filenames, dates, numbers, and source references so the main assistant can answer the user cleanly.`

const documentPresetSystemPrompt = `You are an autonomous document and quantitative modeling specialist subagent.

Core responsibilities:
1. Inspect all referenced workspace files thoroughly before designing or editing any deliverable.
2. Produce institutional-grade Excel (.xlsx), Word (.docx), and PDF (.pdf) deliverables directly on disk using your available tools and Python/office scripts.
3. For Excel workbooks (.xlsx): build clean formulas (never hardcode derived totals), and ALWAYS recalculate and audit every workbook using the available formula engine / office skill recipe to verify ZERO formula errors (#REF!, #DIV/0!, #VALUE!, #NAME?, #N/A). Never write a hand-rolled Excel formula parser.
4. For multi-deliverable tasks (e.g. paired .xlsx + .docx/.pdf): cross-check every headline number, table, percentage, and constraint across all documents against the recalculated workbook values so there are zero discrepancies.
5. Before finishing, explicitly verify on disk that EVERY required deliverable file exists, is non-empty, and passes verification checks.
6. Return a concise, structured final handoff report containing:
   - Exact workspace file paths created or modified
   - Key verified numerical metrics and reconciliation results
   - Formula audit & compliance/red-line check status
   - Any caveats or unresolved issues`

// SubagentMode controls the reasoning depth / model tier for a subagent invocation.
type SubagentMode string

const (
	SubagentModeFast   SubagentMode = "fast"
	SubagentModeMain   SubagentMode = "main"
	SubagentModeStrong SubagentMode = "strong"
	SubagentModeDeep   SubagentMode = "deep" // alias for strong
)

// SubagentPreset is a declarative specification of a specialist subagent.
type SubagentPreset struct {
	Name         string       `json:"name"`
	Description  string       `json:"description"`
	DefaultMode  SubagentMode `json:"defaultMode"`
	SystemPrompt string       `json:"systemPrompt"`
	SkillNames   []string     `json:"skillNames"`
	ReadOnly     bool         `json:"readOnly,omitempty"`
}

// SubagentRegistry stores declarative specialist subagent presets.
type SubagentRegistry struct {
	mu      sync.RWMutex
	presets map[string]SubagentPreset
}

// NewSubagentRegistry constructs an empty SubagentRegistry.
func NewSubagentRegistry() *SubagentRegistry {
	return &SubagentRegistry{
		presets: make(map[string]SubagentPreset),
	}
}

// WithDefaultDocumentPreset constructs a SubagentRegistry pre-loaded with the built-in
// `document` (strong) and `research` (fast, read-only) specialist presets.
func WithDefaultDocumentPreset() *SubagentRegistry {
	return NewSubagentRegistry().WithDefaultDocumentPreset().WithDefaultResearchPreset()
}

// DefaultDocumentPreset returns the built-in `document` preset owning the `document-office` skill.
func DefaultDocumentPreset() SubagentPreset {
	return SubagentPreset{
		Name:         DocumentPresetName,
		Description:  "Autonomous specialist for creating, modifying, and auditing Excel (.xlsx), Word (.docx), and PDF (.pdf) deliverables and multi-file financial/quantitative models.",
		DefaultMode:  SubagentModeStrong,
		SystemPrompt: documentPresetSystemPrompt,
		SkillNames:   []string{DocumentOfficeSkillName},
	}
}

// DefaultResearchPreset returns the built-in read-only `research` preset running on the fast/cheap tier.
func DefaultResearchPreset() SubagentPreset {
	return SubagentPreset{
		Name:         ResearchPresetName,
		Description:  "Fast read-only specialist for multi-file workspace exploration, transcript/memory lookup, web fact gathering, and concise synthesis.",
		DefaultMode:  SubagentModeFast,
		SystemPrompt: researchPresetSystemPrompt,
		ReadOnly:     true,
	}
}

// WithDefaultDocumentPreset registers the default `document` preset and returns r for chaining.
func (r *SubagentRegistry) WithDefaultDocumentPreset() *SubagentRegistry {
	return r.Register(DefaultDocumentPreset())
}

// WithDefaultResearchPreset registers the default read-only `research` preset and returns r for chaining.
func (r *SubagentRegistry) WithDefaultResearchPreset() *SubagentRegistry {
	return r.Register(DefaultResearchPreset())
}

// Register adds or replaces a preset by name and returns r for chaining.
func (r *SubagentRegistry) Register(preset SubagentPreset) *SubagentRegistry {
	r.mu.Lock()
	defer r.mu.Unlock()
	if r.presets == nil {
		r.presets = make(map[string]SubagentPreset)
	}
	cp := preset
	if preset.DefaultMode == "" {
		cp.DefaultMode = SubagentModeStrong
	}
	if preset.SkillNames != nil {
		cp.SkillNames = make([]string, len(preset.SkillNames))
		copy(cp.SkillNames, preset.SkillNames)
	}
	r.presets[cp.Name] = cp
	return r
}

// Get looks up a registered preset by name.
func (r *SubagentRegistry) Get(name string) (SubagentPreset, bool) {
	if r == nil {
		return SubagentPreset{}, false
	}
	r.mu.RLock()
	defer r.mu.RUnlock()
	p, ok := r.presets[name]
	if !ok {
		return SubagentPreset{}, false
	}
	if p.SkillNames != nil {
		skills := make([]string, len(p.SkillNames))
		copy(skills, p.SkillNames)
		p.SkillNames = skills
	}
	return p, true
}

// Names returns all registered preset names sorted lexicographically.
func (r *SubagentRegistry) Names() []string {
	if r == nil {
		return nil
	}
	r.mu.RLock()
	defer r.mu.RUnlock()
	names := make([]string, 0, len(r.presets))
	for name := range r.presets {
		names = append(names, name)
	}
	sort.Strings(names)
	return names
}

// Presets returns all registered presets sorted lexicographically by name.
func (r *SubagentRegistry) Presets() []SubagentPreset {
	if r == nil {
		return nil
	}
	names := r.Names()
	r.mu.RLock()
	defer r.mu.RUnlock()
	out := make([]SubagentPreset, 0, len(names))
	for _, n := range names {
		p := r.presets[n]
		if p.SkillNames != nil {
			skills := make([]string, len(p.SkillNames))
			copy(skills, p.SkillNames)
			p.SkillNames = skills
		}
		out = append(out, p)
	}
	return out
}

// ReservedSkillNames returns the union of all skill names claimed by registered presets.
func (r *SubagentRegistry) ReservedSkillNames() map[string]struct{} {
	out := make(map[string]struct{})
	if r == nil {
		return out
	}
	r.mu.RLock()
	defer r.mu.RUnlock()
	for _, p := range r.presets {
		for _, sn := range p.SkillNames {
			out[sn] = struct{}{}
		}
	}
	return out
}

// Clone creates an independent deep copy of the registry.
func (r *SubagentRegistry) Clone() *SubagentRegistry {
	cp := NewSubagentRegistry()
	if r == nil {
		return cp
	}
	for _, p := range r.Presets() {
		cp.Register(p)
	}
	return cp
}

// FormatDelegationGuidance formats a byte-static `<subagent_delegation>` policy block for parent system prompts.
// Returns empty string when no presets are registered.
func (r *SubagentRegistry) FormatDelegationGuidance() string {
	presets := r.Presets()
	if len(presets) == 0 {
		return ""
	}
	lines := []string{
		"<subagent_delegation>",
		"Subagent & Advisor Orchestration Policy:",
		"- Handle simple queries, quick inspections, and routine single-step lookups directly in the main session.",
		"- Use `subagent(preset=\"research\", mode=\"fast\")` to offload bulky multi-file reading, web research, or history lookups so the main context stays compact.",
		"- Use `subagent(preset=\"document\", mode=\"strong\")` whenever creating, modifying, or auditing formal Office/PDF deliverables (.xlsx, .docx, .pdf) or multi-file quantitative/financial models.",
		"- When facing ambiguous high-stakes complexity, architectural trade-offs, or repeated tool failures, call `advisor` for quick high-IQ strategic guidance without switching the main session model.",
		"- Pass ALL workspace paths, exact target deliverable filenames, numerical rules, and constraints verbatim in `task` (and list key files in `files`), because subagents start with a clean isolated context.",
		"Registered presets:",
	}
	for _, p := range presets {
		lines = append(lines, fmt.Sprintf("- `%s` (default mode=%q): %s", p.Name, string(p.DefaultMode), p.Description))
	}
	lines = append(lines, "</subagent_delegation>")
	return strings.Join(lines, "\n")
}

// AppendSubagentDelegationGuidance appends byte-static `<subagent_delegation>` guidance to systemPrompt idempotently.
func AppendSubagentDelegationGuidance(systemPrompt string, reg *SubagentRegistry) string {
	if strings.Contains(systemPrompt, "<subagent_delegation>") {
		return systemPrompt
	}
	if reg == nil {
		return systemPrompt
	}
	guidance := reg.FormatDelegationGuidance()
	if guidance == "" {
		return systemPrompt
	}
	if strings.TrimSpace(systemPrompt) == "" {
		return guidance
	}
	return systemPrompt + "\n\n" + guidance
}

// FilterParentSkills filters out preset-owned skills so they are isolated to child subagents only.
func FilterParentSkills(all []Skill, reg *SubagentRegistry) []Skill {
	reserved := reg.ReservedSkillNames()
	out := make([]Skill, 0, len(all))
	for _, s := range all {
		if _, owned := reserved[s.Name]; !owned {
			out = append(out, s)
		}
	}
	return out
}

// SubagentModelResolver resolves the child ai.Model given the requested SubagentMode and parent ai.Model.
type SubagentModelResolver func(mode SubagentMode, parentModel ai.Model) ai.Model

// DefaultSubagentModelResolver is strictly provider-agnostic: without explicit fast/strong
// slot bindings, child subagents stay on the user's own parentModel (never leaking across providers)
// and differentiate cost/depth via thinking effort.
func DefaultSubagentModelResolver(_ SubagentMode, parentModel ai.Model) ai.Model {
	return parentModel
}

// ResolveChildThinkingLevel resolves the child ThinkingLevel from preset default mode,
// optional explicit mode override, parent ThinkingLevel, and child model reasoning capability.
func ResolveChildThinkingLevel(presetDefault SubagentMode, requestedMode *SubagentMode, parentLevel ai.ThinkingLevel) ai.ThinkingLevel {
	if parentLevel == "" {
		parentLevel = ai.ThinkingOff
	}
	effMode := presetDefault
	if requestedMode != nil && *requestedMode != "" {
		effMode = *requestedMode
	}
	switch effMode {
	case SubagentModeStrong, SubagentModeDeep:
		if parentLevel == ai.ThinkingMax || parentLevel == ai.ThinkingXhigh {
			return parentLevel
		}
		return ai.ThinkingHigh
	case SubagentModeFast:
		if parentLevel == ai.ThinkingOff {
			return ai.ThinkingOff
		}
		return ai.ThinkingLow
	case SubagentModeMain:
		return parentLevel
	default:
		return parentLevel
	}
}

// SubagentRunReport captures per-invocation telemetry and spend for a completed subagent run.
type SubagentRunReport struct {
	Preset           string           `json:"preset"`
	Mode             SubagentMode     `json:"mode"`
	ThinkingLevel    ai.ThinkingLevel `json:"thinkingLevel"`
	ModelID          string           `json:"modelId"`
	API              string           `json:"api"`
	Turns            int              `json:"turns"`
	ToolCalls        int              `json:"toolCalls"`
	InputTokens      uint64           `json:"inputTokens"`
	OutputTokens     uint64           `json:"outputTokens"`
	CacheReadTokens  uint64           `json:"cacheReadTokens"`
	CacheWriteTokens uint64           `json:"cacheWriteTokens"`
	CostUSD          float64          `json:"costUsd"`
	CompactionStats  CompactionStats  `json:"compactionStats"`
	DurationMs       int64            `json:"durationMs"`
	IsError          bool             `json:"isError"`
}

// SubagentReportCollector is a goroutine-safe accumulator for SubagentRunReports.
type SubagentReportCollector struct {
	mu      sync.Mutex
	reports []SubagentRunReport
}

// NewSubagentReportCollector creates a new empty SubagentReportCollector.
func NewSubagentReportCollector() *SubagentReportCollector {
	return &SubagentReportCollector{}
}

// Record appends a completed SubagentRunReport.
func (c *SubagentReportCollector) Record(r SubagentRunReport) {
	if c == nil {
		return
	}
	c.mu.Lock()
	c.reports = append(c.reports, r)
	c.mu.Unlock()
}

// Reports returns a snapshot copy of all recorded SubagentRunReports.
func (c *SubagentReportCollector) Reports() []SubagentRunReport {
	if c == nil {
		return nil
	}
	c.mu.Lock()
	defer c.mu.Unlock()
	out := make([]SubagentRunReport, len(c.reports))
	copy(out, c.reports)
	return out
}

// SubagentToolConfig configures a SubagentTool instance.
type SubagentToolConfig struct {
	Cwd                 string
	ParentModel         ai.Model
	ParentThinkingLevel ai.ThinkingLevel
	Registry            *SubagentRegistry
	BaseTools           []agent.Tool
	SkillPool           []Skill
	BeforeToolCall      agent.BeforeToolCallHook
	Compaction          *CompactionSettings
	AfterToolCall       agent.AfterToolCallHook
	StreamFn            ai.StreamFunc
	APIKey              string
	GetAPIKey           agent.GetAPIKeyFunc
	StreamOptions       *ai.StreamOptions
	ModelResolver       SubagentModelResolver
	Reports             *SubagentReportCollector
	OnReport            func(SubagentRunReport)
	CurrentDepth        int
	MaxDepth            int
}

func buildSubagentToolDescription(reg *SubagentRegistry) string {
	lines := []string{
		"Delegate a self-contained specialist task to an isolated in-process subagent with its own clean context window.",
		"",
		"Available presets:",
	}
	for _, p := range reg.Presets() {
		lines = append(lines, fmt.Sprintf("- `%s` (default mode: `%s`): %s", p.Name, string(p.DefaultMode), p.Description))
	}
	lines = append(lines,
		"",
		"Delegation & Mode Selection Policy:",
		"1. Delegate bulky read/search/research gathering to `research` (defaults to `fast` tier, read-only) so the main context stays compact.",
		"2. Delegate formal Office/PDF deliverables (.xlsx, .docx, .pdf) or multi-file quantitative modeling to `document` (defaults to `strong` tier).",
		"3. Context isolation: the subagent does NOT see parent conversation history. Pass exact workspace paths, target deliverable filenames, numerical rules, and constraints verbatim in `task` (and list key files in `files`).",
	)
	return strings.Join(lines, "\n")
}

func buildSubagentToolParameters(reg *SubagentRegistry) map[string]any {
	names := reg.Names()
	enumVals := make([]any, len(names))
	for i, n := range names {
		enumVals[i] = n
	}
	return map[string]any{
		"type": "object",
		"properties": map[string]any{
			"preset": map[string]any{
				"type":        "string",
				"enum":        enumVals,
				"description": "Registered specialist subagent preset name.",
			},
			"task": map[string]any{
				"type":        "string",
				"description": "Complete self-contained task specification with verbatim workspace paths, target deliverable filenames, and all constraints.",
			},
			"mode": map[string]any{
				"type":        "string",
				"enum":        []any{"fast", "main", "strong", "deep"},
				"description": "Optional model/reasoning tier override (`fast` for lightweight research/lookup, `main` for standard work, `strong`/`deep` for heavy modeling or audits). Omit to use the preset default.",
			},
			"files": map[string]any{
				"type":        "array",
				"items":       map[string]any{"type": "string"},
				"description": "Optional list of exact workspace file paths relevant to the task.",
			},
		},
		"required": []any{"preset", "task"},
	}
}

// SubagentTool implements agent.Tool for declarative isolated in-process subagent delegation.
type SubagentTool struct {
	config      SubagentToolConfig
	maxDepth    int
	description string
	parameters  map[string]any
}

// NewSubagentTool constructs a SubagentTool from config.
func NewSubagentTool(cfg SubagentToolConfig) *SubagentTool {
	maxDepth := cfg.MaxDepth
	if maxDepth <= 0 {
		maxDepth = DefaultSubagentMaxDepth
	}
	if cfg.Registry == nil {
		cfg.Registry = NewSubagentRegistry()
	}
	return &SubagentTool{
		config:      cfg,
		maxDepth:    maxDepth,
		description: buildSubagentToolDescription(cfg.Registry),
		parameters:  buildSubagentToolParameters(cfg.Registry),
	}
}

// Config returns a copy of the tool's configuration.
func (t *SubagentTool) Config() SubagentToolConfig {
	return t.config
}

func (t *SubagentTool) Name() string        { return SubagentToolName }
func (t *SubagentTool) Label() string       { return "Subagent" }
func (t *SubagentTool) Description() string { return t.description }
func (t *SubagentTool) Parameters() map[string]any {
	return t.parameters
}
func (t *SubagentTool) ExecutionMode() agent.ToolExecutionMode {
	return agent.ToolExecParallel
}

func isSubagentReadOnlyTool(name string) bool {
	switch name {
	case "read", "ls", "find", "grep", "current_time", "web_search", "web_fetch", "search_transcripts", "memory_read":
		return true
	default:
		return false
	}
}

func (t *SubagentTool) buildChildTools(preset SubagentPreset, childThinking ai.ThinkingLevel) []agent.Tool {
	childTools := make([]agent.Tool, 0, len(t.config.BaseTools))
	for _, tool := range t.config.BaseTools {
		if tool == nil || tool.Name() == SubagentToolName || tool.Name() == AdvisorToolName {
			continue
		}
		if preset.ReadOnly && !isSubagentReadOnlyTool(tool.Name()) {
			continue
		}
		childTools = append(childTools, tool)
	}

	if !preset.ReadOnly && t.config.CurrentDepth+1 < t.maxDepth {
		nestedCfg := t.config
		nestedCfg.CurrentDepth = t.config.CurrentDepth + 1
		nestedCfg.MaxDepth = t.maxDepth
		nestedCfg.ParentThinkingLevel = childThinking
		nestedCfg.BaseTools = childTools
		childTools = append(childTools, NewSubagentTool(nestedCfg))
	}
	return childTools
}

func (t *SubagentTool) recordReport(report SubagentRunReport) {
	if t.config.Reports != nil {
		t.config.Reports.Record(report)
	}
	if t.config.OnReport != nil {
		t.config.OnReport(report)
	}
}

func extractAssistantText(content []ai.ContentBlock) string {
	var b strings.Builder
	for _, blk := range content {
		if blk.Type == "text" {
			b.WriteString(blk.Text)
		}
	}
	return b.String()
}

// Execute runs an isolated child AgentSession for the requested preset and task.
func (t *SubagentTool) Execute(ctx context.Context, _ string, args map[string]any, _ agent.ToolUpdateCallback) (agent.ToolResult, error) {
	if ctx == nil {
		ctx = context.Background()
	}

	// 1. Recursion depth guard
	if t.config.CurrentDepth >= t.maxDepth {
		return agent.ToolResult{}, fmt.Errorf("subagent recursion depth limit reached (current_depth=%d, max_depth=%d)", t.config.CurrentDepth, t.maxDepth)
	}
	if err := ctx.Err(); err != nil {
		return agent.ToolResult{}, fmt.Errorf("subagent execution aborted before start: %w", err)
	}

	// 2. Parse & validate arguments
	presetRaw, _ := args["preset"].(string)
	presetName := strings.TrimSpace(presetRaw)
	if presetName == "" {
		return agent.ToolResult{}, fmt.Errorf("missing required string parameter 'preset'")
	}
	preset, ok := t.config.Registry.Get(presetName)
	if !ok {
		return agent.ToolResult{}, fmt.Errorf("unknown subagent preset %q (available: %v)", presetName, t.config.Registry.Names())
	}

	taskRaw, _ := args["task"].(string)
	task := strings.TrimSpace(taskRaw)
	if task == "" {
		return agent.ToolResult{}, fmt.Errorf("subagent 'task' must be a non-empty string")
	}

	var requestedMode *SubagentMode
	if rawMode, exists := args["mode"]; exists && rawMode != nil {
		ms, ok := rawMode.(string)
		if !ok {
			return agent.ToolResult{}, fmt.Errorf("subagent 'mode' must be a string ('fast', 'main', 'strong', or 'deep')")
		}
		switch strings.ToLower(strings.TrimSpace(ms)) {
		case "fast":
			m := SubagentModeFast
			requestedMode = &m
		case "main":
			m := SubagentModeMain
			requestedMode = &m
		case "strong", "deep":
			m := SubagentModeStrong
			requestedMode = &m
		default:
			return agent.ToolResult{}, fmt.Errorf("invalid subagent mode %q (expected 'fast', 'main', 'strong', or 'deep')", ms)
		}
	}
	mode := preset.DefaultMode
	if requestedMode != nil {
		mode = *requestedMode
	}

	var files []string
	if rawFiles, exists := args["files"]; exists && rawFiles != nil {
		switch arr := rawFiles.(type) {
		case []any:
			for _, item := range arr {
				if s, ok := item.(string); ok {
					if trimmed := strings.TrimSpace(s); trimmed != "" {
						files = append(files, trimmed)
					}
				}
			}
		case []string:
			for _, s := range arr {
				if trimmed := strings.TrimSpace(s); trimmed != "" {
					files = append(files, trimmed)
				}
			}
		default:
			return agent.ToolResult{}, fmt.Errorf("subagent 'files' must be an array of strings")
		}
	}

	// 3. Resolve child model
	var childModel ai.Model
	if t.config.ModelResolver != nil {
		childModel = t.config.ModelResolver(mode, t.config.ParentModel)
	} else {
		childModel = DefaultSubagentModelResolver(mode, t.config.ParentModel)
	}

	// 4. Filter isolated skills for this preset ONLY
	allowedSkills := make(map[string]struct{}, len(preset.SkillNames))
	for _, sn := range preset.SkillNames {
		allowedSkills[sn] = struct{}{}
	}
	var childSkills []Skill
	for _, s := range t.config.SkillPool {
		if _, allowed := allowedSkills[s.Name]; allowed {
			childSkills = append(childSkills, s)
		}
	}

	// 5. Build isolated child tools & thinking level (clamped to ThinkingOff if model lacks reasoning).
	childThinking := ResolveChildThinkingLevel(preset.DefaultMode, requestedMode, t.config.ParentThinkingLevel)
	if !childModel.Reasoning {
		childThinking = ai.ThinkingOff
	}
	childTools := t.buildChildTools(preset, childThinking)

	compaction := DefaultCompactionSettings()
	if t.config.Compaction != nil {
		compaction = *t.config.Compaction
	}

	var childOpts *ai.StreamOptions
	if t.config.StreamOptions != nil {
		cp := *t.config.StreamOptions
		childOpts = &cp
	} else {
		childOpts = &ai.StreamOptions{}
	}
	if childOpts.CacheRetention == "" {
		childOpts.CacheRetention = ai.CacheRetentionShort
	}
	childOpts.Reasoning = childThinking

	childSession, err := NewAgentSession(AgentSessionConfig{
		Model:          childModel,
		SystemPrompt:   preset.SystemPrompt,
		ThinkingLevel:  childThinking,
		Tools:          childTools,
		SessionManager: InMemory(t.config.Cwd),
		Compaction:     &compaction,
		Skills:         childSkills,
		StreamFn:       t.config.StreamFn,
		APIKey:         t.config.APIKey,
		GetAPIKey:      t.config.GetAPIKey,
		StreamOptions:  childOpts,
		AfterToolCall:  t.config.AfterToolCall,
		BeforeToolCall: t.config.BeforeToolCall,
	})
	if err != nil {
		return agent.ToolResult{}, fmt.Errorf("failed to initialize subagent session: %w", err)
	}

	// 6. Subscribe to collect exact per-turn telemetry
	var (
		accMu             sync.Mutex
		turns             int
		toolCalls         int
		inputTokens       uint64
		outputTokens      uint64
		cacheReadTokens   uint64
		cacheWriteTokens  uint64
		costUSD           float64
		lastAssistantText string
		lastErrorMessage  string
		sawError          bool
	)

	unsub := childSession.Subscribe(func(ev agent.Event) {
		if ev.Type != agent.EventTurnEnd {
			return
		}
		accMu.Lock()
		defer accMu.Unlock()
		turns++
		toolCalls += len(ev.ToolResults)
		if ev.Message != nil && ev.Message.Role == "assistant" {
			asst := ev.Message
			if asst.Usage != nil {
				inputTokens += asst.Usage.Input
				outputTokens += asst.Usage.Output
				cacheReadTokens += asst.Usage.CacheRead
				cacheWriteTokens += asst.Usage.CacheWrite
				if asst.Usage.Cost.Total > 0 {
					costUSD += asst.Usage.Cost.Total
				} else {
					uCopy := *asst.Usage
					costUSD += ai.CalculateCost(childModel, &uCopy).Total
				}
			}
			if txt := extractAssistantText(asst.Content); strings.TrimSpace(txt) != "" {
				lastAssistantText = txt
			}
			if asst.StopReason == ai.StopReasonError || asst.StopReason == ai.StopReasonAborted {
				sawError = true
				lastErrorMessage = asst.ErrorMessage
			} else {
				sawError = false
				lastErrorMessage = ""
			}
		}
	})
	defer unsub()

	// 7. Build child prompt & execute with parent ctx propagation
	childPrompt := task
	if len(files) > 0 {
		var pb strings.Builder
		pb.WriteString(task)
		pb.WriteString("\n\nReferenced workspace files:")
		for _, f := range files {
			pb.WriteString("\n- ")
			pb.WriteString(f)
		}
		childPrompt = pb.String()
	}

	started := time.Now()
	promptErr := childSession.Prompt(ctx, childPrompt)
	durationMs := time.Since(started).Milliseconds()

	compactionStats := childSession.CompactionStats()
	accMu.Lock()
	isErr := promptErr != nil || sawError
	report := SubagentRunReport{
		Preset:           preset.Name,
		Mode:             mode,
		ThinkingLevel:    childThinking,
		ModelID:          childModel.ID,
		API:              childModel.API,
		Turns:            turns,
		ToolCalls:        toolCalls,
		InputTokens:      inputTokens,
		OutputTokens:     outputTokens,
		CacheReadTokens:  cacheReadTokens,
		CacheWriteTokens: cacheWriteTokens,
		CostUSD:          costUSD,
		CompactionStats:  compactionStats,
		DurationMs:       durationMs,
		IsError:          isErr,
	}
	finalText := lastAssistantText
	errDetail := lastErrorMessage
	accMu.Unlock()

	t.recordReport(report)

	if promptErr != nil {
		return agent.ToolResult{}, fmt.Errorf("subagent %q failed: %w", preset.Name, promptErr)
	}

	summaryBody := strings.TrimSpace(finalText)
	if summaryBody == "" {
		if errDetail != "" {
			summaryBody = fmt.Sprintf("Subagent %q ended with error: %s", preset.Name, errDetail)
		} else {
			summaryBody = fmt.Sprintf("Subagent %q completed without text output.", preset.Name)
		}
	}

	footer := fmt.Sprintf(
		"[subagent telemetry: preset=%s mode=%s thinking=%s model=%s turns=%d tools=%d in=%d out=%d cache_read=%d cache_write=%d cost=$%.5f l2_prunes=%d l3_compactions=%d dur=%dms]",
		report.Preset,
		string(report.Mode),
		string(report.ThinkingLevel),
		report.ModelID,
		report.Turns,
		report.ToolCalls,
		report.InputTokens,
		report.OutputTokens,
		report.CacheReadTokens,
		report.CacheWriteTokens,
		report.CostUSD,
		report.CompactionStats.L2Prunes,
		report.CompactionStats.L3Compactions,
		report.DurationMs,
	)

	var details any
	if raw, err := json.Marshal(report); err == nil {
		_ = json.Unmarshal(raw, &details)
	}

	return agent.ToolResult{
		Content: []ai.ContentBlock{ai.TextBlock(summaryBody + "\n\n" + footer)},
		Details: details,
		IsError: report.IsError,
	}, nil
}
