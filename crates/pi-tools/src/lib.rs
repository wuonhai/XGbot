//! Pure-Rust native Pi coding-agent tools implementing `pi_agent::AgentTool`.

pub mod discover;
pub mod edit;
pub mod file_mutation_queue;
pub mod find;
pub mod grep;
pub mod ls;
pub mod path_utils;
pub mod read;
pub mod shell;
pub mod spill;
pub mod time;
pub mod truncate;
pub mod web;
pub mod write;

use std::path::PathBuf;
use std::sync::Arc;

use pi_agent::AgentTool;

pub use discover::{
    create_tool_hub_tool, DiscoverableToolEntry, DiscoverableToolRegistry, ToolHubTool,
    TOOL_HUB_NAME,
};
pub use edit::{
    apply_edits_to_normalized_content, apply_replacements_to_original, create_edit_tool,
    fuzzy_find_text, generate_diff_string, generate_edit_diff, generate_unified_patch,
    normalize_for_fuzzy_match, normalize_to_lf, AppliedEditsResult, Edit, EditDiff,
    EditOperations, EditTool, EditToolDetails, EditToolOptions, FuzzyMatchResult,
    TextReplacement,
};
pub use file_mutation_queue::{
    with_file_mutation_queue, with_file_mutation_queues, FileMutationQueue,
};
pub use find::{
    create_find_tool, relativize_find_result_path, FindOperations, FindTool, FindToolDetails,
    FindToolOptions,
};
pub use grep::{create_grep_tool, GrepOperations, GrepTool, GrepToolDetails, GrepToolOptions};
pub use ls::{create_ls_tool, LsOperations, LsTool, LsToolDetails, LsToolOptions};
pub use path_utils::{
    expand_path, get_path_comparison_key, normalize_msys_path, normalize_unicode_spaces,
    path_exists, read_candidates, resolve_read_path, resolve_to_cwd, PathCandidate,
};
pub use read::{create_read_tool, ReadOperations, ReadTool, ReadToolDetails, ReadToolOptions};
pub use shell::{
    create_bash_tool, create_powershell_tool, create_shell_tool, default_destructive_command_guard,
    default_shell_tool_name, inspect_shell_command, resolve_effective_timeout,
    resolve_platform_shell, resolve_shell_from_candidates, ResolvedShell, ShellCommandGuard,
    ShellExecOptions, ShellGuardDecision, ShellKind, ShellOperations, ShellTool, ShellToolDetails,
    ShellToolOptions, ShellToolOutput, DEFAULT_SHELL_TIMEOUT_SECS,
};
pub use spill::{
    estimate_text_tokens, SpillOutcome, SpillPolicy, DEFAULT_MAX_INLINE_TOKENS, SPILL_GAP,
};
pub use time::{create_current_time_tool, current_date_utc, CurrentTimeTool, CURRENT_TIME_TOOL_NAME};
pub use truncate::{
    format_size, slice_head, slice_tail, truncate_head, truncate_line, truncate_tail,
    TruncatedBy, TruncatedLine, TruncationOptions, TruncationResult, DEFAULT_MAX_BYTES,
    DEFAULT_MAX_LINES, GREP_MAX_LINE_LENGTH,
};
pub use web::{
    create_web_fetch_tool, create_web_search_tool, create_web_tools, WebFetchTool, WebSearchSource,
    WebSearchTool, WebToolsConfig, DEEPSEEK_WEB_TOOLS_BASE_URL, DEFAULT_WEB_FETCH_MAX_CHARS,
    DEFAULT_WEB_SEARCH_MAX_QUERIES, DEFAULT_WEB_SEARCH_MAX_RESULTS, DEFAULT_WEB_SEARCH_QPS,
    DEFAULT_WEB_SEARCH_SUMMARY_MAX_CHARS, DEFAULT_WEB_TIMEOUT_MS, EXTERNAL_WEB_CONTENT_NOTICE,
};
pub use write::{create_write_tool, WriteOperations, WriteTool, WriteToolOptions};

/// Create the default Pi coding toolset: `read`, `write`, `edit`, and platform shell (`powershell` on Windows, `bash` on Unix).
pub fn create_coding_tools(cwd: impl Into<PathBuf>) -> Vec<Arc<dyn AgentTool>> {
    let cwd = cwd.into();
    vec![
        create_read_tool(cwd.clone()),
        create_write_tool(cwd.clone()),
        create_edit_tool(cwd.clone()),
        create_shell_tool(cwd),
    ]
}

/// Create the Pi read-only exploration toolset: `read`, `grep`, `find`, `ls`, `current_time`.
pub fn create_read_only_tools(cwd: impl Into<PathBuf>) -> Vec<Arc<dyn AgentTool>> {
    let cwd = cwd.into();
    vec![
        create_read_tool(cwd.clone()),
        create_grep_tool(cwd.clone()),
        create_find_tool(cwd.clone()),
        create_ls_tool(cwd),
        create_current_time_tool(),
    ]
}

/// Create all 8 Pi coding-agent tools: `read`, `write`, `edit`, `shell`, `grep`, `find`, `ls`, `current_time`.
pub fn create_all_tools(cwd: impl Into<PathBuf>) -> Vec<Arc<dyn AgentTool>> {
    let cwd = cwd.into();
    vec![
        create_read_tool(cwd.clone()),
        create_write_tool(cwd.clone()),
        create_edit_tool(cwd.clone()),
        create_shell_tool(cwd.clone()),
        create_grep_tool(cwd.clone()),
        create_find_tool(cwd.clone()),
        create_ls_tool(cwd),
        create_current_time_tool(),
    ]
}
