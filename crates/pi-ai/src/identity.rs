//! Client identity, User-Agent formatting, and provider attribution headers
//! matching `pi-mono/packages/ai/src/utils/identity.ts`.

use std::collections::HashMap;

use crate::types::{ClientAttribution, ClientIdentity, UserAgentMode, UserAgentPreset};

pub const PI_AI_VERSION: &str = env!("CARGO_PKG_VERSION");
const DEFAULT_CLIENT: &str = "pi-ai";
const NVIDIA_NIM_HOST: &str = "integrate.api.nvidia.com";
const OPENCODE_HOST: &str = "opencode.ai";

pub fn pi_attribution() -> ClientAttribution {
    ClientAttribution {
        name: "pi".to_string(),
        url: "https://pi.dev".to_string(),
        categories: Some(vec!["cli-agent".to_string()]),
    }
}

pub fn merge_client_identity(
    base: Option<&ClientIdentity>,
    override_id: Option<&ClientIdentity>,
) -> Option<ClientIdentity> {
    if base.is_none() && override_id.is_none() {
        return None;
    }
    let mut merged = base.cloned().unwrap_or_default();
    if let Some(ov) = override_id {
        if let Some(ua) = &ov.user_agent {
            merged.user_agent = Some(ua.clone());
        }
        if let Some(attr) = &ov.attribution {
            merged.attribution = Some(attr.clone());
        }
        if let Some(ver) = &ov.version {
            merged.version = Some(ver.clone());
        }
        if let Some(client) = &ov.client {
            merged.client = Some(client.clone());
        }
    }
    Some(merged)
}

pub fn format_user_agent(identity: Option<&ClientIdentity>) -> String {
    let mode = identity
        .and_then(|i| i.user_agent.as_ref())
        .cloned()
        .unwrap_or(UserAgentMode::Preset(UserAgentPreset::Detailed));
    if let UserAgentMode::Custom { custom } = mode {
        return custom;
    }
    let client = identity
        .and_then(|i| i.client.as_deref())
        .unwrap_or(DEFAULT_CLIENT);
    let suffix = if client.is_empty() {
        String::new()
    } else {
        format!(" {client}")
    };
    if matches!(mode, UserAgentMode::Preset(UserAgentPreset::Short)) {
        return format!("pi{suffix}");
    }
    let version = identity
        .and_then(|i| i.version.as_deref())
        .unwrap_or(PI_AI_VERSION);
    format!(
        "pi/{version} ({}; rust; {}){suffix}",
        std::env::consts::OS,
        std::env::consts::ARCH
    )
}

fn host_matches(base_url: &str, expected: &str) -> bool {
    let trimmed = base_url
        .strip_prefix("https://")
        .or_else(|| base_url.strip_prefix("http://"))
        .unwrap_or(base_url);
    let host = trimmed
        .split('/')
        .next()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("");
    host.eq_ignore_ascii_case(expected)
}

fn is_openrouter(provider: &str, base_url: &str) -> bool {
    provider == "openrouter" || base_url.contains("openrouter.ai")
}

fn is_nvidia_nim(provider: &str, base_url: &str) -> bool {
    provider == "nvidia" || host_matches(base_url, NVIDIA_NIM_HOST)
}

fn is_opencode(provider: &str, base_url: &str) -> bool {
    provider == "opencode" || provider == "opencode-go" || host_matches(base_url, OPENCODE_HOST)
}

pub fn get_attribution_headers(
    provider: &str,
    base_url: &str,
    identity: Option<&ClientIdentity>,
) -> HashMap<String, String> {
    let mut headers = HashMap::new();
    let Some(attribution) = identity
        .and_then(|i| i.attribution.as_ref())
        .and_then(|a| a.as_ref())
    else {
        return headers;
    };

    if is_openrouter(provider, base_url) {
        headers.insert("HTTP-Referer".to_string(), attribution.url.clone());
        headers.insert("X-OpenRouter-Title".to_string(), attribution.name.clone());
        if let Some(cats) = &attribution.categories {
            if !cats.is_empty() {
                headers.insert("X-OpenRouter-Categories".to_string(), cats.join(","));
            }
        }
    } else if is_nvidia_nim(provider, base_url) {
        let mut chars = attribution.name.chars();
        let capitalized = match chars.next() {
            Some(first) => first.to_uppercase().to_string() + chars.as_str(),
            None => String::new(),
        };
        headers.insert("X-BILLING-INVOKE-ORIGIN".to_string(), capitalized);
    } else if is_opencode(provider, base_url) {
        headers.insert("x-opencode-client".to_string(), attribution.name.clone());
    }

    headers
}

pub fn get_open_code_session_headers(
    provider: &str,
    base_url: &str,
    session_id: Option<&str>,
) -> Option<HashMap<String, String>> {
    let sid = session_id.filter(|s| !s.is_empty())?;
    if is_opencode(provider, base_url) {
        let mut map = HashMap::new();
        map.insert("x-opencode-session".to_string(), sid.to_string());
        Some(map)
    } else {
        None
    }
}

pub fn get_identity_headers(
    provider: &str,
    base_url: &str,
    identity: Option<&ClientIdentity>,
) -> HashMap<String, String> {
    let mut headers = get_attribution_headers(provider, base_url, identity);
    headers.insert("User-Agent".to_string(), format_user_agent(identity));
    headers
}
