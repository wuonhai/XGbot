//! Module-level fallback `default_stream_fn` and `pi_ai::stream_simple` bridge
//! matching `pi-mono/packages/agent/src/stream-fn.ts`.

use std::future::Future;
use std::sync::{Arc, LazyLock, RwLock};

use pi_ai::{AssistantMessageEventStream, Model, SimpleStreamOptions, TranscriptContext};

use crate::types::{PiAgentError, StreamFn};

static DEFAULT_STREAM_FN: LazyLock<RwLock<Option<StreamFn>>> = LazyLock::new(|| RwLock::new(None));

/// Configure the fallback used by `Agent` and low-level loops when callers omit `stream_fn`.
pub fn set_default_stream_fn(stream_fn: Option<StreamFn>) {
    let mut guard = DEFAULT_STREAM_FN
        .write()
        .expect("default stream_fn lock poisoned");
    *guard = stream_fn;
}

/// Retrieve the configured default stream function, or error if unset.
pub fn get_default_stream_fn() -> Result<StreamFn, PiAgentError> {
    let guard = DEFAULT_STREAM_FN
        .read()
        .expect("default stream_fn lock poisoned");
    guard.clone().ok_or(PiAgentError::NoDefaultStreamFn)
}

/// Bridge `pi_ai::stream_simple` into a [`StreamFn`].
pub fn stream_simple_fn() -> StreamFn {
    stream_fn_sync(|model, context, options| {
        let ctx = pi_ai::Context {
            system_prompt: None,
            messages: context.messages,
            tools: None,
        };
        pi_ai::stream_simple(&model, &ctx, options.as_ref()).map_err(PiAgentError::Ai)
    })
}

/// Convenience helper wrapping a synchronous closure into a [`StreamFn`].
pub fn stream_fn_sync<F>(f: F) -> StreamFn
where
    F: Fn(
            Model,
            TranscriptContext,
            Option<SimpleStreamOptions>,
        ) -> Result<AssistantMessageEventStream, PiAgentError>
        + Send
        + Sync
        + 'static,
{
    let f = Arc::new(f);
    Arc::new(move |model, context, options| {
        let f = Arc::clone(&f);
        Box::pin(async move { f(model, context, options) })
    })
}

/// Convenience helper wrapping an async closure into a [`StreamFn`].
pub fn stream_fn_async<F, Fut>(f: F) -> StreamFn
where
    F: Fn(Model, TranscriptContext, Option<SimpleStreamOptions>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<AssistantMessageEventStream, PiAgentError>> + Send + 'static,
{
    let f = Arc::new(f);
    Arc::new(move |model, context, options| {
        let f = Arc::clone(&f);
        Box::pin(async move { f(model, context, options).await })
    })
}
