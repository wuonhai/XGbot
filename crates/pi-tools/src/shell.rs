//! Shell execution tool (`powershell` on Windows, `bash` on Unix) with streaming updates,
//! timeout enforcement, abort process-tree termination, and Pi tail truncation + temp-file spill.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use pi_agent::{AgentTool, AgentToolResult, AgentToolUpdateCallback};
use pi_ai::{AbortSignal, JsonValue};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::io::AsyncReadExt;
use tokio::process::Command;

use crate::truncate::{
    format_size, truncate_tail, TruncatedBy, TruncationOptions, TruncationResult,
    DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES,
};

pub const DEFAULT_SHELL_TIMEOUT_SECS: f64 = 120.0;
const MAX_TIMEOUT_SECS: f64 = 2_147_483.647;
const STRUCTURED_OUTPUT_MAX_BYTES: usize = 1024 * 1024;
const UPDATE_THROTTLE_MS: u64 = 100;

const UTF8_OUTPUT_PREFIX: &str =
    "try { [Console]::OutputEncoding=[System.Text.Encoding]::UTF8 } catch {}\n";
const WINDOWS_POWERSHELL_EXIT_SUFFIX: &str = "\n;\nif ($?) { exit 0 }\nif (($LASTEXITCODE -eq 0) -and (\"$($Error[0].FullyQualifiedErrorId)\" -like \"NativeCommandError*\")) { exit 0 }\nexit 1";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellKind {
    Bash,
    Zsh,
    GitBash,
    PowerShell,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedShell {
    pub kind: ShellKind,
    pub program: PathBuf,
}

fn file_name_str(path: &Path) -> Option<&str> {
    let raw = path.to_str()?;
    raw.rsplit(['/', '\\']).next().filter(|s| !s.is_empty())
}

fn is_wsl_bash_trap(path: &Path) -> bool {
    let normalized = path.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
    normalized.ends_with("/system32/bash.exe")
        || normalized.ends_with("/syswow64/bash.exe")
        || normalized.ends_with("/windowsapps/bash.exe")
}

/// Pure, deterministic shell selection over an ordered list of existing executable candidates.
///
/// - Unix (`is_windows == false`): prefers `bash`, falls back to `zsh`, else defaults to `bash`.
/// - Windows (`is_windows == true`): prefers Git Bash (`bash.exe`, ignoring WSL traps like
///   `System32\bash.exe`, `SysWOW64\bash.exe`, `WindowsApps\bash.exe`), falls back to PowerShell
///   (`powershell.exe` / `pwsh.exe`), else defaults to `powershell.exe`.
pub fn resolve_shell_from_candidates(is_windows: bool, candidates: &[PathBuf]) -> ResolvedShell {
    if is_windows {
        for candidate in candidates {
            if file_name_str(candidate)
                .is_some_and(|n| n.eq_ignore_ascii_case("bash.exe"))
                && !is_wsl_bash_trap(candidate)
            {
                return ResolvedShell {
                    kind: ShellKind::GitBash,
                    program: candidate.clone(),
                };
            }
        }
        for candidate in candidates {
            if file_name_str(candidate).is_some_and(|n| {
                n.eq_ignore_ascii_case("powershell.exe") || n.eq_ignore_ascii_case("pwsh.exe")
            }) {
                return ResolvedShell {
                    kind: ShellKind::PowerShell,
                    program: candidate.clone(),
                };
            }
        }
        ResolvedShell {
            kind: ShellKind::PowerShell,
            program: PathBuf::from("powershell.exe"),
        }
    } else {
        for candidate in candidates {
            if file_name_str(candidate) == Some("bash") {
                return ResolvedShell {
                    kind: ShellKind::Bash,
                    program: candidate.clone(),
                };
            }
        }
        for candidate in candidates {
            if file_name_str(candidate) == Some("zsh") {
                return ResolvedShell {
                    kind: ShellKind::Zsh,
                    program: candidate.clone(),
                };
            }
        }
        ResolvedShell {
            kind: ShellKind::Bash,
            program: PathBuf::from("bash"),
        }
    }
}

fn push_if_existing_file(out: &mut Vec<PathBuf>, candidate: PathBuf) {
    if candidate.is_file() && !out.contains(&candidate) {
        out.push(candidate);
    }
}

fn find_in_path(binary_name: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let full = dir.join(binary_name);
            if full.is_file() && !found.contains(&full) {
                found.push(full);
            }
        }
    }
    found
}

/// Resolve the default shell on the current host by probing standard installation paths and `PATH`.
pub fn resolve_platform_shell() -> ResolvedShell {
    let mut candidates = Vec::new();

    if cfg!(windows) {
        // 1. Standard Git for Windows locations
        for standard in [
            r"C:\Program Files\Git\bin\bash.exe",
            r"C:\Program Files\Git\usr\bin\bash.exe",
            r"C:\Program Files (x86)\Git\bin\bash.exe",
            r"C:\Program Files (x86)\Git\usr\bin\bash.exe",
        ] {
            push_if_existing_file(&mut candidates, PathBuf::from(standard));
        }

        if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
            let base = PathBuf::from(local_app_data).join("Programs").join("Git");
            push_if_existing_file(&mut candidates, base.join("bin").join("bash.exe"));
            push_if_existing_file(&mut candidates, base.join("usr").join("bin").join("bash.exe"));
        }

        // 2. Relative to `git.exe` discovered on PATH
        for git_exe in find_in_path("git.exe") {
            if let Some(git_dir) = git_exe.parent() {
                push_if_existing_file(&mut candidates, git_dir.join("bash.exe"));
                if let Some(git_root) = git_dir.parent() {
                    push_if_existing_file(&mut candidates, git_root.join("bin").join("bash.exe"));
                    push_if_existing_file(
                        &mut candidates,
                        git_root.join("usr").join("bin").join("bash.exe"),
                    );
                }
            }
        }

        // 3. `bash.exe` on PATH (WSL traps like System32\bash.exe are filtered by resolve_shell_from_candidates)
        for bash_exe in find_in_path("bash.exe") {
            push_if_existing_file(&mut candidates, bash_exe);
        }

        // 4. PowerShell fallback candidates
        for ps in find_in_path("powershell.exe") {
            push_if_existing_file(&mut candidates, ps);
        }
        for pwsh in find_in_path("pwsh.exe") {
            push_if_existing_file(&mut candidates, pwsh);
        }
        if let Some(sys_root) = std::env::var_os("SystemRoot") {
            push_if_existing_file(
                &mut candidates,
                PathBuf::from(sys_root)
                    .join("System32")
                    .join("WindowsPowerShell")
                    .join("v1.0")
                    .join("powershell.exe"),
            );
        }

        resolve_shell_from_candidates(true, &candidates)
    } else {
        for bash in find_in_path("bash") {
            push_if_existing_file(&mut candidates, bash);
        }
        for standard in ["/bin/bash", "/usr/bin/bash", "/usr/local/bin/bash"] {
            push_if_existing_file(&mut candidates, PathBuf::from(standard));
        }
        for zsh in find_in_path("zsh") {
            push_if_existing_file(&mut candidates, zsh);
        }
        for standard in ["/bin/zsh", "/usr/bin/zsh", "/usr/local/bin/zsh"] {
            push_if_existing_file(&mut candidates, PathBuf::from(standard));
        }
        resolve_shell_from_candidates(false, &candidates)
    }
}

impl ShellKind {
    pub fn platform_default() -> Self {
        resolve_platform_shell().kind
    }

    pub fn tool_name(self) -> &'static str {
        match self {
            Self::Bash | Self::GitBash => "bash",
            Self::Zsh => "zsh",
            Self::PowerShell => "powershell",
        }
    }

    pub fn shell_display_name(self) -> &'static str {
        match self {
            Self::Bash | Self::GitBash => "bash",
            Self::Zsh => "zsh",
            Self::PowerShell => "PowerShell",
        }
    }

    pub fn temp_file_prefix(self) -> &'static str {
        match self {
            Self::Bash | Self::GitBash => "pi-bash",
            Self::Zsh => "pi-zsh",
            Self::PowerShell => "pi-powershell",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShellToolDetails {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncation: Option<TruncationResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub full_output_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub full_output_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ShellToolOutput {
    pub output: String,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub full_output_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub full_output_error: Option<String>,
    pub exit_code: i32,
    pub wall_time_seconds: f64,
}

pub type OnDataCallback = Arc<dyn Fn(&[u8]) + Send + Sync>;

pub struct ShellExecOptions {
    pub on_data: OnDataCallback,
    pub signal: Option<AbortSignal>,
    pub timeout_secs: Option<f64>,
    pub env: Option<HashMap<String, String>>,
}

#[async_trait]
pub trait ShellOperations: Send + Sync {
    async fn exec(
        &self,
        command: &str,
        cwd: &Path,
        options: ShellExecOptions,
    ) -> Result<Option<i32>, String>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellGuardDecision {
    Allow,
    Block { rule_id: String, reason: String },
}

pub type ShellCommandGuard = Arc<dyn Fn(&str) -> ShellGuardDecision + Send + Sync>;

fn strip_quotes(tok: &str) -> &str {
    if tok.len() >= 2 {
        let bytes = tok.as_bytes();
        if (bytes[0] == b'"' && bytes[tok.len() - 1] == b'"')
            || (bytes[0] == b'\'' && bytes[tok.len() - 1] == b'\'')
        {
            return &tok[1..tok.len() - 1];
        }
    }
    tok
}

/// Tokenize a single shell command segment respecting single/double quotes and backslash escapes.
fn shell_tokens(segment: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut chars = segment.chars().peekable();

    while let Some(ch) = chars.next() {
        match quote {
            Some(q) => {
                if ch == '\\' && q == '"' {
                    if let Some(&next) = chars.peek() {
                        if next == '"' || next == '\\' {
                            cur.push(chars.next().unwrap());
                            continue;
                        }
                    }
                }
                if ch == q {
                    quote = None;
                } else {
                    cur.push(ch);
                }
            }
            None => match ch {
                '\'' | '"' => quote = Some(ch),
                c if c.is_whitespace() => {
                    if !cur.is_empty() {
                        tokens.push(std::mem::take(&mut cur));
                    }
                }
                _ => cur.push(ch),
            },
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

/// Split a line/script into logical statements on `;`, `&&`, `||`, and newlines (outside quotes).
fn split_statements(script: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut chars = script.chars().peekable();

    while let Some(ch) = chars.next() {
        match quote {
            Some(q) => {
                cur.push(ch);
                if ch == '\\' && q == '"' {
                    if let Some(next) = chars.next() {
                        cur.push(next);
                    }
                } else if ch == q {
                    quote = None;
                }
            }
            None => match ch {
                '\'' | '"' => {
                    quote = Some(ch);
                    cur.push(ch);
                }
                '\n' | '\r' | ';' => {
                    if !cur.trim().is_empty() {
                        out.push(std::mem::take(&mut cur));
                    } else {
                        cur.clear();
                    }
                }
                '&' if chars.peek() == Some(&'&') => {
                    chars.next();
                    if !cur.trim().is_empty() {
                        out.push(std::mem::take(&mut cur));
                    } else {
                        cur.clear();
                    }
                }
                '|' if chars.peek() == Some(&'|') => {
                    chars.next();
                    if !cur.trim().is_empty() {
                        out.push(std::mem::take(&mut cur));
                    } else {
                        cur.clear();
                    }
                }
                _ => cur.push(ch),
            },
        }
    }
    if !cur.trim().is_empty() {
        out.push(cur);
    }
    out
}

/// Split a statement into pipeline stages on unquoted single `|`.
fn split_pipeline(statement: &str) -> Vec<String> {
    let mut stages = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut chars = statement.chars().peekable();

    while let Some(ch) = chars.next() {
        match quote {
            Some(q) => {
                cur.push(ch);
                if ch == '\\' && q == '"' {
                    if let Some(next) = chars.next() {
                        cur.push(next);
                    }
                } else if ch == q {
                    quote = None;
                }
            }
            None => match ch {
                '\'' | '"' => {
                    quote = Some(ch);
                    cur.push(ch);
                }
                '|' => {
                    if !cur.trim().is_empty() {
                        stages.push(std::mem::take(&mut cur));
                    } else {
                        cur.clear();
                    }
                }
                _ => cur.push(ch),
            },
        }
    }
    if !cur.trim().is_empty() {
        stages.push(cur);
    }
    stages
}

fn command_verb_index(tokens: &[String]) -> Option<usize> {
    let mut idx = 0;
    while idx < tokens.len() {
        let lower = tokens[idx].to_ascii_lowercase();
        let base = lower.rsplit(['/', '\\']).next().unwrap_or(&lower);
        // Skip env assignments like FOO=bar
        if base.contains('=') && !base.starts_with('-') {
            idx += 1;
            continue;
        }
        // Skip wrappers like sudo, env, command, nice, nohup
        if matches!(base, "sudo" | "env" | "command" | "nice" | "nohup") {
            idx += 1;
            while idx < tokens.len() && tokens[idx].starts_with('-') {
                idx += 1;
            }
            continue;
        }
        return Some(idx);
    }
    None
}

fn verb_base(token: &str) -> String {
    let lower = token.to_ascii_lowercase();
    let base = lower.rsplit(['/', '\\']).next().unwrap_or(&lower);
    base.strip_suffix(".exe")
        .or_else(|| base.strip_suffix(".com"))
        .unwrap_or(base)
        .to_string()
}

fn is_catastrophic_root_target(raw: &str) -> bool {
    let t = strip_quotes(raw).trim();
    if t.is_empty() {
        return false;
    }
    // Unix root: `/`, `/*`, `/.`, `/..`, `///`
    if t.chars().all(|c| c == '/') {
        return true;
    }
    if let Some(stripped) = t.strip_prefix('/') {
        let rest = stripped.trim_start_matches('/');
        if matches!(rest, "*" | "." | "..") {
            return true;
        }
        // MSYS drive root: `/c`, `/c/`, `/c/*`
        let mut chars = rest.chars();
        if let Some(drive) = chars.next() {
            if drive.is_ascii_alphabetic() {
                let tail = chars.as_str();
                if tail.is_empty() || tail == "/" || tail == "/*" {
                    return true;
                }
            }
        }
    }
    // Home root: `~`, `~/`, `~/*`, `$HOME`, `${HOME}`, `$HOME/*`
    if matches!(
        t,
        "~" | "~/" | "~/*" | "$HOME" | "${HOME}" | "$HOME/" | "${HOME}/" | "$HOME/*" | "${HOME}/*"
    ) {
        return true;
    }
    // Windows backslash root: `\`, `\*`
    if t == "\\" || t == "\\*" {
        return true;
    }
    // Windows drive root: `C:\`, `C:/`, `C:\*`, `C:/*`, `C:`
    let bytes = t.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let tail = &t[2..];
        if tail.is_empty() || matches!(tail, "\\" | "/" | "\\*" | "/*") {
            return true;
        }
    }
    false
}

fn is_raw_block_device(target: &str) -> bool {
    let lower = strip_quotes(target).to_ascii_lowercase();
    lower.starts_with("/dev/sd")
        || lower.starts_with("/dev/nvme")
        || lower.starts_with("/dev/hd")
        || lower.starts_with("/dev/vd")
        || lower.starts_with("/dev/xvd")
        || lower.starts_with("/dev/disk")
        || lower.starts_with(r"\\.\physicaldrive")
}

fn inspect_single_stage(stage: &str, depth: usize) -> ShellGuardDecision {
    let tokens = shell_tokens(stage);
    let Some(verb_idx) = command_verb_index(&tokens) else {
        return ShellGuardDecision::Allow;
    };
    let verb = verb_base(&tokens[verb_idx]);
    let args = &tokens[verb_idx + 1..];

    // Stage 1 recursion: unpack nested `bash -c "..."`, `sh -lc "..."`, `powershell -Command "..."`
    if depth < 4 && matches!(verb.as_str(), "sh" | "bash" | "zsh" | "dash" | "powershell" | "pwsh" | "cmd") {
        for i in 0..args.len() {
            let flag = args[i].to_ascii_lowercase();
            let is_inline_flag = matches!(
                flag.as_str(),
                "-c" | "-lc" | "-cl" | "/c" | "-command" | "-encodedcommand"
            );
            if is_inline_flag {
                if let Some(inner) = args.get(i + 1) {
                    let decision = inspect_shell_command_depth(inner, depth + 1);
                    if decision != ShellGuardDecision::Allow {
                        return decision;
                    }
                }
            }
        }
    }

    // Rule 1: `destructive-root-delete`
    if verb == "rm" {
        let mut recursive = false;
        let mut past_double_dash = false;
        let mut targets = Vec::new();
        for arg in args {
            if !past_double_dash && arg == "--" {
                past_double_dash = true;
                continue;
            }
            if !past_double_dash && arg.starts_with('-') {
                if arg == "--recursive"
                    || (!arg.starts_with("--") && (arg.contains('r') || arg.contains('R')))
                {
                    recursive = true;
                }
                continue;
            }
            targets.push(arg.as_str());
        }
        if recursive && targets.iter().any(|t| is_catastrophic_root_target(t)) {
            return ShellGuardDecision::Block {
                rule_id: "destructive-root-delete".to_string(),
                reason: "Refusing recursive `rm` targeting filesystem or home root.".to_string(),
            };
        }
    }

    if matches!(verb.as_str(), "del" | "erase" | "rd" | "rmdir") {
        let has_recursive = args.iter().any(|a| a.eq_ignore_ascii_case("/s"));
        let targets_root = args
            .iter()
            .filter(|a| !a.starts_with('/'))
            .any(|t| is_catastrophic_root_target(t));
        if has_recursive && targets_root {
            return ShellGuardDecision::Block {
                rule_id: "destructive-root-delete".to_string(),
                reason: format!("Refusing recursive `{verb}` targeting drive or filesystem root."),
            };
        }
    }

    if verb == "remove-item" || verb == "ri" {
        let has_recurse = args.iter().any(|a| {
            let l = a.to_ascii_lowercase();
            l == "-recurse" || l == "-r"
        });
        let has_force = args.iter().any(|a| {
            let l = a.to_ascii_lowercase();
            l == "-force" || l == "-fo"
        });
        let targets_root = args
            .iter()
            .filter(|a| !a.starts_with('-'))
            .any(|t| is_catastrophic_root_target(t));
        if has_recurse && has_force && targets_root {
            return ShellGuardDecision::Block {
                rule_id: "destructive-root-delete".to_string(),
                reason: "Refusing `Remove-Item -Recurse -Force` targeting drive or filesystem root."
                    .to_string(),
            };
        }
    }

    // Rule 2: `disk-format-wipe`
    if verb == "mkfs" || verb.starts_with("mkfs.") {
        return ShellGuardDecision::Block {
            rule_id: "disk-format-wipe".to_string(),
            reason: format!("Refusing filesystem formatting command `{verb}`."),
        };
    }

    if verb == "dd" {
        for arg in args {
            let lower = arg.to_ascii_lowercase();
            if let Some(target) = lower.strip_prefix("of=") {
                if is_raw_block_device(target) {
                    return ShellGuardDecision::Block {
                        rule_id: "disk-format-wipe".to_string(),
                        reason: format!("Refusing raw block-device write via `dd` (`{arg}`)."),
                    };
                }
            }
        }
    }

    if verb == "format" {
        let formats_drive = args.iter().any(|a| {
            let t = strip_quotes(a);
            let b = t.as_bytes();
            b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
        });
        if formats_drive {
            return ShellGuardDecision::Block {
                rule_id: "disk-format-wipe".to_string(),
                reason: "Refusing Windows drive formatting command `format <drive>:`.".to_string(),
            };
        }
    }

    ShellGuardDecision::Allow
}

fn inspect_pipeline(statement: &str, depth: usize) -> ShellGuardDecision {
    let stages = split_pipeline(statement);
    if stages.len() >= 2 {
        let stage_verbs: Vec<Option<String>> = stages
            .iter()
            .map(|s| {
                let toks = shell_tokens(s);
                command_verb_index(&toks).map(|i| verb_base(&toks[i]))
            })
            .collect();

        for i in 0..stage_verbs.len() - 1 {
            let Some(ref left) = stage_verbs[i] else {
                continue;
            };
            let is_unix_downloader = matches!(left.as_str(), "curl" | "wget");
            let is_ps_downloader =
                matches!(left.as_str(), "iwr" | "irm" | "invoke-webrequest" | "invoke-restmethod");

            for right_opt in &stage_verbs[i + 1..] {
                let Some(ref right) = right_opt else {
                    continue;
                };
                if is_unix_downloader
                    && matches!(right.as_str(), "sh" | "bash" | "zsh" | "dash" | "ash" | "ksh")
                {
                    return ShellGuardDecision::Block {
                        rule_id: "pipe-to-shell".to_string(),
                        reason: format!("Refusing remote script execution (`{left} ... | {right}`)."),
                    };
                }
                if is_ps_downloader && matches!(right.as_str(), "iex" | "invoke-expression") {
                    return ShellGuardDecision::Block {
                        rule_id: "pipe-to-shell".to_string(),
                        reason: format!("Refusing remote PowerShell execution (`{left} ... | {right}`)."),
                    };
                }
            }
        }
    }

    for stage in &stages {
        let decision = inspect_single_stage(stage, depth);
        if decision != ShellGuardDecision::Allow {
            return decision;
        }
    }

    ShellGuardDecision::Allow
}

fn inspect_shell_command_depth(command: &str, depth: usize) -> ShellGuardDecision {
    // Stage 1: Fork-bomb check on whitespace-collapsed raw command
    let compact: String = command.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.contains(":(){:|:&};:") || compact.contains(":(){:|:&};") {
        return ShellGuardDecision::Block {
            rule_id: "fork-bomb".to_string(),
            reason: "Refusing fork-bomb payload.".to_string(),
        };
    }

    // Stage 2: Split multiline / chained statements (also inspects lines inside heredocs!)
    for statement in split_statements(command) {
        let decision = inspect_pipeline(&statement, depth);
        if decision != ShellGuardDecision::Allow {
            return decision;
        }
    }

    ShellGuardDecision::Allow
}

/// Two-stage pre-spawn command inspector catching catastrophic destructive patterns
/// (`destructive-root-delete`, `disk-format-wipe`, `fork-bomb`, `pipe-to-shell`) including inside
/// multiline scripts, heredocs, and nested `bash -c` invocations.
pub fn inspect_shell_command(command: &str) -> ShellGuardDecision {
    inspect_shell_command_depth(command, 0)
}

/// Default pre-spawn guard backed by [`inspect_shell_command`].
pub fn default_destructive_command_guard() -> ShellCommandGuard {
    Arc::new(inspect_shell_command)
}

#[derive(Default)]
pub struct ShellToolOptions {
    pub operations: Option<Arc<dyn ShellOperations>>,
    pub command_prefix: Option<String>,
    pub shell_path: Option<String>,
    pub env: Option<HashMap<String, String>>,
    pub default_timeout_secs: Option<f64>,
    pub command_guard: Option<ShellCommandGuard>,
    pub disable_default_guard: bool,
}

/// Resolve effective shell command timeout in seconds.
///
/// Uses `default_timeout` (or [`DEFAULT_SHELL_TIMEOUT_SECS`] = 120s) whenever `explicit_timeout`
/// is omitted, non-finite, or `<= 0.0`, and clamps excessively large values to `MAX_TIMEOUT_SECS`.
pub fn resolve_effective_timeout(explicit_timeout: Option<f64>, default_timeout: Option<f64>) -> f64 {
    let fallback = default_timeout
        .filter(|t| t.is_finite() && *t > 0.0)
        .unwrap_or(DEFAULT_SHELL_TIMEOUT_SECS)
        .min(MAX_TIMEOUT_SECS);
    match explicit_timeout {
        Some(t) if t.is_finite() && t > 0.0 => t.min(MAX_TIMEOUT_SECS),
        _ => fallback,
    }
}

struct LocalShellOperations {
    kind: ShellKind,
    shell_path: Option<String>,
}

fn kill_process_tree(pid: u32) {
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("taskkill")
            .args(["/F", "/T", "/PID", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("kill")
            .args(["-9", &format!("-{pid}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

#[async_trait]
impl ShellOperations for LocalShellOperations {
    async fn exec(
        &self,
        command: &str,
        cwd: &Path,
        options: ShellExecOptions,
    ) -> Result<Option<i32>, String> {
        if let Some(timeout) = options.timeout_secs {
            if !timeout.is_finite() || timeout <= 0.0 {
                return Err(
                    "Invalid timeout: must be a finite number of seconds".to_string()
                );
            }
            if timeout > MAX_TIMEOUT_SECS {
                return Err(format!(
                    "Invalid timeout: maximum is {MAX_TIMEOUT_SECS} seconds"
                ));
            }
        }
        if options.signal.as_ref().is_some_and(AbortSignal::is_aborted) {
            return Err("aborted".to_string());
        }
        if tokio::fs::metadata(cwd).await.is_err() {
            return Err(format!(
                "Working directory does not exist: {}\nCannot execute {} commands.",
                cwd.display(),
                self.kind.shell_display_name()
            ));
        }

        let mut cmd = match self.kind {
            ShellKind::PowerShell => {
                let exe = self.shell_path.as_deref().unwrap_or("powershell.exe");
                let is_win_ps = Path::new(exe)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|n| n.eq_ignore_ascii_case("powershell.exe"));
                let suffix = if is_win_ps && !command.ends_with('`') {
                    WINDOWS_POWERSHELL_EXIT_SUFFIX
                } else {
                    ""
                };
                let full_script = format!("{UTF8_OUTPUT_PREFIX}{command}{suffix}");
                let mut c = Command::new(exe);
                c.args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-Command",
                    &full_script,
                ]);
                if std::env::var_os("POWERSHELL_TELEMETRY_OPTOUT").is_none() {
                    c.env("POWERSHELL_TELEMETRY_OPTOUT", "1");
                }
                c
            }
            ShellKind::GitBash => {
                let exe = self.shell_path.clone().unwrap_or_else(|| {
                    let resolved = resolve_platform_shell();
                    if resolved.kind == ShellKind::GitBash {
                        resolved.program.to_string_lossy().into_owned()
                    } else {
                        "bash.exe".to_string()
                    }
                });
                let mut c = Command::new(exe);
                c.args(["-c", command]);
                if std::env::var_os("LANG").is_none() {
                    c.env("LANG", "C.UTF-8");
                }
                if std::env::var_os("LC_ALL").is_none() {
                    c.env("LC_ALL", "C.UTF-8");
                }
                c
            }
            ShellKind::Bash => {
                let exe = self.shell_path.as_deref().unwrap_or("bash");
                let mut c = Command::new(exe);
                c.args(["-lc", command]);
                c
            }
            ShellKind::Zsh => {
                let exe = self.shell_path.as_deref().unwrap_or("zsh");
                let mut c = Command::new(exe);
                c.args(["-lc", command]);
                c
            }
        };

        cmd.current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        if let Some(ref env) = options.env {
            for (k, v) in env {
                cmd.env(k, v);
            }
        }

        let mut child = cmd.spawn().map_err(|e| format!("Failed to spawn shell: {e}"))?;
        let pid = child.id();

        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        let on_data_out = Arc::clone(&options.on_data);
        let stdout_task = tokio::spawn(async move {
            if let Some(mut reader) = stdout {
                let mut buf = [0u8; 8192];
                while let Ok(n) = reader.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    (on_data_out)(&buf[..n]);
                }
            }
        });

        let on_data_err = Arc::clone(&options.on_data);
        let stderr_task = tokio::spawn(async move {
            if let Some(mut reader) = stderr {
                let mut buf = [0u8; 8192];
                while let Ok(n) = reader.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    (on_data_err)(&buf[..n]);
                }
            }
        });

        enum Outcome {
            Exited(io::Result<std::process::ExitStatus>),
            Aborted,
            TimedOut,
        }

        let timeout_fut = async {
            if let Some(secs) = options.timeout_secs {
                tokio::time::sleep(Duration::from_secs_f64(secs)).await;
            } else {
                std::future::pending::<()>().await;
            }
        };

        let abort_fut = async {
            if let Some(ref sig) = options.signal {
                sig.cancelled().await;
            } else {
                std::future::pending::<()>().await;
            }
        };

        let outcome = tokio::select! {
            status = child.wait() => Outcome::Exited(status),
            () = abort_fut => Outcome::Aborted,
            () = timeout_fut => Outcome::TimedOut,
        };

        match outcome {
            Outcome::Aborted => {
                if let Some(p) = pid {
                    let _ = tokio::task::spawn_blocking(move || kill_process_tree(p)).await;
                }
                let _ = child.kill().await;
                let _ = child.wait().await;
                let _ = tokio::time::timeout(Duration::from_millis(200), stdout_task).await;
                let _ = tokio::time::timeout(Duration::from_millis(200), stderr_task).await;
                Err("aborted".to_string())
            }
            Outcome::TimedOut => {
                if let Some(p) = pid {
                    let _ = tokio::task::spawn_blocking(move || kill_process_tree(p)).await;
                }
                let _ = child.kill().await;
                let _ = child.wait().await;
                let _ = tokio::time::timeout(Duration::from_millis(200), stdout_task).await;
                let _ = tokio::time::timeout(Duration::from_millis(200), stderr_task).await;
                let secs = options.timeout_secs.unwrap_or(0.0);
                Err(format!("timeout:{secs}"))
            }
            Outcome::Exited(status_res) => {
                let _ = stdout_task.await;
                let _ = stderr_task.await;
                if options.signal.as_ref().is_some_and(AbortSignal::is_aborted) {
                    return Err("aborted".to_string());
                }
                let status = status_res.map_err(|e| format!("Failed waiting for shell: {e}"))?;
                Ok(status.code())
            }
        }
    }
}

use std::io;

/// Streaming UTF-8 decoder + rolling tail accumulator + temp-file spill for shell output.
struct OutputAccumulator {
    max_lines: usize,
    max_bytes: usize,
    max_rolling_bytes: usize,
    temp_file_prefix: String,
    utf8_pending: Vec<u8>,
    raw_chunks: Vec<Vec<u8>>,
    tail_text: String,
    tail_starts_at_line_boundary: bool,
    total_raw_bytes: usize,
    total_decoded_bytes: usize,
    completed_lines: usize,
    total_lines: usize,
    current_line_bytes: usize,
    has_open_line: bool,
    temp_file: Option<File>,
    temp_file_path: Option<String>,
    temp_file_error: Option<String>,
}

impl OutputAccumulator {
    fn new(temp_file_prefix: &str) -> Self {
        Self {
            max_lines: DEFAULT_MAX_LINES,
            max_bytes: DEFAULT_MAX_BYTES,
            max_rolling_bytes: DEFAULT_MAX_BYTES * 2,
            temp_file_prefix: temp_file_prefix.to_string(),
            utf8_pending: Vec::new(),
            raw_chunks: Vec::new(),
            tail_text: String::new(),
            tail_starts_at_line_boundary: true,
            total_raw_bytes: 0,
            total_decoded_bytes: 0,
            completed_lines: 0,
            total_lines: 0,
            current_line_bytes: 0,
            has_open_line: false,
            temp_file: None,
            temp_file_path: None,
            temp_file_error: None,
        }
    }

    fn append(&mut self, data: &[u8]) {
        self.total_raw_bytes += data.len();
        let decoded = self.decode_streaming_utf8(data, false);
        self.append_decoded_text(&decoded);

        if self.temp_file.is_some() || self.should_use_temp_file() {
            self.write_to_temp_file(data);
        } else if !data.is_empty() {
            self.raw_chunks.push(data.to_vec());
        }
    }

    fn finish(&mut self) {
        let decoded = self.decode_streaming_utf8(&[], true);
        self.append_decoded_text(&decoded);
        if self.should_use_temp_file() {
            self.ensure_temp_file();
        }
        if let Some(ref mut f) = self.temp_file {
            let _ = f.flush();
        }
        self.temp_file = None;
    }

    fn decode_streaming_utf8(&mut self, data: &[u8], flush: bool) -> String {
        self.utf8_pending.extend_from_slice(data);
        let mut out = String::new();
        loop {
            match std::str::from_utf8(&self.utf8_pending) {
                Ok(valid) => {
                    out.push_str(valid);
                    self.utf8_pending.clear();
                    break;
                }
                Err(err) => {
                    let valid_up_to = err.valid_up_to();
                    if valid_up_to > 0 {
                        let valid = std::str::from_utf8(&self.utf8_pending[..valid_up_to])
                            .unwrap_or_default();
                        out.push_str(valid);
                    }
                    if let Some(err_len) = err.error_len() {
                        out.push(char::REPLACEMENT_CHARACTER);
                        self.utf8_pending.drain(..valid_up_to + err_len);
                    } else if flush {
                        if valid_up_to < self.utf8_pending.len() {
                            out.push(char::REPLACEMENT_CHARACTER);
                        }
                        self.utf8_pending.clear();
                        break;
                    } else {
                        self.utf8_pending.drain(..valid_up_to);
                        break;
                    }
                }
            }
        }
        out
    }

    fn append_decoded_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let bytes = text.len();
        self.total_decoded_bytes += bytes;
        self.tail_text.push_str(text);
        if self.tail_text.len() > self.max_rolling_bytes * 2 {
            self.trim_tail();
        }

        let mut newlines = 0usize;
        let mut last_newline: Option<usize> = None;
        for (i, b) in text.bytes().enumerate() {
            if b == b'\n' {
                newlines += 1;
                last_newline = Some(i);
            }
        }
        if newlines == 0 {
            self.current_line_bytes += bytes;
            self.has_open_line = true;
        } else {
            self.completed_lines += newlines;
            let tail = &text[last_newline.unwrap() + 1..];
            self.current_line_bytes = tail.len();
            self.has_open_line = !tail.is_empty();
        }
        self.total_lines = self.completed_lines + usize::from(self.has_open_line);
    }

    fn trim_tail(&mut self) {
        if self.tail_text.len() <= self.max_rolling_bytes {
            return;
        }
        let mut start = self.tail_text.len() - self.max_rolling_bytes;
        while start < self.tail_text.len() && !self.tail_text.is_char_boundary(start) {
            start += 1;
        }
        self.tail_starts_at_line_boundary = if start == 0 {
            self.tail_starts_at_line_boundary
        } else {
            self.tail_text.as_bytes()[start - 1] == b'\n'
        };
        self.tail_text.drain(..start);
    }

    fn retained_text(&self) -> &str {
        let clipped = if self.tail_starts_at_line_boundary {
            self.tail_text.as_str()
        } else if let Some(pos) = self.tail_text.find('\n') {
            &self.tail_text[pos + 1..]
        } else {
            self.tail_text.as_str()
        };
        if clipped.trim().is_empty() {
            self.tail_text.as_str()
        } else {
            clipped
        }
    }

    fn should_use_temp_file(&self) -> bool {
        self.total_raw_bytes > self.max_bytes
            || self.total_decoded_bytes > self.max_bytes
            || self.total_lines > self.max_lines
    }

    fn ensure_temp_file(&mut self) {
        if self.temp_file.is_some() || self.temp_file_path.is_some() || self.temp_file_error.is_some()
        {
            return;
        }
        let filename = format!("{}-{}.log", self.temp_file_prefix, uuid::Uuid::new_v4());
        let path = std::env::temp_dir().join(filename);
        match OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&path)
        {
            Ok(mut file) => {
                for chunk in self.raw_chunks.drain(..) {
                    if let Err(e) = file.write_all(&chunk) {
                        self.temp_file_error = Some(e.to_string());
                        return;
                    }
                }
                self.temp_file_path = Some(path.to_string_lossy().into_owned());
                self.temp_file = Some(file);
            }
            Err(e) => {
                self.temp_file_error = Some(e.to_string());
            }
        }
    }

    fn write_to_temp_file(&mut self, data: &[u8]) {
        self.ensure_temp_file();
        if let Some(ref mut file) = self.temp_file {
            if let Err(e) = file.write_all(data) {
                self.temp_file_error = Some(e.to_string());
                self.temp_file = None;
            }
        }
    }

    fn snapshot(&mut self, persist_if_truncated: bool) -> (TruncationResult, Option<String>, Option<String>) {
        let mut tail = truncate_tail(
            self.retained_text(),
            TruncationOptions {
                max_lines: Some(self.max_lines),
                max_bytes: Some(self.max_bytes),
            },
        );
        let truncated =
            self.total_lines > self.max_lines || self.total_decoded_bytes > self.max_bytes;
        let truncated_by = if truncated {
            tail.truncated_by.or(Some(if self.total_decoded_bytes > self.max_bytes {
                TruncatedBy::Bytes
            } else {
                TruncatedBy::Lines
            }))
        } else {
            None
        };
        tail.truncated = truncated;
        tail.truncated_by = truncated_by;
        tail.total_lines = self.total_lines;
        tail.total_bytes = self.total_decoded_bytes;
        tail.max_lines = self.max_lines;
        tail.max_bytes = self.max_bytes;

        if persist_if_truncated && tail.truncated {
            self.ensure_temp_file();
        }

        (
            tail,
            self.temp_file_path.clone(),
            self.temp_file_error.clone(),
        )
    }

    fn read_full_output(&self, max_bytes: usize) -> (String, bool) {
        if let Some(ref path) = self.temp_file_path {
            if self.temp_file_error.is_none() {
                if let Ok(mut file) = File::open(path) {
                    if let Ok(meta) = file.metadata() {
                        let size = meta.len() as usize;
                        if size <= max_bytes {
                            let mut buf = Vec::with_capacity(size);
                            if file.read_to_end(&mut buf).is_ok() {
                                return (String::from_utf8_lossy(&buf).into_owned(), false);
                            }
                        } else {
                            let head_bytes = max_bytes / 2;
                            let tail_bytes = max_bytes - head_bytes;
                            let mut head = vec![0u8; head_bytes];
                            let mut tail = vec![0u8; tail_bytes];
                            if file.read_exact(&mut head).is_ok()
                                && file.seek(SeekFrom::End(-(tail_bytes as i64))).is_ok()
                                && file.read_exact(&mut tail).is_ok()
                            {
                                let head_text = String::from_utf8_lossy(&head);
                                let mut tail_start = 0usize;
                                while tail_start < tail.len()
                                    && (tail[tail_start] & 0xC0) == 0x80
                                {
                                    tail_start += 1;
                                }
                                let tail_text = String::from_utf8_lossy(&tail[tail_start..]);
                                let omitted = size.saturating_sub(head_bytes + tail_bytes);
                                return (
                                    format!(
                                        "{head_text}\n\n[... {omitted} bytes omitted ...]\n\n{tail_text}"
                                    ),
                                    true,
                                );
                            }
                        }
                    }
                }
            }
        }

        let mut all = Vec::new();
        for c in &self.raw_chunks {
            all.extend_from_slice(c);
        }
        (String::from_utf8_lossy(&all).into_owned(), false)
    }
}

fn format_shell_output(
    truncation: &TruncationResult,
    full_path: &Option<String>,
    full_error: &Option<String>,
    last_line_bytes: usize,
    empty_text: &str,
) -> (String, Option<ShellToolDetails>) {
    let mut text = if truncation.content.is_empty() {
        empty_text.to_string()
    } else {
        truncation.content.clone()
    };

    if !truncation.truncated {
        return (text, None);
    }

    let full_notice = if let Some(err) = full_error {
        format!("Could not save the full output: {err}")
    } else if let Some(path) = full_path {
        format!("Full output: {path}")
    } else {
        "Full output unavailable".to_string()
    };

    let start_line = truncation
        .total_lines
        .saturating_sub(truncation.output_lines)
        + 1;
    let end_line = truncation.total_lines;

    if truncation.last_line_partial {
        text.push_str(&format!(
            "\n\n[Showing last {} of line {start_line} (line is {}). {full_notice}]",
            format_size(truncation.output_bytes),
            format_size(last_line_bytes)
        ));
    } else if truncation.truncated_by == Some(TruncatedBy::Lines) {
        text.push_str(&format!(
            "\n\n[Showing lines {start_line}-{end_line} of {}. {full_notice}]",
            truncation.total_lines
        ));
    } else {
        text.push_str(&format!(
            "\n\n[Showing lines {start_line}-{end_line} of {} ({} limit). {full_notice}]",
            truncation.total_lines,
            format_size(DEFAULT_MAX_BYTES)
        ));
    }

    let details = ShellToolDetails {
        truncation: Some(truncation.clone()),
        full_output_path: full_path.clone(),
        full_output_error: full_error.clone(),
    };
    (text, Some(details))
}

fn append_status(text: &str, status: &str) -> String {
    if text.is_empty() {
        status.to_string()
    } else {
        format!("{text}\n\n{status}")
    }
}

pub struct ShellTool {
    cwd: PathBuf,
    kind: ShellKind,
    options: ShellToolOptions,
    description: String,
}

impl ShellTool {
    pub fn new(cwd: impl Into<PathBuf>, kind: ShellKind) -> Self {
        Self::with_options(cwd, kind, ShellToolOptions::default())
    }

    pub fn with_options(
        cwd: impl Into<PathBuf>,
        kind: ShellKind,
        options: ShellToolOptions,
    ) -> Self {
        let description = format!(
            "Execute a {} command in the current working directory. Returns stdout and stderr. Output is truncated to last {DEFAULT_MAX_LINES} lines or {}KB (whichever is hit first). If truncated, full output is saved to a temp file. Optionally provide a timeout in seconds.",
            kind.shell_display_name(),
            DEFAULT_MAX_BYTES / 1024
        );
        Self {
            cwd: cwd.into(),
            kind,
            options,
            description,
        }
    }

    pub fn kind(&self) -> ShellKind {
        self.kind
    }
}

#[async_trait]
impl AgentTool for ShellTool {
    fn name(&self) -> &str {
        self.kind.tool_name()
    }

    fn label(&self) -> &str {
        self.kind.tool_name()
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> JsonValue {
        json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "Shell command to execute"
                },
                "timeout": {
                    "type": "number",
                    "description": "Timeout in seconds (optional, default: 120 seconds)"
                }
            },
            "required": ["command"]
        })
    }

    fn is_pre_effect_error(&self, err: &str) -> bool {
        err.starts_with("[shell_guard:")
            || err.starts_with("Working directory does not exist:")
            || err.starts_with("Missing required string parameter ")
            || err.starts_with("Failed to spawn shell:")
    }

    async fn execute(
        &self,
        _tool_call_id: String,
        params: JsonValue,
        signal: Option<AbortSignal>,
        on_update: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String> {
        let raw_command = params
            .get("command")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| "Missing required string parameter `command`".to_string())?;
        let explicit_timeout = params.get("timeout").and_then(JsonValue::as_f64);
        let timeout_secs = Some(resolve_effective_timeout(
            explicit_timeout,
            self.options.default_timeout_secs,
        ));

        let command = match &self.options.command_prefix {
            Some(prefix) => format!("{prefix}\n{raw_command}"),
            None => raw_command.to_string(),
        };

        // Pre-spawn command guard check (runs before spawning any child process)
        let guard_decision = if let Some(ref custom_guard) = self.options.command_guard {
            custom_guard(&command)
        } else if !self.options.disable_default_guard {
            inspect_shell_command(&command)
        } else {
            ShellGuardDecision::Allow
        };
        if let ShellGuardDecision::Block { rule_id, reason } = guard_decision {
            return Err(format!(
                "[shell_guard:{rule_id}] Blocked destructive command: {reason}"
            ));
        }

        let acc = Arc::new(Mutex::new(OutputAccumulator::new(
            self.kind.temp_file_prefix(),
        )));
        let last_update = Arc::new(Mutex::new(None::<Instant>));

        let on_update_clone = on_update.clone();
        let acc_for_cb = Arc::clone(&acc);
        let last_update_cb = Arc::clone(&last_update);

        let on_data: OnDataCallback = Arc::new(move |chunk: &[u8]| {
            let mut guard = acc_for_cb.lock().unwrap();
            guard.append(chunk);
            if let Some(ref cb) = on_update_clone {
                let mut lu = last_update_cb.lock().unwrap();
                let should_emit = lu
                    .map(|t| t.elapsed() >= Duration::from_millis(UPDATE_THROTTLE_MS))
                    .unwrap_or(true);
                if should_emit {
                    *lu = Some(Instant::now());
                    let (trunc, path, err) = guard.snapshot(true);
                    let details = ShellToolDetails {
                        truncation: trunc.truncated.then_some(trunc.clone()),
                        full_output_path: path,
                        full_output_error: err,
                    };
                    cb(AgentToolResult::text(trunc.content)
                        .with_details(serde_json::to_value(details).unwrap_or_else(|_| json!({}))));
                }
            }
        });

        let local_ops = LocalShellOperations {
            kind: self.kind,
            shell_path: self.options.shell_path.clone(),
        };
        let ops: &dyn ShellOperations = match &self.options.operations {
            Some(custom) => custom.as_ref(),
            None => &local_ops,
        };

        let started_at = Instant::now();
        let exec_res = ops
            .exec(
                &command,
                &self.cwd,
                ShellExecOptions {
                    on_data,
                    signal,
                    timeout_secs,
                    env: self.options.env.clone(),
                },
            )
            .await;

        let (truncation, full_path, full_err, last_line_bytes, full_output, full_truncated) = {
            let mut guard = acc.lock().unwrap();
            guard.finish();
            let (trunc, path, err) = guard.snapshot(true);
            let last_line_bytes = guard.current_line_bytes;
            let (full_out, full_trunc) = guard.read_full_output(STRUCTURED_OUTPUT_MAX_BYTES);
            (trunc, path, err, last_line_bytes, full_out, full_trunc)
        };

        if let Some(ref cb) = on_update {
            let details = ShellToolDetails {
                truncation: truncation.truncated.then_some(truncation.clone()),
                full_output_path: full_path.clone(),
                full_output_error: full_err.clone(),
            };
            cb(AgentToolResult::text(truncation.content.clone())
                .with_details(serde_json::to_value(details).unwrap_or_else(|_| json!({}))));
        }

        let exit_code = match exec_res {
            Ok(code) => code,
            Err(err) => {
                let (text, _) =
                    format_shell_output(&truncation, &full_path, &full_err, last_line_bytes, "");
                if err == "aborted" {
                    return Err(append_status(&text, "Command aborted"));
                }
                if let Some(secs) = err.strip_prefix("timeout:") {
                    return Err(append_status(
                        &text,
                        &format!("Command timed out after {secs} seconds"),
                    ));
                }
                return Err(err);
            }
        };

        let (output_text, details_opt) = format_shell_output(
            &truncation,
            &full_path,
            &full_err,
            last_line_bytes,
            "(no output)",
        );
        let Some(code) = exit_code else {
            return Err(append_status(
                &output_text,
                "Command terminated without an exit code",
            ));
        };

        let wall_time_seconds = (started_at.elapsed().as_secs_f64() * 10.0).round() / 10.0;
        let structured = ShellToolOutput {
            output: full_output,
            truncated: full_truncated,
            full_output_path: if full_truncated {
                full_path.clone()
            } else {
                None
            },
            full_output_error: if full_truncated {
                full_err.clone()
            } else {
                None
            },
            exit_code: code,
            wall_time_seconds,
        };
        let details_val = details_opt
            .and_then(|d| serde_json::to_value(d).ok())
            .unwrap_or_else(|| json!({}));
        let structured_val = serde_json::to_value(&structured).unwrap_or_else(|_| json!({}));

        if code != 0 {
            Ok(AgentToolResult::text(append_status(
                &output_text,
                &format!("Command exited with code {code}"),
            ))
            .with_details(details_val)
            .with_structured_content(structured_val)
            .with_is_error(true))
        } else {
            Ok(AgentToolResult::text(output_text)
                .with_details(details_val)
                .with_structured_content(structured_val))
        }
    }
}

pub fn default_shell_tool_name() -> &'static str {
    ShellKind::platform_default().tool_name()
}

pub fn create_shell_tool(cwd: impl Into<PathBuf>) -> Arc<dyn AgentTool> {
    let resolved = resolve_platform_shell();
    Arc::new(ShellTool::with_options(
        cwd,
        resolved.kind,
        ShellToolOptions {
            shell_path: Some(resolved.program.to_string_lossy().into_owned()),
            ..Default::default()
        },
    ))
}

pub fn create_bash_tool(cwd: impl Into<PathBuf>) -> Arc<dyn AgentTool> {
    if cfg!(windows) {
        let resolved = resolve_platform_shell();
        if resolved.kind == ShellKind::GitBash {
            return Arc::new(ShellTool::with_options(
                cwd,
                ShellKind::GitBash,
                ShellToolOptions {
                    shell_path: Some(resolved.program.to_string_lossy().into_owned()),
                    ..Default::default()
                },
            ));
        }
    }
    Arc::new(ShellTool::new(cwd, ShellKind::Bash))
}

pub fn create_powershell_tool(cwd: impl Into<PathBuf>) -> Arc<dyn AgentTool> {
    Arc::new(ShellTool::new(cwd, ShellKind::PowerShell))
}
