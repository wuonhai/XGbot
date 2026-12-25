package server

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"os"
	"slices"
	"strings"
	"unicode/utf8"

	"github.com/wuonhai/XGbot/internal/agent"
	"github.com/wuonhai/XGbot/internal/ai"
	"github.com/wuonhai/XGbot/internal/session"
)

// One role per workspace. Omitted tool policies inherit the existing host
// and session checks. A bot can restrict, but never expand, host permissions.
type botProfile struct {
	Revision       uint64            `json:"revision"`
	Name           string            `json:"name"`
	Role           string            `json:"role"`
	Requirements   string            `json:"requirements"`
	Tone           string            `json:"tone"`
	Tools          map[string]string `json:"tools"`
	DisabledSkills []string          `json:"disabledSkills"`
	EnabledMCP     []string          `json:"enabledMcp"`
}

type botCatalog struct {
	Profile botProfile `json:"profile"`
	Tools   []string   `json:"tools"`
	Skills  []string   `json:"skills"`
	MCP     []mcpEntry `json:"mcp"`
}

func (a *AppState) readBot() (botProfile, error) {
	var p botProfile
	raw, err := os.ReadFile(a.workspaceFile("bot"))
	if errors.Is(err, os.ErrNotExist) {
		return botProfile{Name: "XGbot", Tools: map[string]string{}, DisabledSkills: []string{}, EnabledMCP: []string{}}, nil
	}
	if err != nil || json.Unmarshal(raw, &p) != nil || p.Revision == 0 || !p.valid() {
		return botProfile{}, ErrInternal("Cannot read BOT profile. Restore the workspace profile before continuing.")
	}
	return p, nil
}

func (p botProfile) valid() bool {
	if strings.TrimSpace(p.Name) == "" || utf8.RuneCountInString(p.Name) > 24 || utf8.RuneCountInString(p.Role) > 120 ||
		utf8.RuneCountInString(p.Requirements) > 4000 || utf8.RuneCountInString(p.Tone) > 1000 || p.Tools == nil || p.DisabledSkills == nil || p.EnabledMCP == nil {
		return false
	}
	for _, v := range p.Tools {
		if v != "ask" && v != "deny" {
			return false
		}
	}
	return true
}

func dedupeStrings(in []string) []string {
	out := make([]string, 0, len(in))
	for _, s := range in {
		if !slices.Contains(out, s) {
			out = append(out, s)
		}
	}
	return out
}

func (a *AppState) botCatalog() (botCatalog, error) {
	p, err := a.readBot()
	if err != nil {
		return botCatalog{}, err
	}
	c := botCatalog{Profile: p, Tools: []string{}, Skills: []string{}, MCP: []mcpEntry{}}
	for _, h := range a.mcp {
		c.MCP = append(c.MCP, h.entry)
	}
	c.Profile.EnabledMCP = slices.DeleteFunc(p.EnabledMCP, func(id string) bool {
		return !slices.ContainsFunc(c.MCP, func(e mcpEntry) bool { return e.ID == id })
	})
	baseTools := a.BuildBaseTools()
	if a.WebToolsReady() && !a.config.EnableWebTools {
		yes := true
		for _, wt := range a.config.BuildChildBaseToolsWithWeb(&yes, a.ResolveWebToolsConfig()) {
			if !slices.ContainsFunc(baseTools, func(t agent.Tool) bool { return t.Name() == wt.Name() }) {
				baseTools = append(baseTools, wt)
			}
		}
		slices.SortFunc(baseTools, func(x, y agent.Tool) int { return strings.Compare(x.Name(), y.Name()) })
	}
	for _, t := range baseTools {
		c.Tools = append(c.Tools, t.Name())
	}
	for _, s := range a.skillsResult.Skills {
		c.Skills = append(c.Skills, s.Name)
	}
	return c, nil
}

func (a *AppState) updateBot(p botProfile) (botCatalog, error) {
	unlock, err := a.lockTimeline()
	if err != nil {
		return botCatalog{}, err
	}
	defer unlock()
	c, err := a.botCatalog()
	if err != nil {
		return c, err
	}
	if c.Profile.Revision != p.Revision {
		return c, ErrConflict("BOT profile changed. Reload before editing.")
	}
	p.Name = strings.TrimSpace(p.Name)
	p.Role = strings.TrimSpace(p.Role)
	p.Requirements = strings.TrimSpace(p.Requirements)
	p.Tone = strings.TrimSpace(p.Tone)
	if !p.valid() {
		return c, ErrBadRequest("Invalid BOT profile")
	}
	for name := range p.Tools {
		if !slices.Contains(c.Tools, name) && c.Profile.Tools[name] == "" {
			return c, ErrBadRequest("Unknown tool")
		}
	}
	for _, name := range p.DisabledSkills {
		if !slices.Contains(c.Skills, name) && !slices.Contains(c.Profile.DisabledSkills, name) {
			return c, ErrBadRequest("Unknown skill")
		}
	}
	for _, name := range p.EnabledMCP {
		if !slices.ContainsFunc(c.MCP, func(e mcpEntry) bool { return e.ID == name }) {
			return c, ErrBadRequest("Unknown MCP server")
		}
	}
	p.DisabledSkills = dedupeStrings(p.DisabledSkills)
	p.EnabledMCP = dedupeStrings(p.EnabledMCP)
	p.Revision++
	raw, err := json.Marshal(p)
	if err != nil {
		return c, err
	}
	if err = atomicWriteFile(a.workspaceFile("bot"), raw, 0600); err != nil {
		return c, err
	}
	a.sessionsMu.RLock()
	for _, m := range a.sessions {
		m.ApprovalGate.cancelMatching(func(name string) bool { return p.denied(name) }, botRevoked)
	}
	a.sessionsMu.RUnlock()
	c.Profile = p
	return c, nil
}

func registerBotRoutes(mux *http.ServeMux, a *AppState) {
	handle := func(w http.ResponseWriter, r *http.Request) {
		var c botCatalog
		var err error
		if r.Method == "PUT" {
			var p botProfile
			if err = decodeStrictJSON(r.Body, &p); err == nil {
				c, err = a.updateBot(p)
			}
		} else {
			c, err = a.botCatalog()
		}
		if err != nil {
			writeError(w, err)
			return
		}
		writeJSON(w, 200, c)
	}
	mux.HandleFunc("GET /bot", handle)
	mux.HandleFunc("PUT /bot", handle)
}

const botRevoked = "Tool unavailable under current BOT permissions"

// Persist the maximum capability set with Begin, including turns interrupted
// before step 1. New grants and style changes wait until the next turn.
type botTurn struct {
	botProfile
	Mode            PermissionMode `json:"permissionMode"`
	AvailableTools  []string       `json:"availableTools"`
	AvailableSkills []string       `json:"availableSkills"`
}

func (p botProfile) denied(name string) bool {
	return p.Tools[name] == "deny" || strings.HasPrefix(name, "mcp_") && !slices.Contains(p.EnabledMCP, name)
}

func (m *ManagedSession) beginTurn(prompt string, budget RunBudget, key, topic string) (StartAction, error) {
	p, err := m.app.readBot()
	if err != nil {
		return StartAction{}, err
	}
	connectors, _ := m.app.ListConnectors()
	b := &botTurn{botProfile: p}
	for _, t := range m.Session.Agent().Tools() {
		if p.denied(t.Name()) {
			continue
		}
		capRes := ResolveToolCapability(connectors, t.Name())
		if capRes.Managed && !capRes.Allowed {
			continue
		}
		b.AvailableTools = append(b.AvailableTools, t.Name())
	}
	for _, s := range m.app.skillsResult.Skills {
		if !slices.Contains(p.DisabledSkills, s.Name) {
			b.AvailableSkills = append(b.AvailableSkills, s.Name)
		}
	}
	return m.Journal.begin(prompt, budget, m.Session.LeafID(), key, m.Memory, topic, b)
}

type botPolicy struct {
	botProfile
	frozen *botTurn
	mode   PermissionMode
}

func (m *ManagedSession) policy() (botPolicy, error) {
	p, err := m.app.readBot()
	if err != nil {
		return botPolicy{}, err
	}
	m.Journal.mu.Lock()
	defer m.Journal.mu.Unlock()
	var frozen *botTurn
	if t := m.Journal.h.currentTurn(); t != nil {
		frozen = t.bot
	}
	return botPolicy{p, frozen, m.Journal.h.settings.PermissionMode}, nil
}

func (p botPolicy) denied(name string) bool {
	return p.botProfile.denied(name) || p.frozen != nil && !slices.Contains(p.frozen.AvailableTools, name)
}

func (p botPolicy) ask(name string) bool {
	return p.Tools[name] == "ask" || p.frozen != nil && p.frozen.Tools[name] == "ask"
}

func (p botPolicy) approval(host, confirm map[string]struct{}, cwd, name string, args map[string]any, allowed func(string) bool) (bool, string, string) {
	ask, scope, risk := EvaluateToolApproval(p.mode, host, confirm, cwd, name, args, allowed)
	if p.frozen != nil && p.frozen.Mode != p.mode {
		if old, oldScope, oldRisk := EvaluateToolApproval(p.frozen.Mode, host, confirm, cwd, name, args, allowed); old && (!ask || oldRisk == "high") {
			ask, scope, risk = old, oldScope, oldRisk
		}
	}
	if p.ask(name) || strings.HasPrefix(name, "mcp_") && args["action"] != "list" && args["action"] != "describe" {
		if risk == "" {
			risk = "medium"
		}
		return true, "", risk
	}
	return ask, scope, risk
}

func (p botPolicy) approvalWithGuard(
	host, confirm map[string]struct{},
	cwd, name string,
	args map[string]any,
	allowed func(string) bool,
	connectors []ConnectorView,
	taint *SessionTaintGuard,
	rules *CustomRuleStore,
) GuardDecision {
	dec := EvaluateToolApprovalWithGuard(p.mode, host, confirm, cwd, name, args, allowed, connectors, taint, rules)
	if dec.Blocked {
		return dec
	}
	if p.frozen != nil && p.frozen.Mode != p.mode {
		old := EvaluateToolApprovalWithGuard(p.frozen.Mode, host, confirm, cwd, name, args, allowed, connectors, taint, rules)
		if old.Blocked {
			return old
		}
		if old.NeedsApproval && (!dec.NeedsApproval || old.Risk == "high") {
			dec = old
		}
	}
	if p.ask(name) {
		dec.NeedsApproval = true
		dec.ScopeKey = ""
		if dec.Risk == "" {
			dec.Risk = "medium"
		}
		if dec.Reason == "" {
			dec.Reason = "该工具在工作区配置中设为每次审批。"
		}
		return dec
	}
	// Preserve legacy MCP approval behavior for non-default modes or non-safe plugin actions.
	if strings.HasPrefix(name, "mcp_") && args["action"] != "list" && args["action"] != "describe" {
		capRes := ResolveToolCapability(connectors, name)
		if p.mode != PermissionDefault || !capRes.Managed || capRes.Spec.Risk != "safe" {
			dec.NeedsApproval = true
			dec.ScopeKey = ""
			if dec.Risk == "" {
				dec.Risk = "medium"
			}
		}
	}
	return dec
}

func (p botPolicy) skills(all []session.Skill) []session.Skill {
	return slices.DeleteFunc(slices.Clone(all), func(s session.Skill) bool {
		return slices.Contains(p.DisabledSkills, s.Name) || p.frozen != nil && !slices.Contains(p.frozen.AvailableSkills, s.Name)
	})
}

func (m *ManagedSession) resumeTurn(req ResumeRequest) (StartAction, error) {
	p, err := m.policy()
	if err != nil {
		return StartAction{}, err
	}
	available := slices.DeleteFunc(m.Session.Agent().Tools(), func(t agent.Tool) bool { return p.denied(t.Name()) })
	return m.Journal.resume(req, available, p.DisabledSkills)
}

func (m *ManagedSession) applyBot(input *ai.Context) ([]string, error) {
	policy, err := m.policy()
	if err != nil {
		return nil, err
	}
	filterSkillReminders(input, nil)
	input.Tools = slices.DeleteFunc(slices.Clone(input.Tools), func(t ai.Tool) bool { return policy.denied(t.Name) })
	p := policy.botProfile
	if policy.frozen != nil {
		p = policy.frozen.botProfile
	}
	if p.Revision > 0 {
		input.SystemPrompt += "\n\nBOT name: " + p.Name
		for _, line := range [][2]string{{"Role", p.Role}, {"Standing requirements", p.Requirements}, {"Response style", p.Tone}} {
			if line[1] != "" {
				input.SystemPrompt += "\n" + line[0] + ": " + line[1]
			}
		}
	}
	skills := session.FilterParentSkills(m.app.skillsResult.Skills, m.app.config.SubagentRegistry)
	skills = policy.skills(skills)
	input.SystemPrompt += session.FormatSkillsForPrompt(skills)
	var names []string
	for _, s := range skills {
		if !s.DisableModelInvocation {
			names = append(names, s.Name)
		}
	}
	return names, nil
}

// Filter only the generated suffix used by AgentSession. Leave original
// messages, tool receipts and the working directory reminder unchanged.
func filterSkillReminders(input *ai.Context, allowed []session.Skill) {
	const start = "<system-reminder>\n"
	const end = "</available_skills>\n</system-reminder>"
	copied := false
	for i, msg := range input.Messages {
		if msg.Role != "user" || len(msg.Content) == 0 {
			continue
		}
		last := len(msg.Content) - 1
		text := msg.Content[last].Text
		if !strings.HasSuffix(text, end) {
			continue
		}
		k := strings.LastIndex(text, start)
		if k < 0 {
			continue
		}
		body := text[k+len(start):]
		pos := strings.Index(body, "The following skills provide specialized instructions for specific tasks.")
		if pos < 0 {
			continue
		}
		var keep []session.Skill
		for _, s := range allowed {
			if strings.Contains(body, "<name>"+s.Name+"</name>") {
				keep = append(keep, s)
			}
		}
		reminder := strings.TrimSpace(strings.TrimSpace(body[:pos]) + session.FormatSkillsForPrompt(keep))
		replacement := strings.TrimSuffix(text[:k], "\n\n")
		if reminder != "" {
			replacement = text[:k] + start + reminder + "\n</system-reminder>"
		}
		if !copied {
			input.Messages = slices.Clone(input.Messages)
			copied = true
		}
		msg.Content = slices.Clone(msg.Content)
		msg.Content[last].Text = replacement
		input.Messages[i] = msg
	}
}

// Child sessions have no approval UI. A protected call must return to the
// parent instead of inheriting a blanket grant through delegation.
func (m *ManagedSession) childGate(host, confirm map[string]struct{}) agent.BeforeToolCallHook {
	return func(_ context.Context, _ string, name string, args map[string]any) (agent.BeforeToolCallResult, error) {
		if p, ok := args["path"].(string); ok && IsProtectedStoragePath(m.app.config.Cwd, m.app.config.SessionsDir, p) {
			return agent.BeforeToolCallResult{Block: true, Reason: "Access to protected XGbot credential/config storage is blocked"}, nil
		}
		if cmd := extractCommandArg(args); cmd != "" && CommandTargetsProtectedStorage(cmd) {
			return agent.BeforeToolCallResult{Block: true, Reason: "Shell access to protected XGbot credential/config storage is blocked"}, nil
		}
		p, err := m.policy()
		ask, _, _ := p.approval(host, confirm, m.app.config.Cwd, name, args, nil)
		if err != nil || p.denied(name) || ask {
			return agent.BeforeToolCallResult{Block: true, Reason: "Restricted tool. Return this request to the parent for review."}, nil
		}
		return agent.BeforeToolCallResult{}, nil
	}
}

func (m *ManagedSession) childStream(base ai.StreamFunc) ai.StreamFunc {
	return func(ctx context.Context, model ai.Model, input ai.Context, opts *ai.StreamOptions) *ai.EventStream {
		p, err := m.policy()
		if err != nil {
			return stoppedStream(err)
		}
		input.Tools = slices.DeleteFunc(slices.Clone(input.Tools), func(t ai.Tool) bool { return p.denied(t.Name) || p.ask(t.Name) })
		filterSkillReminders(&input, p.skills(m.app.skillsResult.Skills))
		return base(ctx, model, input, opts)
	}
}
