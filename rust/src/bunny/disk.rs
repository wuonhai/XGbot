//! Hybrid `.xgbot/bunny/` Markdown + JSON Persistence Layer.
//!
//! Mirrors MiniMax Bunny's human-readable, auditable file architecture alongside SQLite WAL:
//! - `spaces/<slug>/brief.md`: Fixed 7-section brief with fenced-code-aware parser,
//!   12-hex SHA-256 optimistic concurrency revision, 12,000-char soft tidy -> `context-archive.md`,
//!   and 32,000-char hard cap.
//! - `spaces/<slug>/meta.json`: Machine-readable space metadata & revision.
//! - `memory/memory.md` (4 categories: 画像/倾向/做法/去处, 5,000-token cap -> `archived.md`),
//!   `memory/daily/YYYY-MM-DD.md` (3-layer 现象/触发/期待 + 出处), `memory/forgotten.md`.
//! - `skills/candidates/<slug>.md`: Repeated-workflow (>2×) `SKILL.md` candidate drafts.
//! - All writes are atomic (`write .tmp -> fs::rename`) so partial crashes never corrupt Markdown.

use crate::audit::sha256_hex;
use crate::store::normalize_slug;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub const BRIEF_SOFT_LIMIT_CHARS: usize = 12_000;
pub const BRIEF_HARD_LIMIT_CHARS: usize = 32_000;
pub const MAX_MEMORY_TOKENS: usize = 5_000;
pub const LATEST_PROGRESS_MAX_CHARS: usize = 30;
pub const SUGGESTION_LINE_MAX_CHARS: usize = 30;
pub const SUGGESTION_MAX_LINES: usize = 2;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(1);

/// The 7 fixed sections of a Bunny Item Space brief (matching MiniMax Bunny's `spaces/<id>/context.md`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BriefSection {
    LatestProgress,   // ## 最新进展 (locked, <= 30 chars)
    NextSuggestion,   // ## 推进建议 (locked, <= 2 x 30 chars)
    Conventions,      // ## 约定 (locked rules injected into every worker!)
    Decided,          // ## 已定事项 (compressible)
    Progress,         // ## 进展 (compressible)
    OpenQuestions,    // ## 待定问题 (locked)
    NextSteps,        // ## 下一步 (compressible)
}

impl BriefSection {
    pub const ALL: [BriefSection; 7] = [
        Self::LatestProgress,
        Self::NextSuggestion,
        Self::Conventions,
        Self::Decided,
        Self::Progress,
        Self::OpenQuestions,
        Self::NextSteps,
    ];

    #[inline]
    pub const fn heading(self) -> &'static str {
        match self {
            Self::LatestProgress => "最新进展",
            Self::NextSuggestion => "推进建议",
            Self::Conventions => "约定",
            Self::Decided => "已定事项",
            Self::Progress => "进展",
            Self::OpenQuestions => "待定问题",
            Self::NextSteps => "下一步",
        }
    }

    #[inline]
    pub const fn key(self) -> &'static str {
        match self {
            Self::LatestProgress => "latest_progress",
            Self::NextSuggestion => "next_suggestion",
            Self::Conventions => "conventions",
            Self::Decided => "decided",
            Self::Progress => "progress",
            Self::OpenQuestions => "open_questions",
            Self::NextSteps => "next_steps",
        }
    }

    #[inline]
    pub const fn is_locked(self) -> bool {
        matches!(
            self,
            Self::LatestProgress
                | Self::NextSuggestion
                | Self::Conventions
                | Self::OpenQuestions
        )
    }

    pub fn from_heading_or_key(raw: &str) -> Option<Self> {
        let s = raw.trim();
        for sec in Self::ALL {
            if s == sec.heading() || s.eq_ignore_ascii_case(sec.key()) {
                return Some(sec);
            }
        }
        None
    }
}

/// Structured 7-section Item Space brief with optimistic concurrency revision.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpaceBrief {
    pub latest_progress: String,
    pub next_suggestion: String,
    pub conventions: String,
    pub decided: String,
    pub progress: String,
    pub open_questions: String,
    pub next_steps: String,
}

impl Default for SpaceBrief {
    fn default() -> Self {
        Self {
            latest_progress: "已初始化工作线".to_string(),
            next_suggestion: "补充核心约定与首批目标".to_string(),
            conventions: "- 未经确认不改写核心接口契约".to_string(),
            decided: String::new(),
            progress: String::new(),
            open_questions: String::new(),
            next_steps: String::new(),
        }
    }
}

impl SpaceBrief {
    pub fn get(&self, sec: BriefSection) -> &str {
        match sec {
            BriefSection::LatestProgress => &self.latest_progress,
            BriefSection::NextSuggestion => &self.next_suggestion,
            BriefSection::Conventions => &self.conventions,
            BriefSection::Decided => &self.decided,
            BriefSection::Progress => &self.progress,
            BriefSection::OpenQuestions => &self.open_questions,
            BriefSection::NextSteps => &self.next_steps,
        }
    }

    pub fn set(&mut self, sec: BriefSection, val: String) {
        match sec {
            BriefSection::LatestProgress => {
                self.latest_progress = clamp_chars(val.trim(), LATEST_PROGRESS_MAX_CHARS);
            }
            BriefSection::NextSuggestion => {
                let lines: Vec<String> = val
                    .lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .take(SUGGESTION_MAX_LINES)
                    .map(|l| clamp_chars(l, SUGGESTION_LINE_MAX_CHARS))
                    .collect();
                self.next_suggestion = lines.join("\n");
            }
            BriefSection::Conventions => self.conventions = val.trim().to_string(),
            BriefSection::Decided => self.decided = val.trim().to_string(),
            BriefSection::Progress => self.progress = val.trim().to_string(),
            BriefSection::OpenQuestions => self.open_questions = val.trim().to_string(),
            BriefSection::NextSteps => self.next_steps = val.trim().to_string(),
        }
    }

    /// Renders canonical 7-section Markdown.
    pub fn to_markdown(&self) -> String {
        let mut out = String::with_capacity(1024);
        for (i, sec) in BriefSection::ALL.iter().enumerate() {
            if i > 0 {
                out.push('\n');
            }
            out.push_str("## ");
            out.push_str(sec.heading());
            out.push('\n');
            let body = self.get(*sec).trim();
            if !body.is_empty() {
                out.push_str(body);
                out.push('\n');
            }
        }
        out
    }

    /// Computes optimistic concurrency revision (`sha256(canonical_markdown)[..12]`).
    pub fn revision(&self) -> String {
        let md = self.to_markdown();
        sha256_hex(md.as_bytes())[..12].to_string()
    }

    /// Total rendered character count (for soft/hard cap enforcement).
    pub fn char_len(&self) -> usize {
        self.to_markdown().chars().count()
    }

    /// Fenced-code-aware parser: ignores `## ` headers inside triple-backtick (` ``` `) or tilde (`~~~`) fences!
    pub fn from_markdown(md: &str) -> Self {
        let mut brief = SpaceBrief {
            latest_progress: String::new(),
            next_suggestion: String::new(),
            conventions: String::new(),
            decided: String::new(),
            progress: String::new(),
            open_questions: String::new(),
            next_steps: String::new(),
        };
        let mut cur: Option<BriefSection> = None;
        let mut bufs: BTreeMap<&'static str, String> = BTreeMap::new();
        let mut in_fence: Option<char> = None;

        for line in md.lines() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("```") {
                in_fence = match in_fence {
                    Some('`') => None,
                    Some(other) => Some(other),
                    None => Some('`'),
                };
            } else if trimmed.starts_with("~~~") {
                in_fence = match in_fence {
                    Some('~') => None,
                    Some(other) => Some(other),
                    None => Some('~'),
                };
            }

            if in_fence.is_none() {
                if let Some(heading) = line.strip_prefix("## ") {
                    if let Some(sec) = BriefSection::from_heading_or_key(heading) {
                        cur = Some(sec);
                        continue;
                    }
                }
            }

            if let Some(sec) = cur {
                let entry = bufs.entry(sec.key()).or_default();
                if !entry.is_empty() {
                    entry.push('\n');
                }
                entry.push_str(line);
            }
        }

        for sec in BriefSection::ALL {
            if let Some(body) = bufs.remove(sec.key()) {
                brief.set(sec, body);
            }
        }
        brief
    }

    /// Enforces 12,000-char soft tidy and 32,000-char hard cap.
    /// Archives oldest lines from compressible sections (`progress`, `decided`, `next_steps`)
    /// while NEVER touching locked sections (`latest_progress`, `next_suggestion`, `conventions`, `open_questions`)!
    /// Returns `Some(archived_markdown)` if trimming occurred.
    pub fn tidy_if_needed(&mut self) -> Option<String> {
        let total = self.char_len();
        if total <= BRIEF_SOFT_LIMIT_CHARS {
            return None;
        }
        let target = BRIEF_SOFT_LIMIT_CHARS * 80 / 100; // Trim down to ~9,600 chars for headroom
        let mut archived = String::new();
        let compressible = [
            BriefSection::Progress,
            BriefSection::Decided,
            BriefSection::NextSteps,
        ];
        for sec in compressible {
            if self.char_len() <= target {
                break;
            }
            let body = self.get(sec).to_string();
            let lines: Vec<&str> = body.lines().collect();
            if lines.len() <= 2 {
                continue;
            }
            let cut = lines.len() / 2;
            archived.push_str(&format!("\n### 归档自 [{}]\n", sec.heading()));
            for l in &lines[..cut] {
                archived.push_str(l);
                archived.push('\n');
            }
            let kept = lines[cut..].join("\n");
            self.set(sec, kept);
        }
        // Hard-cap guarantee (32k chars) if any single compressible section was a giant line
        if self.char_len() > BRIEF_HARD_LIMIT_CHARS {
            for sec in compressible {
                let b = self.get(sec).to_string();
                if b.chars().count() > 4000 {
                    let tail: String = b
                        .chars()
                        .rev()
                        .take(3500)
                        .collect::<String>()
                        .chars()
                        .rev()
                        .collect();
                    archived.push_str(&format!("\n### 硬上限归档 [{}]\n{b}\n", sec.heading()));
                    self.set(sec, format!("...(早期内容已归档)\n{tail}"));
                }
            }
        }
        if archived.is_empty() {
            None
        } else {
            Some(archived)
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SpaceMetaDisk {
    pub id: String,
    pub slug: String,
    pub title: String,
    pub revision: String,
    pub status: String,
    pub updated_ms: i64,
    pub archive_count: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryCategory {
    Profile,    // 画像
    Preference, // 倾向
    Practice,   // 做法
    Location,   // 去处
}

impl MemoryCategory {
    pub const fn heading(self) -> &'static str {
        match self {
            Self::Profile => "画像",
            Self::Preference => "倾向",
            Self::Practice => "做法",
            Self::Location => "去处",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MemoryEntryDisk {
    pub id: String,
    pub category: MemoryCategory,
    pub content: String,
    pub active: bool, // only `有效` entries are injected
    pub updated_ms: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DailyObservation {
    pub date: String,       // YYYY-MM-DD
    pub phenomenon: String, // 现象
    pub trigger: String,    // 触发
    pub expectation: String,// 期待
    pub source: String,     // 出处
}

/// Manages `.xgbot/bunny/` hybrid Markdown & JSON persistence on disk.
#[derive(Clone, Debug)]
pub struct BunnyDisk {
    root: PathBuf,
}

impl BunnyDisk {
    pub fn new(workspace_root: impl AsRef<Path>) -> Self {
        Self {
            root: workspace_root.as_ref().join(".xgbot").join("bunny"),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn ensure_dirs(&self) -> std::io::Result<()> {
        fs::create_dir_all(self.root.join("spaces"))?;
        fs::create_dir_all(self.root.join("memory").join("daily"))?;
        fs::create_dir_all(self.root.join("skills").join("candidates"))?;
        Ok(())
    }

    pub fn space_dir(&self, slug: &str) -> PathBuf {
        self.root.join("spaces").join(normalize_slug(slug))
    }

    /// Persists `brief.md`, `meta.json`, and appends any overflow to `context-archive.md` atomically.
    pub fn write_space(
        &self,
        meta: &SpaceMetaDisk,
        brief: &SpaceBrief,
        archived_chunk: Option<&str>,
    ) -> std::io::Result<()> {
        let dir = self.space_dir(&meta.slug);
        fs::create_dir_all(&dir)?;
        atomic_write(&dir.join("brief.md"), brief.to_markdown().as_bytes())?;
        let meta_json = serde_json::to_string_pretty(meta)
            .unwrap_or_else(|_| "{}".to_string());
        atomic_write(&dir.join("meta.json"), meta_json.as_bytes())?;
        if let Some(chunk) = archived_chunk {
            let arch_path = dir.join("context-archive.md");
            let mut existing = fs::read_to_string(&arch_path).unwrap_or_default();
            existing.push_str(&format!("\n<!-- archived_ms={} -->\n{chunk}\n", meta.updated_ms));
            atomic_write(&arch_path, existing.as_bytes())?;
        }
        Ok(())
    }

    pub fn read_space_brief(&self, slug: &str) -> Option<SpaceBrief> {
        let path = self.space_dir(slug).join("brief.md");
        let md = fs::read_to_string(path).ok()?;
        Some(SpaceBrief::from_markdown(&md))
    }

    /// Writes `memory/memory.md` (capped at `MAX_MEMORY_TOKENS`, overflowing oldest entries into `memory/archived.md`).
    pub fn sync_memory_markdown(&self, entries: &[MemoryEntryDisk]) -> std::io::Result<(usize, usize)> {
        self.ensure_dirs()?;
        let mut kept_md = String::from("# XGbot Bunny Long-Term Memory\n\n");
        let mut arch_md = String::new();
        let mut est_tokens = 12usize;
        let mut kept_count = 0usize;
        let mut archived_count = 0usize;

        for cat in [
            MemoryCategory::Profile,
            MemoryCategory::Preference,
            MemoryCategory::Practice,
            MemoryCategory::Location,
        ] {
            kept_md.push_str(&format!("## {}\n", cat.heading()));
            for e in entries.iter().filter(|x| x.category == cat) {
                let status = if e.active { "有效" } else { "已失效" };
                let line = format!("- [{status}] {} (id:{})\n", e.content.trim(), e.id);
                let line_toks = estimate_tokens_fast(&line);
                if e.active && est_tokens + line_toks <= MAX_MEMORY_TOKENS {
                    kept_md.push_str(&line);
                    est_tokens += line_toks;
                    kept_count += 1;
                } else {
                    arch_md.push_str(&format!("- [{}] {line}", cat.heading()));
                    archived_count += 1;
                }
            }
            kept_md.push('\n');
        }

        atomic_write(&self.root.join("memory").join("memory.md"), kept_md.as_bytes())?;
        if !arch_md.is_empty() {
            atomic_write(&self.root.join("memory").join("archived.md"), arch_md.as_bytes())?;
        }
        Ok((kept_count, archived_count))
    }

    /// Appends a 3-layer daily observation (`现象`/`触发`/`期待` + `出处`) into `memory/daily/YYYY-MM-DD.md`.
    pub fn append_daily_observation(&self, obs: &DailyObservation) -> std::io::Result<PathBuf> {
        self.ensure_dirs()?;
        let safe_date: String = obs
            .date
            .chars()
            .filter(|c| c.is_ascii_digit() || *c == '-')
            .take(10)
            .collect();
        let fname = if safe_date.len() == 10 {
            format!("{safe_date}.md")
        } else {
            "2026-12-25.md".to_string()
        };
        let path = self.root.join("memory").join("daily").join(fname);
        let mut content = fs::read_to_string(&path).unwrap_or_else(|_| {
            format!("# Daily Observations ({})\n\n", obs.date)
        });
        content.push_str(&format!(
            "### 观察记录\n- **现象**：{}\n- **触发**：{}\n- **期待**：{}\n- **出处**：{}\n\n",
            obs.phenomenon.trim(),
            obs.trigger.trim(),
            obs.expectation.trim(),
            obs.source.trim()
        ));
        atomic_write(&path, content.as_bytes())?;
        Ok(path)
    }

    /// Mirrors forgotten tombstone slugs into `memory/forgotten.md`.
    pub fn append_forgotten(&self, slug: &str, reason: &str, expires_ms: i64) -> std::io::Result<()> {
        self.ensure_dirs()?;
        let path = self.root.join("memory").join("forgotten.md");
        let mut content = fs::read_to_string(&path)
            .unwrap_or_else(|_| "# Forgotten Tombstones (14-Day Anti-Resurrection)\n\n".to_string());
        content.push_str(&format!("- `{slug}` — {reason} (expires_ms={expires_ms})\n"));
        atomic_write(&path, content.as_bytes())
    }

    /// Writes a repeated-workflow (>2×) `SKILL.md` candidate draft into `skills/candidates/<slug>.md`.
    pub fn write_skill_candidate_draft(
        &self,
        slug: &str,
        title: &str,
        trigger_pattern: &str,
        steps: &[String],
        occurrences: u32,
    ) -> std::io::Result<PathBuf> {
        self.ensure_dirs()?;
        let safe_slug = normalize_slug(slug);
        let path = self
            .root
            .join("skills")
            .join("candidates")
            .join(format!("{safe_slug}.md"));
        let mut md = format!(
            "---\nname: {safe_slug}\ndescription: {title} (detected {occurrences}x repeated workflow)\nstatus: candidate\n---\n\n# {title}\n\n## 触发条件\n{trigger_pattern}\n\n## 标准步骤\n"
        );
        for (i, step) in steps.iter().enumerate() {
            md.push_str(&format!("{}. {}\n", i + 1, step.trim()));
        }
        atomic_write(&path, md.as_bytes())?;
        Ok(path)
    }
}

/// Atomic file write: writes to `.tmp.<pid>.<seq>` in the same directory then `fs::rename`.
pub fn atomic_write(target: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let tmp_name = format!(
        ".{}.tmp.{pid}.{seq}",
        target
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("file")
    );
    let tmp_path = target.with_file_name(tmp_name);
    fs::write(&tmp_path, bytes)?;
    fs::rename(&tmp_path, target)?;
    Ok(())
}

#[inline]
pub fn clamp_chars(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i >= max_chars {
            break;
        }
        out.push(ch);
    }
    out
}

/// Fast CJK-aware token estimator (no heap allocs): CJK ~ 1.5 chars/token, ASCII ~ 4 chars/token.
#[inline]
pub fn estimate_tokens_fast(text: &str) -> usize {
    let mut cjk = 0usize;
    let mut ascii = 0usize;
    for ch in text.chars() {
        if ch.is_ascii() {
            ascii += 1;
        } else {
            cjk += 1;
        }
    }
    ((cjk * 2 + 2) / 3) + ((ascii + 3) / 4)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brief_parser_ignores_headings_inside_fenced_code_blocks() {
        let md = "\
## 最新进展
完成 Tokio 架构迁移
## 推进建议
运行压测对比基线
验证 Astryx 面板
## 约定
- 禁止在热路径使用 Arc<Mutex<Node>>
```markdown
## 进展
这行在代码块里，绝不能污染真实进展段落！
```
## 已定事项
- 采用 Vec 代数竞技场
## 进展
真实进展：已落地 arena.rs
## 待定问题
- 是否开启 HTTP/2 推送？
## 下一步
接入双步验收
";
        let parsed = SpaceBrief::from_markdown(md);
        assert_eq!(parsed.latest_progress, "完成 Tokio 架构迁移");
        assert!(parsed.conventions.contains("这行在代码块里"));
        assert_eq!(parsed.progress, "真实进展：已落地 arena.rs");
        assert_eq!(parsed.revision().len(), 12);
        // Round-trip revision stability
        let md2 = parsed.to_markdown();
        assert_eq!(SpaceBrief::from_markdown(&md2).revision(), parsed.revision());
    }

    #[test]
    fn brief_soft_tidy_archives_compressible_but_preserves_locked_sections() {
        let mut brief = SpaceBrief::default();
        brief.set(BriefSection::Conventions, "- 锁定规则：不可丢失".into());
        brief.set(BriefSection::OpenQuestions, "- 锁定问题：不可压缩".into());
        let big_progress = (0..450)
            .map(|i| format!("- 进展条目 #{i}: 完成阶段验证并记录性能指标 delta={i}ms"))
            .collect::<Vec<_>>()
            .join("\n");
        brief.set(BriefSection::Progress, big_progress);
        assert!(brief.char_len() > BRIEF_SOFT_LIMIT_CHARS);

        let archived = brief.tidy_if_needed();
        assert!(archived.is_some());
        assert!(brief.char_len() <= BRIEF_SOFT_LIMIT_CHARS);
        assert_eq!(brief.conventions, "- 锁定规则：不可丢失");
        assert_eq!(brief.open_questions, "- 锁定问题：不可压缩");
    }
}
