use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use pi_agent::{AgentEvent, AgentTool, ThinkingLevel, UnsubscribeFn};
use pi_ai::{
    deepseek_anthropic_model, get_model, known_api, known_provider, Model, SimpleStreamOptions,
    ThinkingLevel as PiThinkingLevel, UserContentBlock,
};
use pi_session::{
    append_subagent_delegation_guidance, filter_parent_skills, format_static_date_context,
    load_skills, AgentSession, AgentSessionConfig, LoadSkillsOptions, LoadSkillsResult,
    SessionManager, SessionSummary, SubagentRunReport, SubagentTool, SubagentToolConfig,
    DEFAULT_SUBAGENT_MAX_DEPTH,
};
use pi_tools::{current_date_utc, SpillPolicy};
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, RwLock};

use crate::approval::{wrap_tools_with_approval, ApprovalGate, ServerEvent};
use crate::audit::AuditLedger;
use crate::config::{apply_model_overrides, ServerConfig, ToolsMode};
use crate::error::ServerError;
use crate::router::CreateSessionRequest;

const SESSION_EVENT_CHANNEL_CAPACITY: usize = 1024;

/// Aggregated telemetry totals across all subagent runs executed in a session.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentTotals {
    pub runs: usize,
    pub turns: usize,
    pub tool_calls: usize,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub cost_usd: f64,
}

impl SubagentTotals {
    pub fn from_reports(reports: &[SubagentRunReport]) -> Self {
        let mut totals = Self {
            runs: reports.len(),
            ..Default::default()
        };
        for r in reports {
            totals.turns += r.turns;
            totals.tool_calls += r.tool_calls;
            totals.input_tokens = totals.input_tokens.saturating_add(r.input_tokens);
            totals.output_tokens = totals.output_tokens.saturating_add(r.output_tokens);
            totals.cache_read_tokens = totals.cache_read_tokens.saturating_add(r.cache_read_tokens);
            totals.cache_write_tokens = totals
                .cache_write_tokens
                .saturating_add(r.cache_write_tokens);
            totals.cost_usd += r.cost_usd;
        }
        totals
    }
}

/// Runtime handle for an active or reopened session.
pub struct ManagedSession {
    pub session: AgentSession,
    pub approval_gate: ApprovalGate,
    pub event_tx: broadcast::Sender<ServerEvent>,
    pub confirm_tools: Vec<String>,
    pub spill_dir: PathBuf,
    pub subagent_reports: Arc<Mutex<Vec<SubagentRunReport>>>,
    _event_sub: UnsubscribeFn,
}

impl ManagedSession {
    pub fn name(&self) -> Option<String> {
        self.session
            .session_manager()
            .lock()
            .expect("session manager lock")
            .session_name()
            .map(ToString::to_string)
    }

    pub fn subagent_runs(&self) -> Vec<SubagentRunReport> {
        self.subagent_reports
            .lock()
            .expect("subagent reports lock")
            .clone()
    }

    pub fn subagent_totals(&self) -> SubagentTotals {
        let guard = self.subagent_reports.lock().expect("subagent reports lock");
        SubagentTotals::from_reports(&guard)
    }
}

/// Shared application state for the Axum router.
#[derive(Clone)]
pub struct AppState {
    config: Arc<ServerConfig>,
    skills_result: Arc<LoadSkillsResult>,
    sessions: Arc<RwLock<HashMap<String, Arc<ManagedSession>>>>,
    audit_ledger: AuditLedger,
}

impl AppState {
    pub fn new(config: ServerConfig) -> Self {
        let skills_result = load_skills(&LoadSkillsOptions {
            cwd: config.cwd.clone(),
            agent_dir: None,
            skill_paths: config.skill_dirs.clone(),
            include_defaults: true,
        });
        let audit_ledger = AuditLedger::new(config.sessions_dir.join("audit_ledger.jsonl"));
        Self {
            config: Arc::new(config),
            skills_result: Arc::new(skills_result),
            sessions: Arc::new(RwLock::new(HashMap::new())),
            audit_ledger,
        }
    }

    pub fn config(&self) -> &ServerConfig {
        &self.config
    }

    pub fn skills_result(&self) -> &LoadSkillsResult {
        &self.skills_result
    }

    pub fn audit_ledger(&self) -> &AuditLedger {
        &self.audit_ledger
    }

    fn build_managed_session(
        &self,
        sm: SessionManager,
        model: Model,
        system_prompt: String,
        confirm_tools: Vec<String>,
        enable_web_tools: Option<bool>,
        thinking_level: Option<ThinkingLevel>,
    ) -> Result<Arc<ManagedSession>, ServerError> {
        let session_id = sm.session_id().to_string();
        let (event_tx, _) = broadcast::channel(SESSION_EVENT_CHANNEL_CAPACITY);
        let approval_gate = ApprovalGate::with_audit(event_tx.clone(), self.audit_ledger.clone());

        // Session-scoped L1 disk spill directory strictly inside OS temp dir (never in user cwd).
        let spill_dir = std::env::temp_dir()
            .join("pi-server-spill")
            .join(&session_id);
        let spill_hook = SpillPolicy::new(spill_dir.clone()).into_after_tool_call_hook();

        let effective_thinking = self.config.resolve_thinking_level(&model, thinking_level);

        let mut simple_options = SimpleStreamOptions::default();
        simple_options.base.cache_retention = self.config.cache_retention;
        simple_options.reasoning = PiThinkingLevel::try_from(effective_thinking).ok();

        let api_key = self.config.resolve_api_key(&model.provider);
        let all_skills = self.skills_result.skills.clone();
        let parent_skills = filter_parent_skills(&all_skills, &self.config.subagent_registry);
        let subagent_reports = Arc::new(Mutex::new(Vec::<SubagentRunReport>::new()));

        let child_base_tools = self
            .config
            .build_child_base_tools_with_web(enable_web_tools);
        let mut parent_tools: Vec<Arc<dyn AgentTool>> = child_base_tools.clone();
        if !self.config.subagent_registry.names().is_empty() {
            let subagent_tool = SubagentTool::new(SubagentToolConfig {
                cwd: self.config.cwd.to_string_lossy().into_owned(),
                parent_model: model.clone(),
                parent_thinking_level: effective_thinking,
                registry: self.config.subagent_registry.clone(),
                base_tools: child_base_tools,
                skill_pool: all_skills,
                compaction: self.config.compaction,
                after_tool_call: Some(spill_hook.clone()),
                stream_fn: None,
                api_key: api_key.clone(),
                simple_options: Some(simple_options.clone()),
                model_resolver: self.config.subagent_model_resolver.clone(),
                reports: Some(Arc::clone(&subagent_reports)),
                current_depth: 0,
                max_depth: DEFAULT_SUBAGENT_MAX_DEPTH,
            });
            parent_tools.push(Arc::new(subagent_tool));
            parent_tools.sort_by(|a, b| a.name().cmp(b.name()));
        }

        let tools =
            wrap_tools_with_approval(parent_tools, &session_id, &confirm_tools, &approval_gate);

        let mut effective_system_prompt = if !self.config.subagent_registry.names().is_empty()
            && self.config.tools_mode != ToolsMode::None
        {
            append_subagent_delegation_guidance(&system_prompt, &self.config.subagent_registry)
        } else {
            system_prompt
        };
        if !effective_system_prompt.contains("Current date:") {
            let date_note = format_static_date_context(&current_date_utc());
            if effective_system_prompt.trim().is_empty() {
                effective_system_prompt = date_note;
            } else {
                effective_system_prompt.push_str("\n\n");
                effective_system_prompt.push_str(&date_note);
            }
        }

        let session = AgentSession::new(AgentSessionConfig {
            model,
            system_prompt: effective_system_prompt,
            thinking_level: effective_thinking,
            tools,
            session_manager: sm,
            compaction: self.config.compaction,
            skills: parent_skills,
            stream_fn: None,
            api_key,
            simple_options: Some(simple_options),
            after_tool_call: Some(spill_hook),
        })?;

        let tx_for_sub = event_tx.clone();
        let ledger_for_sub = self.audit_ledger.clone();
        let sid_for_sub = session_id.clone();
        let event_sub = session.subscribe_sync(move |event, _signal| {
            if let AgentEvent::ToolExecutionEnd {
                tool_name,
                result,
                is_error: true,
                ..
            } = &event
            {
                let text = result
                    .content
                    .iter()
                    .filter_map(|b| match b {
                        UserContentBlock::Text(t) => Some(t.text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                if text.contains("[shell_guard:") {
                    let _ = ledger_for_sub.record(
                        Some(sid_for_sub.clone()),
                        "shell_guard_blocked",
                        Some(tool_name.clone()),
                        "blocked",
                        Some(text),
                        Some("shell_guard".to_string()),
                    );
                }
            }
            let _ = tx_for_sub.send(ServerEvent::Agent(Box::new(event)));
        });

        Ok(Arc::new(ManagedSession {
            session,
            approval_gate,
            event_tx,
            confirm_tools,
            spill_dir,
            subagent_reports,
            _event_sub: event_sub,
        }))
    }

    pub async fn create_session(
        &self,
        req: CreateSessionRequest,
    ) -> Result<Arc<ManagedSession>, ServerError> {
        let cwd_str = self.config.cwd.to_string_lossy().into_owned();
        let mut sm = SessionManager::create(cwd_str, &self.config.sessions_dir)?;

        if let Some(name) = req.name.filter(|s| !s.trim().is_empty()) {
            sm.append_session_info(Some(name))?;
        }

        let model_overridden = req.provider.is_some()
            || req.model.is_some()
            || req.api.is_some()
            || req.base_url.is_some()
            || req.context_window.is_some()
            || req.max_tokens.is_some();

        let model = apply_model_overrides(
            &self.config.default_model,
            req.provider,
            req.model,
            req.api,
            req.base_url,
            req.context_window,
            req.max_tokens,
        );
        if model_overridden {
            sm.append_model_change(model.provider.clone(), model.id.clone())?;
        }
        if let Some(level) = req.thinking_level {
            sm.append_thinking_level_change(level)?;
        }

        let system_prompt = req
            .system_prompt
            .unwrap_or_else(|| self.config.default_system_prompt.clone());
        let confirm_tools = req
            .confirm_tools
            .unwrap_or_else(|| self.config.confirm_tools.clone());

        let managed = self.build_managed_session(
            sm,
            model,
            system_prompt,
            confirm_tools,
            req.enable_web_tools,
            req.thinking_level,
        )?;
        let id = managed.session.session_id();
        self.sessions
            .write()
            .await
            .insert(id.clone(), Arc::clone(&managed));
        let _ = self.audit_ledger.record(
            Some(id),
            "session_created",
            None,
            "created",
            managed.name(),
            Some("api".to_string()),
        );
        Ok(managed)
    }

    pub async fn get_or_open_session(&self, id: &str) -> Result<Arc<ManagedSession>, ServerError> {
        if let Some(existing) = self.sessions.read().await.get(id).cloned() {
            return Ok(existing);
        }

        let summaries = SessionManager::list_sessions(&self.config.sessions_dir)?;
        let summary = summaries
            .into_iter()
            .find(|s| s.id == id)
            .ok_or_else(|| ServerError::NotFound(format!("Session '{id}' not found")))?;

        let sm = SessionManager::open(&summary.path)?;
        let ctx = sm.build_session_context();
        let model = match ctx.model {
            Some((provider, model_id)) => {
                if provider == self.config.default_model.provider
                    && model_id == self.config.default_model.id
                {
                    self.config.default_model.clone()
                } else if provider == known_provider::DEEPSEEK
                    && self.config.default_model.api == known_api::ANTHROPIC_MESSAGES
                {
                    deepseek_anthropic_model(&model_id)
                } else if let Some(builtin) = get_model(&provider, &model_id) {
                    builtin
                } else {
                    let mut m = self.config.default_model.clone();
                    m.provider = provider;
                    m.id = model_id.clone();
                    m.name = model_id;
                    m
                }
            }
            None => self.config.default_model.clone(),
        };

        let saved_thinking = (ctx.thinking_level != ThinkingLevel::Off).then_some(ctx.thinking_level);
        let managed = self.build_managed_session(
            sm,
            model,
            self.config.default_system_prompt.clone(),
            self.config.confirm_tools.clone(),
            None,
            saved_thinking,
        )?;

        let mut guard = self.sessions.write().await;
        if let Some(existing) = guard.get(id).cloned() {
            return Ok(existing);
        }
        guard.insert(id.to_string(), Arc::clone(&managed));
        Ok(managed)
    }

    pub async fn delete_session(&self, id: &str) -> Result<(), ServerError> {
        let removed = self.sessions.write().await.remove(id);
        if let Some(managed) = removed {
            managed.approval_gate.cancel_all();
            managed.session.abort();
            managed.session.wait_for_idle().await;
            if let Some(path) = managed.session.session_file() {
                if path.exists() {
                    SessionManager::delete_session(path)?;
                }
            }
            if managed.spill_dir.exists() {
                let _ = fs::remove_dir_all(&managed.spill_dir);
            }
            let _ = self.audit_ledger.record(
                Some(id.to_string()),
                "session_deleted",
                None,
                "deleted",
                None,
                Some("api".to_string()),
            );
            return Ok(());
        }

        let summaries = SessionManager::list_sessions(&self.config.sessions_dir)?;
        let summary = summaries
            .into_iter()
            .find(|s| s.id == id)
            .ok_or_else(|| ServerError::NotFound(format!("Session '{id}' not found")))?;
        SessionManager::delete_session(&summary.path)?;
        let spill_dir = std::env::temp_dir().join("pi-server-spill").join(id);
        if spill_dir.exists() {
            let _ = fs::remove_dir_all(spill_dir);
        }
        let _ = self.audit_ledger.record(
            Some(id.to_string()),
            "session_deleted",
            None,
            "deleted",
            None,
            Some("api".to_string()),
        );
        Ok(())
    }

    pub fn list_sessions(&self) -> Result<Vec<SessionSummary>, ServerError> {
        Ok(SessionManager::list_sessions(&self.config.sessions_dir)?)
    }
}
