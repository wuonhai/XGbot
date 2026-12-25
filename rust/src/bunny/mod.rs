//! Internalized MiniMax Bunny Persistence & Human-Attention Harness for XGbot.
//!
//! Combines:
//! - [`disk`]: Hybrid `.xgbot/bunny/` Markdown persistence (7-section Space brief, memory.md, daily, SKILL.md drafts)
//! - [`compaction`]: Early 60% soft compaction, 95% hard line, 256 KiB tool watermark, 6-share rebuild budget
//! - [`retrieval`]: Dual-column CJK FTS5, time-decayed BM25, zero-token rare-word precheck, `conversation_read(around=3)`
//! - [`acceptance`]: Two-step verification, anti-injection backwards fenced-JSON parser, <450-char L2 pyramid reports
//! - [`actor`]: Single-owner Tokio `BunnyActor` owning flat generational `Vec<Slot<T>>` arenas (zero `Arc<Mutex<Node>>`!)
//! - [`llm`]: Real async Tokio + `hyper-tls` streaming client (OpenAI / DeepSeek / MiniMax / Anthropic)

pub mod acceptance;
pub mod actor;
pub mod compaction;
pub mod disk;
pub mod llm;
pub mod retrieval;
