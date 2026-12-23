//! Codex-style `.xgbot/config.toml` provider & API key profile management.
//!
//! Supports both direct string keys (`api_key = "sk-..."`) and system
//! environment variable references (`env_key = "DEEPSEEK_API_KEY"`, or
//! `api_key = "${DEEPSEEK_API_KEY}"`).
//!
//! Security boundary: HTTP responses (`ProviderSummary`) NEVER include
//! plaintext API keys — only masked previews or env var names.
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use pi_agent::ThinkingLevel;
use pi_ai::{get_env_api_key, known_api, known_provider, Model};
use serde::{Deserialize, Serialize};

use crate::config::{apply_model_overrides, parse_thinking_level};
use crate::error::ServerError;

/// Directory name under user home or workspace root (all lowercase, never `.pi`).
pub const CONFIG_DIR_NAME: &str = ".xgbot";
/// Config filename inside `.xgbot/`.
pub const CONFIG_FILE_NAME: &str = "config.toml";

/// On-disk TOML schema modeled after Codex's `config.toml`.
/// Accepts both Codex-native `model_provider` / `[model_providers.<id>]`
/// and shorthand `active_provider` / `[providers.<id>]`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct XgbotConfigFile {
    #[serde(
        default,
        alias = "active_provider",
        skip_serializing_if = "Option::is_none"
    )]
    pub model_provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<String>,
    #[serde(
        default,
        alias = "providers",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub model_providers: BTreeMap<String, ProviderProfile>,
}

/// One named provider / key configuration under `[model_providers.<id>]`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProviderProfile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// System environment variable name storing the key (e.g. `DEEPSEEK_API_KEY`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env_key: Option<String>,
    /// Direct string API key (or `${ENV_VAR}` syntax). Never returned in plaintext over HTTP.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
}

/// Sanitized provider view safe for HTTP APIs & Web UI rendering (zero plaintext keys).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderSummary {
    pub id: String,
    pub name: String,
    pub provider: String,
    pub api: String,
    pub base_url: String,
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
    /// `"env"` | `"literal"` | `"none"`
    pub key_mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub env_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_preview: Option<String>,
    pub key_configured: bool,
    pub active: bool,
}

/// Snapshot returned by `GET /providers`, `PUT /providers/*`, `DELETE /providers/*`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProvidersSnapshot {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_id: Option<String>,
    pub active_provider: String,
    pub active_model: String,
    pub active_api: String,
    pub active_base_url: String,
    pub providers: Vec<ProviderSummary>,
}

/// Request body for `PUT /providers/{id}`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UpsertProviderRequest {
    pub name: Option<String>,
    pub provider: String,
    pub api: String,
    pub base_url: String,
    pub model: String,
    /// `"env"` | `"literal"` | `"none"`
    pub key_mode: String,
    pub env_key: Option<String>,
    /// Only used when `key_mode == "literal"`. Empty/omitted preserves existing literal key on edit.
    pub api_key: Option<String>,
    pub context_window: Option<u64>,
    pub max_tokens: Option<u64>,
    #[serde(default)]
    pub set_active: bool,
}

/// Request body for `PUT /providers/active`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SetActiveProviderRequest {
    pub id: String,
}

/// Mask a secret key for display without leaking sensitive material.
pub fn mask_api_key(key: &str) -> String {
    let trimmed = key.trim();
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() <= 8 {
        return "••••".to_string();
    }
    let head: String = chars[..3].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}••••{tail}")
}

/// Extract an environment variable name if `raw` uses `${VAR}` or `$VAR` syntax.
pub fn extract_env_ref(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    let inner = if let Some(rest) = trimmed.strip_prefix("${").and_then(|s| s.strip_suffix('}')) {
        rest.trim()
    } else {
        trimmed.strip_prefix('$')?.trim()
    };
    if is_valid_env_name(inner) {
        Some(inner)
    } else {
        None
    }
}

pub fn is_valid_env_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .enumerate()
            .all(|(i, b)| b == b'_' || b.is_ascii_alphabetic() || (i > 0 && b.is_ascii_digit()))
}

/// Resolve an environment variable from the current process first, and on Windows
/// fall back to User (`HKCU\Environment`) and System (`HKLM\...\Environment`)
/// registry hives so newly added Windows environment variables work immediately
/// without restarting the terminal or server.
pub fn resolve_env_var(name: &str) -> Option<String> {
    if !is_valid_env_name(name) {
        return None;
    }
    if let Ok(val) = std::env::var(name) {
        if !val.trim().is_empty() {
            return Some(val);
        }
    }
    #[cfg(windows)]
    {
        for hive in [
            r"HKCU\Environment",
            r"HKLM\SYSTEM\CurrentControlSet\Control\Session Manager\Environment",
        ] {
            if let Some(val) = query_windows_reg_env(hive, name) {
                return Some(val);
            }
        }
    }
    None
}

#[cfg(windows)]
fn query_windows_reg_env(hive: &str, name: &str) -> Option<String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let out = std::process::Command::new("reg")
        .args(["query", hive, "/v", name])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    parse_reg_query_value(&stdout)
}

#[cfg(any(windows, test))]
fn parse_reg_query_value(stdout: &str) -> Option<String> {
    for line in stdout.lines() {
        for marker in ["REG_SZ", "REG_EXPAND_SZ"] {
            if let Some(idx) = line.find(marker) {
                let value = line[idx + marker.len()..].trim();
                if !value.is_empty() {
                    return Some(value.to_string());
                }
            }
        }
    }
    None
}

pub fn validate_profile_id(id: &str) -> Result<(), ServerError> {
    if id.is_empty()
        || id.len() > 64
        || matches!(id, "active" | "reload" | "__proto__" | "constructor" | "prototype")
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(ServerError::BadRequest(
            "配置标识须为 1..=64 位字母、数字、下划线或短横线，且不能为保留名".into(),
        ));
    }
    Ok(())
}

fn validate_url(url: &str) -> Result<(), ServerError> {
    let trimmed = url.trim();
    if !(trimmed.starts_with("http://") || trimmed.starts_with("https://")) || trimmed.len() > 512 {
        return Err(ServerError::BadRequest(
            "baseUrl 必须以 http:// 或 https:// 开头".into(),
        ));
    }
    Ok(())
}

fn validate_api(api: &str) -> Result<(), ServerError> {
    match api.trim() {
        known_api::ANTHROPIC_MESSAGES
        | known_api::OPENAI_COMPLETIONS
        | known_api::OPENAI_RESPONSES => Ok(()),
        other => Err(ServerError::BadRequest(format!(
            "不支持的协议 api '{other}'（可选: anthropic-messages | openai-completions | openai-responses）"
        ))),
    }
}

/// Resolve user home directory across Windows and Unix without extra crates.
pub fn user_home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Default global config file: `~/.xgbot/config.toml`.
pub fn default_global_config_path() -> Option<PathBuf> {
    user_home_dir().map(|h| h.join(CONFIG_DIR_NAME).join(CONFIG_FILE_NAME))
}

/// Project-local config file: `<cwd>/.xgbot/config.toml`.
pub fn project_config_path(cwd: &Path) -> PathBuf {
    cwd.join(CONFIG_DIR_NAME).join(CONFIG_FILE_NAME)
}

/// Discover config file path with precedence:
/// 1. Explicit `--config` / `XGBOT_CONFIG`
/// 2. Existing project-local `<cwd>/.xgbot/config.toml`
/// 3. Global `~/.xgbot/config.toml`
pub fn discover_config_path(explicit: Option<PathBuf>, cwd: &Path) -> Option<PathBuf> {
    if let Some(path) = explicit {
        return Some(path);
    }
    let local = project_config_path(cwd);
    if local.is_file() {
        return Some(local);
    }
    default_global_config_path()
}

impl ProviderProfile {
    pub fn effective_provider(&self, id: &str) -> String {
        self.provider
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(id)
            .to_string()
    }

    pub fn effective_api(&self) -> String {
        self.api
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(known_api::ANTHROPIC_MESSAGES)
            .to_string()
    }

    pub fn effective_model(&self) -> String {
        self.model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("deepseek-flash")
            .to_string()
    }

    /// Build a concrete [`Model`] by applying this profile over `base`.
    pub fn to_model(&self, id: &str, base: &Model) -> Model {
        apply_model_overrides(
            base,
            Some(self.effective_provider(id)),
            self.model.clone(),
            self.api.clone(),
            self.base_url.clone(),
            self.context_window,
            self.max_tokens,
        )
    }

    /// Determine `(key_mode, env_key_name, literal_value)` cleanly.
    pub fn key_spec(&self) -> (&'static str, Option<&str>, Option<&str>) {
        if let Some(env_name) = self
            .env_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return ("env", Some(env_name), None);
        }
        if let Some(raw) = self
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if let Some(env_name) = extract_env_ref(raw) {
                return ("env", Some(env_name), None);
            }
            return ("literal", None, Some(raw));
        }
        ("none", None, None)
    }

    /// Resolve the actual runtime API key using the provided environment lookup.
    pub fn resolve_key_with<F>(&self, id: &str, env_lookup: F) -> Option<String>
    where
        F: Fn(&str) -> Option<String>,
    {
        match self.key_spec() {
            ("env", Some(env_name), _) => env_lookup(env_name).filter(|s| !s.trim().is_empty()),
            ("literal", _, Some(secret)) => Some(secret.to_string()),
            _ => {
                let provider = self.effective_provider(id);
                // Fall back to provider-standard env lookup (DEEPSEEK_API_KEY, OPENAI_API_KEY, etc.)
                get_env_api_key(&provider, None)
            }
        }
    }

    pub fn resolve_key(&self, id: &str) -> Option<String> {
        self.resolve_key_with(id, resolve_env_var)
    }

    pub fn to_summary(&self, id: &str, base: &Model, active: bool) -> ProviderSummary {
        let model = self.to_model(id, base);
        let (key_mode, env_key, literal) = self.key_spec();
        let resolved = self.resolve_key(id);
        let key_preview = literal.map(mask_api_key);
        ProviderSummary {
            id: id.to_string(),
            name: self
                .name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(id)
                .to_string(),
            provider: model.provider,
            api: model.api,
            base_url: model.base_url,
            model: model.id,
            context_window: self.context_window,
            max_tokens: self.max_tokens,
            key_mode: key_mode.to_string(),
            env_key: env_key.map(str::to_string),
            key_preview,
            key_configured: resolved.is_some(),
            active,
        }
    }
}

impl XgbotConfigFile {
    pub fn load(path: &Path) -> Result<Option<Self>, String> {
        let raw = match fs::read_to_string(path) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("读取配置文件 {} 失败: {e}", path.display())),
        };
        let parsed: Self = toml::from_str(&raw)
            .map_err(|e| format!("解析配置文件 {} 失败: {e}", path.display()))?;
        Ok(Some(parsed))
    }

    pub fn save_atomic(&self, path: &Path) -> Result<(), ServerError> {
        let parent = path
            .parent()
            .ok_or_else(|| ServerError::Internal("无效的配置文件路径".into()))?;
        fs::create_dir_all(parent)
            .map_err(|e| ServerError::Internal(format!("创建配置目录失败: {e}")))?;
        let text = toml::to_string_pretty(self)
            .map_err(|e| ServerError::Internal(format!("序列化 config.toml 失败: {e}")))?;
        let mut tmp = tempfile::NamedTempFile::new_in(parent)
            .map_err(|e| ServerError::Internal(format!("创建临时配置文件失败: {e}")))?;
        use std::io::Write;
        tmp.as_file_mut()
            .write_all(text.as_bytes())
            .map_err(|e| ServerError::Internal(format!("写入配置文件失败: {e}")))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = tmp
                .as_file()
                .set_permissions(fs::Permissions::from_mode(0o600));
        }
        tmp.as_file()
            .sync_all()
            .map_err(|e| ServerError::Internal(format!("刷盘配置文件失败: {e}")))?;
        tmp.persist(path)
            .map_err(|e| ServerError::Internal(format!("替换配置文件失败: {e}")))?;
        Ok(())
    }

    pub fn active_profile(&self) -> Option<(&str, &ProviderProfile)> {
        let id = self.model_provider.as_deref()?;
        self.model_providers.get(id).map(|p| (id, p))
    }

    pub fn parsed_thinking(&self) -> Result<Option<ThinkingLevel>, String> {
        self.thinking
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(parse_thinking_level)
            .transpose()
    }
}

struct StoreInner {
    path: Option<PathBuf>,
    file: XgbotConfigFile,
    /// Startup/fallback model & explicit CLI `--api-key` when no active profile overrides them.
    base_model: Model,
    fallback_api_key: Option<String>,
    /// True once user switches/edits active profile at runtime, overriding startup `--api-key`.
    runtime_switched: bool,
}

/// Thread-safe runtime store for `.xgbot/config.toml` provider profiles & hot-switching.
#[derive(Clone)]
pub struct ProviderStore(Arc<RwLock<StoreInner>>);

impl ProviderStore {
    pub fn new(
        path: Option<PathBuf>,
        file: XgbotConfigFile,
        base_model: Model,
        fallback_api_key: Option<String>,
    ) -> Self {
        Self(Arc::new(RwLock::new(StoreInner {
            path,
            file,
            base_model,
            fallback_api_key,
            runtime_switched: false,
        })))
    }

    /// Current effective default [`Model`] for new sessions and `/health`.
    pub fn active_model(&self) -> Model {
        let g = self.0.read().expect("provider store read");
        if let Some((id, profile)) = g.file.active_profile() {
            if g.runtime_switched {
                return profile.to_model(id, &g.base_model);
            }
        }
        g.base_model.clone()
    }

    /// Resolve API key dynamically for a `(provider, base_url)` pair.
    ///
    /// Priority:
    /// 1. Startup `--api-key` if set AND user hasn't hot-switched providers at runtime
    /// 2. Active profile's key if `(provider, base_url)` matches (or `base_url` is omitted)
    /// 3. Any saved profile matching `(provider, base_url)`, or matching `provider`
    /// 4. Process environment via `pi_ai::get_env_api_key`
    pub fn resolve_api_key(&self, provider: &str, base_url: Option<&str>) -> Option<String> {
        let g = self.0.read().expect("provider store read");
        if !g.runtime_switched {
            if let Some(k) = g
                .fallback_api_key
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(k.to_string());
            }
        }
        let matches_target = |id: &str, p: &ProviderProfile| -> bool {
            let m = p.to_model(id, &g.base_model);
            if m.provider != provider {
                return false;
            }
            match base_url {
                Some(url) if !url.trim().is_empty() => m.base_url == url,
                _ => true,
            }
        };
        if let Some((id, active)) = g.file.active_profile() {
            if matches_target(id, active) {
                let (key_mode, _, _) = active.key_spec();
                if key_mode != "none" {
                    return active.resolve_key(id);
                }
                if let Some(k) = active.resolve_key(id) {
                    return Some(k);
                }
            }
        }
        for (id, profile) in &g.file.model_providers {
            if matches_target(id, profile) {
                if let Some(k) = profile.resolve_key(id) {
                    return Some(k);
                }
            }
        }
        // Fallback: match by provider name alone across profiles
        for (id, profile) in &g.file.model_providers {
            if profile.effective_provider(id) == provider {
                if let Some(k) = profile.resolve_key(id) {
                    return Some(k);
                }
            }
        }
        get_env_api_key(provider, None)
    }

    pub fn snapshot(&self) -> ProvidersSnapshot {
        let g = self.0.read().expect("provider store read");
        let active_id = g
            .file
            .active_profile()
            .map(|(id, _)| id.to_string());
        let active_model = if let Some((id, p)) = g.file.active_profile() {
            if g.runtime_switched {
                p.to_model(id, &g.base_model)
            } else {
                g.base_model.clone()
            }
        } else {
            g.base_model.clone()
        };
        let providers = g
            .file
            .model_providers
            .iter()
            .map(|(id, p)| {
                let is_active = active_id.as_deref() == Some(id.as_str());
                p.to_summary(id, &g.base_model, is_active)
            })
            .collect();
        ProvidersSnapshot {
            config_path: g.path.as_ref().map(|p| p.display().to_string()),
            active_id,
            active_provider: active_model.provider,
            active_model: active_model.id,
            active_api: active_model.api,
            active_base_url: active_model.base_url,
            providers,
        }
    }

    pub fn set_active(&self, id: &str) -> Result<ProvidersSnapshot, ServerError> {
        validate_profile_id(id)?;
        {
            let mut g = self.0.write().expect("provider store write");
            if !g.file.model_providers.contains_key(id) {
                return Err(ServerError::NotFound(format!("未找到配置 '{id}'")));
            }
            let mut next = g.file.clone();
            next.model_provider = Some(id.to_string());
            if let Some(path) = g.path.clone() {
                next.save_atomic(&path)?;
            }
            g.file = next;
            g.runtime_switched = true;
        }
        Ok(self.snapshot())
    }

    pub fn upsert(
        &self,
        id: &str,
        req: UpsertProviderRequest,
    ) -> Result<ProvidersSnapshot, ServerError> {
        validate_profile_id(id)?;
        let provider = req.provider.trim().to_string();
        if provider.is_empty() || provider.len() > 64 {
            return Err(ServerError::BadRequest("provider 不能为空".into()));
        }
        validate_api(&req.api)?;
        validate_url(&req.base_url)?;
        let model = req.model.trim().to_string();
        if model.is_empty() || model.len() > 160 {
            return Err(ServerError::BadRequest("model 不能为空".into()));
        }

        let (env_key, api_key) = match req.key_mode.trim() {
            "env" => {
                let var = req
                    .env_key
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| ServerError::BadRequest("环境变量名不能为空".into()))?;
                if !is_valid_env_name(var) {
                    return Err(ServerError::BadRequest(format!(
                        "环境变量名 '{var}' 格式无效（仅允许字母、数字和下划线）"
                    )));
                }
                (Some(var.to_string()), None)
            }
            "literal" => {
                let incoming = req
                    .api_key
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                (None, incoming)
            }
            "none" => (None, None),
            other => {
                return Err(ServerError::BadRequest(format!(
                    "不支持的 keyMode '{other}'（可选: env | literal | none）"
                )));
            }
        };

        {
            let mut g = self.0.write().expect("provider store write");
            let existing = g.file.model_providers.get(id).cloned();
            let final_api_key = if req.key_mode.trim() == "literal" {
                match api_key {
                    Some(k) => Some(k),
                    None => Some(
                        existing
                            .as_ref()
                            .and_then(|p| p.api_key.clone())
                            .filter(|k| !k.trim().is_empty())
                            .ok_or_else(|| ServerError::BadRequest("请输入密钥字符串".into()))?,
                    ),
                }
            } else {
                None
            };
            let profile = ProviderProfile {
                name: req
                    .name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
                provider: Some(provider),
                api: Some(req.api.trim().to_string()),
                base_url: Some(req.base_url.trim().to_string()),
                model: Some(model),
                env_key,
                api_key: final_api_key,
                context_window: req.context_window.filter(|&v| v > 0),
                max_tokens: req.max_tokens.filter(|&v| v > 0),
            };
            let mut next = g.file.clone();
            next.model_providers.insert(id.to_string(), profile);
            if req.set_active || next.model_provider.is_none() {
                next.model_provider = Some(id.to_string());
            }
            if let Some(path) = g.path.clone() {
                next.save_atomic(&path)?;
            }
            let switched_active = next.model_provider.as_deref() == Some(id);
            g.file = next;
            if req.set_active || switched_active {
                g.runtime_switched = true;
            }
        }
        Ok(self.snapshot())
    }

    pub fn delete(&self, id: &str) -> Result<ProvidersSnapshot, ServerError> {
        validate_profile_id(id)?;
        {
            let mut g = self.0.write().expect("provider store write");
            if !g.file.model_providers.contains_key(id) {
                return Err(ServerError::NotFound(format!("未找到配置 '{id}'")));
            }
            let mut next = g.file.clone();
            next.model_providers.remove(id);
            if next.model_provider.as_deref() == Some(id) {
                next.model_provider = next.model_providers.keys().next().cloned();
            }
            if let Some(path) = g.path.clone() {
                next.save_atomic(&path)?;
            }
            g.file = next;
            g.runtime_switched = true;
        }
        Ok(self.snapshot())
    }

    /// Reload `.xgbot/config.toml` from disk so manual editor changes apply immediately.
    pub fn reload(&self) -> Result<ProvidersSnapshot, ServerError> {
        {
            let mut g = self.0.write().expect("provider store write");
            let Some(path) = g.path.clone() else {
                return Err(ServerError::BadRequest("当前未绑定 config.toml 路径".into()));
            };
            let loaded = XgbotConfigFile::load(&path)
                .map_err(ServerError::BadRequest)?
                .unwrap_or_default();
            g.file = loaded;
            g.runtime_switched = true;
        }
        Ok(self.snapshot())
    }
}

/// Seed a convenient default profile from a model when writing the very first config.
pub fn profile_from_model(name: &str, model: &Model, env_key: Option<&str>) -> ProviderProfile {
    ProviderProfile {
        name: Some(name.to_string()),
        provider: Some(model.provider.clone()),
        api: Some(model.api.clone()),
        base_url: Some(model.base_url.clone()),
        model: Some(model.id.clone()),
        env_key: env_key.map(str::to_string),
        api_key: None,
        context_window: Some(model.context_window),
        max_tokens: Some(model.max_tokens),
    }
}

/// Default env variable name guess for common providers.
pub fn default_env_key_for_provider(provider: &str) -> Option<&'static str> {
    match provider {
        known_provider::DEEPSEEK => Some("DEEPSEEK_API_KEY"),
        known_provider::OPENAI => Some("OPENAI_API_KEY"),
        known_provider::ANTHROPIC => Some("ANTHROPIC_API_KEY"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_keys_and_never_leaks_plaintext() {
        assert_eq!(mask_api_key("sk-1234567890abcdef"), "sk-••••cdef");
        assert_eq!(mask_api_key("short"), "••••");
        assert_eq!(extract_env_ref("${DEEPSEEK_API_KEY}"), Some("DEEPSEEK_API_KEY"));
        assert_eq!(extract_env_ref("$OPENAI_API_KEY"), Some("OPENAI_API_KEY"));
        assert_eq!(extract_env_ref("sk-plain-key"), None);
    }

    #[test]
    fn parses_codex_style_toml_with_both_env_key_and_literal_string() {
        let toml_text = r#"
model_provider = "relay"
thinking = "medium"

[model_providers.deepseek]
name = "DeepSeek 官方"
provider = "deepseek"
api = "anthropic-messages"
base_url = "https://api.deepseek.com/anthropic"
model = "deepseek-flash"
env_key = "DEEPSEEK_API_KEY"

[model_providers.relay]
name = "备用中转"
provider = "openai"
api = "openai-completions"
base_url = "https://relay.example.com/v1"
model = "gpt-5"
api_key = "sk-secret-value-9988"

[model_providers.dollar_ref]
provider = "anthropic"
api = "anthropic-messages"
base_url = "https://api.anthropic.com"
model = "claude-sonnet"
api_key = "${MY_CUSTOM_ANTHROPIC_KEY}"
"#;
        let parsed: XgbotConfigFile = toml::from_str(toml_text).unwrap();
        assert_eq!(parsed.model_provider.as_deref(), Some("relay"));
        assert_eq!(parsed.parsed_thinking().unwrap(), Some(ThinkingLevel::Medium));

        let ds = &parsed.model_providers["deepseek"];
        assert_eq!(ds.key_spec(), ("env", Some("DEEPSEEK_API_KEY"), None));
        assert_eq!(
            ds.resolve_key_with("deepseek", |k| (k == "DEEPSEEK_API_KEY").then(|| "env-ds-key".into())),
            Some("env-ds-key".into())
        );

        let relay = &parsed.model_providers["relay"];
        assert_eq!(relay.key_spec(), ("literal", None, Some("sk-secret-value-9988")));
        assert_eq!(relay.resolve_key_with("relay", |_| None), Some("sk-secret-value-9988".into()));

        let dollar = &parsed.model_providers["dollar_ref"];
        assert_eq!(dollar.key_spec(), ("env", Some("MY_CUSTOM_ANTHROPIC_KEY"), None));
        assert_eq!(
            dollar.resolve_key_with("dollar_ref", |k| (k == "MY_CUSTOM_ANTHROPIC_KEY").then(|| "from-env".into())),
            Some("from-env".into())
        );

        // Summary must NEVER expose plaintext literal key
        let base = crate::config::default_deepseek_anthropic_model();
        let summary = relay.to_summary("relay", &base, true);
        let serialized = serde_json::to_string(&summary).unwrap();
        assert!(!serialized.contains("sk-secret-value-9988"));
        assert_eq!(summary.key_mode, "literal");
        assert_eq!(summary.key_preview.as_deref(), Some("sk-••••9988"));
        assert!(summary.key_configured);
    }

    #[test]
    fn parses_shorthand_active_provider_and_providers_aliases_and_respects_explicit_env_key() {
        let toml_text = r#"
active_provider = "deepseek"

[providers.deepseek]
name = "DeepSeek 官方"
provider = "deepseek"
api = "anthropic-messages"
base_url = "https://api.deepseek.com/anthropic"
model = "deepseek-flash"
env_key = "XGBOT_TEST_NONEXISTENT_KEY_XYZ"

[providers.relay]
name = "中转站"
provider = "openai"
api = "openai-completions"
base_url = "https://relay.example.com/v1"
model = "gpt-5-mini"
api_key = "sk-relay-99998888"
"#;
        let parsed: XgbotConfigFile = toml::from_str(toml_text).unwrap();
        assert_eq!(parsed.model_provider.as_deref(), Some("deepseek"));
        assert_eq!(parsed.model_providers.len(), 2);
        assert!(parsed.model_providers.contains_key("deepseek"));
        assert!(parsed.model_providers.contains_key("relay"));

        // When active profile explicitly declares an unset env_key, ProviderStore must NOT
        // silently fall back to process DEEPSEEK_API_KEY.
        let base = crate::config::default_deepseek_anthropic_model();
        let store = ProviderStore::new(None, parsed, base, None);
        assert_eq!(
            store.resolve_api_key("deepseek", Some("https://api.deepseek.com/anthropic")),
            None
        );
        assert_eq!(
            store.resolve_api_key("openai", Some("https://relay.example.com/v1")),
            Some("sk-relay-99998888".into())
        );

        let sample_reg = "\r\nHKEY_LOCAL_MACHINE\\SYSTEM\\CurrentControlSet\\Control\\Session Manager\\Environment\r\n    DEEPSEEK_API_KEY_W    REG_SZ    sk-sample-value-1234\r\n\r\n";
        assert_eq!(
            parse_reg_query_value(sample_reg).as_deref(),
            Some("sk-sample-value-1234")
        );
    }
}
