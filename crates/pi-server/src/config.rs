use std::collections::HashMap;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;

use pi_agent::{AgentTool, ThinkingLevel};
use pi_ai::{
    deepseek_anthropic_model, get_env_api_key, known_api, known_provider, CacheRetention, Model,
    ModelCost, ModelInputModality, DEEPSEEK_ANTHROPIC_BASE_URL, DEEPSEEK_ANTHROPIC_DEFAULT_MODEL,
};
use pi_session::{
    CompactionSettings, SubagentModelResolver, SubagentRegistry, SubagentTool, SubagentToolConfig,
    DEFAULT_SUBAGENT_MAX_DEPTH,
};
use pi_tools::{
    create_all_tools, create_coding_tools, create_read_only_tools, create_tool_hub_tool,
    create_web_tools, DiscoverableToolRegistry, WebToolsConfig,
};
use serde::{Deserialize, Serialize};

use crate::providers::{
    project_config_path, ProviderProfile, XgbotConfigFile, CONFIG_DIR_NAME, CONFIG_FILE_NAME,
};

/// Active toolset selection mode for `pi-server`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolsMode {
    ReadOnly,
    Coding,
    #[default]
    All,
    None,
}

impl FromStr for ToolsMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "read_only" | "read-only" | "readonly" => Ok(ToolsMode::ReadOnly),
            "coding" => Ok(ToolsMode::Coding),
            "all" => Ok(ToolsMode::All),
            "none" => Ok(ToolsMode::None),
            other => Err(format!(
                "invalid tools mode '{other}' (expected: read_only | coding | all | none)"
            )),
        }
    }
}

/// Default unified DeepSeek model (`deepseek-flash`) over DeepSeek's Anthropic-compatible endpoint
/// (`https://api.deepseek.com/anthropic`, `api: "anthropic-messages"`, 400K context / 128K max output,
/// `reasoning: true`).
pub fn default_deepseek_anthropic_model() -> Model {
    deepseek_anthropic_model(DEEPSEEK_ANTHROPIC_DEFAULT_MODEL)
}

/// Parse a CLI / environment thinking level string (`off|minimal|low|medium|high|xhigh|max`).
pub fn parse_thinking_level(raw: &str) -> Result<ThinkingLevel, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "off" => Ok(ThinkingLevel::Off),
        "minimal" => Ok(ThinkingLevel::Minimal),
        "low" => Ok(ThinkingLevel::Low),
        "medium" => Ok(ThinkingLevel::Medium),
        "high" => Ok(ThinkingLevel::High),
        "xhigh" => Ok(ThinkingLevel::Xhigh),
        "max" => Ok(ThinkingLevel::Max),
        other => Err(format!(
            "invalid thinking level '{other}' (expected: off | minimal | low | medium | high | xhigh | max)"
        )),
    }
}

/// DeepSeek `deepseek-chat` preset over DeepSeek's `/responses` API (`openai-responses`).
pub fn default_deepseek_responses_model() -> Model {
    Model {
        id: "deepseek-chat".to_string(),
        name: "DeepSeek Chat (Responses API)".to_string(),
        api: known_api::OPENAI_RESPONSES.to_string(),
        provider: known_provider::DEEPSEEK.to_string(),
        base_url: "https://api.deepseek.com".to_string(),
        reasoning: false,
        input: vec![ModelInputModality::Text],
        cost: ModelCost {
            input: 0.27,
            output: 1.10,
            cache_read: 0.07,
            cache_write: 0.0,
            image_output: None,
            tiers: None,
        },
        context_window: 65_536,
        max_tokens: 8_192,
        ..Model::default()
    }
}

/// Apply optional provider/model/api/base_url/window/max_tokens overrides cleanly on top of a base [`Model`].
pub fn apply_model_overrides(
    base: &Model,
    provider: Option<String>,
    model_id: Option<String>,
    api: Option<String>,
    base_url: Option<String>,
    context_window: Option<u64>,
    max_tokens: Option<u64>,
) -> Model {
    let provider = provider.filter(|s| !s.trim().is_empty());
    let model_id = model_id.filter(|s| !s.trim().is_empty());
    let api = api.filter(|s| !s.trim().is_empty());
    let base_url = base_url.filter(|s| !s.trim().is_empty());

    let effective_provider = provider.as_deref().unwrap_or(base.provider.as_str());
    let effective_model_id = model_id.as_deref().unwrap_or(base.id.as_str());
    let effective_api = api.as_deref().unwrap_or(base.api.as_str());

    let mut model = if effective_provider == known_provider::DEEPSEEK
        && effective_api == known_api::ANTHROPIC_MESSAGES
        && (model_id.is_some() || provider.is_some() || api.is_some())
    {
        deepseek_anthropic_model(effective_model_id)
    } else {
        base.clone()
    };

    if let Some(p) = provider {
        model.provider = p;
    }
    if let Some(m) = model_id {
        model.id = m.clone();
        model.name = m;
    }
    if let Some(a) = api {
        // When explicitly switching DeepSeek away from Anthropic Messages without specifying
        // a custom base_url, adjust off `/anthropic` to DeepSeek's OpenAI-compatible root.
        if base_url.is_none()
            && model.provider == known_provider::DEEPSEEK
            && a != known_api::ANTHROPIC_MESSAGES
            && model.base_url == DEEPSEEK_ANTHROPIC_BASE_URL
        {
            model.base_url = "https://api.deepseek.com".to_string();
        }
        model.api = a;
    }
    if let Some(url) = base_url {
        model.base_url = url;
    }
    if let Some(cw) = context_window {
        model.context_window = cw;
    }
    if let Some(mt) = max_tokens {
        model.max_tokens = mt;
    }

    model
}

/// Configuration for `pi-server`.
#[derive(Clone)]
pub struct ServerConfig {
    pub cwd: PathBuf,
    pub sessions_dir: PathBuf,
    pub skill_dirs: Vec<PathBuf>,
    pub default_model: Model,
    pub default_system_prompt: String,
    pub tools_mode: ToolsMode,
    pub confirm_tools: Vec<String>,
    pub cors_origins: Vec<String>,
    pub api_key: Option<String>,
    pub cache_retention: Option<CacheRetention>,
    pub default_thinking_level: ThinkingLevel,
    pub compaction: CompactionSettings,
    pub extra_tools: Vec<Arc<dyn AgentTool>>,
    pub subagent_registry: SubagentRegistry,
    pub subagent_model_resolver: Option<SubagentModelResolver>,
    pub enable_web_tools: bool,
    pub web_tools_config: Option<WebToolsConfig>,
    pub discoverable_tools: DiscoverableToolRegistry,
    /// Optional path to Codex-style `.xgbot/config.toml` for provider & key hot-switching.
    pub config_path: Option<PathBuf>,
    /// Loaded `.xgbot/config.toml` contents (kept empty by default for test isolation).
    pub providers_file: XgbotConfigFile,
}

/// Parsed CLI configuration for the `pi-server` binary.
#[derive(Clone)]
pub struct CliArgs {
    pub host: String,
    pub port: u16,
    pub config: ServerConfig,
    pub memory_file: Option<PathBuf>,
    pub memory: bool,
}

impl Default for ServerConfig {
    fn default() -> Self {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let sessions_dir = cwd.join(".pi").join("sessions");
        Self {
            cwd,
            sessions_dir,
            skill_dirs: Vec::new(),
            default_model: default_deepseek_anthropic_model(),
            default_system_prompt:
                "You are Pi, a concise and rigorous coding assistant. Use the available tools to inspect files accurately before answering."
                    .to_string(),
            tools_mode: ToolsMode::All,
            confirm_tools: Vec::new(),
            cors_origins: Vec::new(),
            api_key: None,
            cache_retention: Some(CacheRetention::Short),
            default_thinking_level: ThinkingLevel::High,
            compaction: CompactionSettings::default(),
            extra_tools: Vec::new(),
            subagent_registry: SubagentRegistry::with_default_document_preset(),
            subagent_model_resolver: None,
            enable_web_tools: false,
            web_tools_config: None,
            discoverable_tools: DiscoverableToolRegistry::new(),
            config_path: None,
            providers_file: XgbotConfigFile::default(),
        }
    }
}

impl ServerConfig {
    /// Resolve effective thinking level for a session given its active model and optional override.
    pub fn resolve_thinking_level(
        &self,
        model: &Model,
        session_override: Option<ThinkingLevel>,
    ) -> ThinkingLevel {
        if let Some(explicit) = session_override {
            return explicit;
        }
        if !model.reasoning
            && (model.provider == known_provider::DEEPSEEK || self.default_model.reasoning)
        {
            return ThinkingLevel::Off;
        }
        self.default_thinking_level
    }

    /// Resolve API key from explicit config or environment variables via `pi_ai::get_env_api_key`.
    pub fn resolve_api_key(&self, provider: &str) -> Option<String> {
        self.api_key
            .clone()
            .filter(|k| !k.trim().is_empty())
            .or_else(|| get_env_api_key(provider, None))
    }

    /// Resolve effective [`WebToolsConfig`], inheriting `self.resolve_api_key("deepseek")`
    /// when `web_tools_config.api_key` is `None`.
    pub fn resolve_web_tools_config(&self) -> WebToolsConfig {
        let mut cfg = self.web_tools_config.clone().unwrap_or_default();
        if cfg.api_key.is_none() {
            cfg.api_key = self.resolve_api_key(known_provider::DEEPSEEK);
        }
        cfg
    }

    /// DSH readiness gate: true only when web tools are enabled (or overridden on),
    /// `tools_mode != ToolsMode::None`, and `resolve_web_tools_config().is_ready()`.
    pub fn web_tools_active(&self, enable_override: Option<bool>) -> bool {
        let enabled = enable_override.unwrap_or(self.enable_web_tools);
        enabled && self.tools_mode != ToolsMode::None && self.resolve_web_tools_config().is_ready()
    }

    /// Build the non-subagent base tools according to `tools_mode`, optional readiness-gated
    /// web tools (`web_fetch`, `web_search`), and any `extra_tools`, sorted lexicographically
    /// by tool name. Used as the child toolset for subagents.
    pub fn build_child_base_tools_with_web(
        &self,
        enable_web_override: Option<bool>,
    ) -> Vec<Arc<dyn AgentTool>> {
        let mut tools = match self.tools_mode {
            ToolsMode::ReadOnly => create_read_only_tools(&self.cwd),
            ToolsMode::Coding => create_coding_tools(&self.cwd),
            ToolsMode::All => create_all_tools(&self.cwd),
            ToolsMode::None => Vec::new(),
        };
        if self.web_tools_active(enable_web_override) {
            tools.extend(create_web_tools(self.resolve_web_tools_config()));
        }
        if !self.discoverable_tools.is_empty() && self.tools_mode != ToolsMode::None {
            tools.push(create_tool_hub_tool(self.discoverable_tools.clone()));
        }
        tools.extend(self.extra_tools.iter().cloned());
        tools.sort_by(|a, b| a.name().cmp(b.name()));
        tools
    }

    /// Build the non-subagent base tools using the server's default `enable_web_tools` setting.
    pub fn build_child_base_tools(&self) -> Vec<Arc<dyn AgentTool>> {
        self.build_child_base_tools_with_web(None)
    }

    /// Build the parent's active tool list (including `subagent` when `subagent_registry` is
    /// non-empty), sorted lexicographically by tool name for byte-stable prefix KV caching.
    pub fn build_base_tools(&self) -> Vec<Arc<dyn AgentTool>> {
        let mut tools = self.build_child_base_tools();
        if !self.subagent_registry.names().is_empty() {
            let subagent_tool = SubagentTool::new(SubagentToolConfig {
                cwd: self.cwd.to_string_lossy().into_owned(),
                parent_model: self.default_model.clone(),
                parent_thinking_level: self.resolve_thinking_level(&self.default_model, None),
                registry: self.subagent_registry.clone(),
                base_tools: tools.clone(),
                skill_pool: Vec::new(),
                compaction: self.compaction,
                after_tool_call: None,
                stream_fn: None,
                api_key: self.resolve_api_key(&self.default_model.provider),
                simple_options: None,
                model_resolver: self.subagent_model_resolver.clone(),
                reports: None,
                current_depth: 0,
                max_depth: DEFAULT_SUBAGENT_MAX_DEPTH,
            });
            tools.push(Arc::new(subagent_tool));
            tools.sort_by(|a, b| a.name().cmp(b.name()));
        }
        tools
    }
}

/// Print CLI usage instructions for `pi-server`.
pub fn print_cli_usage() {
    println!(
        "pi-server — Headless Pi HTTP/SSE Agent Server\n\
         \n\
         OPTIONS:\n\
           --host <ADDR>             Bind host (default: 127.0.0.1, env: PI_SERVER_HOST)\n\
           --port <PORT>             Bind port (default: 3000, env: PI_SERVER_PORT)\n\
           --cwd <DIR>               Workspace root directory (default: current dir, env: PI_CWD)\n\
           --config <FILE>           Path to .xgbot/config.toml (default: <cwd>/.xgbot/config.toml or ~/.xgbot/config.toml, env: XGBOT_CONFIG)\n\
           --sessions-dir <DIR>      Persisted JSONL sessions directory (default: <cwd>/.pi/sessions, env: PI_SESSIONS_DIR)\n\
           --memory                  Enable learned workspace memory in the session directory\n\
           --memory-file <FILE>      Opt-in UTF-8 workspace notes, relative to --cwd\n\
           --skill-dir <DIR>         Additional skill directory (repeatable)\n\
           --provider <NAME>         Default provider (default: deepseek, env: PI_PROVIDER)\n\
           --model <ID>              Default model ID (default: deepseek-flash, env: PI_MODEL)\n\
           --api <API>               Provider API (default: anthropic-messages, env: PI_API)\n\
           --base-url <URL>          Provider base URL (default: https://api.deepseek.com/anthropic, env: PI_BASE_URL)\n\
           --thinking <LEVEL>        Default thinking level: off|minimal|low|medium|high|xhigh|max (default: high, env: PI_THINKING_LEVEL)\n\
           --context-window <TOKS>   Override model context window (default: 400000, env: PI_CONTEXT_WINDOW)\n\
           --max-tokens <TOKS>       Override model max output tokens (default: 128000, env: PI_MAX_TOKENS)\n\
           --system-prompt <TEXT>    Default system prompt\n\
           --tools <MODE>            Toolset mode: read_only | coding | all | none (default: all)\n\
           --enable-web-tools        Enable DeepSeek web_search & web_fetch when API key is ready (env: PI_ENABLE_WEB_TOOLS=1|true)\n\
           --web-tools-base-url <URL> Override DeepSeek web tools base URL (default: https://api.deepseek.com/v1/tools, env: PI_WEB_TOOLS_BASE_URL)\n\
           --confirm-tool <NAME>     Tool requiring HITL approval (repeatable or comma-separated)\n\
           --cors-origin <ORIGIN>    Allowed cross-origin browser Origin (repeatable or comma-separated; default: same-origin only; env: PI_CORS_ORIGINS)\n\
           --api-key <KEY>           Explicit provider API key (optional; defaults to env lookup)\n\
           -h, --help                Show this help message"
    );
}

fn next_val(args: &mut impl Iterator<Item = String>, flag: &str) -> Result<String, String> {
    args.next()
        .ok_or_else(|| format!("missing value for {flag}"))
}

fn env_non_empty(env: &HashMap<String, String>, key: &str) -> Option<String> {
    env.get(key)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Parse CLI arguments using the current process's `std::env::args()` and `std::env::vars()`.
pub fn parse_cli_args() -> Result<Option<CliArgs>, String> {
    let env_map: HashMap<String, String> = std::env::vars().collect();
    parse_cli_args_with_env(std::env::args().skip(1), &env_map)
}

/// Parse CLI arguments with an explicit environment variable map (deterministic & testable).
pub fn parse_cli_args_with_env<I, S>(
    args: I,
    env: &HashMap<String, String>,
) -> Result<Option<CliArgs>, String>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut host = env_non_empty(env, "PI_SERVER_HOST").unwrap_or_else(|| "127.0.0.1".to_string());
    let mut port: u16 = env_non_empty(env, "PI_SERVER_PORT")
        .and_then(|v| v.parse().ok())
        .unwrap_or(3000);

    let mut config = ServerConfig::default();
    let mut sessions_dir_explicit = false;
    let mut explicit_config_path = env_non_empty(env, "XGBOT_CONFIG").map(PathBuf::from);
    let mut memory_file = None;
    let mut memory = false;

    if let Some(cwd) = env_non_empty(env, "PI_CWD") {
        config.cwd = PathBuf::from(cwd);
    }
    if let Some(sdir) = env_non_empty(env, "PI_SESSIONS_DIR") {
        config.sessions_dir = PathBuf::from(sdir);
        sessions_dir_explicit = true;
    }
    if let Some(raw_web) = env_non_empty(env, "PI_ENABLE_WEB_TOOLS") {
        match raw_web.to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => config.enable_web_tools = true,
            "0" | "false" | "no" | "off" => config.enable_web_tools = false,
            _ => {
                return Err(format!(
                    "invalid PI_ENABLE_WEB_TOOLS '{raw_web}' (expected: 1 | true | 0 | false)"
                ));
            }
        }
    }
    if let Some(web_base) = env_non_empty(env, "PI_WEB_TOOLS_BASE_URL") {
        let web_cfg = config
            .web_tools_config
            .get_or_insert_with(WebToolsConfig::default);
        web_cfg.base_url = web_base;
    }

    if let Some(raw_cors) = env_non_empty(env, "PI_CORS_ORIGINS") {
        for part in raw_cors.split(',') {
            let trimmed = part.trim();
            if !trimmed.is_empty() {
                config.cors_origins.push(trimmed.to_string());
            }
        }
    }

    let mut provider_override = env_non_empty(env, "PI_PROVIDER");
    let mut model_override = env_non_empty(env, "PI_MODEL");
    let mut api_override = env_non_empty(env, "PI_API");
    let mut base_url_override = env_non_empty(env, "PI_BASE_URL");
    let mut context_window_override = env_non_empty(env, "PI_CONTEXT_WINDOW")
        .map(|raw| {
            raw.parse::<u64>()
                .map_err(|_| format!("invalid PI_CONTEXT_WINDOW '{raw}'"))
        })
        .transpose()?;
    let mut max_tokens_override = env_non_empty(env, "PI_MAX_TOKENS")
        .map(|raw| {
            raw.parse::<u64>()
                .map_err(|_| format!("invalid PI_MAX_TOKENS '{raw}'"))
        })
        .transpose()?;
    let mut thinking_override = env_non_empty(env, "PI_THINKING_LEVEL")
        .map(|raw| parse_thinking_level(&raw))
        .transpose()?;

    let mut iter = args.into_iter().map(Into::into);
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                print_cli_usage();
                return Ok(None);
            }
            "--host" => host = next_val(&mut iter, "--host")?,
            "--port" => {
                let raw = next_val(&mut iter, "--port")?;
                port = raw
                    .parse::<u16>()
                    .map_err(|_| format!("invalid port '{raw}'"))?;
            }
            "--cwd" => config.cwd = PathBuf::from(next_val(&mut iter, "--cwd")?),
            "--config" => explicit_config_path = Some(PathBuf::from(next_val(&mut iter, "--config")?)),
            "--sessions-dir" => {
                config.sessions_dir = PathBuf::from(next_val(&mut iter, "--sessions-dir")?);
                sessions_dir_explicit = true;
            }
            "--memory" => memory = true,
            "--memory-file" => {
                memory_file = Some(PathBuf::from(next_val(&mut iter, "--memory-file")?))
            }
            "--skill-dir" => {
                config
                    .skill_dirs
                    .push(PathBuf::from(next_val(&mut iter, "--skill-dir")?));
            }
            "--provider" => provider_override = Some(next_val(&mut iter, "--provider")?),
            "--model" => model_override = Some(next_val(&mut iter, "--model")?),
            "--api" => api_override = Some(next_val(&mut iter, "--api")?),
            "--base-url" => base_url_override = Some(next_val(&mut iter, "--base-url")?),
            "--context-window" => {
                let raw = next_val(&mut iter, "--context-window")?;
                context_window_override = Some(
                    raw.parse::<u64>()
                        .map_err(|_| format!("invalid context-window '{raw}'"))?,
                );
            }
            "--max-tokens" => {
                let raw = next_val(&mut iter, "--max-tokens")?;
                max_tokens_override = Some(
                    raw.parse::<u64>()
                        .map_err(|_| format!("invalid max-tokens '{raw}'"))?,
                );
            }
            "--thinking" => {
                let raw = next_val(&mut iter, "--thinking")?;
                thinking_override = Some(parse_thinking_level(&raw)?);
            }
            "--system-prompt" => {
                config.default_system_prompt = next_val(&mut iter, "--system-prompt")?;
            }
            "--tools" => {
                let raw = next_val(&mut iter, "--tools")?;
                config.tools_mode = ToolsMode::from_str(&raw)?;
            }
            "--enable-web-tools" => {
                config.enable_web_tools = true;
            }
            "--web-tools-base-url" => {
                let url = next_val(&mut iter, "--web-tools-base-url")?;
                let web_cfg = config
                    .web_tools_config
                    .get_or_insert_with(WebToolsConfig::default);
                web_cfg.base_url = url;
            }
            "--confirm-tool" => {
                let raw = next_val(&mut iter, "--confirm-tool")?;
                for part in raw.split(',') {
                    let trimmed = part.trim();
                    if !trimmed.is_empty() {
                        config.confirm_tools.push(trimmed.to_string());
                    }
                }
            }
            "--cors-origin" => {
                let raw = next_val(&mut iter, "--cors-origin")?;
                for part in raw.split(',') {
                    let trimmed = part.trim();
                    if !trimmed.is_empty() {
                        config.cors_origins.push(trimmed.to_string());
                    }
                }
            }
            "--api-key" => config.api_key = Some(next_val(&mut iter, "--api-key")?),
            other => return Err(format!("unknown argument '{other}' (use --help)")),
        }
    }

    // Discover `.xgbot/config.toml` from explicit `--config`/`XGBOT_CONFIG`,
    // project-local `<cwd>/.xgbot/config.toml`, or `~/.xgbot/config.toml` (via passed `env`).
    let resolved_config_path = explicit_config_path.or_else(|| {
        let local = project_config_path(&config.cwd);
        if local.is_file() {
            return Some(local);
        }
        env_non_empty(env, "USERPROFILE")
            .or_else(|| env_non_empty(env, "HOME"))
            .map(|h| PathBuf::from(h).join(CONFIG_DIR_NAME).join(CONFIG_FILE_NAME))
    });
    if let Some(ref cfg_path) = resolved_config_path {
        if let Some(loaded) = XgbotConfigFile::load(cfg_path)? {
            if let Some((id, active_profile)) = loaded.active_profile() {
                config.default_model = active_profile.to_model(id, &config.default_model);
                if config.api_key.is_none() {
                    config.api_key = active_profile.resolve_key_with(id, |k| env.get(k).cloned());
                }
            }
            if thinking_override.is_none() {
                if let Some(level) = loaded.parsed_thinking()? {
                    thinking_override = Some(level);
                }
            }
            config.providers_file = loaded;
        } else if !config.providers_file.model_providers.contains_key("deepseek") {
            let mut seeded = XgbotConfigFile {
                model_provider: Some("deepseek".to_string()),
                ..Default::default()
            };
            seeded.model_providers.insert(
                "deepseek".to_string(),
                ProviderProfile {
                    name: Some("DeepSeek 官方".to_string()),
                    provider: Some(known_provider::DEEPSEEK.to_string()),
                    api: Some(known_api::ANTHROPIC_MESSAGES.to_string()),
                    base_url: Some(DEEPSEEK_ANTHROPIC_BASE_URL.to_string()),
                    model: Some(DEEPSEEK_ANTHROPIC_DEFAULT_MODEL.to_string()),
                    env_key: Some("DEEPSEEK_API_KEY".to_string()),
                    api_key: None,
                    context_window: Some(400_000),
                    max_tokens: Some(128_000),
                },
            );
            config.providers_file = seeded;
        }
        config.config_path = Some(cfg_path.clone());
    }

    config.default_model = apply_model_overrides(
        &config.default_model,
        provider_override,
        model_override,
        api_override,
        base_url_override,
        context_window_override,
        max_tokens_override,
    );

    if let Some(level) = thinking_override {
        config.default_thinking_level = level;
    } else if !config.default_model.reasoning {
        config.default_thinking_level = ThinkingLevel::Off;
    }

    if !sessions_dir_explicit {
        config.sessions_dir = config.cwd.join(".pi").join("sessions");
    }

    Ok(Some(CliArgs {
        host,
        port,
        config,
        memory_file,
        memory,
    }))
}
