//! Model catalog, cost calculation, thinking-level clamping, and environment API key lookup
//! matching `pi-mono/packages/ai/src/models.ts` and `env-api-keys.ts`.

use std::collections::BTreeSet;

use indexmap::IndexMap;

use crate::types::{
    known_api, known_provider, AnthropicMessagesCompat, Model, ModelCost, ModelCostRates,
    ModelCostTier, ModelInputModality, ModelPromptCache, ModelThinkingLevel,
    OpenAICompletionsCompat, ProviderEnv, ThinkingLevelMap, Usage, UsageCost,
};

pub const ANTHROPIC_AUTH_TOKEN_ENV: &str = "ANTHROPIC_AUTH_TOKEN";
pub const ANTHROPIC_OAUTH_TOKEN_ENV: &str = "ANTHROPIC_OAUTH_TOKEN";
pub const ANTHROPIC_API_KEY_ENV: &str = "ANTHROPIC_API_KEY";

pub const DEEPSEEK_ANTHROPIC_BASE_URL: &str = "https://api.deepseek.com/anthropic";
pub const DEEPSEEK_ANTHROPIC_DEFAULT_MODEL: &str = "deepseek-flash";
pub const DEEPSEEK_ANTHROPIC_CONTEXT_WINDOW: u64 = 400_000;
pub const DEEPSEEK_ANTHROPIC_MAX_TOKENS: u64 = 128_000;

/// Builds a DeepSeek model configured for DeepSeek's Anthropic Messages compatible endpoint
/// (`https://api.deepseek.com/anthropic`) with a 400K context window and 128K max output tokens.
pub fn deepseek_anthropic_model(id: &str) -> Model {
    let is_reasoner = id.contains("reasoner") || id.contains("r1");
    let is_flash = id.contains("flash");
    let is_reasoning = is_reasoner || is_flash || id.contains("v4");
    let name = match id {
        "deepseek-flash" => "DeepSeek V4.1 Flash (Anthropic)".to_string(),
        "deepseek-chat" => "DeepSeek Chat (Anthropic)".to_string(),
        "deepseek-reasoner" => "DeepSeek Reasoner (Anthropic)".to_string(),
        other => format!("{other} (Anthropic)"),
    };
    let cost = if is_reasoner {
        ModelCost {
            input: 0.55,
            output: 2.19,
            cache_read: 0.14,
            cache_write: 0.0,
            ..Default::default()
        }
    } else if is_flash {
        ModelCost {
            input: 0.3,
            output: 1.2,
            cache_read: 0.006,
            cache_write: 0.0,
            ..Default::default()
        }
    } else {
        ModelCost {
            input: 0.27,
            output: 1.1,
            cache_read: 0.07,
            cache_write: 0.0,
            ..Default::default()
        }
    };

    let thinking_level_map = if is_reasoner {
        // `deepseek-reasoner` is an always-reasoning model: explicitly disallow `Off`
        // so `stream_simple` without an explicit `reasoning` option never emits
        // `thinking: { "type": "disabled" }` (which silently turns off CoT on DeepSeek's
        // Anthropic endpoint).
        let mut map = IndexMap::new();
        map.insert(ModelThinkingLevel::Off, None);
        Some(map)
    } else if is_flash {
        // `deepseek-flash` is a unified thinking model supporting explicit `disabled`
        // as well as `output_config.effort` tiers (`low`, `high`, `max`).
        let mut map = IndexMap::new();
        map.insert(ModelThinkingLevel::Off, Some("disabled".to_string()));
        map.insert(ModelThinkingLevel::Minimal, Some("low".to_string()));
        map.insert(ModelThinkingLevel::Low, Some("low".to_string()));
        map.insert(ModelThinkingLevel::Medium, Some("high".to_string()));
        map.insert(ModelThinkingLevel::High, Some("high".to_string()));
        map.insert(ModelThinkingLevel::Xhigh, Some("high".to_string()));
        map.insert(ModelThinkingLevel::Max, Some("max".to_string()));
        Some(map)
    } else {
        None
    };

    Model {
        id: id.to_string(),
        name,
        api: known_api::ANTHROPIC_MESSAGES.to_string(),
        provider: known_provider::DEEPSEEK.to_string(),
        base_url: DEEPSEEK_ANTHROPIC_BASE_URL.to_string(),
        reasoning: is_reasoning,
        thinking_level_map,
        prompt_cache: Some(ModelPromptCache {
            short: Some(300.0),
            long: None,
        }),
        input: vec![ModelInputModality::Text],
        cost,
        context_window: DEEPSEEK_ANTHROPIC_CONTEXT_WINDOW,
        max_tokens: DEEPSEEK_ANTHROPIC_MAX_TOKENS,
        anthropic_compat: Some(AnthropicMessagesCompat {
            supports_eager_tool_input_streaming: Some(false),
            supports_long_cache_retention: Some(false),
            supports_cache_control_on_tools: Some(true),
            supports_temperature: Some(!is_reasoner),
            allow_empty_signature: Some(true),
            supports_strict_tools: Some(false),
            supports_message_threads: Some(false),
            ..Default::default()
        }),
        ..Default::default()
    }
}

const EXTENDED_THINKING_LEVELS: [ModelThinkingLevel; 7] = [
    ModelThinkingLevel::Off,
    ModelThinkingLevel::Minimal,
    ModelThinkingLevel::Low,
    ModelThinkingLevel::Medium,
    ModelThinkingLevel::High,
    ModelThinkingLevel::Xhigh,
    ModelThinkingLevel::Max,
];

/// Calculates tiered usage costs in USD from `model.cost` and updates `usage.cost` in place.
pub fn calculate_cost(model: &Model, usage: &mut Usage) -> UsageCost {
    let input_tokens = usage
        .input
        .saturating_add(usage.cache_read)
        .saturating_add(usage.cache_write);
    let mut rates = ModelCostRates {
        input: model.cost.input,
        output: model.cost.output,
        cache_read: model.cost.cache_read,
        cache_write: model.cost.cache_write,
    };
    let mut matched_threshold: Option<u64> = None;

    if let Some(tiers) = &model.cost.tiers {
        for tier in tiers {
            if input_tokens > tier.input_tokens_above
                && matched_threshold.is_none_or(|prev| tier.input_tokens_above > prev)
            {
                rates = ModelCostRates {
                    input: tier.input,
                    output: tier.output,
                    cache_read: tier.cache_read,
                    cache_write: tier.cache_write,
                };
                matched_threshold = Some(tier.input_tokens_above);
            }
        }
    }

    let long_write = usage.cache_write_1h.unwrap_or(0);
    let short_write = usage.cache_write.saturating_sub(long_write);
    let image_rate = model.cost.image_output;
    let image_tokens = match image_rate {
        None => 0,
        Some(_) => usage.output.min(usage.image_output.unwrap_or(usage.output)),
    };

    usage.cost.input = (rates.input / 1_000_000.0) * (usage.input as f64);
    usage.cost.output = (rates.output * ((usage.output.saturating_sub(image_tokens)) as f64)
        + image_rate.unwrap_or(0.0) * (image_tokens as f64))
        / 1_000_000.0;
    usage.cost.cache_read = (rates.cache_read / 1_000_000.0) * (usage.cache_read as f64);
    usage.cost.cache_write =
        (rates.cache_write * (short_write as f64) + rates.input * 2.0 * (long_write as f64))
            / 1_000_000.0;
    usage.cost.total =
        usage.cost.input + usage.cost.output + usage.cost.cache_read + usage.cost.cache_write;
    usage.cost.total_from_provider = Some(false);
    usage.cost.clone()
}

/// Returns all supported thinking levels for `model` in ascending order.
pub fn get_supported_thinking_levels(model: &Model) -> Vec<ModelThinkingLevel> {
    if !model.reasoning {
        return vec![ModelThinkingLevel::Off];
    }

    EXTENDED_THINKING_LEVELS
        .iter()
        .copied()
        .filter(|level| {
            let entry = model.thinking_level_map.as_ref().and_then(|m| m.get(level));
            match entry {
                Some(None) => false,
                None if matches!(level, ModelThinkingLevel::Xhigh | ModelThinkingLevel::Max) => {
                    false
                }
                _ => true,
            }
        })
        .collect()
}

/// Clamps `level` to the nearest supported thinking level (searching upward first, then downward).
pub fn clamp_thinking_level(model: &Model, level: ModelThinkingLevel) -> ModelThinkingLevel {
    let available = get_supported_thinking_levels(model);
    if available.contains(&level) {
        return level;
    }

    let Some(requested_idx) = EXTENDED_THINKING_LEVELS.iter().position(|l| *l == level) else {
        return available.first().copied().unwrap_or(ModelThinkingLevel::Off);
    };

    for &candidate in &EXTENDED_THINKING_LEVELS[requested_idx..] {
        if available.contains(&candidate) {
            return candidate;
        }
    }
    for &candidate in EXTENDED_THINKING_LEVELS[..requested_idx].iter().rev() {
        if available.contains(&candidate) {
            return candidate;
        }
    }
    available.first().copied().unwrap_or(ModelThinkingLevel::Off)
}

pub fn models_are_equal(a: Option<&Model>, b: Option<&Model>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.id == b.id && a.provider == b.provider,
        _ => false,
    }
}

fn get_provider_env_value(key: &str, env: Option<&ProviderEnv>) -> Option<String> {
    if let Some(map) = env {
        if let Some(v) = map.get(key) {
            if !v.is_empty() {
                return Some(v.clone());
            }
        }
    }
    std::env::var(key).ok().filter(|v| !v.is_empty())
}

fn api_key_env_vars(provider: &str) -> Option<&'static [&'static str]> {
    match provider {
        "github-copilot" => Some(&["COPILOT_GITHUB_TOKEN"]),
        "anthropic" => Some(&[
            ANTHROPIC_AUTH_TOKEN_ENV,
            ANTHROPIC_OAUTH_TOKEN_ENV,
            ANTHROPIC_API_KEY_ENV,
        ]),
        "ant-ling" => Some(&["ANT_LING_API_KEY"]),
        "qwen-token-plan" => Some(&["QWEN_TOKEN_PLAN_TEAM_API_KEY", "QWEN_TOKEN_PLAN_API_KEY"]),
        "qwen-token-plan-cn" => Some(&[
            "QWEN_TOKEN_PLAN_TEAM_CN_API_KEY",
            "QWEN_TOKEN_PLAN_CN_API_KEY",
        ]),
        "qwen-token-plan-individual" => Some(&[
            "QWEN_TOKEN_PLAN_INDIVIDUAL_API_KEY",
            "QWEN_TOKEN_PLAN_API_KEY",
        ]),
        "qwen-token-plan-individual-cn" => Some(&[
            "QWEN_TOKEN_PLAN_INDIVIDUAL_CN_API_KEY",
            "QWEN_TOKEN_PLAN_CN_API_KEY",
        ]),
        "openai" => Some(&["OPENAI_API_KEY"]),
        "azure" => Some(&["AZURE_OPENAI_API_KEY"]),
        "nvidia" => Some(&["NVIDIA_API_KEY"]),
        "deepseek" => Some(&["DEEPSEEK_API_KEY"]),
        "google" => Some(&["GEMINI_API_KEY"]),
        "google-vertex" => Some(&["GOOGLE_CLOUD_API_KEY"]),
        "groq" => Some(&["GROQ_API_KEY"]),
        "cerebras" => Some(&["CEREBRAS_API_KEY"]),
        "xai" => Some(&["XAI_API_KEY"]),
        "typesafe" => Some(&["TYPESAFE_API_KEY"]),
        "radius" => Some(&["RADIUS_API_KEY"]),
        "openrouter" => Some(&["OPENROUTER_API_KEY"]),
        "vercel-ai-gateway" => Some(&["AI_GATEWAY_API_KEY"]),
        "zai" => Some(&["ZAI_API_KEY"]),
        "zai-coding-cn" => Some(&["ZAI_CODING_CN_API_KEY"]),
        "mistral" => Some(&["MISTRAL_API_KEY"]),
        "minimax" => Some(&["MINIMAX_API_KEY"]),
        "minimax-cn" => Some(&["MINIMAX_CN_API_KEY"]),
        "moonshotai" | "moonshotai-cn" => Some(&["MOONSHOT_API_KEY"]),
        "huggingface" => Some(&["HF_TOKEN"]),
        "fireworks" => Some(&["FIREWORKS_API_KEY"]),
        "together" => Some(&["TOGETHER_API_KEY"]),
        "baseten" => Some(&["BASETEN_API_KEY"]),
        "opencode" | "opencode-go" => Some(&["OPENCODE_API_KEY"]),
        "kimi-coding" => Some(&["KIMI_API_KEY"]),
        "meta" => Some(&["META_API_KEY"]),
        "cloudflare-workers-ai" | "cloudflare-ai-gateway" => Some(&["CLOUDFLARE_API_KEY"]),
        "xiaomi" => Some(&["XIAOMI_API_KEY"]),
        "xiaomi-token-plan-cn" => Some(&["XIAOMI_TOKEN_PLAN_CN_API_KEY"]),
        "xiaomi-token-plan-ams" => Some(&["XIAOMI_TOKEN_PLAN_AMS_API_KEY"]),
        "xiaomi-token-plan-sgp" => Some(&["XIAOMI_TOKEN_PLAN_SGP_API_KEY"]),
        _ => None,
    }
}

/// Finds configured environment variables for `provider`.
pub fn find_env_keys(provider: &str, env: Option<&ProviderEnv>) -> Option<Vec<String>> {
    let vars = api_key_env_vars(provider)?;
    let found: Vec<String> = vars
        .iter()
        .filter(|&&var| get_provider_env_value(var, env).is_some())
        .map(|s| (*s).to_string())
        .collect();
    if found.is_empty() {
        None
    } else {
        Some(found)
    }
}

/// Resolves an API key for `provider` from `env` (or `std::env`).
pub fn get_env_api_key(provider: &str, env: Option<&ProviderEnv>) -> Option<String> {
    if let Some(keys) = find_env_keys(provider, env) {
        let selected = if provider == "anthropic" {
            keys.iter().find(|k| k.as_str() != ANTHROPIC_AUTH_TOKEN_ENV)
        } else {
            keys.first()
        };
        if let Some(key_name) = selected {
            return get_provider_env_value(key_name, env);
        }
    }

    if provider == "amazon-bedrock"
        && (get_provider_env_value("AWS_PROFILE", env).is_some()
            || (get_provider_env_value("AWS_ACCESS_KEY_ID", env).is_some()
                && get_provider_env_value("AWS_SECRET_ACCESS_KEY", env).is_some())
            || get_provider_env_value("AWS_BEARER_TOKEN_BEDROCK", env).is_some())
    {
        return Some("<authenticated>".to_string());
    }

    None
}

fn deepseek_compat(mid_convo_sys: bool) -> OpenAICompletionsCompat {
    OpenAICompletionsCompat {
        supports_store: Some(false),
        supports_developer_role: Some(false),
        max_tokens_field: Some("max_tokens".to_string()),
        requires_reasoning_content_on_assistant_messages: Some(true),
        thinking_format: Some("deepseek".to_string()),
        supports_strict_mode: Some(true),
        supports_mid_convo_system_messages: if mid_convo_sys { Some(true) } else { None },
        ..Default::default()
    }
}

fn deepseek_flash_thinking_map() -> ThinkingLevelMap {
    let mut map = IndexMap::new();
    map.insert(ModelThinkingLevel::Minimal, None);
    map.insert(ModelThinkingLevel::Low, Some("low".to_string()));
    map.insert(ModelThinkingLevel::Medium, None);
    map.insert(ModelThinkingLevel::High, Some("high".to_string()));
    map.insert(ModelThinkingLevel::Max, Some("max".to_string()));
    map
}

fn all_builtin_models() -> Vec<Model> {
    let anthropic_cache = Some(ModelPromptCache {
        short: Some(300.0),
        long: Some(3600.0),
    });

    vec![
        // DeepSeek models
        Model {
            id: "deepseek-chat".to_string(),
            name: "DeepSeek Chat".to_string(),
            api: known_api::OPENAI_COMPLETIONS.to_string(),
            provider: known_provider::DEEPSEEK.to_string(),
            base_url: "https://api.deepseek.com".to_string(),
            reasoning: false,
            input: vec![ModelInputModality::Text],
            cost: ModelCost {
                input: 0.27,
                output: 1.1,
                cache_read: 0.07,
                cache_write: 0.0,
                ..Default::default()
            },
            context_window: 128_000,
            max_tokens: 8_192,
            compat: Some(deepseek_compat(false)),
            ..Default::default()
        },
        Model {
            id: "deepseek-reasoner".to_string(),
            name: "DeepSeek Reasoner".to_string(),
            api: known_api::OPENAI_COMPLETIONS.to_string(),
            provider: known_provider::DEEPSEEK.to_string(),
            base_url: "https://api.deepseek.com".to_string(),
            reasoning: true,
            input: vec![ModelInputModality::Text],
            cost: ModelCost {
                input: 0.55,
                output: 2.19,
                cache_read: 0.14,
                cache_write: 0.0,
                ..Default::default()
            },
            context_window: 128_000,
            max_tokens: 64_000,
            compat: Some(deepseek_compat(false)),
            ..Default::default()
        },
        Model {
            id: "deepseek-flash".to_string(),
            name: "DeepSeek V4.1 Flash".to_string(),
            api: known_api::OPENAI_COMPLETIONS.to_string(),
            provider: known_provider::DEEPSEEK.to_string(),
            base_url: "https://api.deepseek.com".to_string(),
            reasoning: true,
            thinking_level_map: Some(deepseek_flash_thinking_map()),
            input: vec![ModelInputModality::Text, ModelInputModality::Image],
            cost: ModelCost {
                input: 0.3,
                output: 1.2,
                cache_read: 0.006,
                cache_write: 0.0,
                ..Default::default()
            },
            context_window: 1_000_000,
            max_tokens: 384_000,
            compat: Some(deepseek_compat(true)),
            ..Default::default()
        },
        Model {
            id: "deepseek-v4-pro".to_string(),
            name: "DeepSeek V4 Pro".to_string(),
            api: known_api::OPENAI_COMPLETIONS.to_string(),
            provider: known_provider::DEEPSEEK.to_string(),
            base_url: "https://api.deepseek.com".to_string(),
            reasoning: true,
            input: vec![ModelInputModality::Text],
            cost: ModelCost {
                input: 1.32,
                output: 3.96,
                cache_read: 0.044,
                cache_write: 0.0,
                ..Default::default()
            },
            context_window: 1_000_000,
            max_tokens: 384_000,
            compat: Some(deepseek_compat(false)),
            ..Default::default()
        },
        // OpenAI models
        Model {
            id: "gpt-4o-mini".to_string(),
            name: "GPT-4o mini".to_string(),
            api: known_api::OPENAI_COMPLETIONS.to_string(),
            provider: known_provider::OPENAI.to_string(),
            base_url: "https://api.openai.com/v1".to_string(),
            reasoning: false,
            input: vec![ModelInputModality::Text, ModelInputModality::Image],
            cost: ModelCost {
                input: 0.15,
                output: 0.6,
                cache_read: 0.075,
                cache_write: 0.0,
                ..Default::default()
            },
            context_window: 128_000,
            max_tokens: 16_384,
            compat: Some(OpenAICompletionsCompat {
                supports_strict_mode: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        },
        Model {
            id: "gpt-4o".to_string(),
            name: "GPT-4o".to_string(),
            api: known_api::OPENAI_COMPLETIONS.to_string(),
            provider: known_provider::OPENAI.to_string(),
            base_url: "https://api.openai.com/v1".to_string(),
            reasoning: false,
            input: vec![ModelInputModality::Text, ModelInputModality::Image],
            cost: ModelCost {
                input: 2.5,
                output: 10.0,
                cache_read: 1.25,
                cache_write: 0.0,
                ..Default::default()
            },
            context_window: 128_000,
            max_tokens: 16_384,
            compat: Some(OpenAICompletionsCompat {
                supports_strict_mode: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        },
        Model {
            id: "o3-mini".to_string(),
            name: "o3-mini".to_string(),
            api: known_api::OPENAI_COMPLETIONS.to_string(),
            provider: known_provider::OPENAI.to_string(),
            base_url: "https://api.openai.com/v1".to_string(),
            reasoning: true,
            input: vec![ModelInputModality::Text],
            cost: ModelCost {
                input: 1.1,
                output: 4.4,
                cache_read: 0.55,
                cache_write: 0.0,
                ..Default::default()
            },
            context_window: 200_000,
            max_tokens: 100_000,
            compat: Some(OpenAICompletionsCompat {
                supports_developer_role: Some(true),
                supports_strict_mode: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        },
        // Anthropic models
        Model {
            id: "claude-sonnet-4-6".to_string(),
            name: "Claude Sonnet 4.6".to_string(),
            api: known_api::ANTHROPIC_MESSAGES.to_string(),
            provider: known_provider::ANTHROPIC.to_string(),
            base_url: "https://api.anthropic.com".to_string(),
            reasoning: true,
            prompt_cache: anthropic_cache.clone(),
            input: vec![ModelInputModality::Text, ModelInputModality::Image],
            cost: ModelCost {
                input: 3.0,
                output: 15.0,
                cache_read: 0.3,
                cache_write: 3.75,
                ..Default::default()
            },
            context_window: 1_000_000,
            max_tokens: 64_000,
            anthropic_compat: Some(AnthropicMessagesCompat {
                supports_strict_tools: Some(true),
                supports_temperature: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        },
        Model {
            id: "claude-opus-4-6".to_string(),
            name: "Claude Opus 4.6".to_string(),
            api: known_api::ANTHROPIC_MESSAGES.to_string(),
            provider: known_provider::ANTHROPIC.to_string(),
            base_url: "https://api.anthropic.com".to_string(),
            reasoning: true,
            prompt_cache: anthropic_cache.clone(),
            input: vec![ModelInputModality::Text, ModelInputModality::Image],
            cost: ModelCost {
                input: 15.0,
                output: 75.0,
                cache_read: 1.5,
                cache_write: 18.75,
                ..Default::default()
            },
            context_window: 1_000_000,
            max_tokens: 64_000,
            anthropic_compat: Some(AnthropicMessagesCompat {
                supports_strict_tools: Some(true),
                supports_temperature: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        },
        Model {
            id: "claude-opus-4-7".to_string(),
            name: "Claude Opus 4.7".to_string(),
            api: known_api::ANTHROPIC_MESSAGES.to_string(),
            provider: known_provider::ANTHROPIC.to_string(),
            base_url: "https://api.anthropic.com".to_string(),
            reasoning: true,
            prompt_cache: anthropic_cache.clone(),
            input: vec![ModelInputModality::Text, ModelInputModality::Image],
            cost: ModelCost {
                input: 15.0,
                output: 75.0,
                cache_read: 1.5,
                cache_write: 18.75,
                ..Default::default()
            },
            context_window: 1_000_000,
            max_tokens: 128_000,
            anthropic_compat: Some(AnthropicMessagesCompat {
                supports_strict_tools: Some(true),
                supports_temperature: Some(false),
                force_adaptive_thinking: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        },
        Model {
            id: "claude-opus-4-8".to_string(),
            name: "Claude Opus 4.8".to_string(),
            api: known_api::ANTHROPIC_MESSAGES.to_string(),
            provider: known_provider::ANTHROPIC.to_string(),
            base_url: "https://api.anthropic.com".to_string(),
            reasoning: true,
            prompt_cache: anthropic_cache,
            input: vec![ModelInputModality::Text, ModelInputModality::Image],
            cost: ModelCost {
                input: 15.0,
                output: 75.0,
                cache_read: 1.5,
                cache_write: 18.75,
                ..Default::default()
            },
            context_window: 1_000_000,
            max_tokens: 128_000,
            anthropic_compat: Some(AnthropicMessagesCompat {
                supports_strict_tools: Some(true),
                supports_temperature: Some(false),
                force_adaptive_thinking: Some(true),
                supports_mid_convo_effort: Some(true),
                supports_mid_convo_system_messages: Some(true),
                supports_mid_convo_tool_changes: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        },
    ]
}

/// Returns built-in models for OpenAI, DeepSeek, and Anthropic.
pub fn get_builtin_models(provider: Option<&str>) -> Vec<Model> {
    let models = all_builtin_models();
    match provider {
        Some(p) => models.into_iter().filter(|m| m.provider == p).collect(),
        None => models,
    }
}

/// Looks up a single built-in model by provider and ID.
pub fn get_model(provider: &str, id: &str) -> Option<Model> {
    all_builtin_models()
        .into_iter()
        .find(|m| m.provider == provider && m.id == id)
}

/// Lists built-in provider IDs.
pub fn get_providers() -> Vec<String> {
    vec![
        known_provider::DEEPSEEK.to_string(),
        known_provider::OPENAI.to_string(),
        known_provider::ANTHROPIC.to_string(),
    ]
}

fn round_rate(per_token: f64) -> f64 {
    ((per_token * 1_000_000.0) * 1e9).round() / 1e9
}

fn parse_rate_opt(raw: Option<&str>) -> Option<f64> {
    raw.and_then(|s| s.parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .map(round_rate)
}

#[derive(Debug, Clone, Default)]
pub struct OpenRouterPricingOverride {
    pub min_prompt_tokens: Option<u64>,
    pub utc_start: Option<u32>,
    pub utc_end: Option<u32>,
    pub utc_days: Option<Vec<String>>,
    pub prompt: Option<String>,
    pub completion: Option<String>,
    pub input_cache_read: Option<String>,
    pub input_cache_write: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct OpenRouterPricing {
    pub prompt: Option<String>,
    pub completion: Option<String>,
    pub input_cache_read: Option<String>,
    pub input_cache_write: Option<String>,
    pub overrides: Option<Vec<OpenRouterPricingOverride>>,
}

/// Converts OpenRouter per-token pricing and prompt-length overrides into `ModelCost` (USD per 1M tokens).
pub fn build_openrouter_cost(pricing: &OpenRouterPricing) -> ModelCost {
    let base_input = parse_rate_opt(pricing.prompt.as_deref()).unwrap_or(0.0);
    let base_output = parse_rate_opt(pricing.completion.as_deref()).unwrap_or(0.0);
    let base_cache_read = parse_rate_opt(pricing.input_cache_read.as_deref()).unwrap_or(0.0);
    let base_cache_write = parse_rate_opt(pricing.input_cache_write.as_deref()).unwrap_or(0.0);

    let mut tiers = Vec::new();
    if let Some(overrides) = &pricing.overrides {
        for ov in overrides {
            // Skip time-of-day / day-of-week overrides
            if ov.utc_start.is_some()
                || ov.utc_end.is_some()
                || ov.utc_days.as_ref().is_some_and(|d| !d.is_empty())
            {
                continue;
            }
            let Some(min_tokens) = ov.min_prompt_tokens else {
                continue;
            };
            tiers.push(ModelCostTier {
                input_tokens_above: min_tokens,
                input: parse_rate_opt(ov.prompt.as_deref()).unwrap_or(base_input),
                output: parse_rate_opt(ov.completion.as_deref()).unwrap_or(base_output),
                cache_read: parse_rate_opt(ov.input_cache_read.as_deref())
                    .unwrap_or(base_cache_read),
                cache_write: parse_rate_opt(ov.input_cache_write.as_deref())
                    .unwrap_or(base_cache_write),
            });
        }
    }
    tiers.sort_by_key(|t| t.input_tokens_above);

    ModelCost {
        input: base_input,
        output: base_output,
        cache_read: base_cache_read,
        cache_write: base_cache_write,
        image_output: None,
        tiers: if tiers.is_empty() { None } else { Some(tiers) },
    }
}

#[derive(Debug, Clone)]
pub struct AiGatewayTier {
    pub cost: f64,
    pub min: u64,
    pub max: Option<u64>,
}

#[derive(Debug, Clone, Default)]
pub struct AiGatewayPricing {
    pub input: f64,
    pub output: f64,
    pub input_cache_read: Option<f64>,
    pub input_cache_write: Option<f64>,
    pub input_tiers: Option<Vec<AiGatewayTier>>,
    pub output_tiers: Option<Vec<AiGatewayTier>>,
}

fn rate_at_tokens(tiers: Option<&[AiGatewayTier]>, tokens: u64, fallback: f64) -> f64 {
    let Some(list) = tiers else {
        return fallback;
    };
    for t in list {
        let within_max = t.max.is_none_or(|m| tokens < m);
        if tokens >= t.min && within_max {
            return round_rate(t.cost);
        }
    }
    fallback
}

/// Converts Vercel AI Gateway bracket pricing into `ModelCost` (USD per 1M tokens).
pub fn get_ai_gateway_cost(pricing: &AiGatewayPricing) -> ModelCost {
    let base_input = round_rate(pricing.input);
    let base_output = round_rate(pricing.output);
    let base_cache_read = pricing.input_cache_read.map(round_rate).unwrap_or(0.0);
    let base_cache_write = pricing.input_cache_write.map(round_rate).unwrap_or(0.0);

    let mut boundaries = BTreeSet::new();
    for tier_list in [
        pricing.input_tiers.as_deref(),
        pricing.output_tiers.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        for tier in tier_list {
            if tier.min > 0 {
                boundaries.insert(tier.min);
            }
        }
    }

    let tiers: Vec<ModelCostTier> = boundaries
        .into_iter()
        .map(|min_tokens| ModelCostTier {
            input_tokens_above: min_tokens.saturating_sub(1),
            input: rate_at_tokens(pricing.input_tiers.as_deref(), min_tokens, base_input),
            output: rate_at_tokens(pricing.output_tiers.as_deref(), min_tokens, base_output),
            cache_read: base_cache_read,
            cache_write: base_cache_write,
        })
        .collect();

    ModelCost {
        input: base_input,
        output: base_output,
        cache_read: base_cache_read,
        cache_write: base_cache_write,
        image_output: None,
        tiers: if tiers.is_empty() { None } else { Some(tiers) },
    }
}
