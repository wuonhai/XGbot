//! Trusted Rust extensions. Register resources once, create hooks per open session.
//! Hooks are synchronous, ordered and deliberately have no handle to tool dispatch.
use crate::{AuditLedger, ContextNote, ServerConfig, ServerError, ServerEvent, StepContext};
use pi_agent::{AgentEvent, AgentTool, AgentToolResult};
use pi_ai::UserContentBlock;
use pi_session::{format_static_date_context, CompactionSettings};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::broadcast;

pub struct SessionInfo<'a> {
    pub id: &'a str,
    pub cwd: &'a Path,
    pub reopening: bool,
}

/// Arguments are validated, including edits from the human approval UI.
pub struct Invocation<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub args: &'a Value,
    pub nested: bool,
}

pub enum Decision {
    Allow,
    Confirm,
    Deny(String),
}

/// Implement only the hooks you need. Parallel calls share the same instance.
/// All except on_event should be pure. Blocking I/O belongs in an AgentTool.
pub trait SessionHooks: Send + Sync {
    /// Return a reason to pause on a failed model attempt. This cannot
    /// authorize a retry that the host would otherwise refuse.
    fn request_error(&self, _error: &crate::RequestError) -> Option<String> {
        None
    }

    /// Return a reason to pause before a new provider attempt. Receipt replay
    /// bypasses this hook. No extension can waive a host budget or manual pause.
    fn pre_step(&self, _step: &crate::PreStep) -> Option<String> {
        None
    }
    /// Append instructions and adjust compaction when creating a session.
    /// The server preserves the resulting settings.
    fn configure(&self, _instructions: &mut String, _compaction: &mut CompactionSettings) {}
    /// Additional context for a new prompt. Never recomputed on resume.
    fn prompt_context(&self, _prompt: &str) -> Option<String> {
        None
    }
    /// Optional, budgeted material for one new model request. Never called on replay.
    fn context(&self, _step: &StepContext<'_>) -> Option<ContextNote> {
        None
    }
    /// A guard can only tighten policy. An edited approval runs the guards again.
    fn guard(&self, _call: &Invocation<'_>) -> Decision {
        Decision::Allow
    }
    /// Replace model-visible content, without changing error, usage or stop flags.
    fn tool_result(
        &self,
        _call: &Invocation<'_>,
        _result: &AgentToolResult,
    ) -> Option<Vec<UserContentBlock>> {
        None
    }
    fn on_event(&self, _event: &ServerEvent) {}
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionInfo {
    pub name: String,
    pub version: String,
    pub tools: Vec<String>,
    pub discoverable: Vec<String>,
}

type Factory = Box<dyn Fn(&SessionInfo<'_>) -> Box<dyn SessionHooks> + Send + Sync>;

/// Host-owned registration. Tool instances are shared, hook instances are per session.
#[must_use]
pub struct Extension {
    info: ExtensionInfo,
    tools: Vec<Arc<dyn AgentTool>>,
    hidden: Vec<(String, Arc<dyn AgentTool>)>,
    skills: Vec<PathBuf>,
    approvals: Vec<String>,
    factory: Option<Factory>,
}

impl Extension {
    pub fn new(name: &str, version: &str) -> Self {
        Self {
            info: ExtensionInfo {
                name: name.into(),
                version: version.into(),
                tools: vec![],
                discoverable: vec![],
            },
            tools: vec![],
            hidden: vec![],
            skills: vec![],
            approvals: vec![],
            factory: None,
        }
    }
    pub fn tool(mut self, tool: Arc<dyn AgentTool>) -> Self {
        self.info.tools.push(tool.name().into());
        self.tools.push(tool);
        self
    }
    pub fn discoverable(mut self, category: &str, tool: Arc<dyn AgentTool>) -> Self {
        self.info.discoverable.push(tool.name().into());
        self.hidden.push((category.into(), tool));
        self
    }
    pub fn skill_dir(mut self, path: impl Into<PathBuf>) -> Self {
        self.skills.push(path.into());
        self
    }
    pub fn require_approval(mut self, name: &str) -> Self {
        self.approvals.push(name.into());
        self
    }
    /// Set the factory for a fresh hook instance on each session open.
    pub fn on_session<H: SessionHooks + 'static>(
        mut self,
        create: impl Fn(&SessionInfo<'_>) -> H + Send + Sync + 'static,
    ) -> Self {
        self.factory = Some(Box::new(move |info| Box::new(create(info))));
        self
    }
}

#[derive(Default)]
pub(crate) struct Registry {
    pub manifest: Vec<ExtensionInfo>,
    factories: Vec<(String, Factory)>,
}

impl Registry {
    pub fn install(
        config: &mut ServerConfig,
        extensions: impl IntoIterator<Item = Extension>,
    ) -> Result<Self, ServerError> {
        let mut registry = Self::default();
        let mut ids = HashSet::new();
        let mut approvals = Vec::new();
        let mut names: HashSet<String> = config
            .build_base_tools()
            .iter()
            .map(|t| t.name().to_owned())
            .collect();
        names.extend(config.discoverable_tools.names());
        // Also reserve names a session can activate later.
        names.extend(["web_search", "web_fetch", "subagent", "tool_hub"].map(String::from));
        for ext in extensions {
            let info = ext.info;
            if info.name.trim().is_empty()
                || info.version.trim().is_empty()
                || info.name == "core"
                || !ids.insert(info.name.clone())
            {
                return Err(ServerError::BadRequest(format!(
                    "Invalid or duplicate extension: {}",
                    info.name
                )));
            }
            for name in info.tools.iter().chain(&info.discoverable) {
                if name.trim().is_empty() || !names.insert(name.clone()) {
                    return Err(ServerError::BadRequest(format!(
                        "{}: invalid or duplicate tool {name}",
                        info.name
                    )));
                }
            }
            config.extra_tools.extend(ext.tools);
            config.skill_dirs.extend(ext.skills);
            approvals.extend(ext.approvals);
            for (category, tool) in ext.hidden {
                let summary = tool
                    .description()
                    .lines()
                    .find(|s| !s.trim().is_empty())
                    .unwrap_or_default()
                    .trim()
                    .to_owned();
                config
                    .discoverable_tools
                    .register_with_category(category, summary, tool);
            }
            if let Some(factory) = ext.factory {
                registry.factories.push((info.name.clone(), factory));
            }
            registry.manifest.push(info);
        }
        // An approval rule can refer to a tool supplied by a later extension.
        for name in approvals {
            if !names.contains(&name) {
                return Err(ServerError::BadRequest(format!(
                    "Unknown approval target: {name}"
                )));
            }
            if !config.confirm_tools.contains(&name) {
                config.confirm_tools.push(name);
            }
        }
        Ok(registry)
    }

    pub fn open(
        &self,
        info: SessionInfo<'_>,
        tx: broadcast::Sender<ServerEvent>,
        audit: AuditLedger,
        skills: &[pi_session::Skill],
    ) -> Result<ExtensionRuntime, ServerError> {
        let mut hooks = Hooks::new();
        for (name, create) in &self.factories {
            let hook = invoke(name, || create(&info))?;
            hooks.push((name.clone(), hook));
        }
        hooks.push((
            "core".into(),
            Box::new(CoreHooks {
                id: info.id.into(),
                cwd: pi_session::format_cwd_reminder(&info.cwd.to_string_lossy()),
                skills: pi_session::format_skills_for_prompt(skills)
                    .trim()
                    .to_owned(),
                audit,
            }),
        ));
        Ok(ExtensionRuntime {
            tx,
            has_custom_hooks: !self.factories.is_empty(),
            hooks: Arc::new(hooks),
        })
    }
}

fn invoke<T>(name: &str, f: impl FnOnce() -> T) -> Result<T, ServerError> {
    catch_unwind(AssertUnwindSafe(f)).map_err(|_| {
        tracing::error!(extension = name, "extension callback panicked");
        ServerError::Internal(format!("Extension {name} failed"))
    })
}

type Hooks = Vec<(String, Box<dyn SessionHooks>)>;

#[derive(Clone)]
pub(crate) struct ExtensionRuntime {
    tx: broadcast::Sender<ServerEvent>,
    hooks: Arc<Hooks>,
    has_custom_hooks: bool,
}

impl ExtensionRuntime {
    pub fn empty(tx: broadcast::Sender<ServerEvent>) -> Self {
        Self {
            tx,
            hooks: Arc::default(),
            has_custom_hooks: false,
        }
    }
    pub fn configure(
        &self,
        prompt: &mut String,
        settings: &mut CompactionSettings,
    ) -> Result<(), ServerError> {
        for (name, h) in self.hooks.iter() {
            let prefix = prompt.clone();
            invoke(name, || h.configure(prompt, settings))?;
            if !prefix.trim().is_empty() && !prompt.starts_with(&prefix) {
                return Err(ServerError::BadRequest(format!(
                    "Extension {name} removed existing instructions"
                )));
            }
        }
        if !settings.threshold_ratio.is_finite() || !settings.retain_ratio.is_finite() {
            return Err(ServerError::BadRequest(
                "Non-finite compaction settings".into(),
            ));
        }
        Ok(())
    }
    pub fn prepare_prompt(&self, mut input: String) -> Result<String, ServerError> {
        for (name, h) in self.hooks.iter() {
            if let Some(text) =
                invoke(name, || h.prompt_context(&input))?.filter(|t| !t.trim().is_empty())
            {
                input.push_str("\n\n<system-reminder>\n");
                input.push_str(&text);
                input.push_str("\n</system-reminder>");
            }
        }
        Ok(input)
    }
    pub fn request_error(&self, error: &crate::RequestError) -> Option<String> {
        self.hooks
            .iter()
            .find_map(|(name, h)| match invoke(name, || h.request_error(error)) {
                Ok(reason) => reason.map(|r| format!("{name}: {r}")),
                Err(_) => Some(format!("{name}: request_error failed")),
            })
    }
    pub fn pre_step(&self, step: &crate::PreStep) -> Option<String> {
        self.hooks
            .iter()
            .find_map(|(name, h)| match invoke(name, || h.pre_step(step)) {
                Ok(reason) => reason.map(|r| format!("{name}: {r}")),
                Err(_) => Some(format!("{name}: pre_step failed")),
            })
    }
    pub fn notes(&self, step: &StepContext<'_>) -> Vec<(String, ContextNote)> {
        self.hooks
            .iter()
            .filter_map(|(name, h)| {
                invoke(name, || h.context(step))
                    .ok()
                    .flatten()
                    .map(|note| (name.clone(), note))
            })
            .collect()
    }
    pub fn guard(&self, call: &Invocation<'_>) -> Result<bool, String> {
        let mut confirm = false;
        for (name, h) in self.hooks.iter() {
            match invoke(name, || h.guard(call)).map_err(|e| e.to_string())? {
                Decision::Allow => {}
                Decision::Confirm => confirm = true,
                Decision::Deny(reason) => return Err(format!("{name}: {reason}")),
            }
        }
        Ok(confirm)
    }
    // The built-in hooks never filter results. Skip cloning arguments in the default host.
    pub fn result_args(&self, args: &Value) -> Option<Value> {
        self.has_custom_hooks.then(|| args.clone())
    }
    pub fn filter(&self, call: &Invocation<'_>, result: &mut AgentToolResult) {
        for (name, h) in self.hooks.iter() {
            if let Ok(Some(content)) = invoke(name, || h.tool_result(call, result)) {
                result.content = content;
                result.structured_content = None;
            }
        }
    }
    pub fn send(&self, event: ServerEvent) {
        for (name, h) in self.hooks.iter() {
            let _ = invoke(name, || h.on_event(&event));
        }
        let _ = self.tx.send(event);
    }
}

// Existing host behavior lives behind the same interface as user extensions.
struct CoreHooks {
    id: String,
    cwd: String,
    skills: String,
    audit: AuditLedger,
}
impl SessionHooks for CoreHooks {
    fn configure(&self, prompt: &mut String, _: &mut CompactionSettings) {
        if !prompt.contains("Current date:") {
            let note = format_static_date_context(&pi_tools::current_date_utc());
            if prompt.trim().is_empty() {
                *prompt = note;
            } else {
                prompt.push_str("\n\n");
                prompt.push_str(&note);
            }
        }
    }
    fn context(&self, step: &StepContext<'_>) -> Option<ContextNote> {
        // Diff-gated reminders can have fallen outside the retained history.
        step.compaction_id?;
        let mut missing = Vec::new();
        for item in [&self.cwd, &self.skills] {
            let present = step.messages.iter().any(|msg| match msg {
                pi_ai::Message::User(user) => match &user.content {
                    pi_ai::UserContent::Text(s) => s.contains(item),
                    pi_ai::UserContent::Blocks(blocks) => blocks
                        .iter()
                        .any(|b| matches!(b,UserContentBlock::Text(t) if t.text.contains(item))),
                },
                _ => false,
            });
            if !item.is_empty() && !present {
                missing.push(item.as_str());
            }
        }
        (!missing.is_empty()).then(|| ContextNote {
            priority: 100,
            text: missing.join("\n\n"),
        })
    }
    fn on_event(&self, event: &ServerEvent) {
        let ServerEvent::Agent(event) = event else {
            return;
        };
        if let AgentEvent::ToolExecutionEnd {
            tool_name,
            result,
            is_error: true,
            ..
        } = event.as_ref()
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
                let _ = self.audit.record(
                    Some(self.id.clone()),
                    "shell_guard_blocked",
                    Some(tool_name.clone()),
                    "blocked",
                    Some(text),
                    Some("shell_guard".into()),
                );
            }
        }
    }
}
