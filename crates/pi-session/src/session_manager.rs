//! Pi v3 JSONL append-only tree `SessionManager`.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use pi_agent::{AgentMessage, ThinkingLevel};
use pi_ai::{
    ContentBlock, Message, TextContent, UserContent, UserContentBlock, UserMessage,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::SessionError;

pub const CURRENT_SESSION_VERSION: u32 = 3;
pub const SESSION_SIDECAR_VERSION: u32 = 1;

pub const COMPACTION_SUMMARY_PREFIX: &str =
    "The conversation history before this point was compacted into the following summary:\n\n<summary>\n";
pub const COMPACTION_SUMMARY_SUFFIX: &str = "\n</summary>";

pub const BRANCH_SUMMARY_PREFIX: &str =
    "The following is a summary of a branch that this conversation came back from:\n\n<summary>\n";
pub const BRANCH_SUMMARY_SUFFIX: &str = "</summary>";

fn default_session_version() -> u32 {
    CURRENT_SESSION_VERSION
}

fn default_header_type() -> String {
    "session".to_string()
}

fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn iso_to_millis(ts: &str) -> u64 {
    DateTime::parse_from_rfc3339(ts)
        .map(|dt| dt.timestamp_millis().max(0) as u64)
        .unwrap_or_else(|_| pi_ai::now_millis())
}

fn generate_short_id(existing: &HashMap<String, usize>) -> String {
    for _ in 0..100 {
        let id = Uuid::new_v4().simple().to_string()[..8].to_string();
        if !existing.contains_key(&id) {
            return id;
        }
    }
    Uuid::new_v4().to_string()
}

fn generate_short_id_set(existing: &HashSet<String>) -> String {
    for _ in 0..100 {
        let id = Uuid::new_v4().simple().to_string()[..8].to_string();
        if !existing.contains(&id) {
            return id;
        }
    }
    Uuid::new_v4().to_string()
}

fn safe_file_timestamp(iso: &str) -> String {
    iso.replace([':', '.'], "-")
}

/// First line of a Pi v3 JSONL session file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionHeader {
    /// A server-created conversation requires its matching execution journal.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub requires_run_log: bool,
    #[serde(rename = "type", default = "default_header_type")]
    pub entry_type: String,
    #[serde(default = "default_session_version")]
    pub version: u32,
    pub id: String,
    pub timestamp: String,
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session: Option<String>,
}

/// Append-only tree entry stored in a Pi v3 JSONL session file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub enum SessionEntry {
    Message {
        id: String,
        #[serde(rename = "parentId")]
        parent_id: Option<String>,
        timestamp: String,
        message: AgentMessage,
    },
    Compaction {
        id: String,
        #[serde(rename = "parentId")]
        parent_id: Option<String>,
        timestamp: String,
        summary: String,
        #[serde(rename = "firstKeptEntryId")]
        first_kept_entry_id: String,
        #[serde(rename = "tokensBefore")]
        tokens_before: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        details: Option<Value>,
    },
    BranchSummary {
        id: String,
        #[serde(rename = "parentId")]
        parent_id: Option<String>,
        timestamp: String,
        #[serde(rename = "fromId")]
        from_id: String,
        summary: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        details: Option<Value>,
    },
    ModelChange {
        id: String,
        #[serde(rename = "parentId")]
        parent_id: Option<String>,
        timestamp: String,
        provider: String,
        #[serde(rename = "modelId")]
        model_id: String,
    },
    ThinkingLevelChange {
        id: String,
        #[serde(rename = "parentId")]
        parent_id: Option<String>,
        timestamp: String,
        #[serde(rename = "thinkingLevel")]
        thinking_level: ThinkingLevel,
    },
    Label {
        id: String,
        #[serde(rename = "parentId")]
        parent_id: Option<String>,
        timestamp: String,
        #[serde(rename = "targetId")]
        target_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
    SessionInfo {
        id: String,
        #[serde(rename = "parentId")]
        parent_id: Option<String>,
        timestamp: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
}

impl SessionEntry {
    pub fn id(&self) -> &str {
        match self {
            SessionEntry::Message { id, .. }
            | SessionEntry::Compaction { id, .. }
            | SessionEntry::BranchSummary { id, .. }
            | SessionEntry::ModelChange { id, .. }
            | SessionEntry::ThinkingLevelChange { id, .. }
            | SessionEntry::Label { id, .. }
            | SessionEntry::SessionInfo { id, .. } => id,
        }
    }

    pub fn parent_id(&self) -> Option<&str> {
        match self {
            SessionEntry::Message { parent_id, .. }
            | SessionEntry::Compaction { parent_id, .. }
            | SessionEntry::BranchSummary { parent_id, .. }
            | SessionEntry::ModelChange { parent_id, .. }
            | SessionEntry::ThinkingLevelChange { parent_id, .. }
            | SessionEntry::Label { parent_id, .. }
            | SessionEntry::SessionInfo { parent_id, .. } => parent_id.as_deref(),
        }
    }

    pub fn set_parent_id(&mut self, new_parent: Option<String>) {
        match self {
            SessionEntry::Message { parent_id, .. }
            | SessionEntry::Compaction { parent_id, .. }
            | SessionEntry::BranchSummary { parent_id, .. }
            | SessionEntry::ModelChange { parent_id, .. }
            | SessionEntry::ThinkingLevelChange { parent_id, .. }
            | SessionEntry::Label { parent_id, .. }
            | SessionEntry::SessionInfo { parent_id, .. } => *parent_id = new_parent,
        }
    }

    pub fn timestamp(&self) -> &str {
        match self {
            SessionEntry::Message { timestamp, .. }
            | SessionEntry::Compaction { timestamp, .. }
            | SessionEntry::BranchSummary { timestamp, .. }
            | SessionEntry::ModelChange { timestamp, .. }
            | SessionEntry::ThinkingLevelChange { timestamp, .. }
            | SessionEntry::Label { timestamp, .. }
            | SessionEntry::SessionInfo { timestamp, .. } => timestamp,
        }
    }

    pub fn entry_type(&self) -> &'static str {
        match self {
            SessionEntry::Message { .. } => "message",
            SessionEntry::Compaction { .. } => "compaction",
            SessionEntry::BranchSummary { .. } => "branch_summary",
            SessionEntry::ModelChange { .. } => "model_change",
            SessionEntry::ThinkingLevelChange { .. } => "thinking_level_change",
            SessionEntry::Label { .. } => "label",
            SessionEntry::SessionInfo { .. } => "session_info",
        }
    }
}

/// Tree node returned by [`SessionManager::get_tree`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionTreeNode {
    pub entry: SessionEntry,
    pub children: Vec<SessionTreeNode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// Resolved LLM-ready session context produced by [`SessionManager::build_session_context`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionContext {
    pub messages: Vec<AgentMessage>,
    pub thinking_level: ThinkingLevel,
    pub model: Option<(String, String)>,
}

/// Lightweight summary returned by [`SessionManager::list_sessions`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSummary {
    pub id: String,
    pub path: PathBuf,
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session: Option<String>,
    pub created: String,
    pub modified: String,
    pub message_count: usize,
    pub first_message: String,
}

/// O(1) sidecar metadata & tail-offset index stored at `<session>.jsonl.idx.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSidecarIndex {
    pub version: u32,
    pub file_size: u64,
    pub modified_ms: u64,
    pub entry_count: usize,
    pub header: SessionHeader,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leaf_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub last_entry_offset: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_timestamp_ms: Option<i64>,
    #[serde(default)]
    pub message_count: usize,
    #[serde(default)]
    pub first_message: String,
}

/// Session listing entry returned by [`SessionManager::list_sessions_indexed`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionListItem {
    pub path: PathBuf,
    pub index: SessionSidecarIndex,
    pub loaded_from_sidecar: bool,
}

/// Compute the sidecar index path (`<stem>.jsonl.idx.json`) for a `.jsonl` session file.
pub fn session_sidecar_path(jsonl_path: &Path) -> PathBuf {
    let mut os = jsonl_path.as_os_str().to_os_string();
    os.push(".idx.json");
    PathBuf::from(os)
}

fn iso_to_i64_millis(ts: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(ts)
        .ok()
        .map(|dt| dt.timestamp_millis())
}

fn millis_to_iso(ms: i64) -> Option<String> {
    DateTime::<Utc>::from_timestamp_millis(ms)
        .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

fn file_size_and_modified_ms(path: &Path) -> Result<(u64, u64), SessionError> {
    let meta = fs::metadata(path)?;
    let size = meta.len();
    let modified_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    Ok((size, modified_ms))
}

fn write_sidecar_atomic(jsonl_path: &Path, index: &SessionSidecarIndex) -> Result<(), SessionError> {
    let sidecar_path = session_sidecar_path(jsonl_path);
    let mut tmp_os = jsonl_path.as_os_str().to_os_string();
    tmp_os.push(format!(".idx.{}.tmp", Uuid::new_v4().simple()));
    let tmp_path = PathBuf::from(tmp_os);

    let payload = serde_json::to_vec(index)?;
    {
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp_path)?;
        f.write_all(&payload)?;
        f.flush()?;
    }

    if let Err(err) = fs::rename(&tmp_path, &sidecar_path) {
        // Fallback if target replacement had a transient conflict on Windows
        let _ = fs::remove_file(&sidecar_path);
        if let Err(retry_err) = fs::rename(&tmp_path, &sidecar_path) {
            let _ = fs::remove_file(&tmp_path);
            tracing::warn!(
                path = %sidecar_path.display(),
                first_error = %err,
                retry_error = %retry_err,
                "failed to atomically replace session sidecar index"
            );
            return Err(SessionError::Io(retry_err));
        }
    }
    Ok(())
}

fn rebuild_sidecar_from_jsonl(jsonl_path: &Path) -> Result<SessionSidecarIndex, SessionError> {
    let (file_size, modified_ms) = file_size_and_modified_ms(jsonl_path)?;
    let file = File::open(jsonl_path)?;
    let mut reader = BufReader::new(file);

    let mut header: Option<SessionHeader> = None;
    let mut entry_count = 0usize;
    let mut leaf_id: Option<String> = None;
    let mut name: Option<String> = None;
    let mut last_entry_offset = 0u64;
    let mut last_timestamp_ms: Option<i64> = None;
    let mut message_count = 0usize;
    let mut first_message = String::new();

    let mut offset = 0u64;
    let mut line = String::new();
    loop {
        line.clear();
        let bytes_read = match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => break,
        };
        let line_start = offset;
        offset = offset.saturating_add(bytes_read as u64);

        if line.trim().is_empty() {
            continue;
        }
        match parse_jsonl_line(&line) {
            Some(Ok(h)) => {
                if header.is_none() {
                    if last_timestamp_ms.is_none() {
                        last_timestamp_ms = iso_to_i64_millis(&h.timestamp);
                    }
                    header = Some(h);
                }
            }
            Some(Err(entry)) => {
                entry_count += 1;
                last_entry_offset = line_start;
                leaf_id = Some(entry.id().to_string());
                if let Some(ts_ms) = iso_to_i64_millis(entry.timestamp()) {
                    last_timestamp_ms = Some(match last_timestamp_ms {
                        Some(prev) => prev.max(ts_ms),
                        None => ts_ms,
                    });
                }
                match &entry {
                    SessionEntry::SessionInfo { name: n, .. } => {
                        name = n
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(ToString::to_string);
                    }
                    SessionEntry::Message { message, .. } => {
                        message_count += 1;
                        if first_message.is_empty() && message.role() == "user" {
                            let txt = extract_message_text(message);
                            if !txt.is_empty() {
                                first_message = txt;
                            }
                        }
                    }
                    _ => {}
                }
            }
            None => {}
        }
    }

    let Some(header) = header else {
        return Err(SessionError::InvalidSessionFile(format!(
            "missing valid session header in {}",
            jsonl_path.display()
        )));
    };

    if first_message.is_empty() {
        first_message = "(no messages)".to_string();
    }

    Ok(SessionSidecarIndex {
        version: SESSION_SIDECAR_VERSION,
        file_size,
        modified_ms,
        entry_count,
        header,
        leaf_id,
        name,
        last_entry_offset,
        last_timestamp_ms,
        message_count,
        first_message,
    })
}

/// Create a Pi `compactionSummary` custom [`AgentMessage`].
pub fn create_compaction_summary_message(
    summary: impl Into<String>,
    tokens_before: usize,
    timestamp_ms: u64,
) -> AgentMessage {
    AgentMessage::Custom(json!({
        "role": "compactionSummary",
        "summary": summary.into(),
        "tokensBefore": tokens_before,
        "timestamp": timestamp_ms,
    }))
}

/// Create a Pi `branchSummary` custom [`AgentMessage`].
pub fn create_branch_summary_message(
    summary: impl Into<String>,
    from_id: impl Into<String>,
    timestamp_ms: u64,
) -> AgentMessage {
    AgentMessage::Custom(json!({
        "role": "branchSummary",
        "summary": summary.into(),
        "fromId": from_id.into(),
        "timestamp": timestamp_ms,
    }))
}

/// Convert [`AgentMessage`]s (including `compactionSummary` and `branchSummary`) to LLM [`Message`]s.
pub fn session_convert_to_llm(messages: &[AgentMessage]) -> Vec<Message> {
    let mut out = Vec::with_capacity(messages.len());
    for msg in messages {
        match msg {
            AgentMessage::Llm(m) => out.push(m.clone()),
            AgentMessage::Custom(v) => {
                let role = v.get("role").and_then(Value::as_str).unwrap_or("");
                let timestamp = v
                    .get("timestamp")
                    .and_then(Value::as_u64)
                    .unwrap_or_else(pi_ai::now_millis);
                match role {
                    "compactionSummary" => {
                        let summary = v.get("summary").and_then(Value::as_str).unwrap_or("");
                        out.push(Message::User(UserMessage {
                            content: UserContent::Blocks(vec![UserContentBlock::Text(
                                TextContent::new(format!(
                                    "{COMPACTION_SUMMARY_PREFIX}{summary}{COMPACTION_SUMMARY_SUFFIX}"
                                )),
                            )]),
                            timestamp,
                        }));
                    }
                    "branchSummary" => {
                        let summary = v.get("summary").and_then(Value::as_str).unwrap_or("");
                        out.push(Message::User(UserMessage {
                            content: UserContent::Blocks(vec![UserContentBlock::Text(
                                TextContent::new(format!(
                                    "{BRANCH_SUMMARY_PREFIX}{summary}{BRANCH_SUMMARY_SUFFIX}"
                                )),
                            )]),
                            timestamp,
                        }));
                    }
                    "custom" => {
                        if let Some(text) = v.get("content").and_then(Value::as_str) {
                            out.push(Message::User(UserMessage {
                                content: UserContent::Blocks(vec![UserContentBlock::Text(
                                    TextContent::new(text),
                                )]),
                                timestamp,
                            }));
                        } else if let Some(arr) = v.get("content").and_then(Value::as_array) {
                            let blocks: Vec<UserContentBlock> = arr
                                .iter()
                                .filter_map(|b| serde_json::from_value::<UserContentBlock>(b.clone()).ok())
                                .collect();
                            if !blocks.is_empty() {
                                out.push(Message::User(UserMessage {
                                    content: UserContent::Blocks(blocks),
                                    timestamp,
                                }));
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    out
}

/// Project a single [`SessionEntry`] into its context-visible [`AgentMessage`]s (if any).
pub(crate) fn entry_to_context_messages(entry: &SessionEntry) -> Vec<AgentMessage> {
    match entry {
        SessionEntry::Message { message, .. } => vec![message.clone()],
        SessionEntry::Compaction {
            summary,
            tokens_before,
            timestamp,
            ..
        } => vec![create_compaction_summary_message(
            summary.clone(),
            *tokens_before,
            iso_to_millis(timestamp),
        )],
        SessionEntry::BranchSummary {
            from_id,
            summary,
            timestamp,
            ..
        } => {
            if summary.is_empty() {
                Vec::new()
            } else {
                vec![create_branch_summary_message(
                    summary.clone(),
                    from_id.clone(),
                    iso_to_millis(timestamp),
                )]
            }
        }
        SessionEntry::ModelChange { .. }
        | SessionEntry::ThinkingLevelChange { .. }
        | SessionEntry::Label { .. }
        | SessionEntry::SessionInfo { .. } => Vec::new(),
    }
}

/// Parse a single JSONL line into header or entry, returning `None` for blank or malformed lines.
fn parse_jsonl_line(line: &str) -> Option<Result<SessionHeader, SessionEntry>> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let val: Value = serde_json::from_str(trimmed).ok()?;
    let entry_type = val.get("type").and_then(Value::as_str)?;
    if entry_type == "session" {
        serde_json::from_value::<SessionHeader>(val).ok().map(Ok)
    } else {
        serde_json::from_value::<SessionEntry>(val).ok().map(Err)
    }
}

/// Parse JSONL content into an optional [`SessionHeader`] and [`SessionEntry`] list, skipping malformed lines.
pub fn parse_session_entries(content: &str) -> (Option<SessionHeader>, Vec<SessionEntry>) {
    let mut header = None;
    let mut entries = Vec::new();
    for line in content.lines() {
        match parse_jsonl_line(line) {
            Some(Ok(h)) => {
                if header.is_none() {
                    header = Some(h);
                }
            }
            Some(Err(e)) => entries.push(e),
            None => {}
        }
    }
    (header, entries)
}

fn build_path<'a>(entries: &'a [SessionEntry], leaf_id: Option<&str>) -> Vec<&'a SessionEntry> {
    if entries.is_empty() {
        return Vec::new();
    }
    let mut by_id: HashMap<&str, &'a SessionEntry> = HashMap::with_capacity(entries.len());
    for entry in entries {
        by_id.insert(entry.id(), entry);
    }

    let start = match leaf_id {
        Some(id) => by_id.get(id).copied(),
        None => entries.last(),
    };
    let Some(mut current) = start else {
        return Vec::new();
    };

    let mut path = Vec::new();
    let mut visited = HashSet::new();
    loop {
        if !visited.insert(current.id()) {
            break;
        }
        path.push(current);
        match current.parent_id().and_then(|pid| by_id.get(pid).copied()) {
            Some(parent) => current = parent,
            None => break,
        }
    }
    path.reverse();
    path
}

/// Build the compaction-aware active entry slice for the path ending at `leaf_id` (or latest entry if `None`).
pub fn build_context_entries(entries: &[SessionEntry], leaf_id: Option<&str>) -> Vec<SessionEntry> {
    let path = build_path(entries, leaf_id);
    if path.is_empty() {
        return Vec::new();
    }

    // Locate latest compaction entry along the path
    let mut latest_compaction_idx: Option<usize> = None;
    for (idx, entry) in path.iter().enumerate() {
        if matches!(entry, SessionEntry::Compaction { .. }) {
            latest_compaction_idx = Some(idx);
        }
    }

    let Some(comp_idx) = latest_compaction_idx else {
        return path.into_iter().cloned().collect();
    };

    let compaction = path[comp_idx];
    let first_kept_id = match compaction {
        SessionEntry::Compaction {
            first_kept_entry_id,
            ..
        } => first_kept_entry_id.as_str(),
        _ => unreachable!(),
    };

    let mut result = Vec::new();
    result.push(compaction.clone());

    let mut found_first_kept = false;
    for entry in &path[..comp_idx] {
        if entry.id() == first_kept_id {
            found_first_kept = true;
        }
        if found_first_kept {
            // Skip system messages in kept range (they are prompt state)
            let is_system = matches!(
                entry,
                SessionEntry::Message {
                    message: AgentMessage::Llm(Message::System(_)),
                    ..
                }
            );
            if !is_system {
                result.push((*entry).clone());
            }
        }
    }

    for entry in &path[comp_idx + 1..] {
        result.push((*entry).clone());
    }

    result
}

/// Build [`SessionContext`] by walking from `leaf_id` (or latest entry if `None`) to root.
pub fn build_session_context(entries: &[SessionEntry], leaf_id: Option<&str>) -> SessionContext {
    let path = build_path(entries, leaf_id);
    let mut thinking_level = ThinkingLevel::Off;
    let mut model: Option<(String, String)> = None;

    for entry in &path {
        match entry {
            SessionEntry::ThinkingLevelChange {
                thinking_level: lvl,
                ..
            } => {
                thinking_level = *lvl;
            }
            SessionEntry::ModelChange {
                provider, model_id, ..
            } => {
                model = Some((provider.clone(), model_id.clone()));
            }
            SessionEntry::Message {
                message: AgentMessage::Llm(Message::Assistant(a)),
                ..
            } => {
                model = Some((a.provider.clone(), a.model.clone()));
            }
            _ => {}
        }
    }

    let context_entries = build_context_entries(entries, leaf_id);
    let mut messages = Vec::new();
    for (idx, entry) in context_entries.iter().enumerate() {
        // Only the newest compaction at index 0 emits a compactionSummary message;
        // any older compaction retained in the kept range is skipped.
        if matches!(entry, SessionEntry::Compaction { .. }) && idx > 0 {
            continue;
        }
        messages.extend(entry_to_context_messages(entry));
    }

    SessionContext {
        messages,
        thinking_level,
        model,
    }
}

fn extract_message_text(message: &AgentMessage) -> String {
    match message {
        AgentMessage::Llm(Message::User(u)) => match &u.content {
            UserContent::Text(s) => s.clone(),
            UserContent::Blocks(blocks) => blocks
                .iter()
                .filter_map(|b| match b {
                    UserContentBlock::Text(t) => Some(t.text.as_str()),
                    UserContentBlock::Image(_) => None,
                })
                .collect::<Vec<_>>()
                .join(" "),
        },
        AgentMessage::Llm(Message::Assistant(a)) => a
            .content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::Text(t) => Some(t.text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    }
}

/// Manages a Pi v3 append-only tree session (in-memory or JSONL file-backed).
#[derive(Debug, Clone)]
pub struct SessionManager {
    persistence_error: Option<String>,
    header: SessionHeader,
    session_file: Option<PathBuf>,
    entries: Vec<SessionEntry>,
    by_id: HashMap<String, usize>,
    labels_by_id: HashMap<String, String>,
    leaf_id: Option<String>,
    last_entry_offset: u64,
    message_count: usize,
    first_message: String,
}

impl SessionManager {
    pub fn in_memory(cwd: impl Into<String>) -> Self {
        let header = SessionHeader {
            requires_run_log: false,
            entry_type: "session".to_string(),
            version: CURRENT_SESSION_VERSION,
            id: Uuid::new_v4().to_string(),
            timestamp: now_iso(),
            cwd: cwd.into(),
            parent_session: None,
        };
        Self {
            header,
            persistence_error: None,
            session_file: None,
            entries: Vec::new(),
            by_id: HashMap::new(),
            labels_by_id: HashMap::new(),
            leaf_id: None,
            last_entry_offset: 0,
            message_count: 0,
            first_message: String::new(),
        }
    }

    pub fn create(
        cwd: impl Into<String>,
        sessions_dir: impl AsRef<Path>,
    ) -> Result<Self, SessionError> {
        Self::create_with_run_log(cwd, sessions_dir, false)
    }

    pub fn create_with_run_log(
        cwd: impl Into<String>,
        sessions_dir: impl AsRef<Path>,
        requires_run_log: bool,
    ) -> Result<Self, SessionError> {
        let dir = sessions_dir.as_ref();
        fs::create_dir_all(dir)?;

        let id = Uuid::new_v4().to_string();
        let timestamp = now_iso();
        let file_name = format!("{}_{}.jsonl", safe_file_timestamp(&timestamp), id);
        let file_path = dir.join(file_name);

        let header = SessionHeader {
            requires_run_log,
            entry_type: "session".to_string(),
            version: CURRENT_SESSION_VERSION,
            id,
            timestamp,
            cwd: cwd.into(),
            parent_session: None,
        };

        {
            let mut file = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&file_path)?;
            writeln!(file, "{}", serde_json::to_string(&header)?)?;
            file.flush()?;
        }

        let manager = Self {
            header,
            persistence_error: None,
            session_file: Some(file_path),
            entries: Vec::new(),
            by_id: HashMap::new(),
            labels_by_id: HashMap::new(),
            leaf_id: None,
            last_entry_offset: 0,
            message_count: 0,
            first_message: String::new(),
        };
        manager.sync_sidecar_best_effort();
        Ok(manager)
    }

    pub fn open(path: impl AsRef<Path>) -> Result<Self, SessionError> {
        let path_ref = path.as_ref();
        let file = File::open(path_ref)?;
        let mut reader = BufReader::new(file);

        let mut header: Option<SessionHeader> = None;
        let mut entries = Vec::new();
        let mut had_trailing_incomplete = false;
        let mut last_entry_offset = 0u64;
        let mut offset = 0u64;
        let mut line = String::new();

        loop {
            line.clear();
            let bytes_read = match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(n) => n,
                Err(_) => {
                    had_trailing_incomplete = true;
                    break;
                }
            };
            let line_start = offset;
            offset = offset.saturating_add(bytes_read as u64);

            if line.trim().is_empty() {
                continue;
            }
            match parse_jsonl_line(&line) {
                Some(Ok(h)) => {
                    if header.is_none() {
                        header = Some(h);
                    }
                }
                Some(Err(e)) => {
                    last_entry_offset = line_start;
                    entries.push(e);
                }
                None => {
                    tracing::warn!(path = %path_ref.display(), "skipping malformed JSONL line in session file");
                    had_trailing_incomplete = true;
                }
            }
        }

        let Some(header) = header else {
            return Err(SessionError::InvalidSessionFile(format!(
                "missing valid session header in {}",
                path_ref.display()
            )));
        };

        if had_trailing_incomplete {
            // Ensure subsequent appends start on a fresh line without disturbing existing bytes.
            if let Ok(raw) = fs::read(path_ref) {
                if !raw.ends_with(b"\n") {
                    if let Ok(mut f) = OpenOptions::new().append(true).open(path_ref) {
                        let _ = writeln!(f);
                    }
                }
            }
        }

        let mut manager = Self {
            header,
            persistence_error: None,
            session_file: Some(path_ref.to_path_buf()),
            entries,
            by_id: HashMap::new(),
            labels_by_id: HashMap::new(),
            leaf_id: None,
            last_entry_offset,
            message_count: 0,
            first_message: String::new(),
        };
        manager.rebuild_index();
        Ok(manager)
    }

    pub fn continue_recent(
        cwd: impl Into<String>,
        sessions_dir: impl AsRef<Path>,
    ) -> Result<Self, SessionError> {
        let cwd_str = cwd.into();
        let dir = sessions_dir.as_ref();
        if dir.exists() {
            let summaries = Self::list_sessions(dir)?;
            for summary in summaries {
                if summary.cwd == cwd_str {
                    return Self::open(&summary.path);
                }
            }
        }
        Self::create(cwd_str, dir)
    }

    fn rebuild_index(&mut self) {
        self.by_id.clear();
        self.labels_by_id.clear();
        self.leaf_id = None;
        self.message_count = 0;
        self.first_message.clear();
        for (idx, entry) in self.entries.iter().enumerate() {
            self.by_id.insert(entry.id().to_string(), idx);
            self.leaf_id = Some(entry.id().to_string());
            match entry {
                SessionEntry::Label {
                    target_id, label, ..
                } => match label {
                    Some(text) if !text.is_empty() => {
                        self.labels_by_id.insert(target_id.clone(), text.clone());
                    }
                    _ => {
                        self.labels_by_id.remove(target_id);
                    }
                },
                SessionEntry::Message { message, .. } => {
                    self.message_count += 1;
                    if self.first_message.is_empty() && message.role() == "user" {
                        let txt = extract_message_text(message);
                        if !txt.is_empty() {
                            self.first_message = txt;
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn sync_sidecar_best_effort(&self) {
        let Some(path) = &self.session_file else {
            return;
        };
        let Ok((file_size, modified_ms)) = file_size_and_modified_ms(path) else {
            return;
        };
        let mut last_timestamp_ms = iso_to_i64_millis(&self.header.timestamp);
        for entry in &self.entries {
            if let Some(ts) = iso_to_i64_millis(entry.timestamp()) {
                last_timestamp_ms = Some(match last_timestamp_ms {
                    Some(prev) => prev.max(ts),
                    None => ts,
                });
            }
        }
        let first_message = if self.first_message.is_empty() {
            "(no messages)".to_string()
        } else {
            self.first_message.clone()
        };
        let index = SessionSidecarIndex {
            version: SESSION_SIDECAR_VERSION,
            file_size,
            modified_ms,
            entry_count: self.entries.len(),
            header: self.header.clone(),
            leaf_id: self.leaf_id.clone(),
            name: self.session_name().map(ToString::to_string),
            last_entry_offset: self.last_entry_offset,
            last_timestamp_ms,
            message_count: self.message_count,
            first_message,
        };
        if let Err(err) = write_sidecar_atomic(path, &index) {
            tracing::warn!(
                path = %path.display(),
                error = %err,
                "failed to sync session sidecar index (jsonl write preserved)"
            );
        }
    }

    /// Persist the branch anchor before its identity is referenced by a run log.
    pub fn checkpoint(&self) -> Result<(), SessionError> {
        if let Some(e) = &self.persistence_error {
            return Err(SessionError::InvalidSessionFile(e.clone()));
        }
        if let Some(path) = &self.session_file {
            OpenOptions::new().write(true).open(path)?.sync_data()?;
        }
        Ok(())
    }

    fn append_entry(&mut self, entry: SessionEntry) -> Result<String, SessionError> {
        if let Some(e) = &self.persistence_error {
            return Err(SessionError::InvalidSessionFile(e.clone()));
        }
        let result = self.try_append_entry(entry);
        if let Err(err) = &result {
            self.persistence_error = Some(err.to_string())
        }
        result
    }

    fn try_append_entry(&mut self, entry: SessionEntry) -> Result<String, SessionError> {
        let id = entry.id().to_string();
        let entry_offset = if let Some(path) = &self.session_file {
            let prev_size = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
            let line = serde_json::to_string(&entry)?;
            {
                let mut file = OpenOptions::new().create(true).append(true).open(path)?;
                writeln!(file, "{line}")?;
                file.flush()?;
            }
            prev_size
        } else {
            0
        };
        if let SessionEntry::Message { message, .. } = &entry {
            self.message_count += 1;
            if self.first_message.is_empty() && message.role() == "user" {
                let txt = extract_message_text(message);
                if !txt.is_empty() {
                    self.first_message = txt;
                }
            }
        }
        let idx = self.entries.len();
        self.entries.push(entry);
        self.by_id.insert(id.clone(), idx);
        self.leaf_id = Some(id.clone());
        self.last_entry_offset = entry_offset;
        self.sync_sidecar_best_effort();
        Ok(id)
    }

    pub fn session_id(&self) -> &str {
        &self.header.id
    }

    pub fn cwd(&self) -> &str {
        &self.header.cwd
    }

    pub fn header(&self) -> &SessionHeader {
        &self.header
    }

    pub fn session_file(&self) -> Option<&Path> {
        self.session_file.as_deref()
    }

    pub fn is_persisted(&self) -> bool {
        self.session_file.is_some()
    }

    pub fn session_name(&self) -> Option<&str> {
        for entry in self.entries.iter().rev() {
            if let SessionEntry::SessionInfo { name, .. } = entry {
                return name.as_deref().map(str::trim).filter(|s| !s.is_empty());
            }
        }
        None
    }

    pub fn get_leaf_id(&self) -> Option<&str> {
        self.leaf_id.as_deref()
    }

    pub fn get_entry(&self, id: &str) -> Option<&SessionEntry> {
        self.by_id.get(id).map(|&idx| &self.entries[idx])
    }

    pub fn get_entries(&self) -> &[SessionEntry] {
        &self.entries
    }

    pub fn get_label(&self, target_id: &str) -> Option<&str> {
        self.labels_by_id.get(target_id).map(String::as_str)
    }

    pub fn append_message(&mut self, message: AgentMessage) -> Result<String, SessionError> {
        let entry = SessionEntry::Message {
            id: generate_short_id(&self.by_id),
            parent_id: self.leaf_id.clone(),
            timestamp: now_iso(),
            message,
        };
        self.append_entry(entry)
    }

    pub fn append_compaction(
        &mut self,
        summary: impl Into<String>,
        first_kept_entry_id: impl Into<String>,
        tokens_before: usize,
        details: Option<Value>,
    ) -> Result<String, SessionError> {
        let entry = SessionEntry::Compaction {
            id: generate_short_id(&self.by_id),
            parent_id: self.leaf_id.clone(),
            timestamp: now_iso(),
            summary: summary.into(),
            first_kept_entry_id: first_kept_entry_id.into(),
            tokens_before,
            details,
        };
        self.append_entry(entry)
    }

    pub fn append_branch_summary(
        &mut self,
        from_id: impl Into<String>,
        summary: impl Into<String>,
        details: Option<Value>,
    ) -> Result<String, SessionError> {
        let entry = SessionEntry::BranchSummary {
            id: generate_short_id(&self.by_id),
            parent_id: self.leaf_id.clone(),
            timestamp: now_iso(),
            from_id: from_id.into(),
            summary: summary.into(),
            details,
        };
        self.append_entry(entry)
    }

    pub fn append_model_change(
        &mut self,
        provider: impl Into<String>,
        model_id: impl Into<String>,
    ) -> Result<String, SessionError> {
        let entry = SessionEntry::ModelChange {
            id: generate_short_id(&self.by_id),
            parent_id: self.leaf_id.clone(),
            timestamp: now_iso(),
            provider: provider.into(),
            model_id: model_id.into(),
        };
        self.append_entry(entry)
    }

    pub fn append_thinking_level_change(
        &mut self,
        thinking_level: ThinkingLevel,
    ) -> Result<String, SessionError> {
        let entry = SessionEntry::ThinkingLevelChange {
            id: generate_short_id(&self.by_id),
            parent_id: self.leaf_id.clone(),
            timestamp: now_iso(),
            thinking_level,
        };
        self.append_entry(entry)
    }

    pub fn append_label(
        &mut self,
        target_id: impl Into<String>,
        label: Option<String>,
    ) -> Result<String, SessionError> {
        let target_id = target_id.into();
        if !self.by_id.contains_key(&target_id) {
            return Err(SessionError::EntryNotFound(target_id));
        }
        let normalized = label.filter(|s| !s.is_empty());
        let entry = SessionEntry::Label {
            id: generate_short_id(&self.by_id),
            parent_id: self.leaf_id.clone(),
            timestamp: now_iso(),
            target_id: target_id.clone(),
            label: normalized.clone(),
        };
        let id = self.append_entry(entry)?;
        match normalized {
            Some(text) => {
                self.labels_by_id.insert(target_id, text);
            }
            None => {
                self.labels_by_id.remove(&target_id);
            }
        }
        Ok(id)
    }

    pub fn append_session_info(&mut self, name: Option<String>) -> Result<String, SessionError> {
        let sanitized = name.map(|n| n.replace(['\r', '\n'], " ").trim().to_string());
        let entry = SessionEntry::SessionInfo {
            id: generate_short_id(&self.by_id),
            parent_id: self.leaf_id.clone(),
            timestamp: now_iso(),
            name: sanitized,
        };
        self.append_entry(entry)
    }

    pub fn get_branch(&self, from_id: Option<&str>) -> Vec<SessionEntry> {
        let start = match from_id {
            Some(id) => Some(id),
            None => self.leaf_id.as_deref(),
        };
        let Some(mut cur_id) = start else {
            return Vec::new();
        };

        let mut path = Vec::new();
        let mut visited = HashSet::new();
        while let Some(&idx) = self.by_id.get(cur_id) {
            if !visited.insert(cur_id.to_string()) {
                break;
            }
            let entry = &self.entries[idx];
            path.push(entry.clone());
            match entry.parent_id() {
                Some(pid) => cur_id = pid,
                None => break,
            }
        }
        path.reverse();
        path
    }

    pub fn get_tree(&self) -> Vec<SessionTreeNode> {
        if self.entries.is_empty() {
            return Vec::new();
        }
        let mut children_map: HashMap<String, Vec<usize>> = HashMap::new();
        let mut root_indices: Vec<usize> = Vec::new();

        for (idx, entry) in self.entries.iter().enumerate() {
            match entry.parent_id() {
                None => root_indices.push(idx),
                Some(pid) if pid == entry.id() => root_indices.push(idx),
                Some(pid) => {
                    if self.by_id.contains_key(pid) {
                        children_map.entry(pid.to_string()).or_default().push(idx);
                    } else {
                        root_indices.push(idx);
                    }
                }
            }
        }

        fn build_node(
            idx: usize,
            entries: &[SessionEntry],
            children_map: &HashMap<String, Vec<usize>>,
            labels_by_id: &HashMap<String, String>,
        ) -> SessionTreeNode {
            let entry = entries[idx].clone();
            let id = entry.id().to_string();
            let label = labels_by_id.get(&id).cloned();
            let mut child_nodes: Vec<SessionTreeNode> = children_map
                .get(&id)
                .map(|indices| {
                    indices
                        .iter()
                        .map(|&ci| build_node(ci, entries, children_map, labels_by_id))
                        .collect()
                })
                .unwrap_or_default();
            child_nodes.sort_by(|a, b| a.entry.timestamp().cmp(b.entry.timestamp()));
            SessionTreeNode {
                entry,
                children: child_nodes,
                label,
            }
        }

        root_indices
            .into_iter()
            .map(|idx| build_node(idx, &self.entries, &children_map, &self.labels_by_id))
            .collect()
    }

    pub fn branch(&mut self, entry_id: &str) -> Result<(), SessionError> {
        if !self.by_id.contains_key(entry_id) {
            return Err(SessionError::EntryNotFound(entry_id.to_string()));
        }
        self.leaf_id = Some(entry_id.to_string());
        Ok(())
    }

    pub fn reset_leaf(&mut self) {
        self.leaf_id = None;
    }

    pub fn create_branched_session(
        &self,
        leaf_id: &str,
        target_dir: impl AsRef<Path>,
    ) -> Result<PathBuf, SessionError> {
        let path = self.get_branch(Some(leaf_id));
        if path.is_empty() {
            return Err(SessionError::EntryNotFound(leaf_id.to_string()));
        }

        // Filter out label entries and re-chain parent IDs so removed labels don't leave orphans.
        let mut path_without_labels: Vec<SessionEntry> = Vec::new();
        let mut replacement_by_label_id: HashMap<String, String> = HashMap::new();
        let mut pending_label_ids: Vec<String> = Vec::new();
        let mut parent_id: Option<String> = None;

        for entry in path {
            if matches!(entry, SessionEntry::Label { .. }) {
                pending_label_ids.push(entry.id().to_string());
                continue;
            }
            for lid in pending_label_ids.drain(..) {
                replacement_by_label_id.insert(lid, entry.id().to_string());
            }
            let mut cloned = entry;
            cloned.set_parent_id(parent_id.clone());
            if let SessionEntry::Compaction {
                id,
                first_kept_entry_id,
                ..
            } = &mut cloned
            {
                if first_kept_entry_id != id {
                    if let Some(rep) = replacement_by_label_id.get(first_kept_entry_id.as_str()) {
                        *first_kept_entry_id = rep.clone();
                    }
                }
            }
            parent_id = Some(cloned.id().to_string());
            path_without_labels.push(cloned);
        }

        let mut used_ids: HashSet<String> = path_without_labels
            .iter()
            .map(|e| e.id().to_string())
            .collect();

        // Recreate resolved labels for entries present on the retained path
        let mut label_entries = Vec::new();
        let mut cur_parent = path_without_labels.last().map(|e| e.id().to_string());
        for entry in &path_without_labels {
            if let Some(lbl) = self.labels_by_id.get(entry.id()) {
                let new_id = generate_short_id_set(&used_ids);
                used_ids.insert(new_id.clone());
                let lbl_entry = SessionEntry::Label {
                    id: new_id.clone(),
                    parent_id: cur_parent.clone(),
                    timestamp: now_iso(),
                    target_id: entry.id().to_string(),
                    label: Some(lbl.clone()),
                };
                cur_parent = Some(new_id);
                label_entries.push(lbl_entry);
            }
        }

        let dir = target_dir.as_ref();
        fs::create_dir_all(dir)?;

        let new_id = Uuid::new_v4().to_string();
        let timestamp = now_iso();
        let new_path = dir.join(format!("{}_{}.jsonl", safe_file_timestamp(&timestamp), new_id));

        let header = SessionHeader {
            requires_run_log: false,
            entry_type: "session".to_string(),
            version: CURRENT_SESSION_VERSION,
            id: new_id,
            timestamp,
            cwd: self.header.cwd.clone(),
            parent_session: self
                .session_file
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
        };

        {
            let mut file = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&new_path)?;
            writeln!(file, "{}", serde_json::to_string(&header)?)?;
            for entry in &path_without_labels {
                writeln!(file, "{}", serde_json::to_string(entry)?)?;
            }
            for entry in &label_entries {
                writeln!(file, "{}", serde_json::to_string(entry)?)?;
            }
            file.flush()?;
        }

        // Best-effort sidecar build for the newly forked session
        let _ = Self::read_session_index(&new_path);

        Ok(new_path)
    }

    pub fn build_context_entries(&self) -> Vec<SessionEntry> {
        build_context_entries(&self.entries, self.leaf_id.as_deref())
    }

    pub fn build_session_context(&self) -> SessionContext {
        build_session_context(&self.entries, self.leaf_id.as_deref())
    }

    /// Read session metadata in O(1) from `<jsonl>.idx.json` when valid and fresh,
    /// or self-heal by rebuilding and atomically writing the sidecar if missing, corrupt,
    /// version-mismatched, or stale (`file_size` / `modified_ms` mismatch).
    ///
    /// Returns `(index, loaded_from_sidecar)`.
    pub fn read_session_index(
        jsonl_path: impl AsRef<Path>,
    ) -> Result<(SessionSidecarIndex, bool), SessionError> {
        let path = jsonl_path.as_ref();
        let (file_size, modified_ms) = file_size_and_modified_ms(path)?;
        let sidecar_path = session_sidecar_path(path);

        if let Ok(raw) = fs::read_to_string(&sidecar_path) {
            if let Ok(index) = serde_json::from_str::<SessionSidecarIndex>(&raw) {
                if index.version == SESSION_SIDECAR_VERSION
                    && index.file_size == file_size
                    && index.modified_ms == modified_ms
                {
                    return Ok((index, true));
                }
            }
        }

        let rebuilt = rebuild_sidecar_from_jsonl(path)?;
        if let Err(err) = write_sidecar_atomic(path, &rebuilt) {
            tracing::warn!(
                path = %sidecar_path.display(),
                error = %err,
                "failed to persist rebuilt sidecar index"
            );
        }
        Ok((rebuilt, false))
    }

    /// List all valid `*.jsonl` sessions in `sessions_dir` using O(1) sidecar indexes,
    /// ignoring `*.idx.json` files and sorting newest-first (`last_timestamp_ms` / `modified_ms` desc).
    pub fn list_sessions_indexed(
        sessions_dir: impl AsRef<Path>,
    ) -> Result<Vec<SessionListItem>, SessionError> {
        let dir = sessions_dir.as_ref();
        if !dir.exists() {
            return Ok(Vec::new());
        }

        let mut items = Vec::new();
        for dir_entry in fs::read_dir(dir)? {
            let dir_entry = dir_entry?;
            let path = dir_entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let Ok((index, loaded_from_sidecar)) = Self::read_session_index(&path) else {
                continue;
            };
            items.push(SessionListItem {
                path,
                index,
                loaded_from_sidecar,
            });
        }

        items.sort_by(|a, b| {
            let a_key = (
                a.index
                    .last_timestamp_ms
                    .unwrap_or(a.index.modified_ms as i64),
                a.index.modified_ms,
            );
            let b_key = (
                b.index
                    .last_timestamp_ms
                    .unwrap_or(b.index.modified_ms as i64),
                b.index.modified_ms,
            );
            b_key.cmp(&a_key)
        });
        Ok(items)
    }

    pub fn list_sessions(
        sessions_dir: impl AsRef<Path>,
    ) -> Result<Vec<SessionSummary>, SessionError> {
        let items = Self::list_sessions_indexed(sessions_dir)?;
        let summaries = items
            .into_iter()
            .map(|item| {
                let idx = item.index;
                let modified = idx
                    .last_timestamp_ms
                    .and_then(millis_to_iso)
                    .unwrap_or_else(|| idx.header.timestamp.clone());
                let first_message = if idx.first_message.is_empty() {
                    "(no messages)".to_string()
                } else {
                    idx.first_message
                };
                SessionSummary {
                    id: idx.header.id,
                    path: item.path,
                    cwd: idx.header.cwd,
                    name: idx.name,
                    parent_session: idx.header.parent_session,
                    created: idx.header.timestamp,
                    modified,
                    message_count: idx.message_count,
                    first_message,
                }
            })
            .collect();
        Ok(summaries)
    }

    pub fn delete_session(path: impl AsRef<Path>) -> Result<(), SessionError> {
        let path_ref = path.as_ref();
        fs::remove_file(path_ref)?;
        let sidecar = session_sidecar_path(path_ref);
        if let Err(err) = fs::remove_file(&sidecar) {
            if err.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(
                    path = %sidecar.display(),
                    error = %err,
                    "failed to remove session sidecar index during delete_session"
                );
            }
        }
        Ok(())
    }
}
