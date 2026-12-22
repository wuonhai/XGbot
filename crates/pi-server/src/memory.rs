//! Optional workspace memory. The live values, revisions and replay receipts
//! share one atomic snapshot protected by a workspace writer lock.
use crate::{ContextNote, Extension, ServerConfig, ServerError, SessionHooks, StepContext};
use pi_ai::now_millis;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const AUTO_TTL: u64 = 90 * 86_400_000;

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Memory {
    pub key: String,
    pub value: String,
    pub revision: u64,
    pub updated_at: u64,
    pub expires_at: Option<u64>,
    pub source: String,
    pub session_id: Option<String>,
    pub turn: Option<u64>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Plan {
    key: String,
    value: Option<String>,
    expected: u64,
    automatic: bool,
    #[serde(default)]
    cancelled: bool,
}

impl Plan {
    /// A delivered user command may amend this plan but cannot introduce a new
    /// key or silently rebase the original optimistic concurrency check.
    pub(crate) fn revised(&self, user: &str) -> Option<Self> {
        let text = user.trim().trim_end_matches(['。', '!', '！']).trim();
        let cmd = text
            .strip_prefix('请')
            .unwrap_or(text)
            .trim()
            .to_lowercase();
        let withdraw_key = [
            "不要保存",
            "不要记住",
            "别记住",
            "do not remember ",
            "don't remember ",
        ]
        .iter()
        .filter_map(|p| cmd.strip_prefix(p))
        .any(|key| memory_key(key.trim_start_matches([' ', ':', '：'])) == self.key);
        if withdraw_key
            || matches!(
                cmd.as_str(),
                "取消本次保存"
                    | "取消本次记忆"
                    | "不要保存"
                    | "别记住"
                    | "不要记住"
                    | "cancel this save"
                    | "do not remember"
                    | "don't remember"
            )
        {
            return Some(Self {
                cancelled: true,
                value: None,
                ..self.clone()
            });
        }
        if !["更正", "忘记", "correct ", "forget "]
            .iter()
            .any(|p| cmd.starts_with(p))
        {
            return None;
        }
        let (key, value, automatic) = extract(text)?;
        if automatic || key != self.key {
            return None;
        }
        Some(Self {
            value,
            automatic: false,
            cancelled: false,
            ..self.clone()
        })
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Receipt {
    turn: u64,
    outcome: String,
}

#[derive(Clone, Serialize, Deserialize)]
struct Index {
    version: u32,
    id: String,
    cwd: PathBuf,
    revision: u64,
    // Keep the digest and revision even after removing the original key and value.
    versions: BTreeMap<String, u64>,
    entries: BTreeMap<String, Memory>,
    receipts: BTreeMap<String, Receipt>,
}

struct Store {
    path: PathBuf,
    _lock: File,
    index: Mutex<Index>,
}

#[derive(Clone)]
pub struct MemoryStore(Arc<Store>);

fn error(e: impl std::fmt::Display) -> ServerError {
    ServerError::Internal(format!("Workspace memory: {e}"))
}

fn digest(key: &str) -> String {
    format!("{:x}", Sha256::digest(key.as_bytes()))
}

fn save(path: &Path, index: &Index) -> Result<(), ServerError> {
    let dir = path.parent().expect("memory directory");
    let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(error)?;
    serde_json::to_writer(tmp.as_file_mut(), index).map_err(error)?;
    tmp.as_file().sync_all().map_err(error)?;
    tmp.persist(path).map_err(error)?;
    #[cfg(unix)]
    File::open(dir)
        .and_then(|dir| dir.sync_all())
        .map_err(error)?;
    Ok(())
}

impl Index {
    fn version_of(&self, key: &str) -> u64 {
        self.versions.get(&digest(key)).copied().unwrap_or_default()
    }
    fn purge(&mut self, now: u64) {
        self.entries
            .retain(|_, m| m.expires_at.is_none_or(|until| now < until));
    }
    fn apply(&mut self, plan: &Plan, now: u64, origin: Option<(&str, u64)>) -> &'static str {
        if plan.cancelled {
            return "cancelled";
        }
        if self.version_of(&plan.key) != plan.expected {
            return "conflict";
        }
        if let (Some(entry), Some(value)) = (self.entries.get(&plan.key), &plan.value) {
            if plan.automatic && entry.source != "automatic" {
                return "protected";
            }
            if entry.value == *value && (plan.automatic || entry.source != "automatic") {
                return "unchanged";
            }
        }
        self.revision += 1;
        self.versions.insert(digest(&plan.key), self.revision);
        let Some(value) = &plan.value else {
            self.entries.remove(&plan.key);
            return "forgotten";
        };
        let source = if plan.automatic {
            "automatic"
        } else if origin.is_some() {
            "explicit"
        } else {
            "manual"
        };
        let old = self.entries.insert(
            plan.key.clone(),
            Memory {
                key: plan.key.clone(),
                value: value.clone(),
                revision: self.revision,
                updated_at: now,
                expires_at: plan.automatic.then_some(now + AUTO_TTL),
                source: source.into(),
                session_id: origin.map(|(s, _)| s.into()),
                turn: origin.map(|(_, t)| t),
            },
        );
        if old.is_some() {
            "corrected"
        } else {
            "stored"
        }
    }
}

impl MemoryStore {
    pub(crate) fn open(config: &ServerConfig) -> Result<Self, ServerError> {
        let cwd = config.cwd.canonicalize().map_err(error)?;
        let dir = &config.sessions_dir;
        std::fs::create_dir_all(dir).map_err(error)?;
        let path = dir.join("memory.json");
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join("memory.lock"))
            .map_err(error)?;
        lock.try_lock()
            .map_err(|_| ServerError::Conflict("Memory store already in use".into()))?;
        let mut index: Index = match File::open(&path) {
            Ok(file) => serde_json::from_reader(file).map_err(error)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let fresh = Index {
                    version: 1,
                    id: uuid::Uuid::new_v4().to_string(),
                    cwd: cwd.clone(),
                    revision: 0,
                    versions: BTreeMap::new(),
                    entries: BTreeMap::new(),
                    receipts: BTreeMap::new(),
                };
                save(&path, &fresh)?;
                fresh
            }
            Err(e) => return Err(error(e)),
        };
        if index.version != 1 || index.cwd != cwd {
            return Err(ServerError::Conflict(
                "Memory workspace or format mismatch".into(),
            ));
        }
        let before = index.entries.len();
        index.purge(now_millis());
        if index.entries.len() != before {
            save(&path, &index)?
        }
        Ok(Self(Arc::new(Store {
            path,
            _lock: lock,
            index: Mutex::new(index),
        })))
    }

    pub(crate) fn extension(&self) -> Extension {
        let store = self.clone();
        let version = format!("1-{}", self.0.index.lock().unwrap().id);
        Extension::new("learned-memory", &version).on_session(move |_| store.clone())
    }

    pub(crate) fn plan(&self, user: &str) -> Option<Plan> {
        let (key, value, automatic) = extract(user)?;
        let expected = self.0.index.lock().unwrap().version_of(&key);
        Some(Plan {
            key,
            value,
            automatic,
            cancelled: false,
            expected,
        })
    }

    // Session leases serialize turns. A single high-water mark per session
    // covers earlier attempts and steps without a growing list of effect IDs.
    pub(crate) fn commit(
        &self,
        session: &str,
        turn: u64,
        plan: &Plan,
    ) -> Result<String, ServerError> {
        let mut current = self.0.index.lock().map_err(error)?;
        if let Some(done) = current.receipts.get(session) {
            if done.turn == turn {
                return Ok(done.outcome.clone());
            }
            if done.turn > turn {
                return Ok("superseded".into());
            }
        }
        let mut next = current.clone();
        let now = now_millis();
        next.purge(now);
        let outcome = next.apply(plan, now, Some((session, turn))).to_owned();
        next.receipts.insert(
            session.into(),
            Receipt {
                turn,
                outcome: outcome.clone(),
            },
        );
        save(&self.0.path, &next)?;
        *current = next;
        Ok(outcome)
    }

    /// Conditional edit or deletion of an existing memory.
    pub fn edit(
        &self,
        key: &str,
        revision: u64,
        value: Option<String>,
    ) -> Result<Option<Memory>, ServerError> {
        let key = memory_key(key);
        let value = value.map(|v| v.trim().to_owned());
        if !valid(&key, value.as_deref()) {
            return Err(ServerError::BadRequest(
                "Invalid or sensitive memory".into(),
            ));
        }
        let mut current = self.0.index.lock().map_err(error)?;
        let mut next = current.clone();
        let now = now_millis();
        next.purge(now);
        let old = next
            .entries
            .get(&key)
            .ok_or_else(|| ServerError::NotFound("Memory not found".into()))?;
        if old.revision != revision {
            return Err(ServerError::Conflict("Memory revision changed".into()));
        }
        next.apply(
            &Plan {
                key: key.clone(),
                value,
                expected: revision,
                cancelled: false,
                automatic: false,
            },
            now,
            None,
        );
        save(&self.0.path, &next)?;
        *current = next;
        Ok(current.entries.get(&key).cloned())
    }
}

impl MemoryStore {
    pub fn search(&self, query: &str, limit: usize) -> Vec<Memory> {
        self.retrieve(query, limit, false)
    }

    fn retrieve(&self, query: &str, limit: usize, for_model: bool) -> Vec<Memory> {
        let index = self.0.index.lock().unwrap();
        let now = now_millis();
        let excluded = for_model
            .then(|| extract(query))
            .flatten()
            .map(|(k, _, _)| k);
        let query = memory_key(&query.chars().take(4096).collect::<String>());
        let words = terms(&query);
        let mut ranked = Vec::new();
        for m in index.entries.values() {
            if m.expires_at.is_some_and(|t| t <= now) || excluded.as_ref() == Some(&m.key) {
                continue;
            }
            let pinned = for_model
                && matches!(
                    m.key.as_str(),
                    "name" | "response style" | "language" | "timezone" | "preference"
                );
            let body = normalize(&m.value);
            let score = if query.is_empty() {
                1
            } else if query.contains(&m.key) || m.key.contains(&query) {
                100
            } else if body.contains(&query) {
                50
            } else {
                words.intersection(&terms(&m.key)).count() * 4
                    + words.intersection(&terms(&body)).count()
            };
            if score > 0 || pinned {
                ranked.push((score, m));
            }
        }
        ranked.sort_by_key(|(score, m)| std::cmp::Reverse((*score, m.revision)));
        ranked
            .into_iter()
            .take(limit)
            .map(|(_, m)| m.clone())
            .collect()
    }
}

impl SessionHooks for MemoryStore {
    fn context(&self, step: &StepContext<'_>) -> Option<ContextNote> {
        let mut text = String::from(
            "Saved user facts for reference only. Current user input takes precedence.",
        );
        let mut count = 0;
        for item in self.retrieve(
            step.latest_instruction.unwrap_or(step.user_prompt),
            12,
            true,
        ) {
            let line = serde_json::to_string(&(&item.key, &item.value)).ok()?;
            if ContextNote::estimated_cost(text.len() + 1 + line.len()) > step.budget.note_limit {
                continue;
            }
            text.push('\n');
            text.push_str(&line);
            count += 1;
            if count == 3 {
                break;
            }
        }
        (count > 0).then_some(ContextNote { priority: 10, text })
    }
}

fn terms(s: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for word in s
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
    {
        if word.is_ascii() {
            if word.len() > 1
                && !matches!(
                    word,
                    "is" | "my"
                        | "the"
                        | "in"
                        | "it"
                        | "for"
                        | "to"
                        | "of"
                        | "and"
                        | "what"
                        | "how"
                        | "do"
                        | "you"
                )
            {
                out.insert(word.into());
            }
        } else {
            let chars: Vec<_> = word.chars().collect();
            for pair in chars.windows(2) {
                out.insert(pair.iter().collect());
            }
        }
    }
    out
}

fn normalize(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn memory_key(key: &str) -> String {
    let key = normalize(key);
    match key.as_str() {
        "名字" | "我的名字" | "姓名" | "my name" => "name".into(),
        "我的偏好" | "偏好" | "my preference" => "preference".into(),
        "时区" | "我的时区" | "my timezone" => "timezone".into(),
        "回复风格" | "回答风格" => "response style".into(),
        "语言" | "回复语言" => "language".into(),
        _ => key,
    }
}

fn valid(key: &str, value: Option<&str>) -> bool {
    let text = format!("{key} {}", value.unwrap_or("")).to_lowercase();
    !key.is_empty()
        && key.chars().count() <= 64
        && key
            .chars()
            .all(|c| c.is_alphanumeric() || " _-.".contains(c))
        && value.is_none_or(|v| {
            !v.is_empty() && v.chars().count() <= 300 && !v.contains(['\n', '\r', '<', '>', '\x60'])
        })
        && ![
            "apikey",
            "access_key",
            "authorization",
            "passphrase",
            "password",
            "passwd",
            "api_key",
            "api-key",
            "api key",
            "secret",
            "token",
            "bearer ",
            "sk-",
            "private key",
            "密码",
            "密钥",
            "令牌",
            "验证码",
            "身份证",
            "银行卡",
        ]
        .iter()
        .any(|s| text.contains(s))
}

fn strip_prefix<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    text.get(..prefix.len())?
        .eq_ignore_ascii_case(prefix)
        .then(|| &text[prefix.len()..])
}

// Only the original HTTP prompt can create a plan. Plan::revised reuses
// this parser for explicit user corrections to the same key.
fn extract(user: &str) -> Option<(String, Option<String>, bool)> {
    let text = user.trim().trim_end_matches(['。', '!', '！']);
    if text.contains(['\n', '\r', '?', '？']) || text.len() > 1400 {
        return None;
    }
    let lower = text.to_lowercase();
    if [
        "别记住",
        "不要记住",
        "不要保存",
        "仅本次",
        "这一次",
        "do not remember",
        "don't remember",
        "just this once",
    ]
    .iter()
    .any(|term| lower.contains(term))
    {
        return None;
    }
    for (prefix, key) in [
        ("我叫", "name"),
        ("我的名字是", "name"),
        ("我的名字叫", "name"),
        ("my name is ", "name"),
        ("我偏好", "preference"),
        ("我更喜欢", "preference"),
        ("我喜欢用", "preference"),
        ("i prefer ", "preference"),
        ("以后请", "response style"),
        ("always respond in ", "language"),
        ("我的时区是", "timezone"),
        ("my timezone is ", "timezone"),
        ("我习惯用", "preference"),
    ] {
        if let Some(v) = strip_prefix(text, prefix) {
            let value = v.trim();
            if key == "name"
                && (value.starts_with('你')
                    || value.chars().count() > 48
                    || !value
                        .chars()
                        .all(|c| c.is_alphabetic() || " -·'.".contains(c)))
            {
                return None;
            }
            return valid(key, Some(value)).then(|| (key.into(), Some(value.into()), true));
        }
    }
    let text = text.strip_prefix("请").unwrap_or(text);
    for prefix in ["记住", "更正", "忘记", "remember ", "correct ", "forget "] {
        let Some(body) = strip_prefix(text, prefix) else {
            continue;
        };
        let body = body.trim_start_matches([' ', ':', '：']);
        let (key, value) = if matches!(prefix, "忘记" | "forget ") {
            (body, None)
        } else {
            let (key, value) = body
                .split_once(['=', ':', '：'])
                .or_else(|| body.split_once("改为"))
                .or_else(|| body.split_once('是'))?;
            (key, Some(value.trim()))
        };
        let key = memory_key(key);
        return valid(&key, value).then(|| (key, value.map(str::to_owned), false));
    }
    None
}
