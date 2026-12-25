package server

import (
	"bytes"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"sync"

	"github.com/BurntSushi/toml"
	"github.com/wuonhai/XGbot/internal/ai"
)

// ConfigDirName is the directory name under user home or workspace root (always .xgbot, never .pi).
const ConfigDirName = ".xgbot"

// ConfigFileName is the TOML config filename inside .xgbot/.
const ConfigFileName = "config.toml"

// DefaultDeepSeekAnthropicModel returns the unified DeepSeek model over DeepSeek's
// Anthropic-compatible endpoint (400K context / 128K output, reasoning enabled).
func DefaultDeepSeekAnthropicModel() ai.Model {
	return DeepSeekAnthropicModel(ai.DeepSeekAnthropicDefaultModel)
}

// DeepSeekAnthropicModel constructs a DeepSeek Anthropic-compatible Model preset for modelID.
func DeepSeekAnthropicModel(modelID string) ai.Model {
	if strings.TrimSpace(modelID) == "" {
		modelID = ai.DeepSeekAnthropicDefaultModel
	}
	return ai.Model{
		ID:        modelID,
		Name:      modelID,
		API:       ai.APIAnthropicMessages,
		Provider:  ai.ProviderDeepSeek,
		BaseURL:   ai.DeepSeekAnthropicBaseURL,
		Reasoning: true,
		Input:     []string{"text"},
		Cost: ai.ModelCost{
			Input:      0.27,
			Output:     1.10,
			CacheRead:  0.07,
			CacheWrite: 0.0,
		},
		ContextWindow: 400_000,
		MaxTokens:     128_000,
	}
}

// ParseThinkingLevel parses a CLI/config thinking level string.
func ParseThinkingLevel(raw string) (ai.ThinkingLevel, error) {
	switch strings.ToLower(strings.TrimSpace(raw)) {
	case "off":
		return ai.ThinkingOff, nil
	case "minimal":
		return ai.ThinkingMinimal, nil
	case "low":
		return ai.ThinkingLow, nil
	case "medium":
		return ai.ThinkingMedium, nil
	case "high":
		return ai.ThinkingHigh, nil
	case "xhigh":
		return ai.ThinkingXhigh, nil
	case "max":
		return ai.ThinkingMax, nil
	default:
		return "", fmt.Errorf("invalid thinking level '%s' (expected: off | minimal | low | medium | high | xhigh | max)", strings.TrimSpace(raw))
	}
}

// ApplyModelOverrides applies optional provider/model/api/base_url/window/max_tokens overrides over base.
func ApplyModelOverrides(
	base ai.Model,
	provider string,
	modelID string,
	api string,
	baseURL string,
	contextWindow *uint64,
	maxTokens *uint64,
) ai.Model {
	provider = strings.TrimSpace(provider)
	modelID = strings.TrimSpace(modelID)
	api = strings.TrimSpace(api)
	baseURL = strings.TrimSpace(baseURL)

	effectiveProvider := base.Provider
	if provider != "" {
		effectiveProvider = provider
	}
	effectiveModelID := base.ID
	if modelID != "" {
		effectiveModelID = modelID
	}
	effectiveAPI := base.API
	if api != "" {
		effectiveAPI = api
	}

	var model ai.Model
	if effectiveProvider == ai.ProviderDeepSeek &&
		effectiveAPI == ai.APIAnthropicMessages &&
		(modelID != "" || provider != "" || api != "") {
		model = DeepSeekAnthropicModel(effectiveModelID)
	} else {
		model = base
	}

	if provider != "" {
		model.Provider = provider
	}
	if modelID != "" {
		model.ID = modelID
		model.Name = modelID
	}
	if api != "" {
		if baseURL == "" &&
			model.Provider == ai.ProviderDeepSeek &&
			api != ai.APIAnthropicMessages &&
			model.BaseURL == ai.DeepSeekAnthropicBaseURL {
			model.BaseURL = ai.DeepSeekOpenAIBaseURL
		}
		model.API = api
	}
	if baseURL != "" {
		model.BaseURL = baseURL
	}
	if contextWindow != nil {
		model.ContextWindow = *contextWindow
	}
	if maxTokens != nil {
		model.MaxTokens = *maxTokens
	}
	return model
}

// XgbotConfigFile represents the on-disk TOML schema modeled after Codex's config.toml.
// Supports both Codex-native `model_provider` + `[model_providers.<id>]`
// and shorthand `active_provider` + `[providers.<id>]`, plus optional `fast_provider`
// and `strong_provider` role slots for 3-tier model orchestration.
type XgbotConfigFile struct {
	ModelProvider  string                     `toml:"model_provider,omitempty"`
	FastProvider   string                     `toml:"fast_provider,omitempty"`
	StrongProvider string                     `toml:"strong_provider,omitempty"`
	Thinking       string                     `toml:"thinking,omitempty"`
	ModelProviders map[string]ProviderProfile `toml:"model_providers,omitempty"`
}

// rawXgbotConfigFile decodes both canonical and shorthand TOML keys.
type rawXgbotConfigFile struct {
	ModelProvider  string                     `toml:"model_provider"`
	ActiveProvider string                     `toml:"active_provider"`
	FastProvider   string                     `toml:"fast_provider"`
	StrongProvider string                     `toml:"strong_provider"`
	Thinking       string                     `toml:"thinking"`
	ModelProviders map[string]ProviderProfile `toml:"model_providers"`
	Providers      map[string]ProviderProfile `toml:"providers"`
}

// ProviderProfile is one named provider/key configuration under `[model_providers.<id>]`.
type ProviderProfile struct {
	Name          string  `toml:"name,omitempty"`
	Provider      string  `toml:"provider,omitempty"`
	API           string  `toml:"api,omitempty"`
	BaseURL       string  `toml:"base_url,omitempty"`
	Model         string  `toml:"model,omitempty"`
	EnvKey        string  `toml:"env_key,omitempty"`
	APIKey        string  `toml:"api_key,omitempty"`
	ContextWindow *uint64 `toml:"context_window,omitempty"`
	MaxTokens     *uint64 `toml:"max_tokens,omitempty"`
}

// ProviderSummary is the sanitized provider view safe for HTTP APIs & Web UI rendering (zero plaintext keys).
type ProviderSummary struct {
	ID            string  `json:"id"`
	Name          string  `json:"name"`
	Provider      string  `json:"provider"`
	API           string  `json:"api"`
	BaseURL       string  `json:"baseUrl"`
	Model         string  `json:"model"`
	ContextWindow *uint64 `json:"contextWindow,omitempty"`
	MaxTokens     *uint64 `json:"maxTokens,omitempty"`
	KeyMode       string  `json:"keyMode"` // "env" | "literal" | "none"
	EnvKey        string  `json:"envKey,omitempty"`
	KeyPreview    string  `json:"keyPreview,omitempty"`
	KeyConfigured bool    `json:"keyConfigured"`
	Active        bool    `json:"active"`
}

// ProvidersSnapshot is returned by GET /providers, PUT /providers/*, DELETE /providers/*, POST /providers/reload.
type ProvidersSnapshot struct {
	ConfigPath     string            `json:"configPath,omitempty"`
	ActiveID       string            `json:"activeId,omitempty"`
	FastID         string            `json:"fastId,omitempty"`
	StrongID       string            `json:"strongId,omitempty"`
	ActiveProvider string            `json:"activeProvider"`
	ActiveModel    string            `json:"activeModel"`
	ActiveAPI      string            `json:"activeApi"`
	ActiveBaseURL  string            `json:"activeBaseUrl"`
	Providers      []ProviderSummary `json:"providers"`
}

// UpsertProviderRequest is the request body for PUT /providers/{id}.
type UpsertProviderRequest struct {
	Name          string  `json:"name,omitempty"`
	Provider      string  `json:"provider"`
	API           string  `json:"api"`
	BaseURL       string  `json:"baseUrl"`
	Model         string  `json:"model"`
	KeyMode       string  `json:"keyMode"` // "env" | "literal" | "none"
	EnvKey        string  `json:"envKey,omitempty"`
	APIKey        string  `json:"apiKey,omitempty"`
	ContextWindow *uint64 `json:"contextWindow,omitempty"`
	MaxTokens     *uint64 `json:"maxTokens,omitempty"`
	SetActive     bool    `json:"setActive"`
}

// SetActiveProviderRequest is the request body for PUT /providers/active.
type SetActiveProviderRequest struct {
	ID string `json:"id"`
}

// SetRoleProvidersRequest is the request body for PUT /providers/roles.
// Passing an empty string for fastId or strongId clears the optional slot so it falls back to main.
type SetRoleProvidersRequest struct {
	FastID   *string `json:"fastId,omitempty"`
	StrongID *string `json:"strongId,omitempty"`
}

// MaskAPIKey masks a secret key for display without leaking sensitive material.
func MaskAPIKey(key string) string {
	trimmed := strings.TrimSpace(key)
	runes := []rune(trimmed)
	if len(runes) <= 8 {
		return "••••"
	}
	return string(runes[:3]) + "••••" + string(runes[len(runes)-4:])
}

// ExtractEnvRef extracts an environment variable name if raw uses ${VAR} or $VAR syntax.
func ExtractEnvRef(raw string) (string, bool) {
	trimmed := strings.TrimSpace(raw)
	var inner string
	if strings.HasPrefix(trimmed, "${") && strings.HasSuffix(trimmed, "}") {
		inner = strings.TrimSpace(trimmed[2 : len(trimmed)-1])
	} else if strings.HasPrefix(trimmed, "$") {
		inner = strings.TrimSpace(trimmed[1:])
	} else {
		return "", false
	}
	if IsValidEnvName(inner) {
		return inner, true
	}
	return "", false
}

// IsValidEnvName validates an ASCII POSIX/Windows environment variable name.
func IsValidEnvName(name string) bool {
	if len(name) == 0 || len(name) > 128 {
		return false
	}
	for i := 0; i < len(name); i++ {
		b := name[i]
		isAlpha := (b >= 'a' && b <= 'z') || (b >= 'A' && b <= 'Z')
		isDigit := b >= '0' && b <= '9'
		if b == '_' || isAlpha || (i > 0 && isDigit) {
			continue
		}
		return false
	}
	return true
}

// ResolveEnvVar resolves an environment variable from the current process first,
// and on Windows falls back to HKCU\Environment then HKLM\...\Environment via native registry APIs.
func ResolveEnvVar(name string) (string, bool) {
	if !IsValidEnvName(name) {
		return "", false
	}
	if val := os.Getenv(name); strings.TrimSpace(val) != "" {
		return val, true
	}
	return lookupWindowsRegistryEnv(name)
}

// DefaultEnvKeyForProvider returns the standard environment variable name for known providers.
func DefaultEnvKeyForProvider(provider string) string {
	switch strings.ToLower(strings.TrimSpace(provider)) {
	case ai.ProviderDeepSeek:
		return "DEEPSEEK_API_KEY"
	case ai.ProviderOpenAI:
		return "OPENAI_API_KEY"
	case ai.ProviderAnthropic:
		return "ANTHROPIC_API_KEY"
	default:
		return ""
	}
}

// GetEnvAPIKey resolves the provider-standard environment API key (with Windows registry fallback).
func GetEnvAPIKey(provider string) (string, bool) {
	p := strings.ToLower(strings.TrimSpace(provider))
	var names []string
	switch p {
	case ai.ProviderDeepSeek:
		names = []string{"DEEPSEEK_API_KEY"}
	case ai.ProviderOpenAI:
		names = []string{"OPENAI_API_KEY"}
	case ai.ProviderAnthropic:
		names = []string{"ANTHROPIC_OAUTH_TOKEN", "ANTHROPIC_API_KEY"}
	default:
		if p != "" {
			upper := strings.ToUpper(strings.ReplaceAll(p, "-", "_")) + "_API_KEY"
			if IsValidEnvName(upper) {
				names = []string{upper}
			}
		}
	}
	for _, n := range names {
		if val, ok := ResolveEnvVar(n); ok {
			return val, true
		}
	}
	return "", false
}

// ValidateProfileID ensures profile IDs are safe, bounded, and not reserved route/prototype names.
func ValidateProfileID(id string) error {
	if len(id) == 0 || len(id) > 64 {
		return ErrBadRequest("配置标识须为 1..=64 位字母、数字、下划线或短横线，且不能为保留名")
	}
	switch id {
	case "active", "reload", "__proto__", "constructor", "prototype":
		return ErrBadRequest("配置标识须为 1..=64 位字母、数字、下划线或短横线，且不能为保留名")
	}
	for i := 0; i < len(id); i++ {
		b := id[i]
		ok := (b >= 'a' && b <= 'z') || (b >= 'A' && b <= 'Z') || (b >= '0' && b <= '9') || b == '_' || b == '-'
		if !ok {
			return ErrBadRequest("配置标识须为 1..=64 位字母、数字、下划线或短横线，且不能为保留名")
		}
	}
	return nil
}

func validateProviderURL(raw string) error {
	trimmed := strings.TrimSpace(raw)
	if (!strings.HasPrefix(trimmed, "http://") && !strings.HasPrefix(trimmed, "https://")) || len(trimmed) > 512 {
		return ErrBadRequest("baseUrl 必须以 http:// 或 https:// 开头")
	}
	return nil
}

func validateProviderAPI(raw string) error {
	switch strings.TrimSpace(raw) {
	case ai.APIAnthropicMessages, ai.APIOpenAICompletions, ai.APIOpenAIResponses:
		return nil
	default:
		return ErrBadRequest(fmt.Sprintf("不支持的协议 api '%s'（可选: anthropic-messages | openai-completions | openai-responses）", strings.TrimSpace(raw)))
	}
}

// UserHomeDir resolves user home directory across Windows and Unix.
func UserHomeDir() string {
	if v := strings.TrimSpace(os.Getenv("USERPROFILE")); v != "" {
		return v
	}
	if v := strings.TrimSpace(os.Getenv("HOME")); v != "" {
		return v
	}
	if h, err := os.UserHomeDir(); err == nil && strings.TrimSpace(h) != "" {
		return h
	}
	return ""
}

// DefaultGlobalConfigPath returns ~/.xgbot/config.toml (empty if home cannot be determined).
func DefaultGlobalConfigPath() string {
	h := UserHomeDir()
	if h == "" {
		return ""
	}
	return filepath.Join(h, ConfigDirName, ConfigFileName)
}

// ProjectConfigPath returns <cwd>/.xgbot/config.toml.
func ProjectConfigPath(cwd string) string {
	return filepath.Join(cwd, ConfigDirName, ConfigFileName)
}

// DiscoverConfigPath discovers config.toml with precedence:
// 1. Explicit --config / XGBOT_CONFIG
// 2. Existing project-local <cwd>/.xgbot/config.toml
// 3. Global ~/.xgbot/config.toml
// NEVER discovers .pi/config.toml.
func DiscoverConfigPath(explicit, cwd string) string {
	if strings.TrimSpace(explicit) != "" {
		return strings.TrimSpace(explicit)
	}
	local := ProjectConfigPath(cwd)
	if info, err := os.Stat(local); err == nil && !info.IsDir() {
		return local
	}
	return DefaultGlobalConfigPath()
}

// EffectiveProvider returns the profile's provider or falls back to profile id.
func (p ProviderProfile) EffectiveProvider(id string) string {
	if s := strings.TrimSpace(p.Provider); s != "" {
		return s
	}
	return id
}

// EffectiveAPI returns the profile's API or defaults to anthropic-messages.
func (p ProviderProfile) EffectiveAPI() string {
	if s := strings.TrimSpace(p.API); s != "" {
		return s
	}
	return ai.APIAnthropicMessages
}

// EffectiveModel returns the profile's model ID or defaults to deepseek-flash.
func (p ProviderProfile) EffectiveModel() string {
	if s := strings.TrimSpace(p.Model); s != "" {
		return s
	}
	return ai.DeepSeekAnthropicDefaultModel
}

// ToModel builds a concrete ai.Model by applying this profile over base.
func (p ProviderProfile) ToModel(id string, base ai.Model) ai.Model {
	return ApplyModelOverrides(
		base,
		p.EffectiveProvider(id),
		p.Model,
		p.API,
		p.BaseURL,
		p.ContextWindow,
		p.MaxTokens,
	)
}

// KeySpec returns (keyMode, envKeyName, literalValue).
func (p ProviderProfile) KeySpec() (keyMode, envKey, literal string) {
	if envName := strings.TrimSpace(p.EnvKey); envName != "" {
		return "env", envName, ""
	}
	if raw := strings.TrimSpace(p.APIKey); raw != "" {
		if envName, ok := ExtractEnvRef(raw); ok {
			return "env", envName, ""
		}
		return "literal", "", raw
	}
	return "none", "", ""
}

// ResolveKeyWith resolves the runtime API key using the provided environment lookup.
func (p ProviderProfile) ResolveKeyWith(id string, envLookup func(string) (string, bool)) (string, bool) {
	mode, envName, literal := p.KeySpec()
	switch mode {
	case "env":
		if envLookup == nil {
			return "", false
		}
		if val, ok := envLookup(envName); ok && strings.TrimSpace(val) != "" {
			return val, true
		}
		return "", false
	case "literal":
		return literal, true
	default:
		provider := p.EffectiveProvider(id)
		return GetEnvAPIKey(provider)
	}
}

// ResolveKey resolves the runtime API key using ResolveEnvVar.
func (p ProviderProfile) ResolveKey(id string) (string, bool) {
	return p.ResolveKeyWith(id, ResolveEnvVar)
}

// ToSummary constructs a sanitized ProviderSummary without ever exposing plaintext secrets.
func (p ProviderProfile) ToSummary(id string, base ai.Model, active bool) ProviderSummary {
	model := p.ToModel(id, base)
	keyMode, envKey, literal := p.KeySpec()
	_, configured := p.ResolveKey(id)
	var preview string
	if literal != "" {
		preview = MaskAPIKey(literal)
	}
	name := strings.TrimSpace(p.Name)
	if name == "" {
		name = id
	}
	return ProviderSummary{
		ID:            id,
		Name:          name,
		Provider:      model.Provider,
		API:           model.API,
		BaseURL:       model.BaseURL,
		Model:         model.ID,
		ContextWindow: copyUint64Ptr(p.ContextWindow),
		MaxTokens:     copyUint64Ptr(p.MaxTokens),
		KeyMode:       keyMode,
		EnvKey:        envKey,
		KeyPreview:    preview,
		KeyConfigured: configured,
		Active:        active,
	}
}

func copyUint64Ptr(v *uint64) *uint64 {
	if v == nil {
		return nil
	}
	c := *v
	return &c
}

// ParseXgbotConfigTOML parses TOML content supporting both Codex-native and shorthand schemas.
func ParseXgbotConfigTOML(raw string) (XgbotConfigFile, error) {
	var dec rawXgbotConfigFile
	if _, err := toml.Decode(raw, &dec); err != nil {
		return XgbotConfigFile{}, err
	}
	cfg := XgbotConfigFile{
		ModelProvider:  strings.TrimSpace(dec.ModelProvider),
		FastProvider:   strings.TrimSpace(dec.FastProvider),
		StrongProvider: strings.TrimSpace(dec.StrongProvider),
		Thinking:       strings.TrimSpace(dec.Thinking),
		ModelProviders: make(map[string]ProviderProfile),
	}
	if cfg.ModelProvider == "" {
		cfg.ModelProvider = strings.TrimSpace(dec.ActiveProvider)
	}
	for id, prof := range dec.Providers {
		cfg.ModelProviders[id] = prof
	}
	for id, prof := range dec.ModelProviders {
		cfg.ModelProviders[id] = prof
	}
	return cfg, nil
}

// LoadXgbotConfigFile loads config.toml from path. Returns (nil, nil) if the file does not exist.
func LoadXgbotConfigFile(path string) (*XgbotConfigFile, error) {
	data, err := os.ReadFile(path)
	if err != nil {
		if errors.Is(err, os.ErrNotExist) {
			return nil, nil
		}
		return nil, fmt.Errorf("读取配置文件 %s 失败: %w", path, err)
	}
	parsed, err := ParseXgbotConfigTOML(string(data))
	if err != nil {
		return nil, fmt.Errorf("解析配置文件 %s 失败: %w", path, err)
	}
	return &parsed, nil
}

// SaveAtomic atomically writes the config file to disk (0600 on Unix).
func (c XgbotConfigFile) SaveAtomic(path string) error {
	if strings.TrimSpace(path) == "" {
		return ErrInternal("无效的配置文件路径")
	}
	var buf bytes.Buffer
	enc := toml.NewEncoder(&buf)
	if err := enc.Encode(c); err != nil {
		return ErrInternal(fmt.Sprintf("序列化 config.toml 失败: %v", err))
	}
	if err := atomicWriteFile(path, buf.Bytes(), 0o600); err != nil {
		return ErrInternal(fmt.Sprintf("写入配置文件失败: %v", err))
	}
	return nil
}

// ActiveProfile returns the active profile if model_provider points to an existing entry.
func (c XgbotConfigFile) ActiveProfile() (string, ProviderProfile, bool) {
	if c.ModelProvider == "" || c.ModelProviders == nil {
		return "", ProviderProfile{}, false
	}
	p, ok := c.ModelProviders[c.ModelProvider]
	if !ok {
		return "", ProviderProfile{}, false
	}
	return c.ModelProvider, p, true
}

// ParsedThinking parses the optional thinking field.
func (c XgbotConfigFile) ParsedThinking() (ai.ThinkingLevel, bool, error) {
	t := strings.TrimSpace(c.Thinking)
	if t == "" {
		return "", false, nil
	}
	lvl, err := ParseThinkingLevel(t)
	if err != nil {
		return "", false, err
	}
	return lvl, true, nil
}

// Clone returns a deep copy of XgbotConfigFile.
func (c XgbotConfigFile) Clone() XgbotConfigFile {
	out := XgbotConfigFile{
		ModelProvider:  c.ModelProvider,
		FastProvider:   c.FastProvider,
		StrongProvider: c.StrongProvider,
		Thinking:       c.Thinking,
		ModelProviders: make(map[string]ProviderProfile, len(c.ModelProviders)),
	}
	for k, v := range c.ModelProviders {
		v.ContextWindow = copyUint64Ptr(v.ContextWindow)
		v.MaxTokens = copyUint64Ptr(v.MaxTokens)
		out.ModelProviders[k] = v
	}
	return out
}

// ProviderStore is a thread-safe runtime store for .xgbot/config.toml provider profiles & hot-switching.
type ProviderStore struct {
	mu              sync.RWMutex
	path            string
	file            XgbotConfigFile
	baseModel       ai.Model
	fallbackAPIKey  string
	runtimeSwitched bool
}

// NewProviderStore creates a new ProviderStore.
func NewProviderStore(path string, file XgbotConfigFile, baseModel ai.Model, fallbackAPIKey string) *ProviderStore {
	if file.ModelProviders == nil {
		file.ModelProviders = make(map[string]ProviderProfile)
	}
	return &ProviderStore{
		path:           path,
		file:           file.Clone(),
		baseModel:      baseModel,
		fallbackAPIKey: fallbackAPIKey,
	}
}

// ActiveModel returns the current effective default ai.Model for new sessions and /health.
func (s *ProviderStore) ActiveModel() ai.Model {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if id, profile, ok := s.file.ActiveProfile(); ok && s.runtimeSwitched {
		return profile.ToModel(id, s.baseModel)
	}
	return s.baseModel
}

// ResolveAPIKey dynamically resolves an API key for a (provider, baseURL) pair.
//
// Priority:
// 1. Startup --api-key if set AND user hasn't hot-switched providers at runtime
// 2. Active profile's key if (provider, baseURL) matches (or baseURL is empty).
//    SECURITY: If active profile explicitly declares an env_key (keyMode != "none")
//    and that env var is unset, returns ("", false) — NEVER silently falls back!
// 3. Any saved profile matching (provider, baseURL), or matching provider
// 4. Process/registry environment via GetEnvAPIKey
func (s *ProviderStore) ResolveAPIKey(provider, baseURL string) (string, bool) {
	s.mu.RLock()
	defer s.mu.RUnlock()

	if !s.runtimeSwitched {
		if k := strings.TrimSpace(s.fallbackAPIKey); k != "" {
			return k, true
		}
	}

	matchesTarget := func(id string, p ProviderProfile) bool {
		m := p.ToModel(id, s.baseModel)
		if m.Provider != provider {
			return false
		}
		if strings.TrimSpace(baseURL) != "" {
			return m.BaseURL == baseURL
		}
		return true
	}

	if id, active, ok := s.file.ActiveProfile(); ok {
		if matchesTarget(id, active) {
			keyMode, _, _ := active.KeySpec()
			if keyMode != "none" {
				return active.ResolveKey(id)
			}
			if k, found := active.ResolveKey(id); found {
				return k, true
			}
		}
	}

	// Deterministic iteration over sorted profile IDs.
	ids := s.sortedIDsLocked()
	for _, id := range ids {
		profile := s.file.ModelProviders[id]
		if matchesTarget(id, profile) {
			if k, found := profile.ResolveKey(id); found {
				return k, true
			}
		}
	}
	for _, id := range ids {
		profile := s.file.ModelProviders[id]
		if profile.EffectiveProvider(id) == provider {
			if k, found := profile.ResolveKey(id); found {
				return k, true
			}
		}
	}
	return GetEnvAPIKey(provider)
}

func (s *ProviderStore) sortedIDsLocked() []string {
	ids := make([]string, 0, len(s.file.ModelProviders))
	for id := range s.file.ModelProviders {
		ids = append(ids, id)
	}
	sort.Strings(ids)
	return ids
}

// Snapshot returns the sanitized ProvidersSnapshot for HTTP responses.
func (s *ProviderStore) Snapshot() ProvidersSnapshot {
	s.mu.RLock()
	defer s.mu.RUnlock()

	activeID, activeProf, hasActive := s.file.ActiveProfile()
	activeModel := s.baseModel
	if hasActive && s.runtimeSwitched {
		activeModel = activeProf.ToModel(activeID, s.baseModel)
	}

	ids := s.sortedIDsLocked()
	summaries := make([]ProviderSummary, 0, len(ids))
	for _, id := range ids {
		prof := s.file.ModelProviders[id]
		summaries = append(summaries, prof.ToSummary(id, s.baseModel, hasActive && id == activeID))
	}

	fastID := s.file.FastProvider
	if fastID != "" {
		if _, ok := s.file.ModelProviders[fastID]; !ok {
			fastID = ""
		}
	}
	strongID := s.file.StrongProvider
	if strongID != "" {
		if _, ok := s.file.ModelProviders[strongID]; !ok {
			strongID = ""
		}
	}

	return ProvidersSnapshot{
		ConfigPath:     s.path,
		ActiveID:       activeID,
		FastID:         fastID,
		StrongID:       strongID,
		ActiveProvider: activeModel.Provider,
		ActiveModel:    activeModel.ID,
		ActiveAPI:      activeModel.API,
		ActiveBaseURL:  activeModel.BaseURL,
		Providers:      summaries,
	}
}

// ModelRole identifies one of the 3 model orchestration tiers.
type ModelRole string

const (
	ModelRoleMain   ModelRole = "main"
	ModelRoleFast   ModelRole = "fast"
	ModelRoleStrong ModelRole = "strong"
)

// ResolvedModelRoute carries the resolved model, thinking effort, and API key for a role.
type ResolvedModelRoute struct {
	Role     ModelRole
	Model    ai.Model
	Thinking ai.ThinkingLevel
	APIKey   string
}

// RoleModel returns the configured model and API key for an optional role ("fast" or "strong"),
// returning ok=false when that slot is unset (so the caller strictly falls back to main).
func (s *ProviderStore) RoleModel(role ModelRole) (ai.Model, string, bool) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	var id string
	switch role {
	case ModelRoleFast:
		id = s.file.FastProvider
	case ModelRoleStrong:
		id = s.file.StrongProvider
	default:
		return ai.Model{}, "", false
	}
	if id == "" {
		return ai.Model{}, "", false
	}
	prof, ok := s.file.ModelProviders[id]
	if !ok {
		return ai.Model{}, "", false
	}
	m := prof.ToModel(id, s.baseModel)
	key, _ := prof.ResolveKey(id)
	return m, key, true
}

// SetRoles updates the optional fastId and/or strongId model role slots and persists atomically.
// Passing an empty string clears that slot so it falls back to the active main model.
func (s *ProviderStore) SetRoles(req SetRoleProvidersRequest) (ProvidersSnapshot, error) {
	s.mu.Lock()
	next := s.file.Clone()
	if req.FastID != nil {
		fid := strings.TrimSpace(*req.FastID)
		if fid != "" {
			if err := ValidateProfileID(fid); err != nil {
				s.mu.Unlock()
				return ProvidersSnapshot{}, err
			}
			if _, ok := next.ModelProviders[fid]; !ok {
				s.mu.Unlock()
				return ProvidersSnapshot{}, ErrNotFound(fmt.Sprintf("未找到快模型配置 '%s'", fid))
			}
		}
		next.FastProvider = fid
	}
	if req.StrongID != nil {
		sid := strings.TrimSpace(*req.StrongID)
		if sid != "" {
			if err := ValidateProfileID(sid); err != nil {
				s.mu.Unlock()
				return ProvidersSnapshot{}, err
			}
			if _, ok := next.ModelProviders[sid]; !ok {
				s.mu.Unlock()
				return ProvidersSnapshot{}, ErrNotFound(fmt.Sprintf("未找到强模型/顾问配置 '%s'", sid))
			}
		}
		next.StrongProvider = sid
	}
	if s.path != "" {
		if err := next.SaveAtomic(s.path); err != nil {
			s.mu.Unlock()
			return ProvidersSnapshot{}, err
		}
	}
	s.file = next
	s.mu.Unlock()
	return s.Snapshot(), nil
}

// SetActive switches the active provider profile and persists config.toml atomically.
func (s *ProviderStore) SetActive(id string) (ProvidersSnapshot, error) {
	if err := ValidateProfileID(id); err != nil {
		return ProvidersSnapshot{}, err
	}
	s.mu.Lock()
	if _, ok := s.file.ModelProviders[id]; !ok {
		s.mu.Unlock()
		return ProvidersSnapshot{}, ErrNotFound(fmt.Sprintf("未找到配置 '%s'", id))
	}
	next := s.file.Clone()
	next.ModelProvider = id
	if s.path != "" {
		if err := next.SaveAtomic(s.path); err != nil {
			s.mu.Unlock()
			return ProvidersSnapshot{}, err
		}
	}
	s.file = next
	s.runtimeSwitched = true
	s.mu.Unlock()
	return s.Snapshot(), nil
}

// Upsert creates or updates a provider profile. When keyMode=="literal" and apiKey is blank,
// preserves the existing literal key on edit.
func (s *ProviderStore) Upsert(id string, req UpsertProviderRequest) (ProvidersSnapshot, error) {
	if err := ValidateProfileID(id); err != nil {
		return ProvidersSnapshot{}, err
	}
	provider := strings.TrimSpace(req.Provider)
	if provider == "" || len(provider) > 64 {
		return ProvidersSnapshot{}, ErrBadRequest("provider 不能为空")
	}
	if err := validateProviderAPI(req.API); err != nil {
		return ProvidersSnapshot{}, err
	}
	if err := validateProviderURL(req.BaseURL); err != nil {
		return ProvidersSnapshot{}, err
	}
	model := strings.TrimSpace(req.Model)
	if model == "" || len(model) > 160 {
		return ProvidersSnapshot{}, ErrBadRequest("model 不能为空")
	}

	keyMode := strings.TrimSpace(req.KeyMode)
	var envKey, incomingAPIKey string
	switch keyMode {
	case "env":
		envVar := strings.TrimSpace(req.EnvKey)
		if envVar == "" {
			return ProvidersSnapshot{}, ErrBadRequest("环境变量名不能为空")
		}
		if !IsValidEnvName(envVar) {
			return ProvidersSnapshot{}, ErrBadRequest(fmt.Sprintf("环境变量名 '%s' 格式无效（仅允许字母、数字和下划线）", envVar))
		}
		envKey = envVar
	case "literal":
		incomingAPIKey = strings.TrimSpace(req.APIKey)
	case "none":
		// no key
	default:
		return ProvidersSnapshot{}, ErrBadRequest(fmt.Sprintf("不支持的 keyMode '%s'（可选: env | literal | none）", keyMode))
	}

	s.mu.Lock()
	existing, hasExisting := s.file.ModelProviders[id]
	var finalAPIKey string
	if keyMode == "literal" {
		if incomingAPIKey != "" {
			finalAPIKey = incomingAPIKey
		} else if hasExisting && strings.TrimSpace(existing.APIKey) != "" {
			finalAPIKey = existing.APIKey
		} else {
			s.mu.Unlock()
			return ProvidersSnapshot{}, ErrBadRequest("请输入密钥字符串")
		}
	}

	var cw, mt *uint64
	if req.ContextWindow != nil && *req.ContextWindow > 0 {
		v := *req.ContextWindow
		cw = &v
	}
	if req.MaxTokens != nil && *req.MaxTokens > 0 {
		v := *req.MaxTokens
		mt = &v
	}

	profile := ProviderProfile{
		Name:          strings.TrimSpace(req.Name),
		Provider:      provider,
		API:           strings.TrimSpace(req.API),
		BaseURL:       strings.TrimSpace(req.BaseURL),
		Model:         model,
		EnvKey:        envKey,
		APIKey:        finalAPIKey,
		ContextWindow: cw,
		MaxTokens:     mt,
	}

	next := s.file.Clone()
	next.ModelProviders[id] = profile
	if req.SetActive || next.ModelProvider == "" {
		next.ModelProvider = id
	}
	if s.path != "" {
		if err := next.SaveAtomic(s.path); err != nil {
			s.mu.Unlock()
			return ProvidersSnapshot{}, err
		}
	}
	switchedActive := next.ModelProvider == id
	s.file = next
	if req.SetActive || switchedActive {
		s.runtimeSwitched = true
	}
	s.mu.Unlock()
	return s.Snapshot(), nil
}

// Delete removes a provider profile and clears any role slot referencing it.
func (s *ProviderStore) Delete(id string) (ProvidersSnapshot, error) {
	if err := ValidateProfileID(id); err != nil {
		return ProvidersSnapshot{}, err
	}
	s.mu.Lock()
	if _, ok := s.file.ModelProviders[id]; !ok {
		s.mu.Unlock()
		return ProvidersSnapshot{}, ErrNotFound(fmt.Sprintf("未找到配置 '%s'", id))
	}
	next := s.file.Clone()
	delete(next.ModelProviders, id)
	if next.FastProvider == id {
		next.FastProvider = ""
	}
	if next.StrongProvider == id {
		next.StrongProvider = ""
	}
	if next.ModelProvider == id {
		next.ModelProvider = ""
		if len(next.ModelProviders) > 0 {
			keys := make([]string, 0, len(next.ModelProviders))
			for k := range next.ModelProviders {
				keys = append(keys, k)
			}
			sort.Strings(keys)
			next.ModelProvider = keys[0]
		}
	}
	if s.path != "" {
		if err := next.SaveAtomic(s.path); err != nil {
			s.mu.Unlock()
			return ProvidersSnapshot{}, err
		}
	}
	s.file = next
	s.runtimeSwitched = true
	s.mu.Unlock()
	return s.Snapshot(), nil
}

// Reload reloads .xgbot/config.toml from disk so manual editor changes apply immediately.
func (s *ProviderStore) Reload() (ProvidersSnapshot, error) {
	s.mu.Lock()
	if s.path == "" {
		s.mu.Unlock()
		return ProvidersSnapshot{}, ErrBadRequest("当前未绑定 config.toml 路径")
	}
	loaded, err := LoadXgbotConfigFile(s.path)
	if err != nil {
		s.mu.Unlock()
		return ProvidersSnapshot{}, ErrBadRequest(err.Error())
	}
	if loaded == nil {
		s.file = XgbotConfigFile{ModelProviders: make(map[string]ProviderProfile)}
	} else {
		s.file = loaded.Clone()
	}
	s.runtimeSwitched = true
	s.mu.Unlock()
	return s.Snapshot(), nil
}

// ActiveSecrets returns resolved non-empty API keys across configured provider profiles
// for in-process secret redaction (never exposed to HTTP responses).
func (s *ProviderStore) ActiveSecrets() []string {
	s.mu.RLock()
	defer s.mu.RUnlock()
	var out []string
	if k := strings.TrimSpace(s.fallbackAPIKey); k != "" {
		out = append(out, k)
	}
	for id, prof := range s.file.ModelProviders {
		if k, ok := prof.ResolveKey(id); ok && strings.TrimSpace(k) != "" {
			out = append(out, k)
		}
	}
	return out
}

// ProfileFromModel seeds a default ProviderProfile from an ai.Model.
func ProfileFromModel(name string, model ai.Model, envKey string) ProviderProfile {
	cw := model.ContextWindow
	mt := model.MaxTokens
	return ProviderProfile{
		Name:          name,
		Provider:      model.Provider,
		API:           model.API,
		BaseURL:       model.BaseURL,
		Model:         model.ID,
		EnvKey:        envKey,
		ContextWindow: &cw,
		MaxTokens:     &mt,
	}
}
