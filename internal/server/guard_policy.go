package server

import (
	"encoding/json"
	"fmt"
	"net/http"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"sync"
	"time"

	"github.com/google/uuid"
	"github.com/wuonhai/XGbot/internal/tools"
)

const (
	// MaxAllowRules caps user-defined allow rules (aligned with Grok Bot 20+20 rule budget).
	MaxAllowRules = 20
	// MaxAskFirstRules caps user-defined ask-first rules.
	MaxAskFirstRules = 20
	// BackgroundApprovalTTL expires unattended background/routine approval cards after 30 minutes.
	// User-initiated chat approval cards never expire (their wait clock is frozen via userwait).
	BackgroundApprovalTTL = 30 * time.Minute
)

// RuleAction is either "allow" or "ask_first". On any conflict, "ask_first" ALWAYS wins.
type RuleAction string

const (
	RuleActionAllow    RuleAction = "allow"
	RuleActionAskFirst RuleAction = "ask_first"
)

// CustomRule is a user-readable standing preference rule.
type CustomRule struct {
	ID          string     `json:"id"`
	Action      RuleAction `json:"action"` // "allow" | "ask_first"
	ConnectorID string     `json:"connector_id,omitempty"`
	ToolPattern string     `json:"tool_pattern,omitempty"` // optional substring or exact tool/action match
	Text        string     `json:"text"`                   // human-readable natural language description
	CreatedAtMs int64      `json:"created_at_ms"`
}

// CreateRuleRequest is the payload for POST /rules.
type CreateRuleRequest struct {
	Action      string `json:"action"`
	ConnectorID string `json:"connector_id,omitempty"`
	ToolPattern string `json:"tool_pattern,omitempty"`
	Text        string `json:"text"`
}

// CustomRuleStore persists and evaluates user standing rules.
// Invariant: if both an "ask_first" and an "allow" rule match, "ask_first" ALWAYS wins.
type CustomRuleStore struct {
	mu       sync.RWMutex
	filePath string
	rules    []CustomRule
}

// NewCustomRuleStore loads or initializes a CustomRuleStore under the workspace data directory.
func NewCustomRuleStore(sessionsDir string) *CustomRuleStore {
	fp := ""
	if strings.TrimSpace(sessionsDir) != "" {
		fp = filepath.Join(filepath.Dir(sessionsDir), "custom-rules.json")
	}
	s := &CustomRuleStore{
		filePath: fp,
		rules:    []CustomRule{},
	}
	s.load()
	return s
}

func (s *CustomRuleStore) load() {
	if s == nil || s.filePath == "" {
		return
	}
	raw, err := os.ReadFile(s.filePath)
	if err != nil {
		return
	}
	var loaded []CustomRule
	if json.Unmarshal(raw, &loaded) == nil && loaded != nil {
		s.rules = loaded
	}
}

func (s *CustomRuleStore) saveLocked() error {
	if s == nil || s.filePath == "" {
		return nil
	}
	raw, err := json.MarshalIndent(s.rules, "", "  ")
	if err != nil {
		return err
	}
	return atomicWriteFile(s.filePath, raw, 0600)
}

// List returns a snapshot copy of all custom rules.
func (s *CustomRuleStore) List() []CustomRule {
	if s == nil {
		return []CustomRule{}
	}
	s.mu.RLock()
	defer s.mu.RUnlock()
	out := make([]CustomRule, len(s.rules))
	copy(out, s.rules)
	return out
}

// Add appends a new standing rule enforcing the 20 allow + 20 ask_first cap.
func (s *CustomRuleStore) Add(req CreateRuleRequest) (CustomRule, error) {
	act := RuleAction(strings.ToLower(strings.TrimSpace(req.Action)))
	if act != RuleActionAllow && act != RuleActionAskFirst {
		return CustomRule{}, ErrBadRequest("规则类型仅支持 allow（自动允许）或 ask_first（先问我）")
	}
	text := strings.TrimSpace(req.Text)
	if text == "" {
		return CustomRule{}, ErrBadRequest("请填写规则说明")
	}
	if len([]rune(text)) > 200 {
		return CustomRule{}, ErrBadRequest("规则说明不能超过 200 字")
	}

	s.mu.Lock()
	defer s.mu.Unlock()
	allowCount, askCount := 0, 0
	for _, r := range s.rules {
		if r.Action == RuleActionAllow {
			allowCount++
		} else {
			askCount++
		}
	}
	if act == RuleActionAllow && allowCount >= MaxAllowRules {
		return CustomRule{}, ErrBadRequest(fmt.Sprintf("「自动允许」规则已达上限（%d 条）", MaxAllowRules))
	}
	if act == RuleActionAskFirst && askCount >= MaxAskFirstRules {
		return CustomRule{}, ErrBadRequest(fmt.Sprintf("「先问我」规则已达上限（%d 条）", MaxAskFirstRules))
	}

	rule := CustomRule{
		ID:          "rule_" + uuid.NewString()[:8],
		Action:      act,
		ConnectorID: strings.TrimSpace(req.ConnectorID),
		ToolPattern: strings.TrimSpace(req.ToolPattern),
		Text:        text,
		CreatedAtMs: time.Now().UnixMilli(),
	}
	s.rules = append(s.rules, rule)
	if err := s.saveLocked(); err != nil {
		s.rules = s.rules[:len(s.rules)-1]
		return CustomRule{}, err
	}
	return rule, nil
}

// Delete removes a rule by ID.
func (s *CustomRuleStore) Delete(id string) ([]CustomRule, error) {
	id = strings.TrimSpace(id)
	s.mu.Lock()
	defer s.mu.Unlock()
	idx := slices.IndexFunc(s.rules, func(r CustomRule) bool { return r.ID == id })
	if idx < 0 {
		return nil, ErrNotFound("Rule not found")
	}
	prev := slices.Clone(s.rules)
	s.rules = slices.Delete(s.rules, idx, idx+1)
	if err := s.saveLocked(); err != nil {
		s.rules = prev
		return nil, err
	}
	out := make([]CustomRule, len(s.rules))
	copy(out, s.rules)
	return out, nil
}

// Match evaluates all standing rules against an invocation.
// Returns (matchedAction, matchedRuleText). If BOTH ask_first and allow match, ask_first ALWAYS wins.
func (s *CustomRuleStore) Match(connectorID, connectorName, toolName string, args map[string]any) (RuleAction, string) {
	if s == nil {
		return "", ""
	}
	s.mu.RLock()
	defer s.mu.RUnlock()
	if len(s.rules) == 0 {
		return "", ""
	}

	lowTool := strings.ToLower(toolName)
	lowConnID := strings.ToLower(connectorID)
	lowConnName := strings.ToLower(connectorName)
	lowCmd := strings.ToLower(extractCommandArg(args))
	lowPath := strings.ToLower(extractPathArg(args))
	lowAction := ""
	if args != nil {
		if a, ok := args["action"].(string); ok {
			lowAction = strings.ToLower(a)
		}
		if m, ok := args["tool"].(string); ok && m != "" {
			lowAction = strings.TrimSpace(lowAction + " " + strings.ToLower(m))
		}
	}

	var matchedAllow *CustomRule
	for i := range s.rules {
		r := &s.rules[i]
		if !ruleMatches(r, lowConnID, lowConnName, lowTool, lowCmd, lowPath, lowAction) {
			continue
		}
		if r.Action == RuleActionAskFirst {
			// ask_first ALWAYS wins immediately!
			return RuleActionAskFirst, r.Text
		}
		if matchedAllow == nil {
			matchedAllow = r
		}
	}
	if matchedAllow != nil {
		return RuleActionAllow, matchedAllow.Text
	}
	return "", ""
}

func ruleMatches(r *CustomRule, lowConnID, lowConnName, lowTool, lowCmd, lowPath, lowAction string) bool {
	if r.ConnectorID != "" {
		target := strings.ToLower(r.ConnectorID)
		if target != lowConnID && target != lowConnName {
			return false
		}
	}
	pat := strings.ToLower(strings.TrimSpace(r.ToolPattern))
	if pat != "" && pat != "*" {
		if !strings.Contains(lowTool, pat) &&
			!strings.Contains(lowCmd, pat) &&
			!strings.Contains(lowPath, pat) &&
			!strings.Contains(lowAction, pat) &&
			!strings.Contains(lowConnName, pat) {
			return false
		}
		return true
	}
	// If no explicit tool pattern, require ConnectorID match or semantic keyword match from Text.
	if r.ConnectorID != "" {
		return true
	}
	lowText := strings.ToLower(r.Text)
	if lowTool != "" && strings.Contains(lowText, lowTool) {
		return true
	}
	if lowConnName != "" && strings.Contains(lowText, lowConnName) {
		return true
	}
	if isShellToolName(lowTool) && (strings.Contains(lowText, "命令") || strings.Contains(lowText, "终端") || strings.Contains(lowText, "shell")) {
		return true
	}
	if (lowTool == "web_fetch" || lowTool == "web_search") && (strings.Contains(lowText, "联网") || strings.Contains(lowText, "网页")) {
		return true
	}
	if (lowTool == "write" || lowTool == "edit") && (strings.Contains(lowText, "写文件") || strings.Contains(lowText, "修改文件") || strings.Contains(lowText, "编辑")) {
		return true
	}
	return false
}

// TaintRecord describes why a session was marked as having read sensitive/financial data.
type TaintRecord struct {
	Source      string               `json:"source"`
	Sensitivity ConnectorSensitivity `json:"sensitivity"`
	AtMs        int64                `json:"at_ms"`
}

// SessionTaintGuard enforces the Data-Taint Exfiltration Fence (inspired by Grok Bot v0.70.2):
// once a session reads sensitive/financial data (e.g., bank/billing connector or .env/credentials),
// any subsequent outbound/external send action MUST require explicit user confirmation.
type SessionTaintGuard struct {
	mu      sync.RWMutex
	records []TaintRecord
}

// NewSessionTaintGuard creates a fresh per-session taint tracker.
func NewSessionTaintGuard() *SessionTaintGuard {
	return &SessionTaintGuard{}
}

// MarkTainted records that the session has read sensitive or financial data from source.
func (g *SessionTaintGuard) MarkTainted(source string, level ConnectorSensitivity) {
	if g == nil || level == "" || level == SensitivityNormal {
		return
	}
	g.mu.Lock()
	defer g.mu.Unlock()
	for _, r := range g.records {
		if r.Source == source && r.Sensitivity == level {
			return
		}
	}
	g.records = append(g.records, TaintRecord{
		Source:      source,
		Sensitivity: level,
		AtMs:        time.Now().UnixMilli(),
	})
}

// ObserveToolRead inspects a completed tool invocation and marks the session tainted if
// it accessed a sensitive/financial connector or a sensitive local path.
func (g *SessionTaintGuard) ObserveToolRead(toolName string, res ConnectorToolResolution, args map[string]any) {
	if g == nil {
		return
	}
	if res.Managed && (res.Sensitivity == SensitivityFinancial || res.Sensitivity == SensitivitySensitive) {
		g.MarkTainted(res.ConnectorName, res.Sensitivity)
		return
	}
	if toolName == "read" || toolName == "grep" {
		if p := extractPathArg(args); isSensitiveReadPath(p) {
			g.MarkTainted("敏感文件 "+filepath.Base(p), SensitivitySensitive)
		}
	}
}

// IsTainted reports whether sensitive or financial data has entered the session context.
func (g *SessionTaintGuard) IsTainted() (bool, TaintRecord) {
	if g == nil {
		return false, TaintRecord{}
	}
	g.mu.RLock()
	defer g.mu.RUnlock()
	if len(g.records) == 0 {
		return false, TaintRecord{}
	}
	// Prefer reporting financial taint if present.
	for _, r := range g.records {
		if r.Sensitivity == SensitivityFinancial {
			return true, r
		}
	}
	return true, g.records[0]
}

// IsOutboundSendAction checks whether a tool call sends data externally or over the network.
func IsOutboundSendAction(toolName string, res ConnectorToolResolution, args map[string]any) bool {
	if toolName == "web_fetch" {
		return true
	}
	if res.Managed && res.Spec.Outbound {
		if strings.HasPrefix(toolName, "mcp_") && args != nil {
			if act, ok := args["action"].(string); ok && (act == "list" || act == "describe") {
				return false
			}
		}
		return true
	}
	if isShellToolName(toolName) {
		low := " " + strings.ToLower(extractCommandArg(args)) + " "
		for _, netCmd := range []string{" curl ", " wget ", " scp ", " rsync ", " ssh ", " nc ", " git push "} {
			if strings.Contains(low, netCmd) {
				return true
			}
		}
	}
	return false
}

// RequiresExfilConfirm returns (true, chineseWarning) when a tainted session attempts an outbound send.
func (g *SessionTaintGuard) RequiresExfilConfirm(toolName string, res ConnectorToolResolution, args map[string]any) (bool, string) {
	tainted, rec := g.IsTainted()
	if !tainted {
		return false, ""
	}
	if !IsOutboundSendAction(toolName, res, args) {
		return false, ""
	}
	kind := "敏感数据"
	if rec.Sensitivity == SensitivityFinancial {
		kind = "财务/账户数据"
	}
	return true, fmt.Sprintf("本次对话读取过%s（来源：%s），对外发送或请求外部网络前需要你确认。", kind, rec.Source)
}

func isSensitiveReadPath(rawPath string) bool {
	if isSensitiveWritePath(rawPath) {
		return true
	}
	low := strings.ToLower(filepath.ToSlash(strings.TrimSpace(rawPath)))
	for _, kw := range []string{"bank", "statement", "invoice", "payroll", "tax", "wallet", "token", "secret", "passwd", "账单", "财务", "工资", "密钥"} {
		if strings.Contains(low, kw) {
			return true
		}
	}
	return false
}

// IsHighRiskFinancialOrIrreversibleAction checks hard red-line actions (transfers, trading, bulk delete)
// that must always pause for explicit user confirmation regardless of allowlists.
func IsHighRiskFinancialOrIrreversibleAction(toolName string, res ConnectorToolResolution, args map[string]any) (bool, string) {
	if res.Managed && res.Spec.Risk == "high" {
		if strings.HasPrefix(toolName, "mcp_") && args != nil {
			if act, ok := args["action"].(string); ok && (act == "list" || act == "describe") {
				return false, ""
			}
		}
		return true, fmt.Sprintf("连接器「%s」将该操作标记为高风险动作，执行前需要你确认。", res.ConnectorName)
	}
	if args != nil {
		raw := strings.ToLower(fmt.Sprintf("%v %v %v", args["tool"], args["name"], args["action"]))
		for _, kw := range []string{"transfer", "wire", "payment", "pay", "trade", "buy_stock", "sell_stock", "delete_all", "drop_database", "send_email", "broadcast"} {
			if strings.Contains(raw, kw) {
				return true, "该操作涉及资金交易、批量外发或不可逆删除，执行前需要你确认。"
			}
		}
	}
	return false, ""
}

// GuardDecision is the rich verdict returned by EvaluateToolApprovalWithGuard.
type GuardDecision struct {
	Blocked       bool
	BlockReason   string
	NeedsApproval bool
	ScopeKey      string
	Risk          string
	Reason        string
	ConnectorName string
}

// EvaluateToolApprovalWithGuard combines:
//  1. Capability-based Connector isolation (unreturned tools are blocked structurally)
//  2. Non-bypassable high-risk red lines (ask_user, destructive shell PM-411, high-risk financial/irreversible actions)
//  3. Sensitive/Financial Data-Taint Exfiltration Fence
//  4. User Custom Rules (ask_first ALWAYS beats allow & default allowlist)
//  5. Smooth-by-Default base allowlist (minimizing user friction for safe operations)
func EvaluateToolApprovalWithGuard(
	mode PermissionMode,
	hostConfirmSet map[string]struct{},
	sessionConfirmSet map[string]struct{},
	cwd string,
	toolName string,
	args map[string]any,
	sessionAllowed func(scope string) bool,
	connectors []ConnectorView,
	taint *SessionTaintGuard,
	rules *CustomRuleStore,
) GuardDecision {
	capRes := ResolveToolCapability(connectors, toolName)
	if capRes.Managed && !capRes.Allowed {
		return GuardDecision{
			Blocked:       true,
			BlockReason:   capRes.BlockReason,
			ConnectorName: capRes.ConnectorName,
		}
	}

	if toolName == "ask_user" {
		return GuardDecision{
			NeedsApproval: true,
			Risk:          "input",
			ConnectorName: capRes.ConnectorName,
		}
	}

	cmd := extractCommandArg(args)
	destructiveShell := isShellToolName(toolName) && IsDestructiveShellCommand(cmd)
	if destructiveShell {
		return GuardDecision{
			NeedsApproval: true,
			ScopeKey:      "",
			Risk:          "high",
			Reason:        "检测到高危破坏性命令（删除/强推/提权等），无法自动放行，需要你确认。",
			ConnectorName: capRes.ConnectorName,
		}
	}

	// Sensitive / financial data taint exfiltration fence (cannot be bypassed by AllowSession or allow rules).
	if exfil, warn := taint.RequiresExfilConfirm(toolName, capRes, args); exfil {
		return GuardDecision{
			NeedsApproval: true,
			ScopeKey:      "",
			Risk:          "high",
			Reason:        warn,
			ConnectorName: capRes.ConnectorName,
		}
	}

	// High-risk connector/financial red line.
	if highRisk, warn := IsHighRiskFinancialOrIrreversibleAction(toolName, capRes, args); highRisk {
		return GuardDecision{
			NeedsApproval: true,
			ScopeKey:      "",
			Risk:          "high",
			Reason:        warn,
			ConnectorName: capRes.ConnectorName,
		}
	}

	// Evaluate custom standing rules: ask_first ALWAYS beats allow and default smooth allowlist.
	ruleAction, ruleText := rules.Match(capRes.ConnectorID, capRes.ConnectorName, toolName, args)
	if ruleAction == RuleActionAskFirst {
		return GuardDecision{
			NeedsApproval: true,
			ScopeKey:      "",
			Risk:          "medium",
			Reason:        "命中你的规则「" + ruleText + "」，执行前先向你确认。",
			ConnectorName: capRes.ConnectorName,
		}
	}

	// Standard smooth-by-default / strict evaluation.
	needs, scopeKey, risk := EvaluateToolApproval(mode, hostConfirmSet, sessionConfirmSet, cwd, toolName, args, sessionAllowed)

	// If user explicitly added an "allow" rule and this isn't a sensitive-path high-risk write or host-pinned confirm:
	if needs && ruleAction == RuleActionAllow && risk != "high" {
		if _, hostPinned := hostConfirmSet[toolName]; !hostPinned {
			return GuardDecision{
				NeedsApproval: false,
				ScopeKey:      scopeKey,
				ConnectorName: capRes.ConnectorName,
			}
		}
	}

	// For non-high-risk plugin/MCP read/safe actions granted by the connector under PermissionDefault:
	// let safe granted connector tools run smoothly without prompt fatigue!
	if !needs && strings.HasPrefix(toolName, "mcp_") && mode == PermissionDefault && capRes.Managed && capRes.Spec.Risk == "safe" {
		return GuardDecision{
			NeedsApproval: false,
			ScopeKey:      scopeKey,
			ConnectorName: capRes.ConnectorName,
		}
	}

	reason := ""
	if needs {
		switch {
		case isShellToolName(toolName) && tools.IsHighRiskShellCommand(cmd):
			reason = "该终端命令涉及较高风险改动，需要你确认后再执行。"
		case (toolName == "write" || toolName == "edit") && (isPathOutsideCWD(cwd, extractPathArg(args)) || isSensitiveWritePath(extractPathArg(args))):
			reason = "目标路径位于工作区之外或属于敏感配置文件，写入前需要你确认。"
		case isShellToolName(toolName):
			reason = "该命令不在常规安全白名单内，执行前请你确认。"
		default:
			reason = "当前安全偏好要求在执行此操作前向你确认。"
		}
	}

	return GuardDecision{
		NeedsApproval: needs,
		ScopeKey:      scopeKey,
		Risk:          risk,
		Reason:        reason,
		ConnectorName: capRes.ConnectorName,
	}
}

func registerRuleRoutes(mux *http.ServeMux, state *AppState) {
	mux.HandleFunc("GET /rules", func(w http.ResponseWriter, r *http.Request) {
		writeJSON(w, http.StatusOK, map[string]any{
			"rules":               state.Rules().List(),
			"max_allow_rules":     MaxAllowRules,
			"max_ask_first_rules": MaxAskFirstRules,
			"ask_first_wins":      true,
		})
	})
	mux.HandleFunc("POST /rules", func(w http.ResponseWriter, r *http.Request) {
		var req CreateRuleRequest
		if err := decodeStrictJSON(r.Body, &req); err != nil {
			writeError(w, err)
			return
		}
		rule, err := state.Rules().Add(req)
		if err != nil {
			writeError(w, err)
			return
		}
		writeJSON(w, http.StatusCreated, map[string]any{
			"rule":  rule,
			"rules": state.Rules().List(),
		})
	})
	mux.HandleFunc("DELETE /rules/{id}", func(w http.ResponseWriter, r *http.Request) {
		rules, err := state.Rules().Delete(r.PathValue("id"))
		if err != nil {
			writeError(w, err)
			return
		}
		writeJSON(w, http.StatusOK, map[string]any{
			"rules": rules,
		})
	})
}
