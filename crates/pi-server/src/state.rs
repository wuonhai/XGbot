use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use pi_agent::{AgentEvent, ThinkingLevel, UnsubscribeFn};
use pi_ai::{
    deepseek_anthropic_model, get_model, known_api, known_provider, Model, SimpleStreamOptions,
    ThinkingLevel as PiThinkingLevel,
};
use pi_session::{
    append_subagent_delegation_guidance, filter_parent_skills, load_skills, AgentSession,
    AgentSessionConfig, LoadSkillsOptions, LoadSkillsResult, SessionManager, SessionSummary,
    SubagentRunReport, SubagentTool, SubagentToolConfig, DEFAULT_SUBAGENT_MAX_DEPTH,
};
use pi_tools::SpillPolicy;
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, RwLock};

use crate::approval::{governed_tool, ApprovalGate, ServerEvent};
use crate::audit::AuditLedger;
use crate::checkpoint::{log_path, Journal, Recorder, Settings};
use crate::config::{apply_model_overrides, ServerConfig, ToolsMode};
use crate::error::ServerError;
use crate::extensions::{Extension, ExtensionInfo, ExtensionRuntime, Registry, SessionInfo};
use crate::providers::ProviderStore;
use crate::router::CreateSessionRequest;
use crate::ui_prompt::append_intelligent_ui_guidance;
use crate::ui_state::{ui_state_path, UiStateStore};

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
    pub(crate) memory: Option<crate::MemoryStore>,
    pub(crate) journal: Journal,
    pub(crate) ui_state: UiStateStore,
    pub(crate) enable_ui: bool,
    pub(crate) enable_web_tools: bool,
    pub(crate) runtime: ExtensionRuntime,
    pub(crate) operation: Arc<tokio::sync::Mutex<()>>,
    pub(crate) last_end: Arc<Mutex<Option<AgentEvent>>>,
    pub session: AgentSession,
    pub approval_gate: ApprovalGate,
    pub event_tx: broadcast::Sender<ServerEvent>,
    pub confirm_tools: Vec<String>,
    pub spill_dir: PathBuf,
    pub subagent_reports: Arc<Mutex<Vec<SubagentRunReport>>>,
    _event_sub: UnsubscribeFn,
}

impl ManagedSession {
    pub(crate) fn reserve(&self) -> Result<tokio::sync::OwnedMutexGuard<()>, ServerError> {
        self.operation
            .clone()
            .try_lock_owned()
            .map_err(|_| ServerError::Conflict("Session is busy".into()))
    }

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
    memory: Option<crate::MemoryStore>,
    config: Arc<ServerConfig>,
    providers: ProviderStore,
    extensions: Arc<Registry>,
    skills_result: Arc<LoadSkillsResult>,
    sessions: Arc<RwLock<HashMap<String, Arc<ManagedSession>>>>,
    audit_ledger: AuditLedger,
}

impl AppState {
    pub fn new(config: ServerConfig) -> Self {
        Self::from_parts(config, Registry::default())
    }

    /// Install trusted extensions before discovering skills or serving sessions.
    pub fn with_extensions(
        mut config: ServerConfig,
        extensions: impl IntoIterator<Item = Extension>,
    ) -> Result<Self, ServerError> {
        let registry = Registry::install(&mut config, extensions)?;
        Ok(Self::from_parts(config, registry))
    }

    /// Opt into a single workspace memory shared by sessions of this host.
    pub fn with_memory(
        config: ServerConfig,
        extensions: impl IntoIterator<Item = Extension>,
    ) -> Result<Self, ServerError> {
        let memory = crate::MemoryStore::open(&config)?;
        let mut state =
            Self::with_extensions(config, extensions.into_iter().chain([memory.extension()]))?;
        state.memory = Some(memory);
        Ok(state)
    }

    pub fn memory(&self) -> Result<&crate::MemoryStore, ServerError> {
        self.memory
            .as_ref()
            .ok_or_else(|| ServerError::NotFound("Learned memory disabled".into()))
    }

    pub fn extensions(&self) -> &[ExtensionInfo] {
        &self.extensions.manifest
    }

    fn from_parts(config: ServerConfig, extensions: Registry) -> Self {
        let skills_result = load_skills(&LoadSkillsOptions {
            cwd: config.cwd.clone(),
            agent_dir: None,
            skill_paths: config.skill_dirs.clone(),
            include_defaults: true,
        });
        let audit_ledger = AuditLedger::new(config.sessions_dir.join("audit_ledger.jsonl"));
        let providers = ProviderStore::new(
            config.config_path.clone(),
            config.providers_file.clone(),
            config.default_model.clone(),
            config.api_key.clone(),
        );
        Self {
            memory: None,
            config: Arc::new(config),
            providers,
            extensions: Arc::new(extensions),
            skills_result: Arc::new(skills_result),
            sessions: Arc::new(RwLock::new(HashMap::new())),
            audit_ledger,
        }
    }

    pub fn providers(&self) -> &ProviderStore {
        &self.providers
    }

    pub fn active_model(&self) -> Model {
        self.providers.active_model()
    }

    pub fn resolve_api_key(&self, provider: &str, base_url: Option<&str>) -> Option<String> {
        self.providers.resolve_api_key(provider, base_url)
    }

    /// Resolve effective [`pi_tools::WebToolsConfig`], honoring `.xgbot/config.toml`
    /// (`ProviderStore`) DeepSeek credentials before falling back to startup config/env.
    pub fn resolve_web_tools_config(&self) -> pi_tools::WebToolsConfig {
        let mut cfg = self.config.web_tools_config.clone().unwrap_or_default();
        if cfg.api_key.is_none() {
            cfg.api_key = self
                .providers
                .resolve_api_key(pi_ai::known_provider::DEEPSEEK, None)
                .or_else(|| self.config.resolve_api_key(pi_ai::known_provider::DEEPSEEK));
        }
        cfg
    }

    /// True when `tools_mode != None` and DeepSeek web tools have a usable API key.
    pub fn web_tools_ready(&self) -> bool {
        self.config.tools_mode != ToolsMode::None && self.resolve_web_tools_config().is_ready()
    }

    /// Effective readiness-gated web tools state for this host or a per-session override.
    pub fn web_tools_active(&self, enable_override: Option<bool>) -> bool {
        enable_override.unwrap_or(self.config.enable_web_tools) && self.web_tools_ready()
    }

    /// Build base tools using runtime-resolved web tool credentials from `ProviderStore`.
    pub fn build_base_tools(&self) -> Vec<Arc<dyn pi_agent::AgentTool>> {
        let mut cfg = (*self.config).clone();
        cfg.web_tools_config = Some(self.resolve_web_tools_config());
        cfg.build_base_tools()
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

    #[allow(clippy::too_many_arguments)]
    fn build_managed_session(
        &self,
        sm: SessionManager,
        journal: Journal,
        mut model: Model,
        mut system_prompt: String,
        mut confirm_tools: Vec<String>,
        mut enable_web_tools: Option<bool>,
        mut enable_ui: bool,
        mut thinking_level: Option<ThinkingLevel>,
    ) -> Result<Arc<ManagedSession>, ServerError> {
        let session_id = sm.session_id().to_string();
        let saved = journal.settings();
        if let Some(cfg) = &saved {
            if cfg.extensions != self.extensions() {
                return Err(ServerError::Conflict(
                    "Session extension mismatch. Restore the original extensions, versions and registration order.".into(),
                ));
            }
            if cfg.session_id != session_id || sm.cwd() != self.config.cwd.to_string_lossy() {
                return Err(ServerError::Conflict(
                    "Checkpoint session or working directory mismatch".into(),
                ));
            }
            let headers = (cfg.model.provider == self.config.default_model.provider
                && cfg.model.base_url == self.config.default_model.base_url)
                .then(|| self.config.default_model.headers.clone())
                .flatten();
            model = cfg.model.clone();
            model.headers = headers;
            system_prompt = cfg.system_prompt.clone();
            confirm_tools = cfg.confirm_tools.clone();
            enable_web_tools = Some(cfg.web);
            enable_ui = cfg.enable_ui;
            thinking_level = Some(cfg.thinking);
        }
        // A session can require more approvals, never drop a host requirement.
        confirm_tools.extend(self.config.confirm_tools.iter().cloned());
        confirm_tools.sort();
        confirm_tools.dedup();
        let (event_tx, _) = broadcast::channel(SESSION_EVENT_CHANNEL_CAPACITY);
        let all_skills = self.skills_result.skills.clone();
        let parent_skills = filter_parent_skills(&all_skills, &self.config.subagent_registry);
        let runtime = self.extensions.open(
            SessionInfo {
                id: &session_id,
                cwd: &self.config.cwd,
                reopening: saved.is_some() || !sm.header().requires_run_log,
            },
            event_tx.clone(),
            self.audit_ledger.clone(),
            &parent_skills,
        )?;
        let approval_gate = ApprovalGate::with_runtime(runtime.clone(), self.audit_ledger.clone());

        let effective_thinking = self.config.resolve_thinking_level(&model, thinking_level);
        let mut compaction = saved
            .as_ref()
            .and_then(|cfg| cfg.compaction)
            .unwrap_or(self.config.compaction);
        let web_enabled = self.web_tools_active(enable_web_tools);
        if saved.is_none() {
            if !self.config.subagent_registry.names().is_empty()
                && self.config.tools_mode != ToolsMode::None
            {
                system_prompt = append_subagent_delegation_guidance(
                    &system_prompt,
                    &self.config.subagent_registry,
                );
            }
            if enable_ui {
                system_prompt = append_intelligent_ui_guidance(&system_prompt);
            }
            runtime.configure(&mut system_prompt, &mut compaction)?;
            sm.checkpoint()?;
            journal.initialize(Settings {
                session_id: session_id.clone(),
                model: model.clone(),
                thinking: effective_thinking,
                system_prompt: system_prompt.clone(),
                confirm_tools: confirm_tools.clone(),
                web: web_enabled,
                enable_ui,
                extensions: self.extensions().to_vec(),
                compaction: Some(compaction),
            })?;
        }
        let ui_state = if enable_ui {
            UiStateStore::open(sm.session_file())
                .unwrap_or_else(|_| UiStateStore::unavailable(sm.session_file()))
        } else {
            UiStateStore::default()
        };

        // Session-scoped L1 disk spill directory strictly inside OS temp dir (never in user cwd).
        let spill_dir = std::env::temp_dir()
            .join("pi-server-spill")
            .join(&session_id);
        let spill_hook = SpillPolicy::new(spill_dir.clone()).into_after_tool_call_hook();

        let mut simple_options = SimpleStreamOptions::default();
        simple_options.base.cache_retention = self.config.cache_retention;
        simple_options.reasoning = PiThinkingLevel::try_from(effective_thinking).ok();

        let api_key = self.resolve_api_key(&model.provider, Some(&model.base_url));
        let subagent_reports = Arc::new(Mutex::new(Vec::<SubagentRunReport>::new()));

        let mut tool_config = (*self.config).clone();
        tool_config.web_tools_config = Some(self.resolve_web_tools_config());
        let nested = |tool| governed_tool(tool, &session_id, &approval_gate, &confirm_tools, None);
        tool_config.discoverable_tools.map_tools(nested);
        let mut parent_tools = tool_config.build_child_base_tools_with_web(Some(web_enabled));
        let child_base_tools = parent_tools.iter().cloned().map(nested).collect();
        if !self.config.subagent_registry.names().is_empty() {
            let subagent_tool = SubagentTool::new(SubagentToolConfig {
                cwd: self.config.cwd.to_string_lossy().into_owned(),
                parent_model: model.clone(),
                parent_thinking_level: effective_thinking,
                registry: self.config.subagent_registry.clone(),
                base_tools: child_base_tools,
                skill_pool: all_skills,
                compaction,
                after_tool_call: Some(spill_hook.clone()),
                stream_fn: Some(crate::approval::child_stream(runtime.clone())),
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

        let tools = parent_tools
            .into_iter()
            .map(|t| {
                governed_tool(
                    t,
                    &session_id,
                    &approval_gate,
                    &confirm_tools,
                    Some(journal.clone()),
                )
            })
            .collect();

        let session = AgentSession::new_with_external_loop_guard(AgentSessionConfig {
            model,
            system_prompt,
            thinking_level: effective_thinking,
            tools,
            session_manager: sm,
            compaction,
            skills: parent_skills,
            stream_fn: Some(journal.model_stream()),
            api_key,
            simple_options: Some(simple_options),
            after_tool_call: Some(spill_hook),
        })?;

        session.agent().set_step_recorder(Arc::new(Recorder {
            journal: journal.clone(),
            manager: session.session_manager(),
            compaction,
            tx: runtime.clone(),
        }));
        let providers_for_key = self.providers.clone();
        let session_base_url = session.agent().state().model.base_url.clone();
        session.agent().set_get_api_key(Some(Arc::new(move |provider: String| {
            let providers = providers_for_key.clone();
            let base_url = session_base_url.clone();
            Box::pin(async move { providers.resolve_api_key(&provider, Some(&base_url)) })
        })));
        let last_end = Arc::new(Mutex::new(None));
        let end_for_sub = last_end.clone();
        let journal_for_sub = journal.clone();
        let tx_for_sub = runtime.clone();
        let event_sub = session.subscribe_sync(move |event, _signal| {
            if let Err(e) = journal_for_sub.observe(&event) {
                tracing::error!(error=%e,"agent event could not be checkpointed");
                // Never publish an unsynced answer fragment.
                return;
            }
            if matches!(event, AgentEvent::AgentEnd { .. }) {
                *end_for_sub.lock().expect("end event lock") = Some(event);
                return;
            }
            if matches!(event, AgentEvent::TurnEnd { .. }) {
                journal_for_sub.emit(&tx_for_sub, "step_end");
            }
            tx_for_sub.send(ServerEvent::Agent(Box::new(event)));
        });

        Ok(Arc::new(ManagedSession {
            memory: self.memory.clone(),
            journal,
            ui_state,
            enable_ui,
            enable_web_tools: web_enabled,
            runtime,
            operation: Arc::default(),
            last_end,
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
        let mut sm = SessionManager::create_with_run_log(cwd_str, &self.config.sessions_dir, true)?;

        if let Some(name) = req.name.filter(|s| !s.trim().is_empty()) {
            sm.append_session_info(Some(name))?;
        }

        let model_overridden = req.provider.is_some()
            || req.model.is_some()
            || req.api.is_some()
            || req.base_url.is_some()
            || req.context_window.is_some()
            || req.max_tokens.is_some();

        let active_default = self.active_model();
        let model = apply_model_overrides(
            &active_default,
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
        sm.append_thinking_level_change(
            self.config
                .resolve_thinking_level(&model, req.thinking_level),
        )?;

        let system_prompt = req
            .system_prompt
            .unwrap_or_else(|| self.config.default_system_prompt.clone());
        let confirm_tools = req
            .confirm_tools
            .unwrap_or_else(|| self.config.confirm_tools.clone());

        let path = sm.session_file().expect("new persisted session").to_owned();
        let journal = Journal::open(&path)?;
        let managed = self
            .build_managed_session(
                sm,
                journal,
                model,
                system_prompt,
                confirm_tools,
                req.enable_web_tools,
                req.enable_ui.unwrap_or(false),
                req.thinking_level,
            )
            .inspect_err(|_| {
                // Only a newly allocated session can be discarded on initialization failure.
                // Reopening an existing session never removes its history.
                if let Err(e) = SessionManager::delete_session(&path) {
                    tracing::warn!(error=%e, "failed to clean up uninitialized session");
                } else if let Err(e) = fs::remove_file(log_path(&path)) {
                    tracing::warn!(error=%e, "failed to clean up uninitialized journal");
                }
            })?;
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

        let mut guard = self.sessions.write().await;
        if let Some(existing) = guard.get(id) {
            return Ok(existing.clone());
        }
        let journal = Journal::open(&summary.path)?;
        let sm = SessionManager::open(&summary.path)?;
        if sm.header().requires_run_log && journal.settings().is_none() {
            return Err(ServerError::Conflict(
                "Missing execution journal. Restore the matching .runs file before continuing."
                    .into(),
            ));
        }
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

        let saved_thinking =
            (ctx.thinking_level != ThinkingLevel::Off).then_some(ctx.thinking_level);
        let managed = self.build_managed_session(
            sm,
            journal,
            model,
            self.config.default_system_prompt.clone(),
            self.config.confirm_tools.clone(),
            None,
            false,
            saved_thinking,
        )?;

        guard.insert(id.to_string(), Arc::clone(&managed));
        Ok(managed)
    }

    pub async fn delete_session(&self, id: &str) -> Result<(), ServerError> {
        let mut guard = self.sessions.write().await;
        // Preserve DELETE's cancellation contract, but wait for the terminal
        // journal commit before unlinking either file.
        let _lease = if let Some(m) = guard.get(id) {
            match m.reserve() {
                Ok(lease) => Some(lease),
                Err(_) if m.session.is_streaming() => {
                    m.session.abort();
                    m.approval_gate.cancel_all();
                    Some(m.operation.clone().lock_owned().await)
                }
                Err(e) => return Err(e),
            }
        } else {
            None
        };
        let removed = guard.remove(id);
        if let Some(managed) = removed {
            managed.approval_gate.cancel_all();
            managed.session.abort();
            managed.session.wait_for_idle().await;
            let session_file = managed.session.session_file();
            let spill_dir = managed.spill_dir.clone();
            // Explicitly drop the managed session (and its locked Journal file
            // handle) BEFORE unlinking `.runs` so Windows NTFS does not leave
            // the path in a delete-pending state.
            drop(managed);
            if let Some(path) = session_file {
                if path.exists() {
                    SessionManager::delete_session(&path)?;
                    if log_path(&path).exists() {
                        fs::remove_file(log_path(&path)).map_err(pi_session::SessionError::Io)?;
                    }
                    if ui_state_path(&path).exists() {
                        let _ = fs::remove_file(ui_state_path(&path));
                    }
                }
            }
            if spill_dir.exists() {
                let _ = fs::remove_dir_all(&spill_dir);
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
        // Verify no other process holds the journal lock, then release our handle
        // before removing the `.runs` file on Windows.
        drop(Journal::open(&summary.path)?);
        SessionManager::delete_session(&summary.path)?;
        fs::remove_file(log_path(&summary.path)).map_err(pi_session::SessionError::Io)?;
        if ui_state_path(&summary.path).exists() {
            let _ = fs::remove_file(ui_state_path(&summary.path));
        }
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
