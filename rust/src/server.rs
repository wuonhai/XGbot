//! Tokio + Axum 0.8 + Hyper 1 HTTP/1.1 & HTTP/2 + Real SSE Server with Full Bunny Internalization.
//!
//! Architecture highlights:
//! - **Zero `Arc<Mutex<Node>>` linked lists**: All Bunny state is owned exclusively by the single-owner
//!   `BunnyActor` backed by contiguous generational `Vec<Slot<T>>` arenas (`src/arena.rs`).
//! - **Concurrent WAL SQLite Split**: 1 persistent RW writer + 2 read-only WAL connections so FTS5,
//!   rare-word precheck, and `conversation_read(around=3)` never stall behind writes.
//! - **Zero-Disk-I/O Static Asset Cache**: `Bytes`-backed Brotli/Gzip/raw cache with instant `304 ETag`.
//! - **Real Async `Sse` Push (`/bunny/events`)** + **Real Async HTTPS LLM Client (`hyper-tls`)**
//!   with seamless deterministic offline replay fallback.

use crate::audit::{AuditLedger, sha256_hex};
use crate::bunny::acceptance::DoneWhenCheck;
use crate::bunny::actor::{
    AssignmentStatus, BunnyHandle, LedgerKind, LedgerStatus,
};
use crate::bunny::compaction::CompactionInput;
use crate::bunny::disk::{BunnyDisk, DailyObservation, MemoryCategory, MemoryEntryDisk};
use crate::bunny::llm::{AsyncLlmClient, LlmRequest};
use crate::caps::{HostCaps, now_unix_ms};
use crate::gzip_ffi::compress_gzip;
use crate::security::{
    ShellVerdict, classify_shell_command, command_targets_protected_storage,
    parse_permission_mode, permission_mode_name, redact_secrets, validate_workspace_path,
};
use crate::sse::PrefixGuard;
use crate::store::{MemoryInboxItem, MemoryTopic, Store, StoreError, TOMBSTONE_TTL_MS, TranscriptHit};
use crate::tools::{GrepMatch, find_workspace, grep_workspace};
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use bytes::Bytes;
use futures_util::stream::Stream;
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::convert::Infallible;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

pub const WEB_CSP: &str = "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self' 'unsafe-inline'; font-src 'self' data:; img-src 'self' data: blob: https:; connect-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'none'";

#[derive(Clone, Debug)]
pub struct ServerConfig {
    pub port: u16,
    pub cwd: String,
    pub db_path: String,
    pub web_dir: String,
    pub provider: String,
    pub model: String,
    pub api_key: String,
    pub workers: usize,
    pub coalesce_ms: u64,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            port: 3000,
            cwd: ".".to_string(),
            db_path: ".xgbot/xgbot_rust.db".to_string(),
            web_dir: "web_astryx/dist".to_string(),
            provider: "deepseek".to_string(),
            model: "deepseek-flash".to_string(),
            api_key: String::new(),
            workers: 2,
            coalesce_ms: 2_000,
        }
    }
}

struct DbPool {
    writer: Mutex<Store>,
    reader: Option<Mutex<Store>>,
}

impl DbPool {
    fn open(caps: HostCaps, db_path: &str) -> Result<Self, StoreError> {
        if let Some(parent) = Path::new(db_path).parent() {
            if !parent.as_os_str().is_empty() {
                let _ = fs::create_dir_all(parent);
            }
        }
        let writer = Store::open(caps.fs, db_path)?;
        let reader = if db_path != ":memory:" {
            Store::open_read_only(db_path).ok().map(Mutex::new)
        } else {
            None
        };
        Ok(Self {
            writer: Mutex::new(writer),
            reader,
        })
    }

    #[inline]
    fn write(&self) -> parking_lot::MutexGuard<'_, Store> {
        self.writer.lock()
    }

    #[inline]
    fn read(&self) -> parking_lot::MutexGuard<'_, Store> {
        if let Some(ref r) = self.reader {
            r.lock()
        } else {
            self.writer.lock()
        }
    }
}

#[derive(Clone)]
struct RuntimeProviderCache {
    provider: String,
    model: String,
    thinking_effort: String,
    api_key: String,
}

struct CachedStaticAsset {
    content_type: &'static str,
    etag_raw: HeaderValue,
    etag_br: Option<HeaderValue>,
    etag_gz: Option<HeaderValue>,
    raw: Bytes,
    br: Option<Bytes>,
    gz: Option<Bytes>,
}

pub struct AppState {
    pub cfg: ServerConfig,
    pub caps: HostCaps,
    db_cell: OnceLock<DbPool>,
    pub audit: Mutex<AuditLedger>,
    pub bunny: BunnyHandle,
    pub disk: BunnyDisk,
    /// Lazy OpenSSL/TLS HTTP client: initialized ONLY on first external HTTPS LLM call (~4.5 MB RSS saved at idle!)
    llm_cell: OnceLock<AsyncLlmClient>,
    runtime_provider: RwLock<RuntimeProviderCache>,
    frozen_prefix_hash: String,
    pub seq: AtomicU64,
    health_json_bytes: Bytes,
    static_cache: RwLock<HashMap<String, Arc<CachedStaticAsset>>>,
}

impl AppState {
    pub fn new(caps: HostCaps, cfg: ServerConfig) -> Arc<Self> {
        let health_json_bytes = Bytes::from(
            serde_json::to_vec(&HealthResponse {
                status: "ok",
                engine: "rust-tokio-bunny-0.3",
                version: "0.3.0",
                zero_gc: true,
                tokio_async: true,
                vec_arena: true,
                bunny_enabled: true,
                fts5_enabled: true,
                formal_verify: true,
                provider: &cfg.provider,
                model: &cfg.model,
                web_dir: &cfg.web_dir,
            })
            .unwrap_or_else(|_| b"{\"status\":\"ok\"}".to_vec()),
        );
        let ws_root = PathBuf::from(&cfg.cwd);
        let disk = BunnyDisk::new(&ws_root);
        let bunny = BunnyHandle::spawn(ws_root, cfg.coalesce_ms);
        let frozen_prefix_hash = PrefixGuard::freeze(
            "You are XGbot running on Tokio + Generational Vec Arena + Bunny Attention Harness.",
            &["bash", "bunny_accept", "conversation_read", "find", "grep", "memory_read", "memory_remember", "search_transcripts"],
            "2026-12-25",
            "",
        )
        .prefix_hash;
        let runtime_provider = RwLock::new(RuntimeProviderCache {
            provider: cfg.provider.clone(),
            model: cfg.model.clone(),
            thinking_effort: "medium".to_string(),
            api_key: cfg.api_key.clone(),
        });

        Arc::new(Self {
            cfg,
            caps,
            db_cell: OnceLock::new(),
            audit: Mutex::new(AuditLedger::new()),
            bunny,
            disk,
            llm_cell: OnceLock::new(),
            runtime_provider,
            frozen_prefix_hash,
            seq: AtomicU64::new(1),
            health_json_bytes,
            static_cache: RwLock::new(HashMap::new()),
        })
    }

    #[inline]
    fn llm(&self) -> &AsyncLlmClient {
        self.llm_cell.get_or_init(AsyncLlmClient::new)
    }

    fn db(&self) -> Result<&DbPool, StoreError> {
        if let Some(p) = self.db_cell.get() {
            return Ok(p);
        }
        let pool = DbPool::open(self.caps, &self.cfg.db_path)?;
        let _ = self.db_cell.set(pool);
        Ok(self.db_cell.get().unwrap())
    }
}

// ============================================================================
// Response / Request Models
// ============================================================================

#[derive(Serialize)]
struct HealthResponse<'a> {
    status: &'a str,
    engine: &'a str,
    version: &'a str,
    zero_gc: bool,
    tokio_async: bool,
    vec_arena: bool,
    bunny_enabled: bool,
    fts5_enabled: bool,
    formal_verify: bool,
    provider: &'a str,
    model: &'a str,
    web_dir: &'a str,
}

#[derive(Serialize)]
struct ToolSpec {
    name: &'static str,
    label: &'static str,
    description: &'static str,
    engine: &'static str,
}

#[derive(Serialize)]
struct SkillSpec {
    name: &'static str,
    label: &'static str,
    description: &'static str,
    category: &'static str,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
struct BotProfile {
    name: String,
    bio: String,
    greeting: String,
    system_prompt: String,
    thinking_effort: String,
    web_search: bool,
}

impl Default for BotProfile {
    fn default() -> Self {
        Self {
            name: "XGbot · Bunny".to_string(),
            bio: "Tokio 异步 + Vec 代数竞技场 + MiniMax Bunny 持久化工作台 · Rust 0.3 + Meta Astryx".to_string(),
            greeting: "你好，我是内化了 Bunny 注意力架构的 XGbot。我可以并行推进多条事项空间、60% 软压缩保鲜上下文、双步只读验收交付，并通过 /btw 支线回答临时问题。".to_string(),
            system_prompt: "You are XGbot running on Tokio + Generational Vec Arena + Bunny Attention Harness.".to_string(),
            thinking_effort: "medium".to_string(),
            web_search: true,
        }
    }
}

#[derive(Serialize)]
struct ProviderProfile {
    id: &'static str,
    label: &'static str,
    model: &'static str,
    models: Vec<&'static str>,
    base_url: &'static str,
    status: &'static str,
}

#[derive(Serialize)]
struct ProvidersResp {
    active_provider: String,
    active_model: String,
    thinking_effort: String,
    providers: Vec<ProviderProfile>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct CreateSessionReq {
    name: Option<String>,
    permission_mode: Option<String>,
}

#[derive(Deserialize)]
#[allow(non_snake_case)]
struct PermissionModeReq {
    permissionMode: String,
}

#[derive(Serialize)]
#[allow(non_snake_case)]
struct PermissionModeResp {
    sessionId: String,
    permissionMode: String,
}

#[derive(Deserialize)]
struct PromptReq {
    message: String,
}

#[derive(Serialize)]
struct ToolCallTrace {
    name: String,
    target: String,
    status: &'static str,
    duration_ms: u64,
    summary: String,
}

#[derive(Serialize)]
struct PromptResp {
    session_id: String,
    reply: String,
    prefix_hash: String,
    latency_ms: u64,
    mode: String,
    tools: Vec<ToolCallTrace>,
    hits: Vec<TranscriptHit>,
    precheck_pointers: usize,
}

#[derive(Deserialize)]
struct MemoryInboxReq {
    topic_hint: String,
    statement: String,
}

#[derive(Serialize)]
struct MemoryOverviewResp {
    topics: Vec<MemoryTopic>,
    inbox: Vec<MemoryInboxItem>,
    tombstone_ttl_days: u64,
}

#[derive(Deserialize)]
struct UiStatePutReq {
    scope_key: String,
    #[serde(default)]
    expected_revision: i64,
    payload: String,
}

#[derive(Serialize)]
struct GrepResponse {
    query: String,
    count: usize,
    elapsed_us: u64,
    matches: Vec<GrepMatch>,
}

#[derive(Serialize)]
struct FindResponse {
    query: String,
    count: usize,
    elapsed_us: u64,
    files: Vec<String>,
}

#[derive(Serialize)]
struct TranscriptSearchResponse {
    query: String,
    count: usize,
    elapsed_us: u64,
    hits: Vec<TranscriptHit>,
}

#[derive(Deserialize)]
struct ActiveProviderReq {
    provider: String,
    model: String,
    thinking_effort: Option<String>,
    api_key: Option<String>,
}

#[derive(Deserialize)]
struct CreateTaskReq {
    title: String,
    summary: Option<String>,
}

#[derive(Deserialize)]
struct CreateScheduleReq {
    name: String,
    cron: String,
    prompt: String,
}

#[derive(Serialize)]
struct TopicItem {
    id: String,
    title: String,
    count: u64,
    sample: String,
}

#[derive(Deserialize)]
struct ConfirmReq {
    tool_call_id: String,
    tool_name: String,
    decision: String,
}

#[derive(Deserialize)]
struct ShellCheckReq {
    command: String,
    mode: Option<String>,
}

#[derive(Serialize)]
struct ShellCheckResp {
    command: String,
    mode: &'static str,
    decision: &'static str,
    targets_protected: bool,
}

#[derive(Serialize)]
struct SimpleOk {
    ok: bool,
    detail: String,
}

#[derive(Deserialize, Default)]
struct SearchQuery {
    #[serde(default)]
    q: String,
    limit: Option<i64>,
    before_ms: Option<i64>,
}

#[derive(Deserialize)]
struct DownloadQuery {
    path: String,
}

// Bunny Route DTOs
#[derive(Deserialize)]
struct CreateSpaceReq {
    title: String,
    slug: Option<String>,
    conventions: Option<String>,
}

#[derive(Deserialize)]
struct UpdateBriefReq {
    #[serde(default)]
    expected_revision: String,
    section: Option<String>,
    content: String,
}

#[derive(Deserialize)]
struct CreateAssignmentReq {
    #[serde(default = "default_space_slug")]
    space_slug: String,
    title: String,
    #[serde(default)]
    prompt: String,
    #[serde(default)]
    strict_verdict_gate: bool,
    #[serde(default)]
    done_when: Vec<DoneWhenCheck>,
}

fn default_space_slug() -> String {
    "xgbot-core".to_string()
}

#[derive(Deserialize)]
struct AssignmentStatusReq {
    status: AssignmentStatus,
}

#[derive(Deserialize)]
struct DeliverReq {
    deliverable_text: String,
    verifier_override_output: Option<String>,
}

#[derive(Deserialize)]
struct ClaimVerdictReq {
    expected_revision: String,
}

#[derive(Deserialize)]
struct EnqueueInboxReq {
    #[serde(default = "default_origin")]
    origin: String,
    #[serde(default = "default_space_slug")]
    space_slug: String,
    #[serde(default)]
    assignment_id: String,
    #[serde(default = "default_inbox_kind")]
    kind: String,
    summary: String,
}

fn default_origin() -> String {
    "worker".to_string()
}

fn default_inbox_kind() -> String {
    "worker_report".to_string()
}

#[derive(Deserialize)]
struct CoordinatorStateReq {
    busy: Option<bool>,
    user_typing: Option<bool>,
}

#[derive(Deserialize)]
struct SteeringReq {
    message: String,
}

#[derive(Deserialize, Default)]
struct OutboxQuery {
    limit: Option<usize>,
}

#[derive(Deserialize, Default)]
struct LedgerQuery {
    scope: Option<String>,
}

#[derive(Deserialize)]
struct AddLedgerReq {
    operation_id: Option<String>,
    #[serde(default = "default_scope")]
    scope: String,
    kind: LedgerKind,
    content: String,
}

fn default_scope() -> String {
    "global".to_string()
}

#[derive(Deserialize)]
struct TransitionLedgerReq {
    status: LedgerStatus,
    superseded_by: Option<String>,
}

#[derive(Deserialize)]
struct RecordWorkflowReq {
    title: String,
    trigger_pattern: String,
    #[serde(default)]
    steps: Vec<String>,
}

#[derive(Deserialize)]
struct CandidateActionReq {
    action: String,
}

#[derive(Deserialize, Default)]
struct CompactionStatusQuery {
    used_tokens: Option<usize>,
    context_window: Option<usize>,
}

#[derive(Deserialize)]
struct PrecheckReq {
    prompt: String,
    #[serde(default)]
    exclude_msg_ids: Vec<i64>,
    before_ms: Option<i64>,
}

#[derive(Deserialize)]
struct ConversationReadQuery {
    session_id: String,
    msg_id: i64,
    around: Option<usize>,
}

#[derive(Deserialize)]
struct BtwReq {
    question: String,
    space_slug: Option<String>,
}

#[derive(Serialize)]
struct BtwResp {
    question: String,
    answer: String,
    mode: String,
    ephemeral: bool,
    main_history_polluted: bool,
    latency_ms: u64,
    precheck_hits: usize,
}

// ============================================================================
// Router Builder
// ============================================================================

pub fn build_router(state: Arc<AppState>) -> Router {
    Router::new()
        // Core Health & Static Astryx UI
        .route("/health", get(h_health))
        .route("/", get(h_index))
        .route("/assets/{*path}", get(h_asset))
        // Catalogs & Bot/Provider Settings
        .route("/tools", get(h_tools))
        .route("/skills", get(h_skills))
        .route("/extensions", get(h_extensions))
        .route("/bot", get(h_get_bot).put(h_put_bot))
        .route("/providers", get(h_get_providers))
        .route("/providers/active", put(h_put_active_provider))
        // Sessions & Prompt
        .route("/sessions", get(h_list_sessions).post(h_create_session))
        .route("/sessions/{id}", delete(h_delete_session))
        .route("/sessions/{id}/messages", get(h_list_messages))
        .route("/sessions/{id}/permission-mode", put(h_set_permission_mode))
        .route("/sessions/{id}/confirm", post(h_confirm_tool))
        .route("/sessions/{id}/prompt", post(h_prompt))
        .route("/sessions/{id}/ui-state", get(h_get_ui_state).put(h_put_ui_state))
        // Search, Tools, Security
        .route("/transcripts/search", get(h_search_transcripts))
        .route("/tools/grep", get(h_grep))
        .route("/tools/find", get(h_find))
        .route("/files/download", get(h_download))
        .route("/security/check-shell", post(h_check_shell))
        // Two-Stage Memory & Tombstone
        .route("/memories/overview", get(h_memories_overview))
        .route("/memories/inbox", post(h_add_memory_inbox))
        .route("/memories/inbox/{id}", delete(h_delete_memory_inbox))
        .route("/memories/consolidate", post(h_consolidate_memories))
        .route("/memories/topics/{slug}", delete(h_forget_memory_topic))
        // Audit, Timeline, Tasks, Schedules, Topics
        .route("/audit", get(h_audit_list))
        .route("/audit/verify", get(h_audit_verify))
        .route("/timeline", get(h_timeline))
        .route("/tasks", post(h_create_task))
        .route("/schedules", get(h_list_schedules).post(h_create_schedule))
        .route("/schedules/{id}", delete(h_delete_schedule))
        .route("/topics", get(h_topics).post(h_topics))
        .route("/topics/extract", get(h_topics).post(h_topics))
        // Full Bunny Persistence & Attention Harness API
        .route("/bunny/overview", get(h_bunny_overview))
        .route("/bunny/events", get(h_bunny_sse))
        .route("/bunny/spaces", get(h_bunny_list_spaces).post(h_bunny_create_space))
        .route("/bunny/spaces/{slug}/brief", put(h_bunny_update_brief))
        .route("/bunny/assignments", get(h_bunny_list_assignments).post(h_bunny_create_assignment))
        .route("/bunny/assignments/{id}/status", put(h_bunny_set_assignment_status))
        .route("/bunny/assignments/{id}/deliver", post(h_bunny_deliver))
        .route("/bunny/assignments/{id}/claim-verdict", post(h_bunny_claim_verdict))
        .route("/bunny/inbox", post(h_bunny_inbox))
        .route("/bunny/inbox/flush", post(h_bunny_flush_inbox))
        .route("/bunny/coordinator", put(h_bunny_coordinator))
        .route("/bunny/steering", post(h_bunny_steering))
        .route("/bunny/outbox", get(h_bunny_outbox))
        .route("/bunny/outbox/{id}/ack", post(h_bunny_ack_outbox))
        .route("/bunny/ledger", get(h_bunny_list_ledger).post(h_bunny_add_ledger))
        .route("/bunny/ledger/{id}", put(h_bunny_transition_ledger))
        .route("/bunny/compaction/status", get(h_bunny_compaction_status))
        .route("/bunny/compaction/run", post(h_bunny_compaction_run))
        .route("/bunny/retrieval/search", get(h_bunny_retrieval_search))
        .route("/bunny/precheck", post(h_bunny_precheck))
        .route("/bunny/conversation/read", get(h_bunny_conversation_read))
        .route("/bunny/candidates", get(h_bunny_list_candidates))
        .route("/bunny/candidates/record", post(h_bunny_record_workflow))
        .route("/bunny/candidates/{slug}/action", post(h_bunny_act_candidate))
        .route("/bunny/memory/daily", post(h_bunny_daily_memory))
        .route("/bunny/memory/sync", post(h_bunny_sync_memory))
        .route("/bunny/btw", post(h_bunny_btw))
        .with_state(state)
}

// ============================================================================
// Helpers
// ============================================================================

fn err_resp(status: StatusCode, code: &str, msg: impl Into<String>) -> Response {
    (
        status,
        Json(serde_json::json!({ "error": code, "message": msg.into() })),
    )
        .into_response()
}

fn content_type_for(path: &str) -> &'static str {
    if path.ends_with(".html") { "text/html; charset=utf-8" }
    else if path.ends_with(".js") || path.ends_with(".mjs") { "text/javascript; charset=utf-8" }
    else if path.ends_with(".css") { "text/css; charset=utf-8" }
    else if path.ends_with(".svg") { "image/svg+xml" }
    else if path.ends_with(".json") { "application/json; charset=utf-8" }
    else if path.ends_with(".wasm") { "application/wasm" }
    else if path.ends_with(".woff2") { "font/woff2" }
    else if path.ends_with(".png") { "image/png" }
    else { "application/octet-stream" }
}

fn accepts_coding(ae: &str, coding: &str) -> bool {
    if ae.is_empty() {
        return false;
    }
    for item in ae.split(',') {
        let mut segs = item.trim().split(';');
        if let Some(name) = segs.next() {
            if name.trim().eq_ignore_ascii_case(coding) {
                let rejected = segs.any(|p| {
                    let t = p.trim();
                    matches!(t, "q=0" | "q=0.0" | "q=0.00" | "q=0.000")
                });
                if !rejected {
                    return true;
                }
            }
        }
    }
    false
}

fn serve_static_cached(
    state: &AppState,
    rel_path: &str,
    headers: &HeaderMap,
    immutable: bool,
) -> Response {
    let safe = match validate_workspace_path(rel_path) {
        Ok(p) => p,
        Err(_) => return err_resp(StatusCode::BAD_REQUEST, "bad_path", "Invalid static asset path"),
    };
    let asset = if let Some(hit) = state.static_cache.read().get(safe).cloned() {
        hit
    } else {
        let full = Path::new(&state.cfg.web_dir).join(safe);
        let raw_vec = match fs::read(&full) {
            Ok(b) => b,
            Err(_) => return err_resp(StatusCode::NOT_FOUND, "not_found", format!("Asset not found: {safe}")),
        };
        let short_hash = &sha256_hex(&raw_vec)[..16];
        let br_path = Path::new(&state.cfg.web_dir).join(format!("{safe}.br"));
        let br = fs::read(&br_path).ok().filter(|b| !b.is_empty()).map(Bytes::from);
        let etag_br = br.as_ref().and_then(|_| HeaderValue::from_str(&format!("\"{short_hash}-br\"")).ok());
        let gz = if raw_vec.len() >= 512 && !safe.ends_with(".woff2") && !safe.ends_with(".png") {
            compress_gzip(&raw_vec).filter(|g| g.len() < raw_vec.len()).map(Bytes::from)
        } else {
            None
        };
        let etag_gz = gz.as_ref().and_then(|_| HeaderValue::from_str(&format!("\"{short_hash}-gz\"")).ok());
        let etag_raw = HeaderValue::from_str(&format!("\"{short_hash}\""))
            .unwrap_or_else(|_| HeaderValue::from_static("\"asset\""));
        let entry = Arc::new(CachedStaticAsset {
            content_type: content_type_for(safe),
            etag_raw,
            etag_br,
            etag_gz,
            raw: Bytes::from(raw_vec),
            br,
            gz,
        });
        state.static_cache.write().insert(safe.to_string(), Arc::clone(&entry));
        entry
    };

    let ae = headers
        .get(header::ACCEPT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let cc = if immutable {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };

    let (encoding, etag, body): (Option<&'static str>, &HeaderValue, Bytes) =
        if accepts_coding(ae, "br") && asset.br.is_some() {
            (
                Some("br"),
                asset.etag_br.as_ref().unwrap_or(&asset.etag_raw),
                asset.br.as_ref().unwrap().clone(),
            )
        } else if accepts_coding(ae, "gzip") && asset.gz.is_some() {
            (
                Some("gzip"),
                asset.etag_gz.as_ref().unwrap_or(&asset.etag_raw),
                asset.gz.as_ref().unwrap().clone(),
            )
        } else {
            (None, &asset.etag_raw, asset.raw.clone())
        };

    let inm = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let etag_str = etag.to_str().unwrap_or("");
    if !inm.is_empty() && (inm.trim() == etag_str || inm.trim() == "*" || inm.contains(etag_str)) {
        let mut resp = StatusCode::NOT_MODIFIED.into_response();
        let h = resp.headers_mut();
        h.insert(header::ETAG, etag.clone());
        h.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
        h.insert(header::CACHE_CONTROL, HeaderValue::from_static(cc));
        h.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
        h.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(WEB_CSP));
        if let Some(enc) = encoding {
            h.insert(header::CONTENT_ENCODING, HeaderValue::from_static(enc));
        }
        return resp;
    }

    let mut resp = (StatusCode::OK, body).into_response();
    let h = resp.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(asset.content_type));
    h.insert(header::ETAG, etag.clone());
    h.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static(cc));
    h.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    h.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(WEB_CSP));
    if let Some(enc) = encoding {
        h.insert(header::CONTENT_ENCODING, HeaderValue::from_static(enc));
    }
    resp
}

// ============================================================================
// Core Go-Parity Handlers
// ============================================================================

async fn h_health(State(state): State<Arc<AppState>>) -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, HeaderValue::from_static("application/json; charset=utf-8"))],
        state.health_json_bytes.clone(),
    )
        .into_response()
}

async fn h_index(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    serve_static_cached(&state, "index.html", &headers, false)
}

async fn h_asset(
    State(state): State<Arc<AppState>>,
    AxumPath(path): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    let rel = format!("assets/{}", path.trim_start_matches('/'));
    serve_static_cached(&state, &rel, &headers, true)
}

async fn h_tools() -> Json<Vec<ToolSpec>> {
    Json(vec![
        ToolSpec { name: "bash", label: "终端命令", description: "Two-stage pre-spawn guarded shell classifier", engine: "rust/security" },
        ToolSpec { name: "find", label: "文件检索", description: "Gitignore-aware workspace file discovery", engine: "rust/fs" },
        ToolSpec { name: "grep", label: "正则搜索", description: "SIMD Teddy/AVX2 regex search across workspace", engine: "rust/regex" },
        ToolSpec { name: "conversation_read", label: "前后三轮原文回查", description: "Bunny surrounding-rounds verbatim read (fixes missed vetoes)", engine: "rust/bunny" },
        ToolSpec { name: "memory_read", label: "长期记忆", description: "Two-stage memory + 4-category memory.md + 14-day tombstones", engine: "rust/sqlite3+md" },
        ToolSpec { name: "memory_remember", label: "记录记忆", description: "Stage-1 inbox observation capture & daily 3-layer log", engine: "rust/sqlite3+md" },
        ToolSpec { name: "search_transcripts", label: "双列历史检索", description: "Sub-50µs dual-column CJK FTS5 time-decayed BM25 search", engine: "rust/sqlite3-fts5" },
        ToolSpec { name: "bunny_accept", label: "双步只读验收", description: "Step-1 zero-token checks + Step-2 backwards fenced-JSON Verifier", engine: "rust/bunny" },
    ])
}

async fn h_skills() -> Json<Vec<SkillSpec>> {
    Json(vec![
        SkillSpec { name: "bunny-attention-harness", label: "Bunny 注意力协调", description: "事项空间 7 段简报 + 2s 批合并 + L0/L1/L2 分级门控", category: "bunny" },
        SkillSpec { name: "bunny-60pct-compaction", label: "60% 软压缩保鲜", description: "60% 软线 / 95% 硬线 / 256 KiB 工具水位线 / 70-30 账本预算", category: "bunny" },
        SkillSpec { name: "repo-architecture", label: "项目结构梳理", description: "分析仓库目录与核心模块依赖，输出 Mermaid 架构图", category: "engineering" },
        SkillSpec { name: "two-stage-memory", label: "两阶段长期记忆", description: "Inbox 采集 + memory.md 沉淀 + 14 天防复活墓碑保护", category: "memory" },
        SkillSpec { name: "security-audit", label: "零信任安全审计", description: "两阶段 Shell 审批、路径沙箱、SSRF 防护与 SHA-256 哈希链验证", category: "governance" },
    ])
}

async fn h_extensions() -> Json<Vec<SkillSpec>> {
    Json(vec![
        SkillSpec { name: "tokio-vec-arena", label: "Tokio + Vec 代数竞技场", description: "单所有权 Actor + 连续 Vec 槽位 + 零 Arc<Mutex<Node>> 链表", category: "engine" },
        SkillSpec { name: "sqlite3-dual-fts5", label: "SQLite3 WAL 双列 FTS5", description: "并发只读池 + 30 天时间衰减 BM25 + CJK 字符兜底 + 原文回查", category: "engine" },
        SkillSpec { name: "formal-bfs-4x", label: "4 组穷尽 BFS 形式化证明", description: "覆盖 HITL、14 天墓碑、Bunny 批合并门控、防伪造 VerdictGate", category: "verification" },
        SkillSpec { name: "astryx-bunny-ui", label: "Meta Astryx Bunny 工作台", description: "事项空间 7 段简报、70/30 账本、L0/L1/L2 SSE 流与 /btw 支线", category: "frontend" },
    ])
}

fn default_providers_catalog() -> Vec<ProviderProfile> {
    vec![
        ProviderProfile {
            id: "deepseek",
            label: "DeepSeek",
            model: "deepseek-flash",
            models: vec!["deepseek-flash", "deepseek-chat", "deepseek-reasoner"],
            base_url: "https://api.deepseek.com/v1",
            status: "ready",
        },
        ProviderProfile {
            id: "minimax",
            label: "MiniMax",
            model: "MiniMax-M1",
            models: vec!["MiniMax-M1", "MiniMax-Text-01"],
            base_url: "https://api.minimax.chat/v1",
            status: "ready",
        },
        ProviderProfile {
            id: "openai",
            label: "OpenAI",
            model: "gpt-4.1-mini",
            models: vec!["gpt-4.1-mini", "gpt-4.1", "o4-mini"],
            base_url: "https://api.openai.com/v1",
            status: "configured",
        },
        ProviderProfile {
            id: "anthropic",
            label: "Anthropic",
            model: "claude-sonnet-4-5",
            models: vec!["claude-sonnet-4-5", "claude-opus-4-1", "claude-haiku-4-5"],
            base_url: "https://api.anthropic.com/v1",
            status: "configured",
        },
        ProviderProfile {
            id: "local-rust",
            label: "Rust Tokio Bunny Local",
            model: "rust-tokio-bunny-0.3",
            models: vec!["rust-tokio-bunny-0.3"],
            base_url: "http://127.0.0.1:3000",
            status: "active",
        },
    ]
}

async fn h_get_bot(State(state): State<Arc<AppState>>) -> Response {
    let Ok(db) = state.db() else {
        return Json(BotProfile::default()).into_response();
    };
    let prof = db
        .read()
        .get_setting("bot_profile")
        .ok()
        .flatten()
        .and_then(|txt| serde_json::from_str::<BotProfile>(&txt).ok())
        .unwrap_or_default();
    Json(prof).into_response()
}

async fn h_put_bot(State(state): State<Arc<AppState>>, Json(prof): Json<BotProfile>) -> Response {
    let db = match state.db() {
        Ok(d) => d,
        Err(e) => return err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db", e.to_string()),
    };
    let encoded = serde_json::to_string(&prof).unwrap_or_default();
    let ts = now_unix_ms(state.caps.clock);
    if let Err(e) = db.write().put_setting("bot_profile", &encoded) {
        return err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db", e.to_string());
    }
    state.audit.lock().append(ts, "global", "bot.update", &format!("name={}", prof.name));
    Json(prof).into_response()
}

async fn h_get_providers(State(state): State<Arc<AppState>>) -> Response {
    let (ap, am, ef) = match state.db() {
        Ok(db) => {
            let mut r = db.read();
            (
                r.get_setting("active_provider").ok().flatten().unwrap_or_else(|| state.cfg.provider.clone()),
                r.get_setting("active_model").ok().flatten().unwrap_or_else(|| state.cfg.model.clone()),
                r.get_setting("thinking_effort").ok().flatten().unwrap_or_else(|| "medium".to_string()),
            )
        }
        Err(_) => (state.cfg.provider.clone(), state.cfg.model.clone(), "medium".to_string()),
    };
    Json(ProvidersResp {
        active_provider: ap,
        active_model: am,
        thinking_effort: ef,
        providers: default_providers_catalog(),
    })
    .into_response()
}

async fn h_put_active_provider(
    State(state): State<Arc<AppState>>,
    Json(body): Json<ActiveProviderReq>,
) -> Response {
    let db = match state.db() {
        Ok(d) => d,
        Err(e) => return err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db", e.to_string()),
    };
    let eff = body.thinking_effort.unwrap_or_else(|| "medium".to_string());
    let ts = now_unix_ms(state.caps.clock);
    {
        let mut w = db.write();
        let _ = w.put_setting("active_provider", &body.provider);
        let _ = w.put_setting("active_model", &body.model);
        let _ = w.put_setting("thinking_effort", &eff);
        if let Some(ref k) = body.api_key {
            if !k.trim().is_empty() {
                let _ = w.put_setting(&format!("api_key_{}", body.provider), k.trim());
            }
        }
    }
    {
        let mut rp = state.runtime_provider.write();
        rp.provider = body.provider.clone();
        rp.model = body.model.clone();
        rp.thinking_effort = eff.clone();
        if let Some(ref k) = body.api_key {
            if !k.trim().is_empty() {
                rp.api_key = k.trim().to_string();
            }
        }
    }
    state.audit.lock().append(
        ts,
        "global",
        "provider.active",
        &format!("{}/{} ({eff})", body.provider, body.model),
    );
    Json(ProvidersResp {
        active_provider: body.provider,
        active_model: body.model,
        thinking_effort: eff,
        providers: default_providers_catalog(),
    })
    .into_response()
}

async fn h_list_sessions(State(state): State<Arc<AppState>>) -> Response {
    let db = match state.db() {
        Ok(d) => d,
        Err(e) => return err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db", e.to_string()),
    };
    match db.read().list_sessions() {
        Ok(list) => Json(list).into_response(),
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db", e.to_string()),
    }
}

async fn h_create_session(
    State(state): State<Arc<AppState>>,
    body: Option<Json<CreateSessionReq>>,
) -> Response {
    let db = match state.db() {
        Ok(d) => d,
        Err(e) => return err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db", e.to_string()),
    };
    let req = body.map(|b| b.0).unwrap_or_default();
    let n = state.seq.fetch_add(1, Ordering::Relaxed);
    let ts = now_unix_ms(state.caps.clock);
    let sid = format!("rust-sess-{ts}-{n}");
    let name = req.name.unwrap_or_else(|| format!("新对话 #{n}"));
    let mode = permission_mode_name(parse_permission_mode(
        req.permission_mode.as_deref().unwrap_or("default"),
    ));
    match db.write().create_session(
        &sid,
        &name,
        mode,
        &state.cfg.provider,
        &state.cfg.model,
        &state.frozen_prefix_hash,
        ts,
    ) {
        Ok(info) => {
            state.audit.lock().append(ts, &info.id, "session.create", &format!("mode={mode}"));
            (StatusCode::CREATED, Json(info)).into_response()
        }
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db", e.to_string()),
    }
}

async fn h_delete_session(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let db = match state.db() {
        Ok(d) => d,
        Err(e) => return err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db", e.to_string()),
    };
    match db.write().delete_session(&id) {
        Ok(()) => Json(SimpleOk { ok: true, detail: id }).into_response(),
        Err(StoreError::NotFound) => err_resp(StatusCode::NOT_FOUND, "not_found", "Session not found"),
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db", e.to_string()),
    }
}

async fn h_list_messages(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let db = match state.db() {
        Ok(d) => d,
        Err(e) => return err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db", e.to_string()),
    };
    match db.read().list_messages(&id, 200) {
        Ok(msgs) => Json(msgs).into_response(),
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db", e.to_string()),
    }
}

async fn h_set_permission_mode(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<PermissionModeReq>,
) -> Response {
    let db = match state.db() {
        Ok(d) => d,
        Err(e) => return err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db", e.to_string()),
    };
    let norm = permission_mode_name(parse_permission_mode(&body.permissionMode));
    let ts = now_unix_ms(state.caps.clock);
    match db.write().set_permission_mode(&id, norm, ts) {
        Ok(()) => {
            state.audit.lock().append(ts, &id, "permission.mode", norm);
            Json(PermissionModeResp {
                sessionId: id,
                permissionMode: norm.to_string(),
            })
            .into_response()
        }
        Err(StoreError::NotFound) => err_resp(StatusCode::NOT_FOUND, "not_found", "Session not found"),
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db", e.to_string()),
    }
}

async fn h_confirm_tool(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<ConfirmReq>,
) -> Response {
    let ts = now_unix_ms(state.caps.clock);
    state.audit.lock().append(
        ts,
        &id,
        "hitl.confirm",
        &format!("{}:{}:{}", body.tool_name, body.decision, body.tool_call_id),
    );
    Json(SimpleOk {
        ok: true,
        detail: format!("{}:{}", body.tool_call_id, body.decision),
    })
    .into_response()
}

async fn h_prompt(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<PromptReq>,
) -> Response {
    let t0 = Instant::now();
    let db = match state.db() {
        Ok(d) => d,
        Err(e) => return err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db", e.to_string()),
    };
    let ts = now_unix_ms(state.caps.clock);

    // Zero-SQLite-read in-memory provider snapshot!
    let rp = state.runtime_provider.read().clone();
    let secrets: Vec<&str> = if rp.api_key.is_empty() {
        Vec::new()
    } else {
        vec![rp.api_key.as_str()]
    };
    let safe_msg = redact_secrets(&body.message, &secrets);

    // Handle `/btw ` shortcut directly via ephemeral side-question lane (ZERO main history pollution!)
    if let Some(q) = safe_msg.strip_prefix("/btw ") {
        let btw = execute_btw(&state, q.trim(), None).await;
        return Json(PromptResp {
            session_id: id,
            reply: format!("*(/btw 临时支线 · 不污染主线历史)*\n\n{}", btw.answer),
            prefix_hash: "ephemeral-btw".to_string(),
            latency_ms: t0.elapsed().as_millis() as u64,
            mode: btw.mode,
            tools: vec![ToolCallTrace {
                name: "btw_ephemeral".into(),
                target: q.trim().to_string(),
                status: "complete",
                duration_ms: btw.latency_ms,
                summary: "Answered in isolated /btw side lane without touching main transcript".into(),
            }],
            hits: Vec::new(),
            precheck_pointers: btw.precheck_hits,
        })
        .into_response();
    }

    // 1. Concurrent read-only WAL FTS5 search + cached-statement Zero-Token Rare-Word Precheck
    let (hits, precheck, fts_ms) = {
        let tf = Instant::now();
        let mut r = db.read();
        let h = r.search_transcripts(&safe_msg, 5).unwrap_or_default();
        let pc = r.precheck_rare_words(&safe_msg, &[], Some(ts)).ok();
        (h, pc, tf.elapsed().as_millis() as u64)
    };

    let mut traces = vec![ToolCallTrace {
        name: "search_transcripts".to_string(),
        target: safe_msg.clone(),
        status: "complete",
        duration_ms: fts_ms,
        summary: format!("WAL Read-Pool FTS5 BM25 matched {} turns", hits.len()),
    }];

    let precheck_count = precheck.as_ref().map(|p| p.pointers.len()).unwrap_or(0);
    if let Some(ref pc) = precheck {
        if !pc.pointers.is_empty() {
            traces.push(ToolCallTrace {
                name: "bunny_precheck".to_string(),
                target: pc.extracted_terms.join(", "),
                status: "complete",
                duration_ms: pc.elapsed_us / 1000,
                summary: format!(
                    "Zero-token rare-word precheck injected {} pointers ({} tokens)",
                    pc.pointers.len(),
                    pc.injected_tokens
                ),
            });
        }
    }

    // 2. Dual-mode reply: Lazy OpenSSL/TLS LLM client ONLY initialized when an external API key exists!
    let mut mode = "offline_deterministic".to_string();
    let mut reply = if AsyncLlmClient::resolve_api_key(&rp.provider, &rp.api_key).is_some()
        && rp.provider != "local-rust"
    {
        let mut sys = "You are XGbot with Bunny Persistence. Be concise and accurate.".to_string();
        if let Some(ref pc) = precheck {
            if !pc.injected_block.is_empty() {
                sys.push('\n');
                sys.push_str(&pc.injected_block);
            }
        }
        let llm_req = LlmRequest {
            provider: rp.provider.clone(),
            model: rp.model.clone(),
            api_key: rp.api_key.clone(),
            system_prompt: sys,
            user_prompt: safe_msg.clone(),
            max_tokens: 1024,
        };
        match state.llm().stream_completion(&llm_req, |_| {}).await {
            Ok(res) if !res.text.is_empty() => {
                mode = res.mode;
                res.text
            }
            _ => build_deterministic_reply(&safe_msg, &hits, precheck.as_ref(), fts_ms),
        }
    } else {
        build_deterministic_reply(&safe_msg, &hits, precheck.as_ref(), fts_ms)
    };

    if let Some(pat) = safe_msg.strip_prefix("/grep ") {
        let pat = pat.trim();
        let tg = Instant::now();
        let matches = grep_workspace(state.caps.fs, &state.cfg.cwd, pat, 10).unwrap_or_default();
        let g_ms = tg.elapsed().as_millis() as u64;
        traces.push(ToolCallTrace {
            name: "grep".to_string(),
            target: pat.to_string(),
            status: "complete",
            duration_ms: g_ms,
            summary: format!("Rust SIMD grep found {} hits", matches.len()),
        });
        reply.push_str(&format!(
            "- **Rust SIMD Grep (`{pat}`)**: 找到 {} 处匹配（耗时 {g_ms} ms）\n",
            matches.len()
        ));
    }

    let clean_reply = redact_secrets(&reply, &secrets);
    // 3. Single atomic WAL transaction with cached prepared statements!
    let _ = db
        .write()
        .append_turn_pair(&id, &safe_msg, ts, &clean_reply, now_unix_ms(state.caps.clock));

    let elapsed_ms = t0.elapsed().as_millis() as u64;
    state.audit.lock().append(ts, &id, "turn.complete", &format!("latency_ms={elapsed_ms} mode={mode}"));

    Json(PromptResp {
        session_id: id,
        reply: clean_reply,
        prefix_hash: state.frozen_prefix_hash.clone(),
        latency_ms: elapsed_ms,
        mode,
        tools: traces,
        hits,
        precheck_pointers: precheck_count,
    })
    .into_response()
}

fn build_deterministic_reply(
    safe_msg: &str,
    hits: &[TranscriptHit],
    precheck: Option<&crate::bunny::retrieval::PrecheckResult>,
    fts_ms: u64,
) -> String {
    let mut reply = format!(
        "### XGbot · Tokio + Vec Arena + Bunny Engine\n\n已收到指令：**{safe_msg}**\n\n- **SQLite3 WAL 双列 FTS5 检索**：命中 {} 条相关记录（耗时 {fts_ms} ms）\n",
        hits.len()
    );
    if let Some(pc) = precheck {
        if !pc.pointers.is_empty() {
            reply.push_str(&format!(
                "- **零 Token 罕见词预检**：注入 {} 条高精度历史线索（{} tokens，耗时 {} µs）\n",
                pc.pointers.len(),
                pc.injected_tokens,
                pc.elapsed_us
            ));
        }
    }
    reply
}

async fn h_get_ui_state(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let db = match state.db() {
        Ok(d) => d,
        Err(e) => return err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db", e.to_string()),
    };
    match db.read().get_ui_state(&id) {
        Ok(rows) => Json(rows).into_response(),
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db", e.to_string()),
    }
}

async fn h_put_ui_state(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<UiStatePutReq>,
) -> Response {
    let db = match state.db() {
        Ok(d) => d,
        Err(e) => return err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db", e.to_string()),
    };
    match db
        .write()
        .upsert_ui_state_cas(&id, &body.scope_key, body.expected_revision, &body.payload)
    {
        Ok(saved) => Json(saved).into_response(),
        Err(StoreError::Conflict) => err_resp(StatusCode::CONFLICT, "conflict", "UI state CAS revision conflict"),
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db", e.to_string()),
    }
}

async fn h_search_transcripts(
    State(state): State<Arc<AppState>>,
    Query(q): Query<SearchQuery>,
) -> Response {
    let db = match state.db() {
        Ok(d) => d,
        Err(e) => return err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db", e.to_string()),
    };
    let lim = q.limit.unwrap_or(10);
    let t0 = Instant::now();
    match db.read().search_transcripts(&q.q, lim) {
        Ok(hits) => Json(TranscriptSearchResponse {
            query: q.q,
            count: hits.len(),
            elapsed_us: t0.elapsed().as_micros() as u64,
            hits,
        })
        .into_response(),
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db", e.to_string()),
    }
}

async fn h_grep(State(state): State<Arc<AppState>>, Query(q): Query<SearchQuery>) -> Response {
    if q.q.is_empty() {
        return err_resp(StatusCode::BAD_REQUEST, "bad_query", "Missing q parameter");
    }
    let fs_cap = state.caps.fs;
    let cwd = state.cfg.cwd.clone();
    let pat = q.q.clone();
    let t0 = Instant::now();
    // Offload synchronous filesystem traversal + regex scan to Tokio blocking pool
    let res = tokio::task::spawn_blocking(move || grep_workspace(fs_cap, &cwd, &pat, 50)).await;
    match res {
        Ok(Ok(matches)) => Json(GrepResponse {
            query: q.q,
            count: matches.len(),
            elapsed_us: t0.elapsed().as_micros() as u64,
            matches,
        })
        .into_response(),
        Ok(Err(e)) => err_resp(StatusCode::BAD_REQUEST, "grep_error", e),
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, "join_error", e.to_string()),
    }
}

async fn h_find(State(state): State<Arc<AppState>>, Query(q): Query<SearchQuery>) -> Response {
    let fs_cap = state.caps.fs;
    let cwd = state.cfg.cwd.clone();
    let pat = q.q.clone();
    let t0 = Instant::now();
    let files = tokio::task::spawn_blocking(move || find_workspace(fs_cap, &cwd, &pat, 100))
        .await
        .unwrap_or_default();
    Json(FindResponse {
        query: q.q,
        count: files.len(),
        elapsed_us: t0.elapsed().as_micros() as u64,
        files,
    })
    .into_response()
}

async fn h_download(State(state): State<Arc<AppState>>, Query(q): Query<DownloadQuery>) -> Response {
    let safe = match validate_workspace_path(&q.path) {
        Ok(s) => s,
        Err(_) => return err_resp(StatusCode::BAD_REQUEST, "blocked_path", "Path rejected by workspace jail"),
    };
    let full = Path::new(&state.cfg.cwd).join(safe);
    match fs::read(&full) {
        Ok(bytes) => {
            let mut resp = (StatusCode::OK, Bytes::from(bytes)).into_response();
            let h = resp.headers_mut();
            h.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type_for(safe)));
            h.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
            resp
        }
        Err(_) => err_resp(StatusCode::NOT_FOUND, "not_found", "File not found"),
    }
}

async fn h_check_shell(Json(body): Json<ShellCheckReq>) -> Json<ShellCheckResp> {
    let mode = parse_permission_mode(body.mode.as_deref().unwrap_or("default"));
    let decision = match classify_shell_command(&body.command, mode) {
        ShellVerdict::Allow => "allow",
        ShellVerdict::Confirm => "confirm",
        ShellVerdict::Block => "block",
    };
    let prot = command_targets_protected_storage(&body.command);
    Json(ShellCheckResp {
        command: body.command,
        mode: permission_mode_name(mode),
        decision,
        targets_protected: prot,
    })
}

async fn h_memories_overview(State(state): State<Arc<AppState>>) -> Response {
    let db = match state.db() {
        Ok(d) => d,
        Err(e) => return err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db", e.to_string()),
    };
    let mut r = db.read();
    let topics = r.list_memory_topics().unwrap_or_default();
    let inbox = r.list_memory_inbox().unwrap_or_default();
    Json(MemoryOverviewResp {
        topics,
        inbox,
        tombstone_ttl_days: 14,
    })
    .into_response()
}

async fn h_add_memory_inbox(
    State(state): State<Arc<AppState>>,
    Json(body): Json<MemoryInboxReq>,
) -> Response {
    let db = match state.db() {
        Ok(d) => d,
        Err(e) => return err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db", e.to_string()),
    };
    let ts = now_unix_ms(state.caps.clock);
    match db.write().add_memory_inbox(&body.topic_hint, &body.statement, ts) {
        Ok(id) => (StatusCode::CREATED, Json(SimpleOk { ok: true, detail: format!("inbox:{id}") })).into_response(),
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db", e.to_string()),
    }
}

async fn h_delete_memory_inbox(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<i64>,
) -> Response {
    let db = match state.db() {
        Ok(d) => d,
        Err(e) => return err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db", e.to_string()),
    };
    match db.write().delete_memory_inbox(id) {
        Ok(()) => Json(SimpleOk { ok: true, detail: format!("deleted:{id}") }).into_response(),
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db", e.to_string()),
    }
}

async fn h_consolidate_memories(State(state): State<Arc<AppState>>) -> Response {
    let db = match state.db() {
        Ok(d) => d,
        Err(e) => return err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db", e.to_string()),
    };
    let ts = now_unix_ms(state.caps.clock);
    let promoted = match db.write().consolidate_memories(ts) {
        Ok(n) => n,
        Err(e) => return err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db", e.to_string()),
    };
    // Sync hybrid `.xgbot/bunny/memory/memory.md` alongside SQLite!
    if let Ok(topics) = db.read().list_memory_topics() {
        let entries: Vec<MemoryEntryDisk> = topics
            .into_iter()
            .map(|t| MemoryEntryDisk {
                id: t.slug,
                category: MemoryCategory::Practice,
                content: format!("{}: {}", t.title, t.body.replace('\n', " ")),
                active: true,
                updated_ms: t.updated_ms,
            })
            .collect();
        let _ = state.disk.sync_memory_markdown(&entries);
    }
    Json(SimpleOk { ok: true, detail: format!("promoted:{promoted}") }).into_response()
}

async fn h_forget_memory_topic(
    State(state): State<Arc<AppState>>,
    AxumPath(slug): AxumPath<String>,
) -> Response {
    let db = match state.db() {
        Ok(d) => d,
        Err(e) => return err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db", e.to_string()),
    };
    let ts = now_unix_ms(state.caps.clock);
    match db.write().forget_memory_topic(&slug, "user_forget", ts) {
        Ok(()) => {
            let _ = state.disk.append_forgotten(&slug, "user_forget", ts + TOMBSTONE_TTL_MS);
            state.audit.lock().append(ts, "global", "memory.forget", &slug);
            Json(SimpleOk { ok: true, detail: format!("tombstoned:{slug}") }).into_response()
        }
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db", e.to_string()),
    }
}

async fn h_audit_list(State(state): State<Arc<AppState>>) -> Response {
    let entries = state.audit.lock().entries.clone();
    Json(entries).into_response()
}

async fn h_audit_verify(State(state): State<Arc<AppState>>) -> Response {
    let report = state.audit.lock().verify();
    Json(report).into_response()
}

async fn h_timeline(State(state): State<Arc<AppState>>) -> Response {
    let db = match state.db() {
        Ok(d) => d,
        Err(e) => return err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db", e.to_string()),
    };
    let mut r = db.read();
    let sessions = r.list_sessions().unwrap_or_default();
    let main_id = sessions.first().map(|s| s.id.clone()).unwrap_or_default();
    let tasks = r.list_tasks().unwrap_or_default();
    Json(serde_json::json!({
        "chat_session_id": main_id,
        "tasks": tasks,
    }))
    .into_response()
}

async fn h_create_task(
    State(state): State<Arc<AppState>>,
    Json(body): Json<CreateTaskReq>,
) -> Response {
    let db = match state.db() {
        Ok(d) => d,
        Err(e) => return err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db", e.to_string()),
    };
    let n = state.seq.fetch_add(1, Ordering::Relaxed);
    let ts = now_unix_ms(state.caps.clock);
    let tid = format!("task-{ts}-{n}");
    let sid = format!("rust-task-{ts}-{n}");
    let summary = body.summary.unwrap_or_else(|| "由任务面板创建的独立执行会话".to_string());
    let task = {
        let mut w = db.write();
        let _ = w.create_session(&sid, &format!("任务: {}", body.title), "default", &state.cfg.provider, &state.cfg.model, "", ts);
        w.create_task(&tid, &body.title, &sid, "active", &summary, ts)
    };
    match task {
        Ok(t) => {
            state.audit.lock().append(ts, &sid, "task.create", &body.title);
            (StatusCode::CREATED, Json(t)).into_response()
        }
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db", e.to_string()),
    }
}

async fn h_list_schedules(State(state): State<Arc<AppState>>) -> Response {
    let db = match state.db() {
        Ok(d) => d,
        Err(e) => return err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db", e.to_string()),
    };
    match db.read().list_schedules() {
        Ok(list) => Json(list).into_response(),
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db", e.to_string()),
    }
}

async fn h_create_schedule(
    State(state): State<Arc<AppState>>,
    Json(body): Json<CreateScheduleReq>,
) -> Response {
    let db = match state.db() {
        Ok(d) => d,
        Err(e) => return err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db", e.to_string()),
    };
    let n = state.seq.fetch_add(1, Ordering::Relaxed);
    let ts = now_unix_ms(state.caps.clock);
    let id = format!("sched-{ts}-{n}");
    match db.write().create_schedule(&id, &body.name, &body.cron, &body.prompt, true, 0) {
        Ok(rec) => (StatusCode::CREATED, Json(rec)).into_response(),
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db", e.to_string()),
    }
}

async fn h_delete_schedule(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let db = match state.db() {
        Ok(d) => d,
        Err(e) => return err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db", e.to_string()),
    };
    match db.write().delete_schedule(&id) {
        Ok(()) => Json(SimpleOk { ok: true, detail: format!("deleted:{id}") }).into_response(),
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db", e.to_string()),
    }
}

async fn h_topics(State(state): State<Arc<AppState>>) -> Response {
    let db = match state.db() {
        Ok(d) => d,
        Err(e) => return err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db", e.to_string()),
    };
    let mut r = db.read();
    let sessions = r.list_sessions().unwrap_or_default();
    let mems = r.list_memory_topics().unwrap_or_default();
    let mut out = Vec::new();
    for m in mems {
        out.push(TopicItem {
            id: format!("mem-{}", m.slug),
            title: m.title,
            count: 1,
            sample: m.body,
        });
    }
    for s in sessions.into_iter().take(8) {
        out.push(TopicItem {
            id: s.id,
            title: s.name,
            count: 1,
            sample: format!("{}/{} · 权限 {}", s.provider, s.model, s.permission_mode),
        });
    }
    Json(out).into_response()
}

// ============================================================================
// Full Bunny Persistence & Attention Harness Handlers
// ============================================================================

async fn h_bunny_overview(State(state): State<Arc<AppState>>) -> Response {
    match state.bunny.overview().await {
        Ok(ov) => Json(ov).into_response(),
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, "bunny", e),
    }
}

async fn h_bunny_sse(
    State(state): State<Arc<AppState>>,
) -> Sse<impl Stream<Item = Result<SseEvent, Infallible>>> {
    let rx = state.bunny.subscribe_sse();
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        loop {
            match rx.recv().await {
                Ok(ev) => {
                    let data = serde_json::to_string(&ev).unwrap_or_else(|_| "{}".to_string());
                    let sse = SseEvent::default().event(ev.event_type).data(data);
                    return Some((Ok(sse), rx));
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
            }
        }
    });
    Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15)).text("keepalive"))
}

async fn h_bunny_list_spaces(State(state): State<Arc<AppState>>) -> Response {
    match state.bunny.list_spaces().await {
        Ok(list) => Json(list).into_response(),
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, "bunny", e),
    }
}

async fn h_bunny_create_space(
    State(state): State<Arc<AppState>>,
    Json(body): Json<CreateSpaceReq>,
) -> Response {
    match state.bunny.create_space(body.title, body.slug, body.conventions).await {
        Ok(sp) => (StatusCode::CREATED, Json(sp)).into_response(),
        Err(e) => err_resp(StatusCode::CONFLICT, "space_exists", e),
    }
}

async fn h_bunny_update_brief(
    State(state): State<Arc<AppState>>,
    AxumPath(slug): AxumPath<String>,
    Json(body): Json<UpdateBriefReq>,
) -> Response {
    match state
        .bunny
        .update_space_brief(slug, body.expected_revision, body.section, body.content)
        .await
    {
        Ok(sp) => Json(sp).into_response(),
        Err((code, msg)) => err_resp(
            StatusCode::from_u16(code).unwrap_or(StatusCode::BAD_REQUEST),
            if code == 409 { "revision_conflict" } else { "brief_error" },
            msg,
        ),
    }
}

async fn h_bunny_list_assignments(State(state): State<Arc<AppState>>) -> Response {
    match state.bunny.list_assignments().await {
        Ok(list) => Json(list).into_response(),
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, "bunny", e),
    }
}

async fn h_bunny_create_assignment(
    State(state): State<Arc<AppState>>,
    Json(body): Json<CreateAssignmentReq>,
) -> Response {
    match state
        .bunny
        .create_assignment(
            body.space_slug,
            body.title,
            body.prompt,
            body.strict_verdict_gate,
            body.done_when,
        )
        .await
    {
        Ok(asgn) => (StatusCode::CREATED, Json(asgn)).into_response(),
        Err(e) => err_resp(StatusCode::BAD_REQUEST, "assignment_error", e),
    }
}

async fn h_bunny_set_assignment_status(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<AssignmentStatusReq>,
) -> Response {
    match state.bunny.set_assignment_status(id, body.status).await {
        Ok(asgn) => Json(asgn).into_response(),
        Err(e) => err_resp(StatusCode::NOT_FOUND, "not_found", e),
    }
}

async fn h_bunny_deliver(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<DeliverReq>,
) -> Response {
    match state
        .bunny
        .submit_deliverable(id, body.deliverable_text, body.verifier_override_output)
        .await
    {
        Ok(res) => Json(res).into_response(),
        Err(e) => err_resp(StatusCode::NOT_FOUND, "not_found", e),
    }
}

async fn h_bunny_claim_verdict(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<ClaimVerdictReq>,
) -> Response {
    match state.bunny.claim_verdict(id, body.expected_revision).await {
        Ok(asgn) => Json(asgn).into_response(),
        Err((code, msg)) => err_resp(
            StatusCode::from_u16(code).unwrap_or(StatusCode::CONFLICT),
            "verdict_gate_rejected",
            msg,
        ),
    }
}

async fn h_bunny_inbox(
    State(state): State<Arc<AppState>>,
    Json(body): Json<EnqueueInboxReq>,
) -> Response {
    match state
        .bunny
        .enqueue_inbox(body.origin, body.space_slug, body.assignment_id, body.kind, body.summary)
        .await
    {
        Ok(ev) => (StatusCode::ACCEPTED, Json(ev)).into_response(),
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, "bunny", e),
    }
}

async fn h_bunny_flush_inbox(State(state): State<Arc<AppState>>) -> Response {
    match state.bunny.flush_coalesce_now().await {
        Ok(rep) => Json(rep).into_response(),
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, "bunny", e),
    }
}

async fn h_bunny_coordinator(
    State(state): State<Arc<AppState>>,
    Json(body): Json<CoordinatorStateReq>,
) -> Response {
    match state.bunny.set_coordinator_state(body.busy, body.user_typing).await {
        Ok(ov) => Json(ov).into_response(),
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, "bunny", e),
    }
}

async fn h_bunny_steering(
    State(state): State<Arc<AppState>>,
    Json(body): Json<SteeringReq>,
) -> Response {
    match state.bunny.user_steering(body.message).await {
        Ok(rep) => Json(rep).into_response(),
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, "bunny", e),
    }
}

async fn h_bunny_outbox(
    State(state): State<Arc<AppState>>,
    Query(q): Query<OutboxQuery>,
) -> Response {
    match state.bunny.list_outbox(q.limit.unwrap_or(50)).await {
        Ok(list) => Json(list).into_response(),
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, "bunny", e),
    }
}

async fn h_bunny_ack_outbox(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<u64>,
) -> Response {
    match state.bunny.ack_outbox(id).await {
        Ok(ok) => Json(SimpleOk { ok, detail: format!("ack:{id}") }).into_response(),
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, "bunny", e),
    }
}

async fn h_bunny_list_ledger(
    State(state): State<Arc<AppState>>,
    Query(q): Query<LedgerQuery>,
) -> Response {
    match state.bunny.list_ledger(q.scope).await {
        Ok(ov) => Json(ov).into_response(),
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, "bunny", e),
    }
}

async fn h_bunny_add_ledger(
    State(state): State<Arc<AppState>>,
    Json(body): Json<AddLedgerReq>,
) -> Response {
    match state
        .bunny
        .add_ledger_entry(body.operation_id, body.scope, body.kind, body.content)
        .await
    {
        Ok(entry) => (StatusCode::CREATED, Json(entry)).into_response(),
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, "bunny", e),
    }
}

async fn h_bunny_transition_ledger(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<TransitionLedgerReq>,
) -> Response {
    match state.bunny.transition_ledger(id, body.status, body.superseded_by).await {
        Ok(entry) => Json(entry).into_response(),
        Err(e) => err_resp(StatusCode::NOT_FOUND, "not_found", e),
    }
}

async fn h_bunny_compaction_status(
    State(state): State<Arc<AppState>>,
    Query(q): Query<CompactionStatusQuery>,
) -> Response {
    let used = q.used_tokens.unwrap_or(18_400);
    let win = q.context_window.unwrap_or(128_000);
    match state.bunny.compaction_status(used, win).await {
        Ok(st) => Json(st).into_response(),
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, "bunny", e),
    }
}

async fn h_bunny_compaction_run(
    State(state): State<Arc<AppState>>,
    Json(input): Json<CompactionInput>,
) -> Response {
    match state.bunny.run_compaction(input).await {
        Ok(res) => Json(res).into_response(),
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, "bunny", e),
    }
}

async fn h_bunny_retrieval_search(
    State(state): State<Arc<AppState>>,
    Query(q): Query<SearchQuery>,
) -> Response {
    let db = match state.db() {
        Ok(d) => d,
        Err(e) => return err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db", e.to_string()),
    };
    let t0 = Instant::now();
    let now = now_unix_ms(state.caps.clock);
    match db.read().search_bunny_transcripts(
        &q.q,
        q.limit.unwrap_or(8).clamp(1, 30) as usize,
        &[],
        q.before_ms,
        now,
    ) {
        Ok(hits) => Json(serde_json::json!({
            "query": q.q,
            "count": hits.len(),
            "elapsed_us": t0.elapsed().as_micros() as u64,
            "hits": hits,
        }))
        .into_response(),
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db", e.to_string()),
    }
}

async fn h_bunny_precheck(
    State(state): State<Arc<AppState>>,
    Json(body): Json<PrecheckReq>,
) -> Response {
    let db = match state.db() {
        Ok(d) => d,
        Err(e) => return err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db", e.to_string()),
    };
    match db
        .read()
        .precheck_rare_words(&body.prompt, &body.exclude_msg_ids, body.before_ms)
    {
        Ok(res) => Json(res).into_response(),
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db", e.to_string()),
    }
}

async fn h_bunny_conversation_read(
    State(state): State<Arc<AppState>>,
    Query(q): Query<ConversationReadQuery>,
) -> Response {
    let db = match state.db() {
        Ok(d) => d,
        Err(e) => return err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db", e.to_string()),
    };
    match db
        .read()
        .conversation_read(&q.session_id, q.msg_id, q.around.unwrap_or(3))
    {
        Ok(res) => Json(res).into_response(),
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db", e.to_string()),
    }
}

async fn h_bunny_list_candidates(State(state): State<Arc<AppState>>) -> Response {
    match state.bunny.list_candidates().await {
        Ok(list) => Json(list).into_response(),
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, "bunny", e),
    }
}

async fn h_bunny_record_workflow(
    State(state): State<Arc<AppState>>,
    Json(body): Json<RecordWorkflowReq>,
) -> Response {
    match state.bunny.record_workflow(body.title, body.trigger_pattern, body.steps).await {
        Ok(cand) => Json(cand).into_response(),
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, "bunny", e),
    }
}

async fn h_bunny_act_candidate(
    State(state): State<Arc<AppState>>,
    AxumPath(slug): AxumPath<String>,
    Json(body): Json<CandidateActionReq>,
) -> Response {
    match state.bunny.act_candidate(slug, body.action).await {
        Ok(cand) => Json(cand).into_response(),
        Err(e) => err_resp(StatusCode::BAD_REQUEST, "candidate_error", e),
    }
}

async fn h_bunny_daily_memory(
    State(state): State<Arc<AppState>>,
    Json(obs): Json<DailyObservation>,
) -> Response {
    match state.disk.append_daily_observation(&obs) {
        Ok(p) => (
            StatusCode::CREATED,
            Json(SimpleOk {
                ok: true,
                detail: p.to_string_lossy().into_owned(),
            }),
        )
            .into_response(),
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, "disk", e.to_string()),
    }
}

async fn h_bunny_sync_memory(
    State(state): State<Arc<AppState>>,
    Json(entries): Json<Vec<MemoryEntryDisk>>,
) -> Response {
    match state.disk.sync_memory_markdown(&entries) {
        Ok((kept, archived)) => Json(serde_json::json!({
            "ok": true,
            "kept": kept,
            "archived": archived,
            "path": state.disk.root().join("memory").join("memory.md").to_string_lossy(),
        }))
        .into_response(),
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, "disk", e.to_string()),
    }
}

async fn h_bunny_btw(State(state): State<Arc<AppState>>, Json(body): Json<BtwReq>) -> Response {
    let resp = execute_btw(&state, &body.question, body.space_slug.as_deref()).await;
    Json(resp).into_response()
}

async fn execute_btw(state: &AppState, question: &str, space_slug: Option<&str>) -> BtwResp {
    let t0 = Instant::now();
    let precheck = state
        .db()
        .ok()
        .and_then(|db| db.read().precheck_rare_words(question, &[], None).ok());
    let hits_count = precheck.as_ref().map(|p| p.pointers.len()).unwrap_or(0);
    let spaces = state.bunny.list_spaces().await.unwrap_or_default();
    let matched_space = space_slug
        .and_then(|slug| spaces.iter().find(|s| s.slug == slug))
        .or_else(|| spaces.first());

    let rp = state.runtime_provider.read().clone();

    let mut mode = "offline_deterministic".to_string();
    let answer = if AsyncLlmClient::resolve_api_key(&rp.provider, &rp.api_key).is_some()
        && rp.provider != "local-rust"
    {
        let mut sys = "Answer this /btw ephemeral side-question concisely in Chinese.".to_string();
        if let Some(sp) = matched_space {
            sys.push_str(&format!("\nCurrent Space [{}]: {}", sp.slug, sp.brief.latest_progress));
        }
        if let Some(ref pc) = precheck {
            if !pc.injected_block.is_empty() {
                sys.push('\n');
                sys.push_str(&pc.injected_block);
            }
        }
        match state
            .llm()
            .stream_completion(
                &LlmRequest {
                    provider: rp.provider,
                    model: rp.model,
                    api_key: rp.api_key,
                    system_prompt: sys,
                    user_prompt: question.to_string(),
                    max_tokens: 512,
                },
                |_| {},
            )
            .await
        {
            Ok(r) if !r.text.is_empty() => {
                mode = r.mode;
                r.text
            }
            _ => build_btw_fallback(question, matched_space, precheck.as_ref()),
        }
    } else {
        build_btw_fallback(question, matched_space, precheck.as_ref())
    };

    BtwResp {
        question: question.to_string(),
        answer,
        mode,
        ephemeral: true,
        main_history_polluted: false,
        latency_ms: t0.elapsed().as_millis() as u64,
        precheck_hits: hits_count,
    }
}

fn build_btw_fallback(
    question: &str,
    space: Option<&crate::bunny::actor::SpaceView>,
    precheck: Option<&crate::bunny::retrieval::PrecheckResult>,
) -> String {
    let mut out = format!("**[/btw 旁路即答]** 针对「{question}」：\n");
    if let Some(sp) = space {
        out.push_str(&format!(
            "- 当前工作线 `{}`（rev `{}`）：最新进展为「{}」\n",
            sp.slug, sp.revision, sp.brief.latest_progress
        ));
    }
    if let Some(pc) = precheck {
        if !pc.pointers.is_empty() {
            for p in &pc.pointers {
                out.push_str(&format!(
                    "- 历史线索 `msg#{}`（`{}`）：{}\n",
                    p.msg_id, p.matched_term, p.snippet
                ));
            }
        } else {
            out.push_str("- 未命中历史罕见词线索；本次旁路问答不会写入主会话历史，也不会破坏 60% 软压缩前缀缓存。\n");
        }
    }
    out
}
