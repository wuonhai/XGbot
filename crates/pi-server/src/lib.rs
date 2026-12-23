//! Headless Axum HTTP/SSE server for Pi (`pi-ai` + `pi-agent` + `pi-tools` + `pi-session`).

pub mod approval;
pub mod audit;
mod checkpoint;
pub use checkpoint::{PreStep, RequestError, ResumeRequest, RunBudget, RunUsage};
pub mod config;
pub mod context;
pub use context::{workspace_memory, ContextBudget, ContextNote, StepContext};
pub mod error;
pub mod extensions;
pub mod memory;
pub use memory::{Memory, MemoryStore};
pub mod providers;
pub mod router;
pub mod state;
mod ui_prompt;
pub mod ui_state;
mod web;

pub use approval::{
    wrap_tools_with_approval, ApprovalDecision, ApprovalGate, ApprovalGatedTool,
    PendingApprovalInfo, ServerEvent,
};
pub use audit::{AuditEntry, AuditLedger, AuditVerificationReport, AUDIT_GENESIS_HASH};
pub use config::{
    apply_model_overrides, default_deepseek_anthropic_model, default_deepseek_responses_model,
    parse_cli_args, parse_cli_args_with_env, parse_thinking_level, print_cli_usage, CliArgs,
    ServerConfig, ToolsMode,
};
pub use error::ServerError;
pub use extensions::{Decision, Extension, ExtensionInfo, Invocation, SessionHooks, SessionInfo};
pub use router::{
    build_router, AuditQuery, BranchRequest, CompactRequest, CompleteRequest, ConfirmRequest,
    CreateSessionRequest, PromptRequest, ToolInfo,
};
pub use state::{AppState, ManagedSession, SubagentTotals};
