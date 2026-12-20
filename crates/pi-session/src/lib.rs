//! Headless Pi session management, context compaction, skills discovery, and `AgentSession` orchestration.

pub mod agent_session;
pub mod compaction;
pub mod session_manager;
pub mod skills;
pub mod subagent;

use thiserror::Error;

/// Unified error type for `pi-session`.
#[derive(Debug, Error)]
pub enum SessionError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("Session entry not found: {0}")]
    EntryNotFound(String),
    #[error("Invalid session file: {0}")]
    InvalidSessionFile(String),
    #[error("Invalid session id: {0}")]
    InvalidSessionId(String),
    #[error("Compaction error: {0}")]
    Compaction(String),
    #[error("Skill error: {0}")]
    Skill(String),
    #[error(transparent)]
    Agent(#[from] pi_agent::PiAgentError),
    #[error(transparent)]
    Ai(#[from] pi_ai::PiAiError),
}

pub use agent_session::{
    build_effective_system_prompt, canonical_json_string, format_cwd_reminder,
    format_skills_reminder, AgentSession, AgentSessionConfig, CompactionStats, RepeatToolReminder,
    DEFAULT_MAX_OVERFLOW_RETRIES, DEFAULT_REPEAT_TOOL_THRESHOLDS,
};
pub use compaction::{
    compact, compact_with_warm_prefix, estimate_agent_message_tokens,
    estimate_framed_compaction_tokens, estimate_session_context_tokens, find_cut_point,
    prepare_compaction, prepare_compaction_with_keep_recent, prune_oversized_tool_results,
    serialize_conversation, should_compact, should_compact_for_budget,
    tool_pairing_balanced_before, CompactionBudget, CompactionPreparation, CompactionResult,
    CompactionSettings, CutPointResult, PruneStats, PruneToolResultsOutput, WarmPrefixContext,
    DEFAULT_HEADROOM_TOKENS, DEFAULT_KEEP_RECENT_TOKENS, DEFAULT_PRUNE_HEAD_CHARS,
    DEFAULT_PRUNE_TAIL_CHARS, DEFAULT_PRUNE_THRESHOLD_CHARS, DEFAULT_RESERVE_TOKENS,
    DEFAULT_RETAIN_RATIO, DEFAULT_THRESHOLD_RATIO, SUMMARIZATION_SYSTEM_PROMPT,
    TOOL_RESULT_MAX_CHARS, TOOL_RESULT_PRUNE_MARKER, WARM_PREFIX_COMPACTION_INSTRUCTION,
};
pub use session_manager::{
    build_context_entries, build_session_context, create_branch_summary_message,
    create_compaction_summary_message, parse_session_entries, session_convert_to_llm,
    session_sidecar_path, SessionContext, SessionEntry, SessionHeader, SessionListItem,
    SessionManager, SessionSidecarIndex, SessionSummary, SessionTreeNode, BRANCH_SUMMARY_PREFIX,
    BRANCH_SUMMARY_SUFFIX, COMPACTION_SUMMARY_PREFIX, COMPACTION_SUMMARY_SUFFIX,
    CURRENT_SESSION_VERSION, SESSION_SIDECAR_VERSION,
};

/// Format a byte-static daily date note for system prompts so volatile second-level timestamps
/// never invalidate provider prefix KV caches.
pub fn format_static_date_context(date_yyyy_mm_dd: &str) -> String {
    format!(
        "Current date: {date_yyyy_mm_dd}. Call the `current_time` tool whenever you need exact time-of-day or timezone."
    )
}
pub use skills::{
    find_skill, format_skills_for_prompt, load_skills, load_skills_from_dir, parse_frontmatter,
    read_skill_body, DiagnosticKind, LoadSkillsOptions, LoadSkillsResult, Skill, SkillDiagnostic,
    MAX_DESCRIPTION_LENGTH, MAX_NAME_LENGTH,
};
pub use subagent::{
    append_subagent_delegation_guidance, default_document_preset, default_subagent_model_resolver,
    filter_parent_skills, resolve_child_thinking_level, SubagentMode, SubagentModelResolver,
    SubagentPreset, SubagentRegistry, SubagentRunReport, SubagentTool, SubagentToolConfig,
    DEFAULT_SUBAGENT_MAX_DEPTH, DOCUMENT_OFFICE_SKILL_NAME, DOCUMENT_PRESET_NAME,
    SUBAGENT_TOOL_NAME,
};
