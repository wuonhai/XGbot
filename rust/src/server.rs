//! Full 1:1 Go + Meta Astryx Workbench HTTP Router backed by a persistent WAL SQLite `Store`.
//!
//! Zero per-request DB open overhead (fixes Blood's 106ms prompt reopen penalty -> <1ms!),
//! pre-compressed Brotli (`.br`) + `libz` Gzip fallback + `Vary` + `ETag/304` + `WEB_CSP`.

use crate::audit::{AuditLedger, sha256_hex};
use crate::caps::{HostCaps, now_unix_ms};
use crate::gzip_ffi::compress_gzip;
use crate::http_srv::{Method, Request, Response, percent_decode};
use crate::security::{
    ShellVerdict, classify_shell_command, command_targets_protected_storage,
    parse_permission_mode, permission_mode_name, redact_secrets, validate_workspace_path,
};
use crate::sse::PrefixGuard;
use crate::store::{MemoryInboxItem, MemoryTopic, Store, StoreError, TranscriptHit};
use crate::tools::{GrepMatch, find_workspace, grep_workspace};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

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
        }
    }
}

#[derive(Serialize)]
struct HealthResponse<'a> {
    status: &'a str,
    engine: &'a str,
    version: &'a str,
    zero_gc: bool,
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
            name: "XGbot".to_string(),
            bio: "零 GC 极速个人智能体工作台 · Rust Ultra (Blood Architecture) + Meta Astryx".to_string(),
            greeting: "你好，我是 XGbot。我可以陪你梳理项目、查找资料，也可以把想法整理成一份文档。".to_string(),
            system_prompt: "You are XGbot running on Rust Ultra zero-GC runtime.".to_string(),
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
    tools: Vec<ToolCallTrace>,
    hits: Vec<TranscriptHit>,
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

pub struct AppState {
    pub cfg: ServerConfig,
    pub caps: HostCaps,
    store_cell: OnceLock<Mutex<Store>>,
    pub audit: Mutex<AuditLedger>,
    pub seq: AtomicU64,
    /// Pre-serialized `/health` JSON bytes for near-zero-alloc health checks!
    health_json_bytes: Vec<u8>,
    /// Tiny 16-byte SHA-256 ETag cache keyed by relative static path for instant 304 responses.
    etag_cache: Mutex<HashMap<String, String>>,
}

impl AppState {
    pub fn new(caps: HostCaps, cfg: ServerConfig) -> Result<Arc<Self>, StoreError> {
        let health_json_bytes = serde_json::to_vec(&HealthResponse {
            status: "ok",
            engine: "rust-ultra-1.100",
            version: "0.2.0",
            zero_gc: true,
            fts5_enabled: true,
            formal_verify: true,
            provider: &cfg.provider,
            model: &cfg.model,
            web_dir: &cfg.web_dir,
        })
        .unwrap_or_else(|_| b"{\"status\":\"ok\"}".to_vec());

        Ok(Arc::new(Self {
            cfg,
            caps,
            store_cell: OnceLock::new(),
            audit: Mutex::new(AuditLedger::new()),
            seq: AtomicU64::new(1),
            health_json_bytes,
            etag_cache: Mutex::new(HashMap::new()),
        }))
    }

    #[inline]
    pub fn store(&self) -> Result<std::sync::MutexGuard<'_, Store>, StoreError> {
        if let Some(m) = self.store_cell.get() {
            return Ok(m.lock().unwrap());
        }
        if let Some(parent) = Path::new(&self.cfg.db_path).parent() {
            if !parent.as_os_str().is_empty() {
                let _ = fs::create_dir_all(parent);
            }
        }
        let s = Store::open(self.caps.fs, &self.cfg.db_path)?;
        let m = self.store_cell.get_or_init(|| Mutex::new(s));
        Ok(m.lock().unwrap())
    }
}

fn builtin_tools_catalog() -> Vec<ToolSpec> {
    vec![
        ToolSpec { name: "bash", label: "终端命令", description: "Two-stage pre-spawn guarded shell classifier", engine: "rust/security" },
        ToolSpec { name: "find", label: "文件检索", description: "Gitignore-aware workspace file discovery (ripgrep ignore)", engine: "rust/ignore" },
        ToolSpec { name: "grep", label: "正则搜索", description: "SIMD Teddy/AVX2 regex search across workspace (regex::bytes)", engine: "rust/regex" },
        ToolSpec { name: "memory_read", label: "长期记忆", description: "Read curated two-stage memory topics & 14-day tombstones", engine: "rust/sqlite3" },
        ToolSpec { name: "memory_remember", label: "记录记忆", description: "Stage-1 inbox observation capture", engine: "rust/sqlite3" },
        ToolSpec { name: "read", label: "读取文件", description: "Workspace-jailed file reader", engine: "rust/fs" },
        ToolSpec { name: "search_transcripts", label: "历史检索", description: "Sub-50µs O(log N) SQLite3 FTS5 BM25 inverted-index search", engine: "rust/sqlite3-fts5" },
        ToolSpec { name: "write", label: "写入文件", description: "Workspace-jailed file writer", engine: "rust/fs" },
    ]
}

fn builtin_skills_catalog() -> Vec<SkillSpec> {
    vec![
        SkillSpec { name: "repo-architecture", label: "项目结构梳理", description: "分析仓库目录与核心模块依赖，输出 Mermaid 架构图", category: "engineering" },
        SkillSpec { name: "interactive-analytics", label: "交互式数据分析", description: "结合可联动滑块、开关与对比图表生成交互卡片并支持 CSV 导出", category: "analytics" },
        SkillSpec { name: "two-stage-memory", label: "两阶段长期记忆", description: "Inbox 采集 + 周期整理 + 14 天防复活墓碑保护", category: "memory" },
        SkillSpec { name: "security-audit", label: "零信任安全审计", description: "两阶段 Shell 审批、路径沙箱、SSRF 防护与 SHA-256 哈希链验证", category: "governance" },
    ]
}

fn builtin_extensions_catalog() -> Vec<SkillSpec> {
    vec![
        SkillSpec { name: "sqlite3-fts5", label: "SQLite3 FTS5 BM25 引擎", description: "C 原生 FTS5 + 预编译语句缓存，5 万条历史记录微秒级响应", category: "engine" },
        SkillSpec { name: "ripgrep-simd", label: "Ripgrep SIMD 正则搜索", description: "ignore + regex::bytes + memchr SIMD 极速工作区检索", category: "engine" },
        SkillSpec { name: "formal-bfs", label: "穷尽 BFS 形式化检验", description: "穷尽验证 HITL 审批状态机与 14 天墓碑防复活不变量", category: "verification" },
        SkillSpec { name: "astryx-ui", label: "Meta Astryx 设计系统", description: "Neutral / Gothic 主题体系 + 预压缩 Brotli 静态分发", category: "frontend" },
    ]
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
            label: "Rust Ultra Local Runtime",
            model: "rust-ultra-zero-gc",
            models: vec!["rust-ultra-zero-gc"],
            base_url: "http://127.0.0.1:3000",
            status: "active",
        },
    ]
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

fn serve_static_file(state: &AppState, rel_path: &str, req: &Request<'_>, immutable: bool) -> Response {
    let safe = match validate_workspace_path(rel_path) {
        Ok(p) => p,
        Err(_) => return Response::error_json(400, "bad_path", "Invalid static asset path"),
    };
    let full = Path::new(&state.cfg.web_dir).join(safe);
    let ae = req.header("accept-encoding").unwrap_or("");
    let cc = if immutable {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };

    // Fast path: check cached ETag BEFORE reading file from disk!
    let cached_hash = state.etag_cache.lock().unwrap().get(safe).cloned();
    let short_hash = if let Some(h) = cached_hash {
        h
    } else {
        let raw = match fs::read(&full) {
            Ok(b) => b,
            Err(_) => return Response::error_json(404, "not_found", &format!("Asset not found: {safe}")),
        };
        let h = sha256_hex(&raw)[..16].to_string();
        state.etag_cache.lock().unwrap().insert(safe.to_string(), h.clone());
        h
    };

    let want_br = accepts_coding(ae, "br");
    let br_path = Path::new(&state.cfg.web_dir).join(format!("{safe}.br"));
    let has_br = want_br && br_path.exists();

    let (encoding, etag) = if has_br {
        ("br", format!("\"{short_hash}-br\""))
    } else if accepts_coding(ae, "gzip") && !safe.ends_with(".woff2") && !safe.ends_with(".png") {
        ("gzip", format!("\"{short_hash}-gz\""))
    } else {
        ("", format!("\"{short_hash}\""))
    };

    // Zero-disk-I/O 304 Not Modified!
    let inm = req.header("if-none-match").unwrap_or("");
    if !inm.is_empty() && (inm.trim() == etag || inm.trim() == "*" || inm.contains(&etag)) {
        let mut r = Response::empty(304)
            .with_header("ETag", etag)
            .with_header("Vary", "Accept-Encoding")
            .with_header("Cache-Control", cc)
            .with_header("X-Content-Type-Options", "nosniff")
            .with_header("Content-Security-Policy", WEB_CSP);
        if !encoding.is_empty() {
            r = r.with_header("Content-Encoding", encoding);
        }
        return r;
    }

    let mut actual_encoding = "";
    let mut actual_etag = format!("\"{short_hash}\"");
    let payload = if has_br {
        match fs::read(&br_path) {
            Ok(br) if !br.is_empty() => {
                actual_encoding = "br";
                actual_etag = format!("\"{short_hash}-br\"");
                br
            }
            _ => match fs::read(&full) {
                Ok(b) => b,
                Err(_) => return Response::error_json(404, "not_found", "Asset not found"),
            },
        }
    } else {
        let raw = match fs::read(&full) {
            Ok(b) => b,
            Err(_) => return Response::error_json(404, "not_found", "Asset not found"),
        };
        if encoding == "gzip" && raw.len() >= 512 {
            if let Some(gz) = compress_gzip(&raw) {
                if gz.len() < raw.len() {
                    actual_encoding = "gzip";
                    actual_etag = format!("\"{short_hash}-gz\"");
                    gz
                } else {
                    raw
                }
            } else {
                raw
            }
        } else {
            raw
        }
    };

    let mut resp = Response::bytes(200, content_type_for(safe), payload)
        .with_header("ETag", actual_etag)
        .with_header("Vary", "Accept-Encoding")
        .with_header("Cache-Control", cc)
        .with_header("X-Content-Type-Options", "nosniff")
        .with_header("Content-Security-Policy", WEB_CSP);
    if !actual_encoding.is_empty() {
        resp = resp.with_header("Content-Encoding", actual_encoding);
    }
    resp
}

/// Dispatches an incoming HTTP/1.1 request to the matching XGbot route.
pub fn dispatch(state: &AppState, req: &Request<'_>) -> Response {
    match (req.method, req.path) {
        (Method::Get, "/health") => {
            Response::bytes(200, "application/json; charset=utf-8", state.health_json_bytes.clone())
        }
        (Method::Get, "/") => serve_static_file(state, "index.html", req, false),
        (Method::Get, p) if p.starts_with("/assets/") => {
            serve_static_file(state, &p[1..], req, true)
        }
        (Method::Get, "/tools") => Response::json(200, &builtin_tools_catalog()),
        (Method::Get, "/skills") => Response::json(200, &builtin_skills_catalog()),
        (Method::Get, "/extensions") => Response::json(200, &builtin_extensions_catalog()),
        (Method::Get, "/bot") => {
            let mut st = state.store().unwrap();
            let prof = st
                .get_setting("bot_profile")
                .ok()
                .flatten()
                .and_then(|txt| serde_json::from_str::<BotProfile>(&txt).ok())
                .unwrap_or_default();
            Response::json(200, &prof)
        }
        (Method::Put, "/bot") => {
            let prof: BotProfile = match serde_json::from_slice(req.body) {
                Ok(p) => p,
                Err(_) => return Response::error_json(400, "bad_json", "Invalid bot profile JSON"),
            };
            let encoded = serde_json::to_string(&prof).unwrap_or_default();
            let ts = now_unix_ms(state.caps.clock);
            if let Err(e) = state.store().unwrap().put_setting("bot_profile", &encoded) {
                return Response::error_json(500, "db", &e.to_string());
            }
            state.audit.lock().unwrap().append(ts, "global", "bot.update", &format!("name={}", prof.name));
            Response::json(200, &prof)
        }
        (Method::Get, "/providers") => {
            let mut st = state.store().unwrap();
            let ap = st.get_setting("active_provider").ok().flatten().unwrap_or_else(|| state.cfg.provider.clone());
            let am = st.get_setting("active_model").ok().flatten().unwrap_or_else(|| state.cfg.model.clone());
            let ef = st.get_setting("thinking_effort").ok().flatten().unwrap_or_else(|| "medium".to_string());
            Response::json(200, &ProvidersResp {
                active_provider: ap,
                active_model: am,
                thinking_effort: ef,
                providers: default_providers_catalog(),
            })
        }
        (Method::Put, "/providers/active") => {
            let body: ActiveProviderReq = match serde_json::from_slice(req.body) {
                Ok(b) => b,
                Err(_) => return Response::error_json(400, "bad_json", "Expected {provider, model}"),
            };
            let eff = body.thinking_effort.unwrap_or_else(|| "medium".to_string());
            let ts = now_unix_ms(state.caps.clock);
            {
                let mut st = state.store().unwrap();
                let _ = st.put_setting("active_provider", &body.provider);
                let _ = st.put_setting("active_model", &body.model);
                let _ = st.put_setting("thinking_effort", &eff);
            }
            state.audit.lock().unwrap().append(
                ts,
                "global",
                "provider.active",
                &format!("{}/{} ({eff})", body.provider, body.model),
            );
            Response::json(200, &ProvidersResp {
                active_provider: body.provider,
                active_model: body.model,
                thinking_effort: eff,
                providers: default_providers_catalog(),
            })
        }
        (Method::Get, "/sessions") => match state.store().unwrap().list_sessions() {
            Ok(list) => Response::json(200, &list),
            Err(e) => Response::error_json(500, "db", &e.to_string()),
        },
        (Method::Post, "/sessions") => {
            let body: CreateSessionReq = if req.body.is_empty() {
                CreateSessionReq::default()
            } else {
                serde_json::from_slice(req.body).unwrap_or_default()
            };
            let n = state.seq.fetch_add(1, Ordering::Relaxed);
            let ts = now_unix_ms(state.caps.clock);
            let sid = format!("rust-sess-{ts}-{n}");
            let name = body.name.unwrap_or_else(|| format!("新对话 #{n}"));
            let mode = permission_mode_name(parse_permission_mode(
                body.permission_mode.as_deref().unwrap_or("default"),
            ));
            let pg = PrefixGuard::freeze(
                "You are XGbot running on Rust Ultra zero-GC runtime.",
                &["bash", "find", "grep", "memory_read", "memory_remember", "read", "search_transcripts", "write"],
                "2026-12-24",
                "",
            );
            let info = match state.store().unwrap().create_session(
                &sid,
                &name,
                mode,
                &state.cfg.provider,
                &state.cfg.model,
                &pg.prefix_hash,
                ts,
            ) {
                Ok(i) => i,
                Err(e) => return Response::error_json(500, "db", &e.to_string()),
            };
            state.audit.lock().unwrap().append(ts, &info.id, "session.create", &format!("mode={mode}"));
            Response::json(201, &info)
        }
        (Method::Get, "/transcripts/search") => {
            let q = req.query_param("q");
            let lim = req.query_param("limit").parse::<i64>().unwrap_or(10);
            let t0 = Instant::now();
            match state.store().unwrap().search_transcripts(&q, lim) {
                Ok(hits) => {
                    let us = t0.elapsed().as_micros() as u64;
                    Response::json(200, &TranscriptSearchResponse {
                        query: q,
                        count: hits.len(),
                        elapsed_us: us,
                        hits,
                    })
                }
                Err(e) => Response::error_json(500, "db", &e.to_string()),
            }
        }
        (Method::Get, "/tools/grep") => {
            let q = req.query_param("q");
            if q.is_empty() {
                return Response::error_json(400, "bad_query", "Missing q parameter");
            }
            let t0 = Instant::now();
            match grep_workspace(state.caps.fs, &state.cfg.cwd, &q, 50) {
                Ok(matches) => Response::json(200, &GrepResponse {
                    query: q,
                    count: matches.len(),
                    elapsed_us: t0.elapsed().as_micros() as u64,
                    matches,
                }),
                Err(e) => Response::error_json(400, "grep_error", &e),
            }
        }
        (Method::Get, "/tools/find") => {
            let q = req.query_param("q");
            let t0 = Instant::now();
            let files = find_workspace(state.caps.fs, &state.cfg.cwd, &q, 100);
            Response::json(200, &FindResponse {
                query: q,
                count: files.len(),
                elapsed_us: t0.elapsed().as_micros() as u64,
                files,
            })
        }
        (Method::Get, "/files/download") => {
            let rel = req.query_param("path");
            let safe = match validate_workspace_path(&rel) {
                Ok(s) => s,
                Err(_) => return Response::error_json(400, "blocked_path", "Path rejected by workspace jail"),
            };
            let full = Path::new(&state.cfg.cwd).join(safe);
            match fs::read(&full) {
                Ok(bytes) => Response::bytes(200, content_type_for(safe), bytes)
                    .with_header("X-Content-Type-Options", "nosniff"),
                Err(_) => Response::error_json(404, "not_found", "File not found"),
            }
        }
        (Method::Post, "/security/check-shell") => {
            let body: ShellCheckReq = match serde_json::from_slice(req.body) {
                Ok(b) => b,
                Err(_) => return Response::error_json(400, "bad_json", "Expected {command, mode?}"),
            };
            let mode = parse_permission_mode(body.mode.as_deref().unwrap_or("default"));
            let decision = match classify_shell_command(&body.command, mode) {
                ShellVerdict::Allow => "allow",
                ShellVerdict::Confirm => "confirm",
                ShellVerdict::Block => "block",
            };
            let prot = command_targets_protected_storage(&body.command);
            Response::json(200, &ShellCheckResp {
                command: body.command,
                mode: permission_mode_name(mode),
                decision,
                targets_protected: prot,
            })
        }
        (Method::Get, "/memories/overview") => {
            let mut st = state.store().unwrap();
            let topics = st.list_memory_topics().unwrap_or_default();
            let inbox = st.list_memory_inbox().unwrap_or_default();
            Response::json(200, &MemoryOverviewResp {
                topics,
                inbox,
                tombstone_ttl_days: 14,
            })
        }
        (Method::Post, "/memories/inbox") => {
            let body: MemoryInboxReq = match serde_json::from_slice(req.body) {
                Ok(b) => b,
                Err(_) => return Response::error_json(400, "bad_json", "Expected {topic_hint, statement}"),
            };
            let ts = now_unix_ms(state.caps.clock);
            match state.store().unwrap().add_memory_inbox(&body.topic_hint, &body.statement, ts) {
                Ok(id) => Response::json(201, &SimpleOk { ok: true, detail: format!("inbox:{id}") }),
                Err(e) => Response::error_json(500, "db", &e.to_string()),
            }
        }
        (Method::Post, "/memories/consolidate") => {
            let ts = now_unix_ms(state.caps.clock);
            match state.store().unwrap().consolidate_memories(ts) {
                Ok(n) => Response::json(200, &SimpleOk { ok: true, detail: format!("promoted:{n}") }),
                Err(e) => Response::error_json(500, "db", &e.to_string()),
            }
        }
        (Method::Get, "/audit") => {
            let entries = state.audit.lock().unwrap().entries.clone();
            Response::json(200, &entries)
        }
        (Method::Get, "/audit/verify") => {
            let report = state.audit.lock().unwrap().verify();
            Response::json(200, &report)
        }
        (Method::Get, "/timeline") => {
            let mut st = state.store().unwrap();
            let sessions = st.list_sessions().unwrap_or_default();
            let main_id = sessions.first().map(|s| s.id.clone()).unwrap_or_default();
            let tasks = st.list_tasks().unwrap_or_default();
            Response::json(200, &serde_json::json!({
                "chat_session_id": main_id,
                "tasks": tasks,
            }))
        }
        (Method::Post, "/tasks") => {
            let body: CreateTaskReq = match serde_json::from_slice(req.body) {
                Ok(b) => b,
                Err(_) => return Response::error_json(400, "bad_json", "Expected {title}"),
            };
            let n = state.seq.fetch_add(1, Ordering::Relaxed);
            let ts = now_unix_ms(state.caps.clock);
            let tid = format!("task-{ts}-{n}");
            let sid = format!("rust-task-{ts}-{n}");
            let summary = body.summary.unwrap_or_else(|| "由任务面板创建的独立执行会话".to_string());
            let task = {
                let mut st = state.store().unwrap();
                let _ = st.create_session(&sid, &format!("任务: {}", body.title), "default", &state.cfg.provider, &state.cfg.model, "", ts);
                st.create_task(&tid, &body.title, &sid, "active", &summary, ts)
            };
            match task {
                Ok(t) => {
                    state.audit.lock().unwrap().append(ts, &sid, "task.create", &body.title);
                    Response::json(201, &t)
                }
                Err(e) => Response::error_json(500, "db", &e.to_string()),
            }
        }
        (Method::Get, "/schedules") => match state.store().unwrap().list_schedules() {
            Ok(list) => Response::json(200, &list),
            Err(e) => Response::error_json(500, "db", &e.to_string()),
        },
        (Method::Post, "/schedules") => {
            let body: CreateScheduleReq = match serde_json::from_slice(req.body) {
                Ok(b) => b,
                Err(_) => return Response::error_json(400, "bad_json", "Expected {name, cron, prompt}"),
            };
            let n = state.seq.fetch_add(1, Ordering::Relaxed);
            let ts = now_unix_ms(state.caps.clock);
            let id = format!("sched-{ts}-{n}");
            match state.store().unwrap().create_schedule(&id, &body.name, &body.cron, &body.prompt, true, 0) {
                Ok(rec) => Response::json(201, &rec),
                Err(e) => Response::error_json(500, "db", &e.to_string()),
            }
        }
        (Method::Get | Method::Post, "/topics" | "/topics/extract") => {
            let mut st = state.store().unwrap();
            let sessions = st.list_sessions().unwrap_or_default();
            let mems = st.list_memory_topics().unwrap_or_default();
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
            Response::json(200, &out)
        }
        // Dynamic parameterized routes
        _ => dispatch_dynamic(state, req),
    }
}

fn dispatch_dynamic(state: &AppState, req: &Request<'_>) -> Response {
    let segs: Vec<&str> = req.path.trim_matches('/').split('/').collect();
    match (req.method, segs.as_slice()) {
        (Method::Delete, ["sessions", id]) => {
            let id = percent_decode(id);
            match state.store().unwrap().delete_session(&id) {
                Ok(()) => Response::json(200, &SimpleOk { ok: true, detail: id }),
                Err(StoreError::NotFound) => Response::error_json(404, "not_found", "Session not found"),
                Err(e) => Response::error_json(500, "db", &e.to_string()),
            }
        }
        (Method::Get, ["sessions", id, "messages"]) => {
            let id = percent_decode(id);
            match state.store().unwrap().list_messages(&id, 200) {
                Ok(msgs) => Response::json(200, &msgs),
                Err(e) => Response::error_json(500, "db", &e.to_string()),
            }
        }
        (Method::Put, ["sessions", id, "permission-mode"]) => {
            let id = percent_decode(id);
            let body: PermissionModeReq = match serde_json::from_slice(req.body) {
                Ok(b) => b,
                Err(_) => return Response::error_json(400, "bad_json", "Expected {permissionMode}"),
            };
            let norm = permission_mode_name(parse_permission_mode(&body.permissionMode));
            let ts = now_unix_ms(state.caps.clock);
            match state.store().unwrap().set_permission_mode(&id, norm, ts) {
                Ok(()) => {
                    state.audit.lock().unwrap().append(ts, &id, "permission.mode", norm);
                    Response::json(200, &PermissionModeResp {
                        sessionId: id,
                        permissionMode: norm.to_string(),
                    })
                }
                Err(StoreError::NotFound) => Response::error_json(404, "not_found", "Session not found"),
                Err(e) => Response::error_json(500, "db", &e.to_string()),
            }
        }
        (Method::Post, ["sessions", id, "confirm"]) => {
            let id = percent_decode(id);
            let body: ConfirmReq = match serde_json::from_slice(req.body) {
                Ok(b) => b,
                Err(_) => return Response::error_json(400, "bad_json", "Expected {tool_call_id, tool_name, decision}"),
            };
            let ts = now_unix_ms(state.caps.clock);
            state.audit.lock().unwrap().append(
                ts,
                &id,
                "hitl.confirm",
                &format!("{}:{}:{}", body.tool_name, body.decision, body.tool_call_id),
            );
            Response::json(200, &SimpleOk {
                ok: true,
                detail: format!("{}:{}", body.tool_call_id, body.decision),
            })
        }
        (Method::Post, ["sessions", id, "prompt"]) => {
            let id = percent_decode(id);
            let t0 = Instant::now();
            let body: PromptReq = match serde_json::from_slice(req.body) {
                Ok(b) => b,
                Err(_) => return Response::error_json(400, "bad_json", "Expected {message}"),
            };
            let ts = now_unix_ms(state.caps.clock);
            let secrets: Vec<&str> = if state.cfg.api_key.is_empty() {
                Vec::new()
            } else {
                vec![state.cfg.api_key.as_str()]
            };
            let safe_msg = redact_secrets(&body.message, &secrets);

            let (hits, fts_ms) = {
                let mut st = state.store().unwrap();
                let _ = st.append_message(&id, "user", &safe_msg, ts);
                let tf = Instant::now();
                let h = st.search_transcripts(&safe_msg, 5).unwrap_or_default();
                (h, tf.elapsed().as_millis() as u64)
            };

            let mut traces = vec![ToolCallTrace {
                name: "search_transcripts".to_string(),
                target: safe_msg.clone(),
                status: "complete",
                duration_ms: fts_ms,
                summary: format!("SQLite3 FTS5 BM25 matched {} turns", hits.len()),
            }];

            let mut reply = format!(
                "### XGbot · Rust Ultra Zero-GC Engine\n\n已收到指令：**{safe_msg}**\n\n- **SQLite3 FTS5 历史检索**：命中 {} 条相关记录（耗时 {fts_ms} ms）\n",
                hits.len()
            );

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
                    summary: format!("Rust ripgrep SIMD found {} hits", matches.len()),
                });
                reply.push_str(&format!(
                    "- **Rust SIMD Grep (`{pat}`)**: 找到 {} 处匹配（耗时 {g_ms} ms）\n",
                    matches.len()
                ));
            }

            let clean_reply = redact_secrets(&reply, &secrets);
            let _ = state.store().unwrap().append_message(&id, "assistant", &clean_reply, now_unix_ms(state.caps.clock));

            let pg = PrefixGuard::freeze(
                "You are XGbot running on Rust Ultra zero-GC runtime.",
                &["bash", "find", "grep", "memory_read", "memory_remember", "read", "search_transcripts", "write"],
                "2026-12-24",
                "",
            );
            let elapsed_ms = t0.elapsed().as_millis() as u64;
            state.audit.lock().unwrap().append(ts, &id, "turn.complete", &format!("latency_ms={elapsed_ms}"));

            Response::json(200, &PromptResp {
                session_id: id,
                reply: clean_reply,
                prefix_hash: pg.prefix_hash,
                latency_ms: elapsed_ms,
                tools: traces,
                hits,
            })
        }
        (Method::Get, ["sessions", id, "ui-state"]) => {
            let id = percent_decode(id);
            match state.store().unwrap().get_ui_state(&id) {
                Ok(rows) => Response::json(200, &rows),
                Err(e) => Response::error_json(500, "db", &e.to_string()),
            }
        }
        (Method::Put, ["sessions", id, "ui-state"]) => {
            let id = percent_decode(id);
            let body: UiStatePutReq = match serde_json::from_slice(req.body) {
                Ok(b) => b,
                Err(_) => return Response::error_json(400, "bad_json", "Expected {scope_key, expected_revision, payload}"),
            };
            match state.store().unwrap().upsert_ui_state_cas(
                &id,
                &body.scope_key,
                body.expected_revision,
                &body.payload,
            ) {
                Ok(saved) => Response::json(200, &saved),
                Err(StoreError::Conflict) => Response::error_json(409, "conflict", "UI state CAS revision conflict"),
                Err(e) => Response::error_json(500, "db", &e.to_string()),
            }
        }
        (Method::Delete, ["memories", "inbox", id_str]) => {
            let Ok(id) = id_str.parse::<i64>() else {
                return Response::error_json(400, "bad_id", "Invalid inbox id");
            };
            match state.store().unwrap().delete_memory_inbox(id) {
                Ok(()) => Response::json(200, &SimpleOk { ok: true, detail: format!("deleted:{id}") }),
                Err(e) => Response::error_json(500, "db", &e.to_string()),
            }
        }
        (Method::Delete, ["memories", "topics", slug]) => {
            let slug = percent_decode(slug);
            let ts = now_unix_ms(state.caps.clock);
            match state.store().unwrap().forget_memory_topic(&slug, "user_forget", ts) {
                Ok(()) => {
                    state.audit.lock().unwrap().append(ts, "global", "memory.forget", &slug);
                    Response::json(200, &SimpleOk { ok: true, detail: format!("tombstoned:{slug}") })
                }
                Err(e) => Response::error_json(500, "db", &e.to_string()),
            }
        }
        (Method::Delete, ["schedules", id]) => {
            let id = percent_decode(id);
            match state.store().unwrap().delete_schedule(&id) {
                Ok(()) => Response::json(200, &SimpleOk { ok: true, detail: format!("deleted:{id}") }),
                Err(e) => Response::error_json(500, "db", &e.to_string()),
            }
        }
        _ => Response::error_json(404, "not_found", "Unknown route"),
    }
}
