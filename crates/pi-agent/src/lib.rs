//! Pure Rust port of Pi-Mono's `packages/agent` (`pi-agent-core`) runtime library.

pub mod agent;
pub mod agent_loop;
pub mod proxy;
pub mod stream_fn;
pub mod types;

pub use pi_ai;

pub use agent::{
    default_convert_to_llm, default_model, Agent, AgentEventListener, PromptInput, UnsubscribeFn,
    UnsubscribeHandle,
};
pub use agent_loop::{
    agent_loop, agent_loop_continue, default_agent_identity, run_agent_loop,
    run_agent_loop_continue, run_tool_call, AgentEventSink, RunToolCallOptions, ToolUpdateSink,
};
pub use proxy::{stream_proxy, ProxyAssistantMessageEvent, ProxyStreamOptions};
pub use stream_fn::{
    get_default_stream_fn, set_default_stream_fn, stream_fn_async, stream_fn_sync,
    stream_simple_fn,
};
pub use types::*;
