//! Headless Axum HTTP/SSE server for Pi (`pi-ai` + `pi-agent` + `pi-tools` + `pi-session`).

pub mod approval;
pub mod audit;
pub mod config;
pub mod error;
pub mod router;
pub mod state;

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
pub use router::{
    build_router, AuditQuery, BranchRequest, CompactRequest, CompleteRequest, ConfirmRequest,
    CreateSessionRequest, PromptRequest, ToolInfo,
};
pub use state::{AppState, ManagedSession, SubagentTotals};
