package server

import (
	"fmt"
	"os"
	"path/filepath"
	"strconv"
	"strings"

	"github.com/wuonhai/XGbot/internal/agent"
	"github.com/wuonhai/XGbot/internal/ai"
	"github.com/wuonhai/XGbot/internal/session"
	"github.com/wuonhai/XGbot/internal/tools"
)

// ToolsMode selects which built-in toolset is exposed to sessions.
type ToolsMode string

const (
	ToolsModeReadOnly ToolsMode = "read_only"
	ToolsModeCoding   ToolsMode = "coding"
	ToolsModeAll      ToolsMode = "all"
	ToolsModeNone     ToolsMode = "none"
)

// ParseToolsMode parses a CLI/config tools mode string.
func ParseToolsMode(raw string) (ToolsMode, error) {
	switch strings.ToLower(strings.TrimSpace(raw)) {
	case "read_only", "read-only", "readonly":
		return ToolsModeReadOnly, nil
	case "coding":
		return ToolsModeCoding, nil
	case "all":
		return ToolsModeAll, nil
	case "none":
		return ToolsModeNone, nil
	default:
		return "", fmt.Errorf("invalid tools mode '%s' (expected: read_only | coding | all | none)", strings.TrimSpace(raw))
	}
}

// ServerConfig holds runtime configuration for the XGbot HTTP/SSE server.
type ServerConfig struct {
	Cwd                   string
	SessionsDir           string
	SkillDirs             []string
	MCPConfig             string
	DefaultModel          ai.Model
	DefaultSystemPrompt   string
	ToolsMode             ToolsMode
	ConfirmTools          []string
	CORSOrigins           []string
	APIKey                string
	CacheRetention        ai.CacheRetention
	DefaultThinkingLevel  ai.ThinkingLevel
	Compaction            session.CompactionSettings
	ExtraTools            []agent.Tool
	SubagentRegistry      *session.SubagentRegistry
	SubagentModelResolver session.SubagentModelResolver
	EnableWebTools        bool
	WebToolsConfig        *tools.WebToolsConfig
	DiscoverableTools     *tools.DiscoverableToolRegistry
	ConfigPath            string
	ProvidersFile         XgbotConfigFile
	// Optional custom StreamFn override (used primarily in unit tests).
	StreamFn ai.StreamFunc
	// Optional static workspace memory notes loaded via --memory-file.
	WorkspaceNotes string
	// Enable opt-in learned workspace memory (--memory).
	MemoryEnabled bool
	// Enable administrator UI inspection views (--admin or XGBOT_ADMIN=1).
	AdminMode bool
	// Optional local frontend directory (--web-dir or XGBOT_WEB_DIR) served live from disk
	// via os.DirFS instead of embedded assets (zero Go rebuild needed while editing web/*).
	WebDir string
	// Persistent WAL SQLite database path (--db, defaults to <cwd>/.xgbot/xgbot.db).
	DBPath string
	// Bunny batch coalescing window in milliseconds (--coalesce-ms, defaults to 2000).
	CoalesceMs int
}

// CLIArgs holds parsed CLI configuration for the xgbot binary.
type CLIArgs struct {
	Host       string
	Port       uint16
	Config     ServerConfig
	MemoryFile string
	Memory     bool
}

// DefaultServerConfig returns a ServerConfig with XGbot defaults
// (sessions_dir defaulting to <cwd>/.xgbot/sessions, DeepSeek Anthropic 400K/128K model).
func DefaultServerConfig() ServerConfig {
	cwd, err := os.Getwd()
	if err != nil || cwd == "" {
		cwd = "."
	}
	comp := session.DefaultCompactionSettings()
	comp.ThresholdRatio = 0.60
	return ServerConfig{
		Cwd:                  cwd,
		SessionsDir:          filepath.Join(cwd, ConfigDirName, "sessions"),
		DefaultModel:         DefaultDeepSeekAnthropicModel(),
		DefaultSystemPrompt:  "You are XGbot, a concise and rigorous assistant. Prefer dedicated structured tools (read, ls, find, grep, edit, write, web_search, web_fetch) over bash/shell commands; only invoke bash when no structured tool can perform the task.",
		ToolsMode:            ToolsModeAll,
		CacheRetention:       ai.CacheRetentionShort,
		DefaultThinkingLevel: ai.ThinkingHigh,
		Compaction:           comp,
		SubagentRegistry:     session.WithDefaultDocumentPreset(),
		DiscoverableTools:    tools.NewDiscoverableToolRegistry(),
	}
}

// ResolveThinkingLevel computes the effective thinking level for a model and optional session override.
func (c *ServerConfig) ResolveThinkingLevel(model ai.Model, sessionOverride *ai.ThinkingLevel) ai.ThinkingLevel {
	if sessionOverride != nil && *sessionOverride != "" {
		return *sessionOverride
	}
	if !model.Reasoning && (model.Provider == ai.ProviderDeepSeek || c.DefaultModel.Reasoning) {
		return ai.ThinkingOff
	}
	return c.DefaultThinkingLevel
}

// ResolveAPIKey resolves API key from explicit config or environment variables.
func (c *ServerConfig) ResolveAPIKey(provider string) string {
	if k := strings.TrimSpace(c.APIKey); k != "" {
		return k
	}
	if k, ok := GetEnvAPIKey(provider); ok {
		return k
	}
	return ""
}

// ResolveWebToolsConfig returns effective WebToolsConfig inheriting DeepSeek API key when unset.
func (c *ServerConfig) ResolveWebToolsConfig() tools.WebToolsConfig {
	cfg := tools.DefaultWebToolsConfig()
	if c.WebToolsConfig != nil {
		cfg = *c.WebToolsConfig
	}
	if strings.TrimSpace(cfg.APIKey) == "" {
		cfg.APIKey = c.ResolveAPIKey(ai.ProviderDeepSeek)
	}
	return cfg
}

// WebToolsActive reports whether web tools should be active given an optional per-session override.
func (c *ServerConfig) WebToolsActive(enableOverride *bool) bool {
	enabled := c.EnableWebTools
	if enableOverride != nil {
		enabled = *enableOverride
	}
	return enabled && c.ToolsMode != ToolsModeNone && c.ResolveWebToolsConfig().IsReady()
}

// BuildChildBaseToolsWithWeb builds non-subagent base tools sorted lexicographically by Name().
func (c *ServerConfig) BuildChildBaseToolsWithWeb(enableWebOverride *bool, webCfg tools.WebToolsConfig) []agent.Tool {
	var list []agent.Tool
	switch c.ToolsMode {
	case ToolsModeReadOnly:
		list = tools.CreateReadOnlyTools(c.Cwd)
	case ToolsModeCoding:
		list = tools.CreateCodingTools(c.Cwd)
	case ToolsModeAll:
		list = tools.CreateAllTools(c.Cwd)
	case ToolsModeNone:
		list = nil
	default:
		list = tools.CreateAllTools(c.Cwd)
	}

	webEnabled := c.EnableWebTools
	if enableWebOverride != nil {
		webEnabled = *enableWebOverride
	}
	if webEnabled && c.ToolsMode != ToolsModeNone && webCfg.IsReady() {
		list = append(list, tools.CreateWebTools(webCfg)...)
	}
	if c.DiscoverableTools != nil && c.DiscoverableTools.Len() > 0 && c.ToolsMode != ToolsModeNone {
		list = append(list, tools.CreateToolHubTool(c.DiscoverableTools))
	}
	if len(c.ExtraTools) > 0 {
		list = append(list, c.ExtraTools...)
	}
	return tools.SortTools(list)
}

// PrintCLIUsage prints CLI flags and defaults to stdout.
func PrintCLIUsage() {
	fmt.Print(`xgbot — Pure-Go HTTP/SSE Agent Server

OPTIONS:
  --host <ADDR>               Bind host (default: 127.0.0.1, env: PI_SERVER_HOST)
  --port <PORT>               Bind port (default: 3000, env: PI_SERVER_PORT)
  --cwd <DIR>                 Workspace root directory (default: current dir, env: PI_CWD)
  --web-dir <DIR>             Serve Web UI live from a local directory instead of embedded assets (dev mode, env: XGBOT_WEB_DIR)
  --config <FILE>             Path to .xgbot/config.toml (default: <cwd>/.xgbot/config.toml or ~/.xgbot/config.toml, env: XGBOT_CONFIG)
  --sessions-dir <DIR>        Persisted JSONL sessions directory (default: <cwd>/.xgbot/sessions, env: PI_SESSIONS_DIR)
  --memory                    Enable learned workspace memory & Dreaming in the session directory (default: enabled)
  --no-memory                 Disable learned workspace memory & Dreaming
  --memory-file <FILE>        Opt-in UTF-8 workspace notes, relative to --cwd
  --skill-dir <DIR>           Additional skill directory (repeatable)
  --mcp-config <FILE>         Trusted TOML server definitions (disabled until enabled in BOT)
  --provider <NAME>           Default provider (default: deepseek, env: PI_PROVIDER)
  --model <ID>                Default model ID (default: deepseek-flash, env: PI_MODEL)
  --api <API>                 Provider API (default: anthropic-messages, env: PI_API)
  --base-url <URL>            Provider base URL (default: https://api.deepseek.com/anthropic, env: PI_BASE_URL)
  --thinking <LEVEL>          Default thinking level: off|minimal|low|medium|high|xhigh|max (default: high, env: PI_THINKING_LEVEL)
  --context-window <TOKS>     Override model context window (default: 400000, env: PI_CONTEXT_WINDOW)
  --max-tokens <TOKS>         Override model max output tokens (default: 128000, env: PI_MAX_TOKENS)
  --system-prompt <TEXT>      Default system prompt
  --tools <MODE>              Toolset mode: read_only | coding | all | none (default: all)
  --enable-web-tools          Enable DeepSeek web_search & web_fetch when API key is ready (env: PI_ENABLE_WEB_TOOLS=1|true)
  --web-tools-base-url <URL>  Override DeepSeek web tools base URL (default: https://api.deepseek.com/v1/tools, env: PI_WEB_TOOLS_BASE_URL)
  --confirm-tool <NAME>       Tool requiring HITL approval (repeatable or comma-separated)
  --cors-origin <ORIGIN>      Allowed cross-origin browser Origin (repeatable or comma-separated; default: same-origin only; env: PI_CORS_ORIGINS)
  --api-key <KEY>             Explicit provider API key (optional; defaults to config/env lookup)
  -h, --help                  Show this help message
`)
}

// ParseCLIArgs parses os.Args[1:] and os.Environ(). Returns (nil, nil) if -h/--help was requested.
func ParseCLIArgs() (*CLIArgs, error) {
	env := make(map[string]string)
	for _, kv := range os.Environ() {
		if k, v, ok := strings.Cut(kv, "="); ok {
			env[k] = v
		}
	}
	return ParseCLIArgsWithEnv(os.Args[1:], env)
}

func envNonEmpty(env map[string]string, key string) string {
	return strings.TrimSpace(env[key])
}

// ParseCLIArgsWithEnv deterministically parses CLI arguments and environment variables.
func ParseCLIArgsWithEnv(args []string, env map[string]string) (*CLIArgs, error) {
	host := envNonEmpty(env, "PI_SERVER_HOST")
	if host == "" {
		host = "127.0.0.1"
	}
	var port uint16 = 3000
	if raw := envNonEmpty(env, "PI_SERVER_PORT"); raw != "" {
		if parsed, err := strconv.ParseUint(raw, 10, 16); err == nil {
			port = uint16(parsed)
		}
	}

	cfg := DefaultServerConfig()
	sessionsDirExplicit := false
	explicitConfigPath := envNonEmpty(env, "XGBOT_CONFIG")
	var memoryFile string
	memory := true

	if v := envNonEmpty(env, "PI_CWD"); v != "" {
		cfg.Cwd = v
	}
	if v := envNonEmpty(env, "XGBOT_WEB_DIR"); v != "" {
		cfg.WebDir = v
	}
	if v := envNonEmpty(env, "PI_SESSIONS_DIR"); v != "" {
		cfg.SessionsDir = v
		sessionsDirExplicit = true
	}
	if v := envNonEmpty(env, "PI_ENABLE_WEB_TOOLS"); v != "" {
		switch strings.ToLower(v) {
		case "1", "true", "yes", "on":
			cfg.EnableWebTools = true
		case "0", "false", "no", "off":
			cfg.EnableWebTools = false
		default:
			return nil, fmt.Errorf("invalid PI_ENABLE_WEB_TOOLS '%s' (expected: 1 | true | 0 | false)", v)
		}
	}
	if v := envNonEmpty(env, "PI_WEB_TOOLS_BASE_URL"); v != "" {
		wc := tools.DefaultWebToolsConfig()
		wc.BaseURL = v
		cfg.WebToolsConfig = &wc
	}
	if v := envNonEmpty(env, "PI_CORS_ORIGINS"); v != "" {
		for _, part := range strings.Split(v, ",") {
			if t := strings.TrimSpace(part); t != "" {
				cfg.CORSOrigins = append(cfg.CORSOrigins, t)
			}
		}
	}

	providerOverride := envNonEmpty(env, "PI_PROVIDER")
	modelOverride := envNonEmpty(env, "PI_MODEL")
	apiOverride := envNonEmpty(env, "PI_API")
	baseURLOverride := envNonEmpty(env, "PI_BASE_URL")

	var contextWindowOverride *uint64
	if raw := envNonEmpty(env, "PI_CONTEXT_WINDOW"); raw != "" {
		n, err := strconv.ParseUint(raw, 10, 64)
		if err != nil {
			return nil, fmt.Errorf("invalid PI_CONTEXT_WINDOW '%s'", raw)
		}
		contextWindowOverride = &n
	}
	var maxTokensOverride *uint64
	if raw := envNonEmpty(env, "PI_MAX_TOKENS"); raw != "" {
		n, err := strconv.ParseUint(raw, 10, 64)
		if err != nil {
			return nil, fmt.Errorf("invalid PI_MAX_TOKENS '%s'", raw)
		}
		maxTokensOverride = &n
	}
	var thinkingOverride *ai.ThinkingLevel
	if raw := envNonEmpty(env, "PI_THINKING_LEVEL"); raw != "" {
		lvl, err := ParseThinkingLevel(raw)
		if err != nil {
			return nil, err
		}
		thinkingOverride = &lvl
	}

	nextVal := func(i *int, flag string) (string, error) {
		if *i+1 >= len(args) {
			return "", fmt.Errorf("missing value for %s", flag)
		}
		*i++
		return args[*i], nil
	}

	for i := 0; i < len(args); i++ {
		arg := args[i]
		switch arg {
		case "-h", "--help":
			PrintCLIUsage()
			return nil, nil
		case "--host":
			v, err := nextVal(&i, "--host")
			if err != nil {
				return nil, err
			}
			host = v
		case "--port":
			v, err := nextVal(&i, "--port")
			if err != nil {
				return nil, err
			}
			p, err := strconv.ParseUint(v, 10, 16)
			if err != nil {
				return nil, fmt.Errorf("invalid port '%s'", v)
			}
			port = uint16(p)
		case "--cwd":
			v, err := nextVal(&i, "--cwd")
			if err != nil {
				return nil, err
			}
			cfg.Cwd = v
		case "--web-dir":
			v, err := nextVal(&i, "--web-dir")
			if err != nil {
				return nil, err
			}
			cfg.WebDir = v
		case "--config":
			v, err := nextVal(&i, "--config")
			if err != nil {
				return nil, err
			}
			explicitConfigPath = v
		case "--sessions-dir":
			v, err := nextVal(&i, "--sessions-dir")
			if err != nil {
				return nil, err
			}
			cfg.SessionsDir = v
			sessionsDirExplicit = true
		case "--db":
			v, err := nextVal(&i, "--db")
			if err != nil {
				return nil, err
			}
			cfg.DBPath = v
		case "--coalesce-ms":
			v, err := nextVal(&i, "--coalesce-ms")
			if err != nil {
				return nil, err
			}
			ms, err := strconv.Atoi(v)
			if err != nil || ms <= 0 {
				return nil, fmt.Errorf("invalid coalesce-ms '%s'", v)
			}
			cfg.CoalesceMs = ms
		case "--memory":
			memory = true
		case "--no-memory":
			memory = false
		case "--admin":
			cfg.AdminMode = true
		case "--memory-file":
			v, err := nextVal(&i, "--memory-file")
			if err != nil {
				return nil, err
			}
			memoryFile = v
		case "--mcp-config":
			v, err := nextVal(&i, arg)
			if err != nil {
				return nil, err
			}
			cfg.MCPConfig = v
		case "--skill-dir":
			v, err := nextVal(&i, "--skill-dir")
			if err != nil {
				return nil, err
			}
			cfg.SkillDirs = append(cfg.SkillDirs, v)
		case "--provider":
			v, err := nextVal(&i, "--provider")
			if err != nil {
				return nil, err
			}
			providerOverride = v
		case "--model":
			v, err := nextVal(&i, "--model")
			if err != nil {
				return nil, err
			}
			modelOverride = v
		case "--api":
			v, err := nextVal(&i, "--api")
			if err != nil {
				return nil, err
			}
			apiOverride = v
		case "--base-url":
			v, err := nextVal(&i, "--base-url")
			if err != nil {
				return nil, err
			}
			baseURLOverride = v
		case "--context-window":
			v, err := nextVal(&i, "--context-window")
			if err != nil {
				return nil, err
			}
			n, err := strconv.ParseUint(v, 10, 64)
			if err != nil {
				return nil, fmt.Errorf("invalid context-window '%s'", v)
			}
			contextWindowOverride = &n
		case "--max-tokens":
			v, err := nextVal(&i, "--max-tokens")
			if err != nil {
				return nil, err
			}
			n, err := strconv.ParseUint(v, 10, 64)
			if err != nil {
				return nil, fmt.Errorf("invalid max-tokens '%s'", v)
			}
			maxTokensOverride = &n
		case "--thinking":
			v, err := nextVal(&i, "--thinking")
			if err != nil {
				return nil, err
			}
			lvl, err := ParseThinkingLevel(v)
			if err != nil {
				return nil, err
			}
			thinkingOverride = &lvl
		case "--system-prompt":
			v, err := nextVal(&i, "--system-prompt")
			if err != nil {
				return nil, err
			}
			cfg.DefaultSystemPrompt = v
		case "--tools":
			v, err := nextVal(&i, "--tools")
			if err != nil {
				return nil, err
			}
			mode, err := ParseToolsMode(v)
			if err != nil {
				return nil, err
			}
			cfg.ToolsMode = mode
		case "--enable-web-tools":
			cfg.EnableWebTools = true
		case "--web-tools-base-url":
			v, err := nextVal(&i, "--web-tools-base-url")
			if err != nil {
				return nil, err
			}
			if cfg.WebToolsConfig == nil {
				wc := tools.DefaultWebToolsConfig()
				cfg.WebToolsConfig = &wc
			}
			cfg.WebToolsConfig.BaseURL = v
		case "--confirm-tool":
			v, err := nextVal(&i, "--confirm-tool")
			if err != nil {
				return nil, err
			}
			for _, part := range strings.Split(v, ",") {
				if t := strings.TrimSpace(part); t != "" {
					cfg.ConfirmTools = append(cfg.ConfirmTools, t)
				}
			}
		case "--cors-origin":
			v, err := nextVal(&i, "--cors-origin")
			if err != nil {
				return nil, err
			}
			for _, part := range strings.Split(v, ",") {
				if t := strings.TrimSpace(part); t != "" {
					cfg.CORSOrigins = append(cfg.CORSOrigins, t)
				}
			}
		case "--api-key":
			v, err := nextVal(&i, "--api-key")
			if err != nil {
				return nil, err
			}
			cfg.APIKey = v
		default:
			return nil, fmt.Errorf("unknown argument '%s' (use --help)", arg)
		}
	}

	if v := strings.ToLower(strings.TrimSpace(env["XGBOT_ADMIN"])); v == "1" || v == "true" {
		cfg.AdminMode = true
	}

	// Discover .xgbot/config.toml (--config/XGBOT_CONFIG > <cwd>/.xgbot/config.toml > ~/.xgbot/config.toml).
	resolvedConfigPath := explicitConfigPath
	if resolvedConfigPath == "" {
		local := ProjectConfigPath(cfg.Cwd)
		if info, err := os.Stat(local); err == nil && !info.IsDir() {
			resolvedConfigPath = local
		} else if h := envNonEmpty(env, "USERPROFILE"); h != "" {
			resolvedConfigPath = filepath.Join(h, ConfigDirName, ConfigFileName)
		} else if h := envNonEmpty(env, "HOME"); h != "" {
			resolvedConfigPath = filepath.Join(h, ConfigDirName, ConfigFileName)
		}
	}

	if resolvedConfigPath != "" {
		loaded, err := LoadXgbotConfigFile(resolvedConfigPath)
		if err != nil {
			return nil, err
		}
		if loaded != nil {
			if id, prof, ok := loaded.ActiveProfile(); ok {
				cfg.DefaultModel = prof.ToModel(id, cfg.DefaultModel)
				if cfg.APIKey == "" {
					if k, found := prof.ResolveKeyWith(id, func(name string) (string, bool) {
						v, exists := env[name]
						if strings.TrimSpace(v) != "" {
							return v, exists
						}
						return lookupWindowsRegistryEnv(name)
					}); found {
						cfg.APIKey = k
					}
				}
			}
			if thinkingOverride == nil {
				if lvl, ok, err := loaded.ParsedThinking(); err != nil {
					return nil, err
				} else if ok {
					thinkingOverride = &lvl
				}
			}
			cfg.ProvidersFile = *loaded
		} else {
			cw := uint64(400_000)
			mt := uint64(128_000)
			cfg.ProvidersFile = XgbotConfigFile{
				ModelProvider: "deepseek",
				ModelProviders: map[string]ProviderProfile{
					"deepseek": {
						Name:          "DeepSeek 官方",
						Provider:      ai.ProviderDeepSeek,
						API:           ai.APIAnthropicMessages,
						BaseURL:       ai.DeepSeekAnthropicBaseURL,
						Model:         ai.DeepSeekAnthropicDefaultModel,
						EnvKey:        "DEEPSEEK_API_KEY",
						ContextWindow: &cw,
						MaxTokens:     &mt,
					},
				},
			}
		}
		cfg.ConfigPath = resolvedConfigPath
	}

	cfg.DefaultModel = ApplyModelOverrides(
		cfg.DefaultModel,
		providerOverride,
		modelOverride,
		apiOverride,
		baseURLOverride,
		contextWindowOverride,
		maxTokensOverride,
	)

	if thinkingOverride != nil {
		cfg.DefaultThinkingLevel = *thinkingOverride
	} else if !cfg.DefaultModel.Reasoning {
		cfg.DefaultThinkingLevel = ai.ThinkingOff
	}

	if !sessionsDirExplicit {
		cfg.SessionsDir = filepath.Join(cfg.Cwd, ConfigDirName, "sessions")
	}

	cfg.MemoryEnabled = memory
	return &CLIArgs{
		Host:       host,
		Port:       port,
		Config:     cfg,
		MemoryFile: memoryFile,
		Memory:     memory,
	}, nil
}

// IntoAppState loads optional --memory-file and constructs an AppState.
func (c *CLIArgs) IntoAppState() (*AppState, error) {
	const maxMemoryFileBytes = 64 * 1024
	cfg := c.Config
	if strings.TrimSpace(c.MemoryFile) != "" {
		p := c.MemoryFile
		if !filepath.IsAbs(p) {
			p = filepath.Join(cfg.Cwd, p)
		}
		info, err := os.Stat(p)
		if err != nil {
			return nil, ErrBadRequest(fmt.Sprintf("Workspace memory %s: %v", p, err))
		}
		if info.Size() > maxMemoryFileBytes {
			return nil, ErrBadRequest("Workspace memory exceeds 64 KiB")
		}
		raw, err := os.ReadFile(p)
		if err != nil {
			return nil, ErrBadRequest(fmt.Sprintf("Workspace memory: %v", err))
		}
		cfg.WorkspaceNotes = string(raw)
	}
	if strings.TrimSpace(cfg.WebDir) != "" {
		absDir, err := filepath.Abs(strings.TrimSpace(cfg.WebDir))
		if err != nil {
			return nil, fmt.Errorf("invalid --web-dir %q: %w", cfg.WebDir, err)
		}
		info, err := os.Stat(absDir)
		if err != nil || !info.IsDir() {
			return nil, fmt.Errorf("invalid --web-dir %q: directory not found", cfg.WebDir)
		}
		idxInfo, err := os.Stat(filepath.Join(absDir, "index.html"))
		if err != nil || idxInfo.IsDir() {
			return nil, fmt.Errorf("invalid --web-dir %q: index.html not found", cfg.WebDir)
		}
		cfg.WebDir = absDir
	}
	cfg.MemoryEnabled = c.Memory
	return NewAppState(cfg)
}
