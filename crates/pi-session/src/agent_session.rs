//! Headless `AgentSession` orchestrator combining `pi_agent::Agent`, `SessionManager`,
//! DeepSeek Harness mid-loop L2/L3 compaction, overflow recovery, prefix hygiene,
//! `RepeatToolReminder`, composable `after_tool_call` hooks, and discovered `Skill`s.

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use pi_agent::{
    stream_simple_fn, AfterToolCallHook, AfterToolCallResult, Agent, AgentContext, AgentEvent,
    AgentEventListener, AgentInitialState, AgentMessage, AgentOptions, AgentRequestUpdate,
    AgentState, AgentTool, BoxFuture, PrepareRequestContext, PrepareRequestHook, PromptInput,
    StreamFn, ThinkingLevel, UnsubscribeFn,
};
use pi_ai::{
    create_initial_system_message, is_context_overflow, to_tool_declaration, AbortSignal,
    AssistantMessage, Message, Model, SimpleStreamOptions, TextContent, Tool, UserContent,
    UserContentBlock,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::compaction::{
    compact_with_warm_prefix, estimate_agent_message_tokens, estimate_session_context_tokens,
    prepare_compaction, prepare_compaction_with_keep_recent, prune_oversized_tool_results,
    should_compact_for_budget, CompactionResult, CompactionSettings, WarmPrefixContext,
    DEFAULT_PRUNE_HEAD_CHARS, DEFAULT_PRUNE_TAIL_CHARS, DEFAULT_PRUNE_THRESHOLD_CHARS,
};
use crate::session_manager::{
    session_convert_to_llm, SessionContext, SessionEntry, SessionManager, SessionTreeNode,
};
use crate::skills::{find_skill as find_skill_in_slice, format_skills_for_prompt, Skill};
use crate::SessionError;

pub const DEFAULT_MAX_OVERFLOW_RETRIES: usize = 1;
pub const DEFAULT_REPEAT_TOOL_THRESHOLDS: [usize; 3] = [3, 5, 8];

const REPEAT_EXCLUDED_TOOLS: &[&str] = &["todo_write", "team_task_update", "update_goal"];
const REPEAT_RESET_TOOLS: &[&str] = &["wait_agent", "job_output", "ask_user_question"];

/// Compaction telemetry counters tracked on [`AgentSession`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionStats {
    pub l2_prunes: usize,
    pub l3_compactions: usize,
    pub overflow_recoveries: usize,
    pub l3_skipped_after_l2: usize,
}

fn canonicalize_value(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut sorted: BTreeMap<String, Value> = BTreeMap::new();
            for (k, v) in map {
                sorted.insert(k.clone(), canonicalize_value(v));
            }
            let mut out = serde_json::Map::new();
            for (k, v) in sorted {
                out.insert(k, v);
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(canonicalize_value).collect()),
        other => other.clone(),
    }
}

/// Canonical JSON serializer sorting object keys lexicographically at every depth.
pub fn canonical_json_string(value: &Value) -> String {
    serde_json::to_string(&canonicalize_value(value)).unwrap_or_default()
}

/// Format the DSH-style runtime working directory line: `Current working directory: "<escaped>".`
pub fn format_cwd_reminder(cwd: &str) -> String {
    let escaped = serde_json::to_string(cwd).unwrap_or_else(|_| format!("\"{cwd}\""));
    format!("Current working directory: {escaped}.")
}

/// Format visible skills wrapped in a `<system-reminder>` block for diff-gated tail injection.
pub fn format_skills_reminder(skills: &[Skill]) -> String {
    let body = format_skills_for_prompt(skills);
    let trimmed = body.trim();
    if trimmed.is_empty() {
        String::new()
    } else {
        format!("<system-reminder>\n{trimmed}\n</system-reminder>")
    }
}

/// Build an effective system prompt string by appending `<available_skills>` XML when visible skills exist.
///
/// Note: [`AgentSession`] keeps its leading `SystemMessage` byte-static and instead injects
/// `<available_skills>` as a diff-gated tail `<system-reminder>` for prefix KV cache stability.
pub fn build_effective_system_prompt(base_prompt: &str, skills: &[Skill]) -> String {
    let skills_block = format_skills_for_prompt(skills);
    if skills_block.is_empty() {
        base_prompt.to_string()
    } else if base_prompt.is_empty() {
        skills_block.trim_start_matches('\n').to_string()
    } else {
        format!("{base_prompt}{skills_block}")
    }
}

/// Advisory loop guard tracking consecutive identical `(tool_name, canonical_args)` calls.
#[derive(Debug, Clone)]
pub struct RepeatToolReminder {
    pub thresholds: Vec<usize>,
    excluded_tools: HashSet<String>,
    reset_tools: HashSet<String>,
    last_signature: Option<(String, String)>,
    consecutive_count: usize,
}

impl Default for RepeatToolReminder {
    fn default() -> Self {
        Self::new(DEFAULT_REPEAT_TOOL_THRESHOLDS.to_vec())
    }
}

impl RepeatToolReminder {
    pub fn new(thresholds: Vec<usize>) -> Self {
        Self {
            thresholds,
            excluded_tools: REPEAT_EXCLUDED_TOOLS
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            reset_tools: REPEAT_RESET_TOOLS
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            last_signature: None,
            consecutive_count: 0,
        }
    }

    pub fn record(&mut self, tool_name: &str, args: &Value) -> Option<String> {
        if self.reset_tools.contains(tool_name) {
            self.reset();
            return None;
        }
        if self.excluded_tools.contains(tool_name) {
            return None;
        }

        let sig = (tool_name.to_string(), canonical_json_string(args));
        if self.last_signature.as_ref() == Some(&sig) {
            self.consecutive_count += 1;
        } else {
            self.last_signature = Some(sig);
            self.consecutive_count = 1;
        }

        let pos = self
            .thresholds
            .iter()
            .position(|&t| t == self.consecutive_count)?;
        let count = self.consecutive_count;
        let msg = match pos {
            0 => format!(
                "<system-reminder>\nNotice: You have called `{tool_name}` with identical arguments {count} times in a row. Check whether you already have the needed information or should try a different approach.\n</system-reminder>"
            ),
            1 => format!(
                "<system-reminder>\nWarning: You have repeated the exact same `{tool_name}` call {count} consecutive times. Stop repeating this call and adjust your parameters, inspect a different artifact, or move on to the next step.\n</system-reminder>"
            ),
            _ => format!(
                "<system-reminder>\nURGENT: Stuck loop detected — `{tool_name}` has been invoked with identical arguments {count} consecutive times. Do NOT call `{tool_name}` again with these arguments; synthesize what you have or change strategy immediately.\n</system-reminder>"
            ),
        };
        Some(msg)
    }

    pub fn reset(&mut self) {
        self.last_signature = None;
        self.consecutive_count = 0;
    }

    pub fn consecutive_count(&self) -> usize {
        self.consecutive_count
    }
}

/// Configuration for constructing an [`AgentSession`].
#[derive(Clone)]
pub struct AgentSessionConfig {
    pub model: Model,
    pub system_prompt: String,
    pub thinking_level: ThinkingLevel,
    pub tools: Vec<Arc<dyn AgentTool>>,
    pub session_manager: SessionManager,
    pub compaction: CompactionSettings,
    pub skills: Vec<Skill>,
    pub stream_fn: Option<StreamFn>,
    pub api_key: Option<String>,
    pub simple_options: Option<SimpleStreamOptions>,
    pub after_tool_call: Option<AfterToolCallHook>,
}

fn sorted_tool_declarations(tools: &[Arc<dyn AgentTool>]) -> Vec<Tool> {
    let mut decls: Vec<Tool> = tools
        .iter()
        .map(|t| to_tool_declaration(&t.to_tool()))
        .collect();
    decls.sort_by(|a, b| a.name.cmp(&b.name));
    decls
}

fn build_agent_messages_with_system(
    static_system_prompt: &str,
    tools: &[Arc<dyn AgentTool>],
    context_messages: &[AgentMessage],
) -> Vec<AgentMessage> {
    let tool_decls = sorted_tool_declarations(tools);
    let initial_system = create_initial_system_message(
        Some(static_system_prompt),
        if tool_decls.is_empty() {
            None
        } else {
            Some(&tool_decls)
        },
    );

    let mut out = Vec::with_capacity(context_messages.len() + 1);
    if context_messages.first().is_none_or(|m| m.role() != "system") {
        if let Some(sys) = initial_system {
            out.push(AgentMessage::from(sys));
        }
    }
    out.extend(context_messages.iter().cloned());
    out
}

fn raw_messages_tokens(messages: &[AgentMessage]) -> usize {
    messages.iter().map(estimate_agent_message_tokens).sum()
}

fn append_reminder_to_prompt_input(input: PromptInput, reminder: &str) -> PromptInput {
    match input {
        PromptInput::Text { text, images } => {
            let combined = if text.is_empty() {
                reminder.to_string()
            } else {
                format!("{text}\n\n{reminder}")
            };
            PromptInput::Text {
                text: combined,
                images,
            }
        }
        PromptInput::Message(mut msg) => {
            inject_reminder_into_message(&mut msg, reminder);
            PromptInput::Message(msg)
        }
        PromptInput::Messages(mut msgs) => {
            if let Some(last) = msgs.last_mut() {
                inject_reminder_into_message(last, reminder);
            } else {
                msgs.push(AgentMessage::user_text(reminder));
            }
            PromptInput::Messages(msgs)
        }
    }
}

fn inject_reminder_into_message(msg: &mut AgentMessage, reminder: &str) {
    if let AgentMessage::Llm(Message::User(u)) = msg {
        match &mut u.content {
            UserContent::Text(s) => {
                if s.is_empty() {
                    *s = reminder.to_string();
                } else {
                    s.push_str("\n\n");
                    s.push_str(reminder);
                }
            }
            UserContent::Blocks(blocks) => {
                blocks.push(UserContentBlock::Text(TextContent::new(format!(
                    "\n\n{reminder}"
                ))));
            }
        }
    }
}

fn extract_user_message_text(msg: &AgentMessage) -> Option<String> {
    if let AgentMessage::Llm(Message::User(u)) = msg {
        let text = match &u.content {
            UserContent::Text(s) => s.clone(),
            UserContent::Blocks(blocks) => blocks
                .iter()
                .filter_map(|b| match b {
                    UserContentBlock::Text(t) => Some(t.text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join(""),
        };
        Some(text)
    } else {
        None
    }
}

fn find_last_emitted_skills_body(messages: &[AgentMessage], current_skills_body: &str) -> bool {
    if current_skills_body.is_empty() {
        return false;
    }
    for msg in messages.iter().rev() {
        if let Some(text) = extract_user_message_text(msg) {
            if text.contains(current_skills_body) {
                return true;
            }
        }
    }
    false
}

fn find_last_reported_cwd(messages: &[AgentMessage]) -> Option<String> {
    const PREFIX: &str = "Current working directory: ";
    for msg in messages.iter().rev() {
        if let Some(text) = extract_user_message_text(msg) {
            for line in text.lines().rev() {
                if let Some(rest) = line.trim().strip_prefix(PREFIX) {
                    let json_part = rest.strip_suffix('.').unwrap_or(rest).trim();
                    if let Ok(parsed) = serde_json::from_str::<String>(json_part) {
                        return Some(parsed);
                    }
                }
            }
        }
    }
    None
}

struct MidLoopState {
    l2_pruned_messages: Option<Vec<AgentMessage>>,
    l3_compacted_in_run: bool,
    last_overflow_error: Option<AssistantMessage>,
}

/// Headless Pi session orchestrator.
#[derive(Clone)]
pub struct AgentSession {
    agent: Agent,
    session_manager: Arc<Mutex<SessionManager>>,
    compaction: CompactionSettings,
    skills: Arc<Mutex<Vec<Skill>>>,
    last_emitted_skills_body: Arc<Mutex<Option<String>>>,
    cwd: Arc<Mutex<String>>,
    last_reported_cwd: Arc<Mutex<Option<String>>>,
    static_system_prompt: String,
    simple_options: Option<SimpleStreamOptions>,
    api_key: Option<String>,
    stats: Arc<Mutex<CompactionStats>>,
    repeat_reminder: Arc<Mutex<RepeatToolReminder>>,
    mid_loop: Arc<Mutex<MidLoopState>>,
    _agent_sub: Arc<Mutex<Option<UnsubscribeFn>>>,
}

impl AgentSession {
    pub fn new(config: AgentSessionConfig) -> Result<Self, SessionError> {
        Self::build(config, true)
    }

    /// The host derives reminders from its durable step receipts.
    pub fn new_with_external_loop_guard(config: AgentSessionConfig) -> Result<Self, SessionError> {
        Self::build(config, false)
    }

    fn build(config: AgentSessionConfig, local_reminders: bool) -> Result<Self, SessionError> {
        let static_system_prompt = config.system_prompt.clone();

        let initial_ctx = config.session_manager.build_session_context();
        let initial_thinking = if initial_ctx.thinking_level != ThinkingLevel::Off {
            initial_ctx.thinking_level
        } else {
            config.thinking_level
        };

        let initial_skills_body = format_skills_for_prompt(&config.skills).trim().to_string();
        let initial_emitted_skills =
            if find_last_emitted_skills_body(&initial_ctx.messages, &initial_skills_body) {
                Some(initial_skills_body)
            } else {
                None
            };
        let initial_cwd = config.session_manager.cwd().to_string();
        let initial_reported_cwd = find_last_reported_cwd(&initial_ctx.messages);

        let session_id = config.session_manager.session_id().to_string();
        let session_manager = Arc::new(Mutex::new(config.session_manager));
        let skills = Arc::new(Mutex::new(config.skills));
        let last_emitted_skills_body = Arc::new(Mutex::new(initial_emitted_skills));
        let cwd = Arc::new(Mutex::new(initial_cwd));
        let last_reported_cwd = Arc::new(Mutex::new(initial_reported_cwd));
        let stats = Arc::new(Mutex::new(CompactionStats::default()));
        let repeat_reminder = Arc::new(Mutex::new(RepeatToolReminder::default()));
        let mid_loop = Arc::new(Mutex::new(MidLoopState {
            l2_pruned_messages: None,
            l3_compacted_in_run: false,
            last_overflow_error: None,
        }));

        // Sort tools lexicographically once at session startup for byte-stable prefix KV cache.
        let mut sorted_tools = config.tools;
        sorted_tools.sort_by(|a, b| a.name().cmp(b.name()));

        let convert_to_llm = Arc::new(|msgs: Vec<AgentMessage>| {
            Box::pin(async move { session_convert_to_llm(&msgs) })
                as BoxFuture<'static, Vec<Message>>
        });

        let get_api_key = config.api_key.clone().map(|key| {
            Arc::new(move |_provider: String| {
                let key = key.clone();
                Box::pin(async move { Some(key) }) as BoxFuture<'static, Option<String>>
            }) as pi_agent::GetApiKeyFn
        });

        let stream_fn = config.stream_fn.unwrap_or_else(stream_simple_fn);

        // Compose external `after_tool_call` (runs FIRST, e.g. SpillPolicy) with `RepeatToolReminder` (runs SECOND).
        let ext_after_tool = config.after_tool_call.clone();
        let repeat_for_hook = Arc::clone(&repeat_reminder);
        let composed_after_tool: AfterToolCallHook = Arc::new(move |ctx, sig| {
            let ext = ext_after_tool.clone();
            let repeat = Arc::clone(&repeat_for_hook);
            Box::pin(async move {
                let mut combined: Option<AfterToolCallResult> = None;
                let mut effective_content = ctx.result.content.clone();

                if let Some(ext_fn) = ext {
                    if let Some(ext_res) = ext_fn(ctx.clone(), sig).await? {
                        if let Some(c) = &ext_res.content {
                            effective_content = c.clone();
                        }
                        combined = Some(ext_res);
                    }
                }

                let reminder_opt = {
                    let mut guard = repeat.lock().expect("repeat reminder lock");
                    guard.record(&ctx.tool_call.name, &ctx.args)
                };

                if let Some(reminder_text) = reminder_opt {
                    effective_content.push(UserContentBlock::Text(TextContent::new(format!(
                        "\n\n{reminder_text}"
                    ))));
                    let mut res = combined.unwrap_or_default();
                    res.content = Some(effective_content);
                    return Ok(Some(res));
                }

                Ok(combined)
            })
        });

        // Wire mid-loop proactive pressure check (L2 batch prune -> L3 warm-prefix compaction) into `prepare_request`.
        let sm_for_prep = Arc::clone(&session_manager);
        let stats_for_prep = Arc::clone(&stats);
        let mid_for_prep = Arc::clone(&mid_loop);
        let compaction_for_prep = config.compaction;
        let sys_for_prep = static_system_prompt.clone();
        let simple_opts_for_prep = config.simple_options.clone();
        let api_key_for_prep = config.api_key.clone();
        let sid_for_prep = session_id.clone();

        let prepare_request: PrepareRequestHook =
            Arc::new(move |req_ctx: PrepareRequestContext, _sig: Option<AbortSignal>| {
                let sm = Arc::clone(&sm_for_prep);
                let stats = Arc::clone(&stats_for_prep);
                let mid = Arc::clone(&mid_for_prep);
                let sys_prompt = sys_for_prep.clone();
                let simple_opts = simple_opts_for_prep.clone();
                let api_key = api_key_for_prep.clone();
                let sid = sid_for_prep.clone();

                Box::pin(async move {
                    if !compaction_for_prep.enabled || req_ctx.model.context_window == 0 {
                        return None;
                    }

                    let ctx_window = req_ctx.model.context_window as usize;
                    let max_out = req_ctx.model.max_tokens as usize;
                    let budget = compaction_for_prep.effective_budget(ctx_window, max_out);

                    let has_l2_prune = mid
                        .lock()
                        .expect("mid loop lock")
                        .l2_pruned_messages
                        .is_some();
                    let measured_tokens = if has_l2_prune {
                        raw_messages_tokens(&req_ctx.context.messages)
                    } else {
                        estimate_session_context_tokens(&req_ctx.context.messages)
                    };

                    if !should_compact_for_budget(
                        measured_tokens,
                        ctx_window,
                        max_out,
                        &compaction_for_prep,
                    ) {
                        return None;
                    }

                    // Stage 1: L2 pressure-gated batch tool-result pruning
                    let mut working_messages = req_ctx.context.messages.clone();
                    let pruned = prune_oversized_tool_results(
                        &working_messages,
                        DEFAULT_PRUNE_THRESHOLD_CHARS,
                        DEFAULT_PRUNE_HEAD_CHARS,
                        DEFAULT_PRUNE_TAIL_CHARS,
                    );
                    if pruned.stats.pruned_count > 0 {
                        working_messages = pruned.messages;
                        let remeasured = raw_messages_tokens(&working_messages);
                        {
                            let mut st = stats.lock().expect("compaction stats lock");
                            st.l2_prunes += 1;
                        }
                        if !should_compact_for_budget(
                            remeasured,
                            ctx_window,
                            max_out,
                            &compaction_for_prep,
                        ) {
                            {
                                let mut st = stats.lock().expect("compaction stats lock");
                                st.l3_skipped_after_l2 += 1;
                            }
                            mid.lock().expect("mid loop lock").l2_pruned_messages =
                                Some(working_messages.clone());
                            return Some(AgentRequestUpdate {
                                context: Some(AgentContext {
                                    messages: working_messages,
                                    tools: req_ctx.context.tools,
                                }),
                                ..Default::default()
                            });
                        }
                    }

                    // Stage 2: L3 warm-prefix LLM compaction
                    let path_entries = {
                        let guard = sm.lock().expect("session manager lock");
                        guard.get_branch(None)
                    };
                    let mut prep = match prepare_compaction_with_keep_recent(
                        &path_entries,
                        &compaction_for_prep,
                        budget.retain_tokens,
                    ) {
                        Some(p) => p,
                        None => {
                            if pruned.stats.pruned_count > 0 {
                                mid.lock().expect("mid loop lock").l2_pruned_messages =
                                    Some(working_messages.clone());
                                return Some(AgentRequestUpdate {
                                    context: Some(AgentContext {
                                        messages: working_messages,
                                        tools: req_ctx.context.tools,
                                    }),
                                    ..Default::default()
                                });
                            }
                            return None;
                        }
                    };

                    if pruned.stats.pruned_count > 0 {
                        prep.messages_to_summarize = prune_oversized_tool_results(
                            &prep.messages_to_summarize,
                            DEFAULT_PRUNE_THRESHOLD_CHARS,
                            DEFAULT_PRUNE_HEAD_CHARS,
                            DEFAULT_PRUNE_TAIL_CHARS,
                        )
                        .messages;
                    }

                    let warm_prefix = WarmPrefixContext {
                        system_prompt: Some(sys_prompt.clone()),
                        tools: sorted_tool_declarations(&req_ctx.context.tools),
                        session_id: Some(sid),
                    };

                    let mut opts = simple_opts.unwrap_or_default();
                    if opts.base.api_key.is_none() {
                        opts.base.api_key = api_key;
                    }

                    match compact_with_warm_prefix(
                        &prep,
                        &warm_prefix,
                        &req_ctx.model,
                        Some(&opts),
                        None,
                    )
                    .await
                    {
                        Ok(result) => {
                            let new_ctx = {
                                let mut guard = sm.lock().expect("session manager lock");
                                if let Err(err) = guard.append_compaction(
                                    result.summary.clone(),
                                    result.first_kept_entry_id.clone(),
                                    result.tokens_before,
                                    result.details.clone(),
                                ) {
                                    tracing::error!(error = %err, "failed to persist mid-loop compaction");
                                    return None;
                                }
                                guard.build_session_context()
                            };
                            {
                                let mut st = stats.lock().expect("compaction stats lock");
                                st.l3_compactions += 1;
                            }
                            {
                                let mut m = mid.lock().expect("mid loop lock");
                                m.l2_pruned_messages = None;
                                m.l3_compacted_in_run = true;
                            }
                            let rebuilt = build_agent_messages_with_system(
                                &sys_prompt,
                                &req_ctx.context.tools,
                                &new_ctx.messages,
                            );
                            Some(AgentRequestUpdate {
                                context: Some(AgentContext {
                                    messages: rebuilt,
                                    tools: req_ctx.context.tools,
                                }),
                                ..Default::default()
                            })
                        }
                        Err(err) => {
                            tracing::warn!(error = %err, "mid-loop L3 compaction skipped/failed");
                            if pruned.stats.pruned_count > 0 {
                                mid.lock().expect("mid loop lock").l2_pruned_messages =
                                    Some(working_messages.clone());
                                Some(AgentRequestUpdate {
                                    context: Some(AgentContext {
                                        messages: working_messages,
                                        tools: req_ctx.context.tools,
                                    }),
                                    ..Default::default()
                                })
                            } else {
                                None
                            }
                        }
                    }
                })
            });

        let model_window_for_sub = config.model.context_window;
        let agent = Agent::new(AgentOptions {
            initial_state: Some(AgentInitialState {
                system_prompt: Some(static_system_prompt.clone()),
                model: Some(config.model),
                thinking_level: Some(initial_thinking),
                tools: Some(sorted_tools),
                messages: Some(initial_ctx.messages),
            }),
            convert_to_llm: Some(convert_to_llm),
            stream_fn: Some(stream_fn),
            get_api_key,
            after_tool_call: if local_reminders {
                Some(composed_after_tool)
            } else {
                config.after_tool_call
            },
            prepare_request: Some(prepare_request),
            session_id: Some(session_id),
            ..Default::default()
        })?;

        // Subscribe to persist finalized non-system messages into SessionManager.
        // Overflow error assistant messages are held aside briefly so reactive recovery can retry cleanly.
        let sm_for_sub = Arc::clone(&session_manager);
        let mid_for_sub = Arc::clone(&mid_loop);
        let sub = agent.subscribe_sync(move |event, _signal| {
            if let AgentEvent::MessageEnd { message } = event {
                if message.role() == "system" {
                    return;
                }
                if let Some(asst) = message.as_assistant() {
                    if is_context_overflow(asst, Some(model_window_for_sub)) {
                        mid_for_sub.lock().expect("mid loop lock").last_overflow_error =
                            Some(asst.clone());
                        return;
                    }
                }
                let mut sm = sm_for_sub.lock().expect("session manager lock");
                if let Err(err) = sm.append_message(message) {
                    tracing::error!(error = %err, "failed to persist message to session");
                }
            }
        });

        Ok(Self {
            agent,
            session_manager,
            compaction: config.compaction,
            skills,
            last_emitted_skills_body,
            cwd,
            last_reported_cwd,
            static_system_prompt,
            simple_options: config.simple_options,
            api_key: config.api_key,
            stats,
            repeat_reminder,
            mid_loop,
            _agent_sub: Arc::new(Mutex::new(Some(sub))),
        })
    }

    pub fn agent(&self) -> &Agent {
        &self.agent
    }

    pub fn session_manager(&self) -> Arc<Mutex<SessionManager>> {
        Arc::clone(&self.session_manager)
    }

    pub fn skills(&self) -> Vec<Skill> {
        self.skills.lock().expect("skills lock").clone()
    }

    pub fn find_skill(&self, name: &str) -> Option<Skill> {
        let guard = self.skills.lock().expect("skills lock");
        find_skill_in_slice(&guard, name).cloned()
    }

    pub fn update_skills(&self, new_skills: Vec<Skill>) {
        *self.skills.lock().expect("skills lock") = new_skills;
    }

    pub fn cwd(&self) -> String {
        self.cwd.lock().expect("cwd lock").clone()
    }

    pub fn set_cwd(&self, cwd: impl Into<String>) {
        *self.cwd.lock().expect("cwd lock") = cwd.into();
    }

    pub fn compaction_settings(&self) -> CompactionSettings {
        self.compaction
    }

    pub fn compaction_stats(&self) -> CompactionStats {
        *self.stats.lock().expect("compaction stats lock")
    }

    /// Returns the byte-static leading system prompt (skills are delivered via diff-gated tail `<system-reminder>`).
    pub fn effective_system_prompt(&self) -> &str {
        &self.static_system_prompt
    }

    pub fn session_id(&self) -> String {
        self.session_manager
            .lock()
            .expect("session manager lock")
            .session_id()
            .to_string()
    }

    pub fn session_file(&self) -> Option<PathBuf> {
        self.session_manager
            .lock()
            .expect("session manager lock")
            .session_file()
            .map(PathBuf::from)
    }

    pub fn leaf_id(&self) -> Option<String> {
        self.session_manager
            .lock()
            .expect("session manager lock")
            .get_leaf_id()
            .map(ToString::to_string)
    }

    pub fn get_tree(&self) -> Vec<SessionTreeNode> {
        self.session_manager
            .lock()
            .expect("session manager lock")
            .get_tree()
    }

    pub fn get_entries(&self) -> Vec<SessionEntry> {
        self.session_manager
            .lock()
            .expect("session manager lock")
            .get_entries()
            .to_vec()
    }

    pub fn state(&self) -> AgentState {
        self.agent.state()
    }

    pub fn messages(&self) -> Vec<AgentMessage> {
        self.agent.state().messages
    }

    pub fn is_streaming(&self) -> bool {
        self.agent.state().is_streaming
    }

    pub async fn wait_for_idle(&self) {
        self.agent.wait_for_idle().await;
    }

    pub fn set_model(&self, model: Model) -> Result<String, SessionError> {
        let provider = model.provider.clone();
        let model_id = model.id.clone();
        self.agent.set_model(model);
        let id = self
            .session_manager
            .lock()
            .expect("session manager lock")
            .append_model_change(provider, model_id)?;
        Ok(id)
    }

    pub fn set_thinking_level(&self, level: ThinkingLevel) -> Result<String, SessionError> {
        self.agent.set_thinking_level(level);
        let id = self
            .session_manager
            .lock()
            .expect("session manager lock")
            .append_thinking_level_change(level)?;
        Ok(id)
    }

    pub fn steer(&self, message: AgentMessage) {
        self.agent.steer(message);
    }

    pub fn follow_up(&self, message: AgentMessage) {
        self.agent.follow_up(message);
    }

    pub fn abort(&self) {
        self.agent.abort();
    }

    pub fn subscribe(&self, listener: AgentEventListener) -> UnsubscribeFn {
        self.agent.subscribe(listener)
    }

    pub fn subscribe_sync<F>(&self, listener: F) -> UnsubscribeFn
    where
        F: Fn(AgentEvent, AbortSignal) + Send + Sync + 'static,
    {
        self.agent.subscribe_sync(listener)
    }

    fn sync_agent_from_context(&self, ctx: &SessionContext) {
        let tools = self.agent.state().tools;
        let synced =
            build_agent_messages_with_system(&self.static_system_prompt, &tools, &ctx.messages);
        self.agent.replace_messages(synced);
        self.agent.set_thinking_level(ctx.thinking_level);
    }

    fn sync_after_run(&self) {
        let (l2_pruned, l3_compacted) = {
            let mut m = self.mid_loop.lock().expect("mid loop lock");
            let l2 = m.l2_pruned_messages.take();
            let l3 = m.l3_compacted_in_run;
            m.l3_compacted_in_run = false;
            (l2, l3)
        };
        if l3_compacted {
            let ctx = self
                .session_manager
                .lock()
                .expect("session manager lock")
                .build_session_context();
            self.sync_agent_from_context(&ctx);
        } else if let Some(pruned_msgs) = l2_pruned {
            // Merge any final assistant reply emitted after the L2 prune
            let live = self.agent.state().messages;
            if live.len() > pruned_msgs.len() {
                let mut merged = pruned_msgs;
                merged.extend_from_slice(&live[merged.len()..]);
                self.agent.replace_messages(merged);
            } else {
                self.agent.replace_messages(pruned_msgs);
            }
        }
    }

    fn build_warm_prefix_context(&self) -> WarmPrefixContext {
        let tools = sorted_tool_declarations(&self.agent.state().tools);
        WarmPrefixContext {
            system_prompt: Some(self.static_system_prompt.clone()),
            tools,
            session_id: Some(self.session_id()),
        }
    }

    async fn run_overflow_recovery(&self) -> Result<bool, SessionError> {
        let current_ctx = self
            .session_manager
            .lock()
            .expect("session manager lock")
            .build_session_context();
        let tools = self.agent.state().tools;
        let mut live_msgs =
            build_agent_messages_with_system(&self.static_system_prompt, &tools, &current_ctx.messages);

        let mut shrunk = false;

        // 1. Try L2 batch tool-result pruning first
        let pruned = prune_oversized_tool_results(
            &live_msgs,
            DEFAULT_PRUNE_THRESHOLD_CHARS,
            DEFAULT_PRUNE_HEAD_CHARS,
            DEFAULT_PRUNE_TAIL_CHARS,
        );
        if pruned.stats.pruned_count > 0 {
            live_msgs = pruned.messages;
            self.stats.lock().expect("compaction stats lock").l2_prunes += 1;
            shrunk = true;
        }

        // 2. Run maximal L3 warm-prefix compaction (`keep_recent_tokens = 0`)
        let path_entries = self
            .session_manager
            .lock()
            .expect("session manager lock")
            .get_branch(None);
        if let Some(mut prep) =
            prepare_compaction_with_keep_recent(&path_entries, &self.compaction, 0)
        {
            if pruned.stats.pruned_count > 0 {
                prep.messages_to_summarize = prune_oversized_tool_results(
                    &prep.messages_to_summarize,
                    DEFAULT_PRUNE_THRESHOLD_CHARS,
                    DEFAULT_PRUNE_HEAD_CHARS,
                    DEFAULT_PRUNE_TAIL_CHARS,
                )
                .messages;
            }
            let model = self.agent.state().model;
            let mut opts = self.simple_options.clone().unwrap_or_default();
            if opts.base.api_key.is_none() {
                opts.base.api_key = self.api_key.clone();
            }
            let warm_prefix = self.build_warm_prefix_context();
            match compact_with_warm_prefix(&prep, &warm_prefix, &model, Some(&opts), None).await {
                Ok(result) => {
                    let new_ctx = {
                        let mut sm = self.session_manager.lock().expect("session manager lock");
                        sm.append_compaction(
                            result.summary.clone(),
                            result.first_kept_entry_id.clone(),
                            result.tokens_before,
                            result.details.clone(),
                        )?;
                        sm.build_session_context()
                    };
                    self.stats
                        .lock()
                        .expect("compaction stats lock")
                        .l3_compactions += 1;
                    self.sync_agent_from_context(&new_ctx);
                    return Ok(true);
                }
                Err(err) => {
                    tracing::warn!(error = %err, "overflow L3 compaction failed");
                }
            }
        }

        if shrunk {
            self.agent.replace_messages(live_msgs);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    async fn handle_post_run_and_overflow(&self) -> Result<(), SessionError> {
        let mut overflow_retries = 0usize;

        loop {
            let overflow_err = self
                .mid_loop
                .lock()
                .expect("mid loop lock")
                .last_overflow_error
                .take();

            let Some(err_asst) = overflow_err else {
                self.sync_after_run();
                return Ok(());
            };

            if overflow_retries < DEFAULT_MAX_OVERFLOW_RETRIES && self.run_overflow_recovery().await? {
                overflow_retries += 1;
                self.stats
                    .lock()
                    .expect("compaction stats lock")
                    .overflow_recoveries += 1;
                self.agent.continue_run().await?;
                continue;
            }

            // Recovery exhausted or could not shrink -> persist the overflow assistant error
            let mut sm = self.session_manager.lock().expect("session manager lock");
            sm.append_message(AgentMessage::from(err_asst))?;
            drop(sm);
            self.sync_after_run();
            return Ok(());
        }
    }

    fn apply_diff_gated_runtime_reminders(&self, input: PromptInput) -> PromptInput {
        let mut sections: Vec<String> = Vec::new();

        // 1. Diff-gated working directory reminder (DSH-style: keeps static system prompt cache-warm)
        let current_cwd = self.cwd.lock().expect("cwd lock").clone();
        if !current_cwd.trim().is_empty() {
            let mut last_cwd = self
                .last_reported_cwd
                .lock()
                .expect("last_reported_cwd lock");
            if last_cwd.as_deref() != Some(current_cwd.as_str()) {
                sections.push(format_cwd_reminder(&current_cwd));
                *last_cwd = Some(current_cwd);
            }
        }

        // 2. Diff-gated skills reminder
        let current_skills_body = {
            let guard = self.skills.lock().expect("skills lock");
            format_skills_for_prompt(&guard).trim().to_string()
        };
        if !current_skills_body.is_empty() {
            let mut last_skills = self
                .last_emitted_skills_body
                .lock()
                .expect("skills reminder lock");
            if last_skills.as_deref() != Some(current_skills_body.as_str()) {
                sections.push(current_skills_body.clone());
                *last_skills = Some(current_skills_body);
            }
        }

        if sections.is_empty() {
            return input;
        }

        let block = format!(
            "<system-reminder>\n{}\n</system-reminder>",
            sections.join("\n\n")
        );
        append_reminder_to_prompt_input(input, &block)
    }

    pub async fn prompt(&self, input: impl Into<PromptInput>) -> Result<(), SessionError> {
        self.repeat_reminder
            .lock()
            .expect("repeat reminder lock")
            .reset();
        let prepared_input = self.apply_diff_gated_runtime_reminders(input.into());
        self.agent.prompt(prepared_input).await?;
        self.handle_post_run_and_overflow().await
    }

    /// Restore an exact prepared step on a new branch. The failed suffix
    /// remains inspectable but is never fed back to the model.
    pub async fn resume_step(
        &self,
        leaf: &str,
        messages: Vec<AgentMessage>,
        recovery: pi_agent::StepRecovery,
    ) -> Result<(), SessionError> {
        self.session_manager
            .lock()
            .expect("session manager lock")
            .branch(leaf)?;
        self.agent.replace_messages(messages);
        self.agent.resume_step(recovery).await?;
        self.handle_post_run_and_overflow().await
    }

    pub async fn continue_run(&self) -> Result<(), SessionError> {
        self.agent.continue_run().await?;
        self.handle_post_run_and_overflow().await
    }

    pub fn branch(&self, entry_id: &str) -> Result<(), SessionError> {
        let ctx = {
            let mut sm = self.session_manager.lock().expect("session manager lock");
            sm.branch(entry_id)?;
            sm.build_session_context()
        };
        self.sync_agent_from_context(&ctx);
        Ok(())
    }

    pub fn branch_with_summary(
        &self,
        entry_id: &str,
        summary: impl Into<String>,
        details: Option<Value>,
    ) -> Result<String, SessionError> {
        let (summary_entry_id, ctx) = {
            let mut sm = self.session_manager.lock().expect("session manager lock");
            let from_id = sm.get_leaf_id().unwrap_or("root").to_string();
            sm.branch(entry_id)?;
            let summary_id = sm.append_branch_summary(from_id, summary, details)?;
            let ctx = sm.build_session_context();
            (summary_id, ctx)
        };
        self.sync_agent_from_context(&ctx);
        Ok(summary_entry_id)
    }

    pub async fn compact_now(
        &self,
        custom_instructions: Option<&str>,
    ) -> Result<Option<CompactionResult>, SessionError> {
        let path_entries = {
            let sm = self.session_manager.lock().expect("session manager lock");
            sm.get_branch(None)
        };

        let Some(prep) = prepare_compaction(&path_entries, &self.compaction) else {
            return Ok(None);
        };

        let model = self.agent.state().model;
        let mut opts = self.simple_options.clone().unwrap_or_default();
        if opts.base.api_key.is_none() {
            opts.base.api_key = self.api_key.clone();
        }
        let warm_prefix = self.build_warm_prefix_context();

        let result =
            compact_with_warm_prefix(&prep, &warm_prefix, &model, Some(&opts), custom_instructions)
                .await?;

        let ctx = {
            let mut sm = self.session_manager.lock().expect("session manager lock");
            sm.append_compaction(
                result.summary.clone(),
                result.first_kept_entry_id.clone(),
                result.tokens_before,
                result.details.clone(),
            )?;
            sm.build_session_context()
        };
        self.stats
            .lock()
            .expect("compaction stats lock")
            .l3_compactions += 1;
        self.sync_agent_from_context(&ctx);

        Ok(Some(result))
    }
}
