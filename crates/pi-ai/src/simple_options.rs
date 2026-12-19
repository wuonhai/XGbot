//! Simple stream option resolution, context clamping, and thinking budget calculations
//! matching `pi-mono/packages/ai/src/api/simple-options.ts`.

use crate::models::clamp_thinking_level;
use crate::overflow::estimate_context_tokens;
use crate::types::{
    Model, ModelThinkingLevel, SamplingParams, SimpleStreamOptions, StreamOptions, ThinkingBudgets,
    ThinkingLevel, TranscriptContext,
};

const CONTEXT_SAFETY_TOKENS: i64 = 4096;
const CONTEXT_SAFETY_RATIO: f64 = 0.15;
const MIN_OUTPUT_WITH_RATIO_MARGIN: i64 = 32_768;
const MIN_MAX_TOKENS: i64 = 1;

pub const MIN_ANSWER_TOKENS: u64 = 1024;
pub const DEFAULT_MINIMAL_BUDGET: u64 = 1024;
pub const DEFAULT_LOW_BUDGET: u64 = 2048;
pub const DEFAULT_MEDIUM_BUDGET: u64 = 8192;
pub const DEFAULT_HIGH_BUDGET: u64 = 16384;

pub fn clamp_max_tokens_to_context(
    model: &Model,
    context: &TranscriptContext,
    max_tokens: u64,
) -> u64 {
    if model.context_window == 0 {
        return max_tokens.max(1);
    }
    let window = model.context_window as i64;
    let input = estimate_context_tokens(context).tokens as i64;
    let ratio_margin = ((input as f64) * CONTEXT_SAFETY_RATIO).ceil() as i64;
    let margin = CONTEXT_SAFETY_TOKENS.max(ratio_margin);
    let mut room = window - input - margin;
    if room < MIN_OUTPUT_WITH_RATIO_MARGIN {
        room = MIN_OUTPUT_WITH_RATIO_MARGIN.min(window - input - CONTEXT_SAFETY_TOKENS);
    }
    let clamped_room = room.max(MIN_MAX_TOKENS) as u64;
    max_tokens.min(clamped_room)
}

pub fn resolve_sampling_params(
    model: &Model,
    thinking_level: ModelThinkingLevel,
    request_params: Option<&SamplingParams>,
) -> Option<SamplingParams> {
    let effective = clamp_thinking_level(model, thinking_level);
    let level_params = model
        .sampling_params_by_thinking_level
        .as_ref()
        .and_then(|m| m.get(&effective));

    if model.sampling_params.is_none() && level_params.is_none() && request_params.is_none() {
        return None;
    }

    let mut merged = SamplingParams::new();
    if let Some(p) = &model.sampling_params {
        for (k, v) in p {
            merged.insert(k.clone(), v.clone());
        }
    }
    if let Some(p) = level_params {
        for (k, v) in p {
            merged.insert(k.clone(), v.clone());
        }
    }
    if let Some(p) = request_params {
        for (k, v) in p {
            merged.insert(k.clone(), v.clone());
        }
    }
    Some(merged)
}

pub fn build_base_options(
    model: &Model,
    context: &TranscriptContext,
    options: Option<&SimpleStreamOptions>,
    api_key: Option<&str>,
) -> StreamOptions {
    let thinking_level = options
        .and_then(|o| o.reasoning)
        .map(ModelThinkingLevel::from)
        .unwrap_or(ModelThinkingLevel::Off);
    let base = options.map(|o| &o.base);
    let sampling_params = resolve_sampling_params(
        model,
        thinking_level,
        base.and_then(|b| b.sampling_params.as_ref()),
    );
    let requested_max = base.and_then(|b| b.max_tokens).unwrap_or(model.max_tokens);
    let max_tokens = clamp_max_tokens_to_context(model, context, requested_max);

    let mut out = base.cloned().unwrap_or_default();
    out.sampling_params = sampling_params;
    out.max_tokens = Some(max_tokens);
    if let Some(key) = api_key.filter(|k| !k.is_empty()) {
        out.api_key = Some(key.to_string());
    }
    out
}

pub fn clamp_reasoning(effort: Option<ThinkingLevel>) -> Option<ThinkingLevel> {
    effort.map(|e| match e {
        ThinkingLevel::Xhigh | ThinkingLevel::Max => ThinkingLevel::High,
        other => other,
    })
}

pub fn thinking_budget_for_level(
    reasoning_level: ThinkingLevel,
    custom_budgets: Option<&ThinkingBudgets>,
) -> u64 {
    let clamped = clamp_reasoning(Some(reasoning_level)).expect("some");
    match clamped {
        ThinkingLevel::Minimal => custom_budgets
            .and_then(|b| b.minimal)
            .unwrap_or(DEFAULT_MINIMAL_BUDGET),
        ThinkingLevel::Low => custom_budgets
            .and_then(|b| b.low)
            .unwrap_or(DEFAULT_LOW_BUDGET),
        ThinkingLevel::Medium => custom_budgets
            .and_then(|b| b.medium)
            .unwrap_or(DEFAULT_MEDIUM_BUDGET),
        ThinkingLevel::High | ThinkingLevel::Xhigh | ThinkingLevel::Max => custom_budgets
            .and_then(|b| b.high)
            .unwrap_or(DEFAULT_HIGH_BUDGET),
    }
}

pub fn clamp_thinking_budget_to_answer_room(thinking_budget: u64, ceiling: u64) -> u64 {
    thinking_budget.min(ceiling.saturating_sub(MIN_ANSWER_TOKENS))
}

pub fn adjust_max_tokens_for_thinking(
    base_max_tokens: Option<u64>,
    model_max_tokens: u64,
    reasoning_level: ThinkingLevel,
    custom_budgets: Option<&ThinkingBudgets>,
) -> (u64, u64) {
    let mut thinking_budget = thinking_budget_for_level(reasoning_level, custom_budgets);
    let max_tokens = match base_max_tokens {
        None => model_max_tokens,
        Some(base) => base.saturating_add(thinking_budget).min(model_max_tokens),
    };
    if max_tokens <= thinking_budget {
        thinking_budget = clamp_thinking_budget_to_answer_room(thinking_budget, max_tokens);
    }
    (max_tokens, thinking_budget)
}
