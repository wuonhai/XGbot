//! API provider registry and top-level `stream`/`complete`/`stream_simple`/`complete_simple`
//! dispatch matching `pi-mono/packages/ai/src/compat.ts`.

pub mod anthropic;
pub mod openai_completions;
pub mod openai_responses;

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, RwLock};

use crate::event_stream::AssistantMessageEventStream;
use crate::models::get_env_api_key;
use crate::transcript::normalize_context;
use crate::types::{
    AssistantMessage, Context, Model, PiAiError, SimpleStreamOptions, StreamOptions,
    TranscriptContext,
};

const AMBIENT_AUTH_MARKER: &str = "<authenticated>";

/// Uniform API provider contract registered by `api` name (e.g. `"openai-completions"`, `"anthropic-messages"`, `"faux:..."`).
pub trait ApiProvider: Send + Sync {
    fn api(&self) -> &str;

    fn stream(
        &self,
        model: &Model,
        context: &TranscriptContext,
        options: Option<&StreamOptions>,
    ) -> AssistantMessageEventStream;

    fn stream_simple(
        &self,
        model: &Model,
        context: &TranscriptContext,
        options: Option<&SimpleStreamOptions>,
    ) -> AssistantMessageEventStream;
}

struct RegisteredApiProvider {
    provider: Arc<dyn ApiProvider>,
    source_id: Option<String>,
}

static API_PROVIDER_REGISTRY: LazyLock<RwLock<HashMap<String, RegisteredApiProvider>>> =
    LazyLock::new(|| {
        let mut map = HashMap::new();
        insert_builtins(&mut map);
        RwLock::new(map)
    });

fn insert_builtins(map: &mut HashMap<String, RegisteredApiProvider>) {
    let openai: Arc<dyn ApiProvider> = Arc::new(openai_completions::OpenAICompletionsProvider);
    map.entry(openai.api().to_string()).or_insert(RegisteredApiProvider {
        provider: openai,
        source_id: None,
    });
    let openai_resp: Arc<dyn ApiProvider> = Arc::new(openai_responses::OpenAIResponsesProvider);
    map.entry(openai_resp.api().to_string())
        .or_insert(RegisteredApiProvider {
            provider: openai_resp,
            source_id: None,
        });
    let anthropic: Arc<dyn ApiProvider> = Arc::new(anthropic::AnthropicMessagesProvider);
    map.entry(anthropic.api().to_string())
        .or_insert(RegisteredApiProvider {
            provider: anthropic,
            source_id: None,
        });
}

pub fn register_api_provider(provider: Arc<dyn ApiProvider>, source_id: Option<String>) {
    let mut reg = API_PROVIDER_REGISTRY.write().expect("api registry lock");
    reg.insert(
        provider.api().to_string(),
        RegisteredApiProvider {
            provider,
            source_id,
        },
    );
}

pub fn get_api_provider(api: &str) -> Option<Arc<dyn ApiProvider>> {
    let reg = API_PROVIDER_REGISTRY.read().expect("api registry lock");
    reg.get(api).map(|entry| Arc::clone(&entry.provider))
}

pub fn get_api_providers() -> Vec<Arc<dyn ApiProvider>> {
    let reg = API_PROVIDER_REGISTRY.read().expect("api registry lock");
    reg.values().map(|e| Arc::clone(&e.provider)).collect()
}

pub fn unregister_api_providers(source_id: &str) {
    let mut reg = API_PROVIDER_REGISTRY.write().expect("api registry lock");
    reg.retain(|_, entry| entry.source_id.as_deref() != Some(source_id));
}

pub fn register_built_in_api_providers() {
    let mut reg = API_PROVIDER_REGISTRY.write().expect("api registry lock");
    insert_builtins(&mut reg);
}

pub fn reset_api_providers() {
    let mut reg = API_PROVIDER_REGISTRY.write().expect("api registry lock");
    reg.clear();
    insert_builtins(&mut reg);
}

fn with_env_api_key(model: &Model, options: Option<&StreamOptions>) -> Option<StreamOptions> {
    if options
        .and_then(|o| o.api_key.as_deref())
        .is_some_and(|k| !k.trim().is_empty())
    {
        return options.cloned();
    }
    let env = options.and_then(|o| o.env.as_ref());
    let key = get_env_api_key(&model.provider, env)?;
    if key == AMBIENT_AUTH_MARKER {
        return options.cloned();
    }
    let mut merged = options.cloned().unwrap_or_default();
    merged.api_key = Some(key);
    Some(merged)
}

fn resolve_provider(api: &str) -> Result<Arc<dyn ApiProvider>, PiAiError> {
    get_api_provider(api).ok_or_else(|| PiAiError::NoProviderRegistered(api.to_string()))
}

pub fn stream(
    model: &Model,
    context: &Context,
    options: Option<&StreamOptions>,
) -> Result<AssistantMessageEventStream, PiAiError> {
    let transcript = normalize_context(context);
    let provider = resolve_provider(&model.api)?;
    let resolved_opts = with_env_api_key(model, options);
    Ok(provider.stream(model, &transcript, resolved_opts.as_ref().or(options)))
}

pub async fn complete(
    model: &Model,
    context: &Context,
    options: Option<&StreamOptions>,
) -> Result<AssistantMessage, PiAiError> {
    let s = stream(model, context, options)?;
    Ok(s.result().await)
}

pub fn stream_simple(
    model: &Model,
    context: &Context,
    options: Option<&SimpleStreamOptions>,
) -> Result<AssistantMessageEventStream, PiAiError> {
    let transcript = normalize_context(context);
    let provider = resolve_provider(&model.api)?;
    let mut merged = options.cloned().unwrap_or_default();
    if let Some(with_key) = with_env_api_key(model, Some(&merged.base)) {
        merged.base = with_key;
    }
    Ok(provider.stream_simple(model, &transcript, Some(&merged)))
}

pub async fn complete_simple(
    model: &Model,
    context: &Context,
    options: Option<&SimpleStreamOptions>,
) -> Result<AssistantMessage, PiAiError> {
    let s = stream_simple(model, context, options)?;
    Ok(s.result().await)
}
