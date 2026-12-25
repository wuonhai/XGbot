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

// botProfile holds the workspace's assistant persona ONLY (name, role, requirements, tone).
// All tool/connector/MCP capability permissions live exclusively in ConnectorRegistry + GuardPolicy.
type botProfile struct {
	Revision     uint64 `json:"revision"`
	Name         string `json:"name"`
	Role         string `json:"role"`
	Requirements string `json:"requirements"`
	Tone         string `json:"tone"`
}

type botCatalog struct {
	Profile botProfile `json:"profile"`
}

func (a *AppState) readBot() (botProfile, error) {
	var p botProfile
	raw, err := os.ReadFile(a.workspaceFile("bot"))
	if errors.Is(err, os.ErrNotExist) {
		return botProfile{Name: "XGbot"}, nil
	}
	if err != nil || json.Unmarshal(raw, &p) != nil || p.Revision == 0 || !p.valid() {
		return botProfile{}, ErrInternal("Cannot read BOT profile. Restore the workspace profile before continuing.")
	}
	return p, nil
}

func (p botProfile) valid() bool {
	return strings.TrimSpace(p.Name) != "" &&
		utf8.RuneCountInString(p.Name) <= 24 &&
		utf8.RuneCountInString(p.Role) <= 120 &&
		utf8.RuneCountInString(p.Requirements) <= 4000 &&
		utf8.RuneCountInString(p.Tone) <= 1000
}

func (a *AppState) botCatalog() (botCatalog, error) {
	p, err := a.readBot()
	if err != nil {
		return botCatalog{}, err
	}
	return botCatalog{Profile: p}, nil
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
	p.Revision++
	raw, err := json.Marshal(p)
	if err != nil {
		return c, err
	}
	if err = atomicWriteFile(a.workspaceFile("bot"), raw, 0600); err != nil {
		return c, err
	}
	c.Profile = p
	return c, nil
}

func registerBotRoutes(mux *http.ServeMux, a *AppState) {
	handle := func(w http.ResponseWriter, r *http.Request) {
		var c botCatalog
		var err error
		if r.Method == http.MethodPut {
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
		writeJSON(w, http.StatusOK, c)
	}
	mux.HandleFunc("GET /bot", handle)
	mux.HandleFunc("PUT /bot", handle)
}

const botRevoked = "该能力已被当前连接器关闭，无法执行"

// botTurn freezes the persona and active connector-granted tool surface at Begin,
// including turns interrupted before step 1.
type botTurn struct {
	botProfile
	Mode            PermissionMode `json:"permissionMode"`
	AvailableTools  []string       `json:"availableTools"`
	AvailableSkills []string       `json:"availableSkills"`
}

func (m *ManagedSession) beginTurn(prompt string, budget RunBudget, key, topic string) (StartAction, error) {
	p, err := m.app.readBot()
	if err != nil {
		return StartAction{}, err
	}
	connectors, _ := m.app.ListConnectors()
	b := &botTurn{botProfile: p}
	for _, t := range m.Session.Agent().Tools() {
		capRes := ResolveToolCapability(connectors, t.Name())
		if capRes.Managed && !capRes.Allowed {
			continue
		}
		b.AvailableTools = append(b.AvailableTools, t.Name())
	}
	for _, s := range m.app.skillsResult.Skills {
		b.AvailableSkills = append(b.AvailableSkills, s.Name)
	}
	return m.Journal.begin(prompt, budget, m.Session.LeafID(), key, topic, b)
}

type botPolicy struct {
	botProfile
	frozen     *botTurn
	mode       PermissionMode
	connectors []ConnectorView
}

func (m *ManagedSession) policy() (botPolicy, error) {
	p, err := m.app.readBot()
	if err != nil {
		return botPolicy{}, err
	}
	connectors, _ := m.app.ListConnectors()
	m.Journal.mu.Lock()
	defer m.Journal.mu.Unlock()
	var frozen *botTurn
	if t := m.Journal.h.currentTurn(); t != nil {
		frozen = t.bot
	}
	return botPolicy{
		botProfile: p,
		frozen:     frozen,
		mode:       m.Journal.h.settings.PermissionMode,
		connectors: connectors,
	}, nil
}

func (p botPolicy) denied(name string) bool {
	if p.frozen != nil && !slices.Contains(p.frozen.AvailableTools, name) {
		return true
	}
	capRes := ResolveToolCapability(p.connectors, name)
	return capRes.Managed && !capRes.Allowed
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
	return dec
}

func (p botPolicy) skills(all []session.Skill) []session.Skill {
	if p.frozen == nil {
		return slices.Clone(all)
	}
	return slices.DeleteFunc(slices.Clone(all), func(s session.Skill) bool {
		return !slices.Contains(p.frozen.AvailableSkills, s.Name)
	})
}

func (m *ManagedSession) resumeTurn(req ResumeRequest) (StartAction, error) {
	p, err := m.policy()
	if err != nil {
		return StartAction{}, err
	}
	available := slices.DeleteFunc(m.Session.Agent().Tools(), func(t agent.Tool) bool { return p.denied(t.Name()) })
	return m.Journal.resume(req, available, nil)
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
		if err != nil || p.denied(name) {
			return agent.BeforeToolCallResult{Block: true, Reason: "Restricted tool. Return this request to the parent for review."}, nil
		}
		dec := p.approvalWithGuard(host, confirm, m.app.config.Cwd, name, args, nil, p.connectors, m.TaintGuard, m.app.rules)
		if dec.Blocked || dec.NeedsApproval {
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
		input.Tools = slices.DeleteFunc(slices.Clone(input.Tools), func(t ai.Tool) bool { return p.denied(t.Name) })
		filterSkillReminders(&input, p.skills(m.app.skillsResult.Skills))
		return base(ctx, model, input, opts)
	}
}
