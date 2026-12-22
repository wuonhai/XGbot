//! Bounded request-only context. The session tree and tool history stay unmodified.
use crate::{Extension, SessionHooks};
use pi_agent::{AgentMessage, ThinkingLevel};
use pi_ai::{Message, TranscriptContext, UserMessage};
use pi_session::{estimate_session_context_tokens, CompactionBudget, CompactionSettings};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::Arc;

/// Read-only view after pruning, summarization and conversion to model messages.
pub struct StepContext<'a> {
    pub turn: usize,
    pub step: usize,
    /// Original turn input before prompt hooks, even after compaction.
    pub user_prompt: &'a str,
    /// Newest user input delivered through the durable inbox for this turn.
    pub latest_instruction: Option<&'a str>,
    pub messages: &'a [Message],
    pub budget: &'a ContextBudget,
    pub compaction_id: Option<&'a str>,
}

/// Higher priority notes are considered first. Ties keep registration order.
pub struct ContextNote {
    pub priority: i32,
    pub text: String,
}

impl ContextNote {
    // Charge UTF-8 bytes including the wrapper, just as the final selector does.
    pub(crate) fn estimated_cost(text_bytes: usize) -> usize {
        (text_bytes + "<system-reminder>\n\n</system-reminder>".len()).div_ceil(3) + 8
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextBudget {
    pub context_window: usize,
    pub max_output_tokens: usize,
    pub auto_compact: bool,
    #[serde(flatten)]
    pub compaction: CompactionBudget,
    pub base_tokens: usize,
    pub note_limit: usize,
}

impl ContextBudget {
    pub(crate) fn new(
        model: &pi_ai::Model,
        settings: CompactionSettings,
        raw: &[AgentMessage],
    ) -> Self {
        let context_window = model.context_window as usize;
        let max_output_tokens = model.max_tokens as usize;
        let compaction = settings.effective_budget(context_window, max_output_tokens);
        let base_tokens = estimate_session_context_tokens(raw);
        let limit = compaction.threshold_tokens;
        // Leave one token below the proactive pressure boundary. Never evict
        // a user message or tool receipt to make room for optional context.
        let note_limit = limit
            .saturating_sub(base_tokens)
            .saturating_sub(1)
            .min(limit / 10)
            .min(2048);
        Self {
            context_window,
            max_output_tokens,
            auto_compact: settings.enabled,
            compaction,
            base_tokens,
            note_limit,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ContextReport {
    pub budget: ContextBudget,
    pub compaction_id: Option<String>,
    pub pruned_tool_results: usize,
    pub notes: Vec<NoteReport>,
    pub estimated_tokens: usize,
    pub sha256: String,
}
#[derive(Serialize, Deserialize)]
pub(crate) struct NoteReport {
    source: String,
    tokens: usize,
    included: bool,
}

/// Store the normalized transcript without copying the entire prefix into every
/// request. Unchanged LLM messages refer to the already durable agent snapshot.
/// Rendered summaries, custom blocks and transient notes are self-contained.
#[derive(Serialize, Deserialize)]
enum Part {
    Range { start: usize, end: usize },
    Inline(Box<Message>),
}

#[derive(Serialize, Deserialize)]
pub(crate) struct FrozenInput {
    parts: Vec<Part>,
    pub thinking: ThinkingLevel,
    pub report: ContextReport,
}

fn fingerprint(input: &TranscriptContext, thinking: ThinkingLevel) -> Result<String, String> {
    let mut hasher = Sha256::new();
    serde_json::to_writer(&mut hasher, &(thinking, input)).map_err(|e| e.to_string())?;
    Ok(format!("{:x}", hasher.finalize()))
}

impl FrozenInput {
    pub fn prepare(
        raw: &[AgentMessage],
        input: &mut TranscriptContext,
        thinking: ThinkingLevel,
        budget: ContextBudget,
        compaction_id: Option<String>,
        mut notes: Vec<(String, ContextNote)>,
    ) -> Result<Self, String> {
        notes.sort_by_key(|(_, n)| std::cmp::Reverse(n.priority));
        let mut used = 0;
        let mut reports = Vec::new();
        let mut blocks = Vec::new();
        for (source, note) in notes {
            let text = note.text.trim();
            if text.is_empty() {
                continue;
            }
            let tokens = ContextNote::estimated_cost(text.len());
            let included = tokens <= budget.note_limit - used;
            if included {
                used += tokens;
                blocks.push(format!("<system-reminder>\n{text}\n</system-reminder>"));
            }
            reports.push(NoteReport {
                source,
                tokens,
                included,
            });
        }
        if !blocks.is_empty() {
            // Keep the tool-call/result pairs intact and the prefix stable across the batch.
            let pos = input
                .messages
                .iter()
                .rposition(|m| matches!(m, Message::User(_)))
                .map_or(input.messages.len(), |i| i + 1);
            let timestamp = input
                .messages
                .get(pos.saturating_sub(1))
                .map_or(0, Message::timestamp);
            input.messages.insert(
                pos,
                Message::User(UserMessage::text(blocks.join("\n\n"), timestamp)),
            );
        }
        let mut sources = raw
            .iter()
            .enumerate()
            .filter_map(|(i, m)| m.as_llm().map(|v| (i, v)))
            .peekable();
        let mut parts = Vec::new();
        for message in &input.messages {
            if let Some(&(index, original)) = sources.peek() {
                if original == message {
                    sources.next();
                    match parts.last_mut() {
                        Some(Part::Range { end, .. }) if *end == index => *end += 1,
                        _ => parts.push(Part::Range {
                            start: index,
                            end: index + 1,
                        }),
                    }
                    continue;
                }
            }
            parts.push(Part::Inline(Box::new(message.clone())));
        }
        let pruned_tool_results = input.messages.iter().filter(|message| {
            let Message::ToolResult(result) = message else { return false };
            result.content.iter().any(|block| {
                matches!(block, pi_ai::UserContentBlock::Text(t) if t.text.contains(pi_session::TOOL_RESULT_PRUNE_MARKER))
            })
        }).count();
        let report = ContextReport {
            pruned_tool_results,
            estimated_tokens: budget.base_tokens.saturating_add(used),
            budget,
            compaction_id,
            notes: reports,
            sha256: fingerprint(input, thinking)?,
        };
        Ok(Self {
            parts,
            thinking,
            report,
        })
    }

    pub fn restore(&self, raw: &[AgentMessage]) -> Result<TranscriptContext, String> {
        let mut messages = Vec::with_capacity(raw.len());
        let mut cursor = 0;
        for part in &self.parts {
            match part {
                Part::Range { start, end } => {
                    if *start < cursor || start >= end {
                        return Err("Invalid frozen message range".into());
                    }
                    for original in raw
                        .get(*start..*end)
                        .ok_or("Missing frozen message range")?
                    {
                        messages.push(
                            original
                                .as_llm()
                                .ok_or("Invalid frozen message reference")?
                                .clone(),
                        );
                    }
                    cursor = *end;
                }
                Part::Inline(m) => messages.push((**m).clone()),
            }
        }
        let input = TranscriptContext { messages };
        if fingerprint(&input, self.thinking)? != self.report.sha256 {
            return Err("Frozen model input checksum mismatch".into());
        }
        Ok(input)
    }
}

/// Host-selected, read-only workspace notes. Load once at host startup, never
/// from a model-supplied path. Only the selected text enters model requests.
pub fn workspace_memory(text: impl Into<Arc<str>>) -> Extension {
    struct Memory(Arc<str>);
    impl SessionHooks for Memory {
        fn context(&self, _: &StepContext<'_>) -> Option<ContextNote> {
            (!self.0.trim().is_empty()).then(|| ContextNote {
                priority: 0,
                text: format!("Workspace notes:\n{}", self.0),
            })
        }
    }
    let text = text.into();
    Extension::new("workspace-memory", "1").on_session(move |_| Memory(text.clone()))
}

impl crate::CliArgs {
    /// Only an explicit host option can add a file to the workspace context.
    pub fn into_state(
        self,
        extensions: impl IntoIterator<Item = Extension>,
    ) -> Result<crate::AppState, crate::ServerError> {
        const MAX_MEMORY_BYTES: u64 = 64 * 1024;
        let memory = self
            .memory_file
            .map(|path| {
                use std::io::Read;
                let mut text = String::new();
                let path = self.config.cwd.join(path);
                let file = std::fs::File::open(&path).map_err(|e| {
                    crate::ServerError::BadRequest(format!(
                        "Workspace memory {}: {e}",
                        path.display()
                    ))
                })?;
                file.take(MAX_MEMORY_BYTES + 1)
                    .read_to_string(&mut text)
                    .map_err(|e| {
                        crate::ServerError::BadRequest(format!("Workspace memory: {e}"))
                    })?;
                if text.len() as u64 > MAX_MEMORY_BYTES {
                    return Err(crate::ServerError::BadRequest(
                        "Workspace memory exceeds 64 KiB".into(),
                    ));
                }
                Ok(workspace_memory(text))
            })
            .transpose()?;
        let installed = extensions.into_iter().chain(memory);
        if self.memory {
            crate::AppState::with_memory(self.config, installed)
        } else {
            crate::AppState::with_extensions(self.config, installed)
        }
    }
}
