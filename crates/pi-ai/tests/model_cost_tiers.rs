use pi_ai::{
    build_openrouter_cost, calculate_cost, get_ai_gateway_cost, get_env_api_key, get_model,
    AiGatewayPricing, AiGatewayTier, Model, ModelCost, ModelCostTier, OpenRouterPricing,
    OpenRouterPricingOverride, ProviderEnv, Usage,
};

#[test]
fn openrouter_turns_prompt_length_overrides_into_tiers() {
    let cost = build_openrouter_cost(&OpenRouterPricing {
        prompt: Some("0.0000001".to_string()),
        completion: Some("0.0000005".to_string()),
        input_cache_read: Some("0.00000001".to_string()),
        input_cache_write: Some("0.000000125".to_string()),
        overrides: Some(vec![OpenRouterPricingOverride {
            min_prompt_tokens: Some(100_000),
            prompt: Some("0.0000005".to_string()),
            completion: Some("0.0000025".to_string()),
            input_cache_read: Some("0.00000005".to_string()),
            input_cache_write: Some("0.000000625".to_string()),
            ..Default::default()
        }]),
    });

    assert_eq!(
        cost,
        ModelCost {
            input: 0.1,
            output: 0.5,
            cache_read: 0.01,
            cache_write: 0.125,
            image_output: None,
            tiers: Some(vec![ModelCostTier {
                input_tokens_above: 100_000,
                input: 0.5,
                output: 2.5,
                cache_read: 0.05,
                cache_write: 0.625,
            }]),
        }
    );
}

#[test]
fn openrouter_keeps_base_rates_missing_from_override() {
    let cost = build_openrouter_cost(&OpenRouterPricing {
        prompt: Some("0.000002".to_string()),
        completion: Some("0.000012".to_string()),
        input_cache_read: Some("0.0000002".to_string()),
        input_cache_write: Some("0.000000375".to_string()),
        overrides: Some(vec![OpenRouterPricingOverride {
            min_prompt_tokens: Some(200_000),
            prompt: Some("0.000004".to_string()),
            completion: Some("0.000018".to_string()),
            ..Default::default()
        }]),
    });

    assert_eq!(
        cost.tiers,
        Some(vec![ModelCostTier {
            input_tokens_above: 200_000,
            input: 4.0,
            output: 18.0,
            cache_read: 0.2,
            cache_write: 0.375,
        }])
    );
}

#[test]
fn openrouter_skips_time_of_day_overrides() {
    let cost = build_openrouter_cost(&OpenRouterPricing {
        prompt: Some("0.000000132".to_string()),
        completion: Some("0.000000528".to_string()),
        overrides: Some(vec![
            OpenRouterPricingOverride {
                utc_start: Some(0),
                utc_end: Some(1600),
                prompt: Some("0.000000132".to_string()),
                completion: Some("0.000000528".to_string()),
                ..Default::default()
            },
            OpenRouterPricingOverride {
                utc_days: Some(vec!["saturday".to_string()]),
                min_prompt_tokens: Some(1000),
                prompt: Some("0.0000001".to_string()),
                ..Default::default()
            },
        ]),
        ..Default::default()
    });

    assert_eq!(
        cost,
        ModelCost {
            input: 0.132,
            output: 0.528,
            cache_read: 0.0,
            cache_write: 0.0,
            image_output: None,
            tiers: None,
        }
    );
}

#[test]
fn vercel_ai_gateway_turns_bracket_starts_into_tiers() {
    let cost = get_ai_gateway_cost(&AiGatewayPricing {
        input: 0.000001,
        output: 0.000005,
        input_cache_read: Some(0.0000002),
        input_cache_write: None,
        input_tiers: Some(vec![
            AiGatewayTier {
                cost: 0.000001,
                min: 0,
                max: Some(32_001),
            },
            AiGatewayTier {
                cost: 0.0000018,
                min: 32_001,
                max: Some(128_001),
            },
            AiGatewayTier {
                cost: 0.000003,
                min: 128_001,
                max: None,
            },
        ]),
        output_tiers: Some(vec![
            AiGatewayTier {
                cost: 0.000005,
                min: 0,
                max: Some(32_001),
            },
            AiGatewayTier {
                cost: 0.000009,
                min: 32_001,
                max: Some(128_001),
            },
            AiGatewayTier {
                cost: 0.000015,
                min: 128_001,
                max: None,
            },
        ]),
    });

    assert_eq!(
        cost,
        ModelCost {
            input: 1.0,
            output: 5.0,
            cache_read: 0.2,
            cache_write: 0.0,
            image_output: None,
            tiers: Some(vec![
                ModelCostTier {
                    input_tokens_above: 32_000,
                    input: 1.8,
                    output: 9.0,
                    cache_read: 0.2,
                    cache_write: 0.0,
                },
                ModelCostTier {
                    input_tokens_above: 128_000,
                    input: 3.0,
                    output: 15.0,
                    cache_read: 0.2,
                    cache_write: 0.0,
                },
            ]),
        }
    );
}

#[test]
fn vercel_ai_gateway_returns_base_rates_without_tiers() {
    let cost = get_ai_gateway_cost(&AiGatewayPricing {
        input: 0.000003,
        output: 0.000015,
        ..Default::default()
    });
    assert_eq!(
        cost,
        ModelCost {
            input: 3.0,
            output: 15.0,
            cache_read: 0.0,
            cache_write: 0.0,
            image_output: None,
            tiers: None,
        }
    );
}

#[test]
fn calculate_cost_selects_highest_matching_tier_and_prices_1h_cache_writes() {
    let model = Model {
        id: "tiered".to_string(),
        cost: ModelCost {
            input: 3.0,
            output: 15.0,
            cache_read: 0.3,
            cache_write: 3.75,
            image_output: None,
            tiers: Some(vec![
                ModelCostTier {
                    input_tokens_above: 100_000,
                    input: 6.0,
                    output: 30.0,
                    cache_read: 0.6,
                    cache_write: 7.5,
                },
                ModelCostTier {
                    input_tokens_above: 200_000,
                    input: 10.0,
                    output: 50.0,
                    cache_read: 1.0,
                    cache_write: 12.5,
                },
            ]),
        },
        ..Default::default()
    };

    // Below threshold: uses base rates, 1h write priced at 2x base input
    let mut usage = Usage {
        input: 50_000,
        output: 10_000,
        cache_read: 20_000,
        cache_write: 30_000,
        cache_write_1h: Some(10_000),
        total_tokens: 110_000,
        ..Default::default()
    };
    let cost = calculate_cost(&model, &mut usage);
    assert!((cost.input - 0.15).abs() < 1e-9);
    assert!((cost.output - 0.15).abs() < 1e-9);
    assert!((cost.cache_read - 0.006).abs() < 1e-9);
    // shortWrite = 20_000 * 3.75 / 1e6 = 0.075, longWrite = 10_000 * (3.0 * 2) / 1e6 = 0.06
    assert!((cost.cache_write - 0.135).abs() < 1e-9);
    assert!((cost.total - (0.15 + 0.15 + 0.006 + 0.135)).abs() < 1e-9);
    assert_eq!(cost.total_from_provider, Some(false));

    // Above 200_000 input+cacheRead+cacheWrite: selects 200k tier
    let mut high_usage = Usage {
        input: 150_000,
        output: 10_000,
        cache_read: 60_000,
        cache_write: 0,
        total_tokens: 220_000,
        ..Default::default()
    };
    let high_cost = calculate_cost(&model, &mut high_usage);
    assert!((high_cost.input - 1.5).abs() < 1e-9);
    assert!((high_cost.output - 0.5).abs() < 1e-9);
    assert!((high_cost.cache_read - 0.06).abs() < 1e-9);
}

#[test]
fn builtin_models_include_deepseek_openai_and_anthropic_and_env_keys() {
    let ds_chat = get_model("deepseek", "deepseek-chat").expect("deepseek-chat");
    assert_eq!(ds_chat.api, "openai-completions");
    assert_eq!(ds_chat.base_url, "https://api.deepseek.com");
    assert_eq!(
        ds_chat.compat.as_ref().and_then(|c| c.max_tokens_field.as_deref()),
        Some("max_tokens")
    );

    let ds_reasoner = get_model("deepseek", "deepseek-reasoner").expect("deepseek-reasoner");
    assert!(ds_reasoner.reasoning);
    assert_eq!(
        ds_reasoner
            .compat
            .as_ref()
            .and_then(|c| c.requires_reasoning_content_on_assistant_messages),
        Some(true)
    );

    assert!(get_model("openai", "gpt-4o-mini").is_some());
    assert!(get_model("anthropic", "claude-sonnet-4-6").is_some());

    let mut env = ProviderEnv::new();
    env.insert("DEEPSEEK_API_KEY".to_string(), "sk-ds-test".to_string());
    assert_eq!(
        get_env_api_key("deepseek", Some(&env)).as_deref(),
        Some("sk-ds-test")
    );
}
