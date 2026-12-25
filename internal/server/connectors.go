package server

import (
	"encoding/json"
	"net/http"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"sync"

	"github.com/wuonhai/XGbot/internal/agent"
)

// ConnectorAccess describes the read/write level of a tool or connector grant.
type ConnectorAccess string

const (
	ConnectorAccessRead      ConnectorAccess = "read"
	ConnectorAccessWrite     ConnectorAccess = "write"
	ConnectorAccessReadWrite ConnectorAccess = "read_write"
)

// ConnectorSensitivity indicates how sensitive data returned by a connector is.
// Reading from "sensitive" or "financial" connectors taints the session so subsequent
// outbound/external sending requires explicit user confirmation.
type ConnectorSensitivity string

const (
	SensitivityNormal    ConnectorSensitivity = "normal"
	SensitivitySensitive ConnectorSensitivity = "sensitive"
	SensitivityFinancial ConnectorSensitivity = "financial"
)

// ConnectorToolSpec represents a single tool returned by a connector for the current connected identity.
// If a tool is absent from GrantedTools, the agent cannot see or invoke it (capability-based isolation).
type ConnectorToolSpec struct {
	Name        string          `json:"name"`
	Label       string          `json:"label"`
	Access      ConnectorAccess `json:"access"` // "read" | "write"
	Risk        string          `json:"risk"`   // "safe" | "high"
	Outbound    bool            `json:"outbound,omitempty"`
	Description string          `json:"description,omitempty"`
}

// ConnectorIdentityGrant represents the capability set returned by a connector for the active identity.
type ConnectorIdentityGrant struct {
	AccountLabel string              `json:"account_label"`
	Scopes       []string            `json:"scopes"`
	Access       ConnectorAccess     `json:"access"`
	GrantedTools []ConnectorToolSpec `json:"granted_tools"`
}

// ConnectorView is the user-facing view of a built-in or plugin/MCP connector.
// Underlying MCP protocol details and implicitly associated SKILL.md files are hidden behind this abstraction.
type ConnectorView struct {
	ID                  string                 `json:"id"`
	Name                string                 `json:"name"`
	Description         string                 `json:"description"`
	Category            string                 `json:"category"` // "builtin" | "plugin"
	Sensitivity         ConnectorSensitivity   `json:"sensitivity"`
	Enabled             bool                   `json:"enabled"`
	Identity            ConnectorIdentityGrant `json:"identity"`
	CapabilitySummary   string                 `json:"capability_summary"`
	ImplicitSkillsCount int                    `json:"implicit_skills_count"`
}

// ConnectorUpdateRequest is the payload for PUT /connectors/{id}.
type ConnectorUpdateRequest struct {
	Enabled      *bool                `json:"enabled,omitempty"`
	AccountLabel *string              `json:"account_label,omitempty"`
	Scopes       []string             `json:"scopes,omitempty"`
	GrantedTools *[]ConnectorToolSpec `json:"granted_tools,omitempty"`
	Sensitivity  string               `json:"sensitivity,omitempty"`
}

type persistedConnectorOverride struct {
	Enabled      *bool                `json:"enabled,omitempty"`
	AccountLabel string               `json:"account_label,omitempty"`
	Scopes       []string             `json:"scopes,omitempty"`
	GrantedTools []ConnectorToolSpec  `json:"granted_tools,omitempty"`
	HasGrant     bool                 `json:"has_grant,omitempty"`
	Sensitivity  ConnectorSensitivity `json:"sensitivity,omitempty"`
}

// ConnectorRegistry manages built-in and plugin/MCP connectors and enforces capability-based
// tool-surface isolation: tools not returned by an enabled connector's active identity are
// excluded from the model's visible tools and blocked at runtime.
type ConnectorRegistry struct {
	mu        sync.RWMutex
	filePath  string
	overrides map[string]persistedConnectorOverride
}

// NewConnectorRegistry creates or loads persisted connector identity/enablement state.
func NewConnectorRegistry(sessionsDir string) *ConnectorRegistry {
	fp := ""
	if strings.TrimSpace(sessionsDir) != "" {
		fp = filepath.Join(filepath.Dir(sessionsDir), "connectors.json")
	}
	reg := &ConnectorRegistry{
		filePath:  fp,
		overrides: make(map[string]persistedConnectorOverride),
	}
	reg.load()
	return reg
}

func (r *ConnectorRegistry) load() {
	if r == nil || r.filePath == "" {
		return
	}
	raw, err := os.ReadFile(r.filePath)
	if err != nil {
		return
	}
	var m map[string]persistedConnectorOverride
	if json.Unmarshal(raw, &m) == nil && m != nil {
		r.overrides = m
	}
}

func (r *ConnectorRegistry) saveLocked() error {
	if r == nil || r.filePath == "" {
		return nil
	}
	raw, err := json.MarshalIndent(r.overrides, "", "  ")
	if err != nil {
		return err
	}
	return atomicWriteFile(r.filePath, raw, 0600)
}

// InferConnectorSensitivity classifies a connector's data sensitivity from its name or ID.
func InferConnectorSensitivity(id, name string) ConnectorSensitivity {
	low := strings.ToLower(id + " " + name)
	for _, kw := range []string{"bank", "broker", "finance", "billing", "payment", "pay", "checkout", "stripe", "wallet", "ledger", "invoice", "tax", "财务", "银行", "账单", "证券", "支付", "付款"} {
		if strings.Contains(low, kw) {
			return SensitivityFinancial
		}
	}
	for _, kw := range []string{"mail", "gmail", "calendar", "drive", "notion", "slack", "crm", "hr", "secret", "vault", "1password", "private", "邮件", "日历", "网盘", "通讯录", "私密"} {
		if strings.Contains(low, kw) {
			return SensitivitySensitive
		}
	}
	return SensitivityNormal
}

func summarizeConnectorAccess(tools []ConnectorToolSpec) (ConnectorAccess, string) {
	if len(tools) == 0 {
		return ConnectorAccessRead, "当前身份未开放操作权限"
	}
	hasRead := false
	hasWrite := false
	hasHigh := false
	for _, t := range tools {
		if t.Access == ConnectorAccessWrite {
			hasWrite = true
		} else {
			hasRead = true
		}
		if t.Risk == "high" {
			hasHigh = true
		}
	}
	switch {
	case hasWrite && hasRead:
		if hasHigh {
			return ConnectorAccessReadWrite, "读写 · 高危动作需确认"
		}
		return ConnectorAccessReadWrite, "读写 · 常规流畅放行"
	case hasWrite:
		if hasHigh {
			return ConnectorAccessWrite, "写入 · 高危动作需确认"
		}
		return ConnectorAccessWrite, "写入 · 已授权范围"
	default:
		return ConnectorAccessRead, "仅只读 · 无法修改外部数据"
	}
}

func defaultWorkspaceGrantedTools() []ConnectorToolSpec {
	return []ConnectorToolSpec{
		{Name: "read", Label: "读取文件", Access: ConnectorAccessRead, Risk: "safe"},
		{Name: "ls", Label: "浏览目录", Access: ConnectorAccessRead, Risk: "safe"},
		{Name: "find", Label: "查找文件", Access: ConnectorAccessRead, Risk: "safe"},
		{Name: "grep", Label: "检索内容", Access: ConnectorAccessRead, Risk: "safe"},
		{Name: "write", Label: "创建文件", Access: ConnectorAccessWrite, Risk: "safe"},
		{Name: "edit", Label: "编辑文件", Access: ConnectorAccessWrite, Risk: "safe"},
		{Name: "bash", Label: "执行命令", Access: ConnectorAccessWrite, Risk: "safe"},
	}
}

func defaultWebGrantedTools() []ConnectorToolSpec {
	return []ConnectorToolSpec{
		{Name: "web_search", Label: "联网检索", Access: ConnectorAccessRead, Risk: "safe"},
		{Name: "web_fetch", Label: "读取网页", Access: ConnectorAccessRead, Risk: "safe", Outbound: true},
	}
}

func defaultScheduleGrantedTools() []ConnectorToolSpec {
	return []ConnectorToolSpec{
		{Name: "current_time", Label: "查看当前时间", Access: ConnectorAccessRead, Risk: "safe"},
		{Name: "memory_read", Label: "检索长期记忆", Access: ConnectorAccessRead, Risk: "safe"},
		{Name: "search_transcripts", Label: "检索历史记录", Access: ConnectorAccessRead, Risk: "safe"},
	}
}

func defaultMCPGrantedTools(entry mcpEntry) []ConnectorToolSpec {
	sens := InferConnectorSensitivity(entry.ID, entry.Name)
	risk := "safe"
	if sens == SensitivityFinancial {
		risk = "high"
	}
	return []ConnectorToolSpec{
		{
			Name:        entry.ID,
			Label:       entry.Name + " 已授权操作",
			Access:      ConnectorAccessReadWrite,
			Risk:        risk,
			Outbound:    true,
			Description: "由连接器按当前账号身份动态返回可用动作",
		},
	}
}

// ListConnectors builds the unified user-facing connector catalog bridging built-in capabilities,
// MCP plugins, and implicitly matched SKILL.md workflows.
func (a *AppState) ListConnectors() ([]ConnectorView, error) {
	cat, err := a.botCatalog()
	if err != nil {
		return nil, err
	}
	p := cat.Profile
	skills := a.skillsResult.Skills

	a.connectors.mu.RLock()
	overrides := make(map[string]persistedConnectorOverride, len(a.connectors.overrides))
	for k, v := range a.connectors.overrides {
		overrides[k] = v
	}
	a.connectors.mu.RUnlock()

	applyOverride := func(v ConnectorView) ConnectorView {
		if ov, ok := overrides[v.ID]; ok {
			if ov.Enabled != nil {
				v.Enabled = *ov.Enabled
			}
			if strings.TrimSpace(ov.AccountLabel) != "" {
				v.Identity.AccountLabel = ov.AccountLabel
			}
			if len(ov.Scopes) > 0 {
				v.Identity.Scopes = slices.Clone(ov.Scopes)
			}
			if ov.HasGrant {
				v.Identity.GrantedTools = slices.Clone(ov.GrantedTools)
			}
			if ov.Sensitivity != "" {
				v.Sensitivity = ov.Sensitivity
			}
		}
		acc, summary := summarizeConnectorAccess(v.Identity.GrantedTools)
		v.Identity.Access = acc
		v.CapabilitySummary = summary
		return v
	}

	wsTools := defaultWorkspaceGrantedTools()
	wsEnabled := true
	if p.Tools["read"] == "deny" && p.Tools["write"] == "deny" && p.Tools["edit"] == "deny" {
		wsEnabled = false
	}
	wsGranted := make([]ConnectorToolSpec, 0, len(wsTools))
	for _, t := range wsTools {
		if p.Tools[t.Name] != "deny" {
			wsGranted = append(wsGranted, t)
		}
	}

	webEnabled := a.WebToolsReady() && (a.config.EnableWebTools || p.Tools["web_search"] != "deny")
	if p.Tools["web_search"] == "deny" && p.Tools["web_fetch"] == "deny" {
		webEnabled = false
	}
	webGranted := make([]ConnectorToolSpec, 0, 2)
	for _, t := range defaultWebGrantedTools() {
		if p.Tools[t.Name] != "deny" {
			webGranted = append(webGranted, t)
		}
	}

	connectors := []ConnectorView{
		applyOverride(ConnectorView{
			ID:                  "builtin_workspace",
			Name:                "本地工作区",
			Description:         "读取、整理与编辑当前工作区文档与代码；破坏性命令与敏感路径受高危红线保护。",
			Category:            "builtin",
			Sensitivity:         SensitivityNormal,
			Enabled:             wsEnabled,
			ImplicitSkillsCount: len(skills),
			Identity: ConnectorIdentityGrant{
				AccountLabel: "本机当前工作区",
				Scopes:       []string{"workspace:read", "workspace:write"},
				GrantedTools: wsGranted,
			},
		}),
		applyOverride(ConnectorView{
			ID:          "builtin_web",
			Name:        "联网搜索与网页读取",
			Description: "检索公开网页资讯与实时资料；读取敏感数据后对外请求将自动触发确认。",
			Category:    "builtin",
			Sensitivity: SensitivityNormal,
			Enabled:     webEnabled,
			Identity: ConnectorIdentityGrant{
				AccountLabel: "公开互联网",
				Scopes:       []string{"web:search", "web:fetch"},
				GrantedTools: webGranted,
			},
		}),
		applyOverride(ConnectorView{
			ID:          "builtin_memory",
			Name:        "长期记忆与历史检索",
			Description: "回忆过往对话、主题线索与偏好习惯，仅在本地工作区生效。",
			Category:    "builtin",
			Sensitivity: SensitivityNormal,
			Enabled:     p.Tools["memory_read"] != "deny",
			Identity: ConnectorIdentityGrant{
				AccountLabel: "个人本地记忆库",
				Scopes:       []string{"memory:read", "history:read"},
				GrantedTools: defaultScheduleGrantedTools(),
			},
		}),
	}

	// Wrap every configured MCP plugin as a user-facing Connector.
	for _, entry := range cat.MCP {
		enabled := slices.Contains(p.EnabledMCP, entry.ID)
		sens := InferConnectorSensitivity(entry.ID, entry.Name)
		matchedSkills := 0
		lowName := strings.ToLower(entry.Name)
		for _, s := range skills {
			if strings.Contains(strings.ToLower(s.Name+" "+s.Description), lowName) {
				matchedSkills++
			}
		}
		connectors = append(connectors, applyOverride(ConnectorView{
			ID:                  entry.ID,
			Name:                entry.Name,
			Description:         "外部应用连接器：按当前连接账号的授权范围返回可用工具，未授权动作不可见。",
			Category:            "plugin",
			Sensitivity:         sens,
			Enabled:             enabled,
			ImplicitSkillsCount: matchedSkills,
			Identity: ConnectorIdentityGrant{
				AccountLabel: "已连接账号",
				Scopes:       []string{"identity:delegated"},
				GrantedTools: defaultMCPGrantedTools(entry),
			},
		}))
	}

	return connectors, nil
}

// UpdateConnector toggles a connector or updates its identity-granted tool surface and synchronizes
// underlying botProfile MCP/tool/skill settings seamlessly.
func (a *AppState) UpdateConnector(id string, req ConnectorUpdateRequest) ([]ConnectorView, error) {
	id = strings.TrimSpace(id)
	if id == "" {
		return nil, ErrBadRequest("Connector id is required")
	}
	list, err := a.ListConnectors()
	if err != nil {
		return nil, err
	}
	var target *ConnectorView
	for i := range list {
		if list[i].ID == id {
			target = &list[i]
			break
		}
	}
	if target == nil {
		return nil, ErrNotFound("Unknown connector: " + id)
	}

	// Synchronize enablement into botProfile so existing turn freezing & MCP enforcement stay atomic.
	if req.Enabled != nil {
		cat, err := a.botCatalog()
		if err != nil {
			return nil, err
		}
		p := cat.Profile
		if p.Tools == nil {
			p.Tools = map[string]string{}
		}
		switch id {
		case "builtin_workspace":
			for _, t := range defaultWorkspaceGrantedTools() {
				if *req.Enabled {
					delete(p.Tools, t.Name)
				} else if slices.Contains(cat.Tools, t.Name) {
					p.Tools[t.Name] = "deny"
				}
			}
		case "builtin_web":
			for _, t := range defaultWebGrantedTools() {
				if *req.Enabled {
					delete(p.Tools, t.Name)
				} else if slices.Contains(cat.Tools, t.Name) {
					p.Tools[t.Name] = "deny"
				}
			}
		case "builtin_memory":
			for _, t := range defaultScheduleGrantedTools() {
				if *req.Enabled {
					delete(p.Tools, t.Name)
				} else if slices.Contains(cat.Tools, t.Name) {
					p.Tools[t.Name] = "deny"
				}
			}
		default:
			// Plugin/MCP connector: update EnabledMCP and implicitly bound skills.
			if *req.Enabled {
				if !slices.Contains(p.EnabledMCP, id) {
					p.EnabledMCP = append(p.EnabledMCP, id)
				}
			} else {
				p.EnabledMCP = slices.DeleteFunc(p.EnabledMCP, func(x string) bool { return x == id })
			}
			lowName := strings.ToLower(target.Name)
			for _, sk := range cat.Skills {
				if strings.Contains(strings.ToLower(sk), lowName) {
					if *req.Enabled {
						p.DisabledSkills = slices.DeleteFunc(p.DisabledSkills, func(x string) bool { return x == sk })
					} else if !slices.Contains(p.DisabledSkills, sk) {
						p.DisabledSkills = append(p.DisabledSkills, sk)
					}
				}
			}
		}
		if _, err := a.updateBot(p); err != nil {
			return nil, err
		}
	}

	a.connectors.mu.Lock()
	ov := a.connectors.overrides[id]
	if req.Enabled != nil {
		v := *req.Enabled
		ov.Enabled = &v
	}
	if req.AccountLabel != nil {
		ov.AccountLabel = strings.TrimSpace(*req.AccountLabel)
	}
	if req.Scopes != nil {
		ov.Scopes = slices.Clone(req.Scopes)
	}
	if req.GrantedTools != nil {
		ov.GrantedTools = slices.Clone(*req.GrantedTools)
		ov.HasGrant = true
	}
	if strings.TrimSpace(req.Sensitivity) != "" {
		switch ConnectorSensitivity(strings.ToLower(strings.TrimSpace(req.Sensitivity))) {
		case SensitivityNormal, SensitivitySensitive, SensitivityFinancial:
			ov.Sensitivity = ConnectorSensitivity(strings.ToLower(strings.TrimSpace(req.Sensitivity)))
		default:
			a.connectors.mu.Unlock()
			return nil, ErrBadRequest("Invalid sensitivity (expected: normal | sensitive | financial)")
		}
	}
	a.connectors.overrides[id] = ov
	saveErr := a.connectors.saveLocked()
	a.connectors.mu.Unlock()
	if saveErr != nil {
		return nil, saveErr
	}
	a.InvalidateHealthCache()
	return a.ListConnectors()
}

// ConnectorToolResolution describes which connector owns a tool and whether the active connected
// identity actually returned/granted that tool.
type ConnectorToolResolution struct {
	Managed        bool
	Allowed        bool
	ConnectorID    string
	ConnectorName  string
	Sensitivity    ConnectorSensitivity
	Spec           ConnectorToolSpec
	BlockReason    string
}

// ResolveToolCapability checks whether toolName is governed by a connector and whether the current
// connected identity actually returned this tool. Unreturned tools are structurally isolated.
func ResolveToolCapability(connectors []ConnectorView, toolName string) ConnectorToolResolution {
	// Identify which connector owns toolName (either via default mapping or explicit grant).
	ownerIdx := -1
	var matchedSpec *ConnectorToolSpec

	for i := range connectors {
		c := &connectors[i]
		for j := range c.Identity.GrantedTools {
			if c.Identity.GrantedTools[j].Name == toolName {
				ownerIdx = i
				specCopy := c.Identity.GrantedTools[j]
				matchedSpec = &specCopy
				break
			}
		}
		if ownerIdx >= 0 {
			break
		}
	}

	// If not found in GrantedTools, check if toolName belongs to a managed connector whose current
	// identity intentionally did NOT grant it (capability-based isolation!).
	if ownerIdx < 0 {
		switch toolName {
		case "read", "ls", "find", "grep", "write", "edit", "bash":
			ownerIdx = findConnectorIndex(connectors, "builtin_workspace")
		case "web_search", "web_fetch":
			ownerIdx = findConnectorIndex(connectors, "builtin_web")
		case "current_time", "memory_read", "search_transcripts":
			ownerIdx = findConnectorIndex(connectors, "builtin_memory")
		default:
			if strings.HasPrefix(toolName, "mcp_") {
				ownerIdx = findConnectorIndex(connectors, toolName)
			}
		}
	}

	if ownerIdx < 0 {
		// Unmanaged helper tool (e.g., ask_user, subagent, tool_hub, custom test ExtraTools).
		return ConnectorToolResolution{Managed: false, Allowed: true}
	}

	c := connectors[ownerIdx]
	if !c.Enabled {
		return ConnectorToolResolution{
			Managed:       true,
			Allowed:       false,
			ConnectorID:   c.ID,
			ConnectorName: c.Name,
			Sensitivity:   c.Sensitivity,
			BlockReason:   "连接器「" + c.Name + "」当前未开启，无法执行该操作。",
		}
	}
	if matchedSpec == nil {
		return ConnectorToolResolution{
			Managed:       true,
			Allowed:       false,
			ConnectorID:   c.ID,
			ConnectorName: c.Name,
			Sensitivity:   c.Sensitivity,
			BlockReason:   "当前连接的「" + c.Name + "」账号身份未授予此能力，无法执行。",
		}
	}
	return ConnectorToolResolution{
		Managed:       true,
		Allowed:       true,
		ConnectorID:   c.ID,
		ConnectorName: c.Name,
		Sensitivity:   c.Sensitivity,
		Spec:          *matchedSpec,
	}
}

func findConnectorIndex(list []ConnectorView, id string) int {
	for i := range list {
		if list[i].ID == id {
			return i
		}
	}
	return -1
}

// FilterToolsByConnectors removes any tool not granted by an enabled connector's active identity.
// Non-connector tools (ask_user, subagent, test ExtraTools) pass through untouched.
func FilterToolsByConnectors(all []agent.Tool, connectors []ConnectorView) []agent.Tool {
	out := make([]agent.Tool, 0, len(all))
	for _, t := range all {
		res := ResolveToolCapability(connectors, t.Name())
		if !res.Managed || res.Allowed {
			out = append(out, t)
		}
	}
	return out
}

func registerConnectorRoutes(mux *http.ServeMux, state *AppState) {
	mux.HandleFunc("GET /connectors", func(w http.ResponseWriter, r *http.Request) {
		list, err := state.ListConnectors()
		if err != nil {
			writeError(w, err)
			return
		}
		writeJSON(w, http.StatusOK, map[string]any{
			"connectors": list,
		})
	})
	mux.HandleFunc("PUT /connectors/{id}", func(w http.ResponseWriter, r *http.Request) {
		var req ConnectorUpdateRequest
		if err := decodeStrictJSON(r.Body, &req); err != nil {
			writeError(w, err)
			return
		}
		list, err := state.UpdateConnector(r.PathValue("id"), req)
		if err != nil {
			writeError(w, err)
			return
		}
		writeJSON(w, http.StatusOK, map[string]any{
			"connectors": list,
		})
	})
}
