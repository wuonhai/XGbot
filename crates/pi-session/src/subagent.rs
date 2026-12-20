//! Declarative in-process `subagent` delegation tool with context & skill isolation,
//! mode-aware model routing (`deep` -> `deepseek-reasoner`, `fast` -> `deepseek-chat`),
//! recursion depth guards, and aggregated run telemetry.

use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use async_trait::async_trait;
use pi_agent::{
    AfterToolCallHook, AgentEvent, AgentTool, AgentToolResult, AgentToolUpdateCallback, StreamFn,
    ThinkingLevel,
};
use pi_ai::{
    calculate_cost, deepseek_anthropic_model, known_provider, AbortSignal, CacheRetention,
    ContentBlock, JsonValue, Model, SimpleStreamOptions, StopReason, DEEPSEEK_ANTHROPIC_BASE_URL,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::agent_session::{AgentSession, AgentSessionConfig, CompactionStats};
use crate::compaction::CompactionSettings;
use crate::session_manager::SessionManager;
use crate::skills::Skill;

pub const SUBAGENT_TOOL_NAME: &str = "subagent";
pub const DEFAULT_SUBAGENT_MAX_DEPTH: usize = 1;
pub const DOCUMENT_PRESET_NAME: &str = "document";
pub const DOCUMENT_OFFICE_SKILL_NAME: &str = "document-office";

const DOCUMENT_PRESET_SYSTEM_PROMPT: &str = "\
You are an autonomous document and quantitative modeling specialist subagent.

Core responsibilities:
1. Inspect all referenced workspace files thoroughly before designing or editing any deliverable.
2. Produce institutional-grade Excel (.xlsx), Word (.docx), and PDF (.pdf) deliverables directly on disk using your available tools and Python/office scripts.
3. For Excel workbooks (.xlsx): build clean formulas (never hardcode derived totals), and ALWAYS recalculate and audit every workbook using the available Rust/Python Excel formula engine (e.g. formualizer / office skill recipe) to verify ZERO formula errors (#REF!, #DIV/0!, #VALUE!, #NAME?, #N/A). Never write a hand-rolled Excel formula parser.
4. For multi-deliverable tasks (e.g. paired .xlsx + .docx/.pdf): cross-check every headline number, table, percentage, and constraint across all documents against the recalculated workbook values so there are zero discrepancies.
5. Before finishing, explicitly verify on disk that EVERY required deliverable file exists, is non-empty, and passes verification checks.
6. Return a concise, structured final handoff report containing:
   - Exact workspace file paths created or modified
   - Key verified numerical metrics and reconciliation results
   - Formula audit & compliance/red-line check status
   - Any caveats or unresolved issues";

/// Reasoning depth / model tier for a subagent invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SubagentMode {
    #[default]
    Deep,
    Fast,
}

impl SubagentMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            SubagentMode::Deep => "deep",
            SubagentMode::Fast => "fast",
        }
    }
}

/// Declarative specification of a specialist subagent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentPreset {
    pub name: String,
    pub description: String,
    pub default_mode: SubagentMode,
    pub system_prompt: String,
    pub skill_names: Vec<String>,
}

/// Registry of declarative [`SubagentPreset`] definitions.
#[derive(Debug, Clone, Default)]
pub struct SubagentRegistry {
    presets: BTreeMap<String, SubagentPreset>,
}

impl SubagentRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_default_document_preset() -> Self {
        let mut reg = Self::new();
        reg.register(default_document_preset());
        reg
    }

    pub fn register(&mut self, preset: SubagentPreset) -> &mut Self {
        self.presets.insert(preset.name.clone(), preset);
        self
    }

    pub fn get(&self, name: &str) -> Option<&SubagentPreset> {
        self.presets.get(name)
    }

    pub fn names(&self) -> Vec<String> {
        self.presets.keys().cloned().collect()
    }

    pub fn presets(&self) -> Vec<&SubagentPreset> {
        self.presets.values().collect()
    }

    /// Union of all skill names claimed by registered presets (reserved for subagents).
    pub fn reserved_skill_names(&self) -> HashSet<String> {
        self.presets
            .values()
            .flat_map(|p| p.skill_names.iter().cloned())
            .collect()
    }

    /// Format a concise, byte-static `<subagent_delegation>` policy block for parent system prompts.
    /// Returns `None` when no presets are registered.
    pub fn format_delegation_guidance(&self) -> Option<String> {
        if self.presets.is_empty() {
            return None;
        }
        let mut lines = vec![
            "<subagent_delegation>".to_string(),
            "Subagent Delegation Policy:".to_string(),
            "- Handle simple queries, quick inspections, and routine single-step lookups directly in the main session.".to_string(),
            "- MANDATORY: Whenever a task requires creating, modifying, or deeply auditing formal Office/PDF deliverables (.xlsx, .docx, .pdf), multi-file quantitative/financial modeling, or complex multi-constraint analytical reports, you MUST delegate execution to `subagent(preset=\"document\")` rather than authoring/computing deliverables directly in the main session.".to_string(),
            "- Omit `mode` (defaults to \"deep\" -> deepseek-reasoner) unless ALL 3 objective mechanical downgrade criteria hold simultaneously: (1) pure mechanical export or template fill with NO new formula derivation or cross-sheet reconciliation; (2) single data source with NO cross-file verification or conflict resolution; (3) NO analytical conclusions, risk judgments, or red-line compliance checks required.".to_string(),
            "- Pass ALL workspace paths, environment/directory notes, exact target deliverable filenames, numerical rules, and constraints verbatim in `task` (and list key files in `files`), because the subagent starts with a clean isolated context.".to_string(),
            "- After `subagent` returns, verify the reported deliverables and status cleanly before answering the user.".to_string(),
            "Registered presets:".to_string(),
        ];
        for preset in self.presets.values() {
            lines.push(format!(
                "- `{}` (default mode=\"{}\"): {}",
                preset.name,
                preset.default_mode.as_str(),
                preset.description
            ));
        }
        lines.push("</subagent_delegation>".to_string());
        Some(lines.join("\n"))
    }
}

/// Append byte-static `<subagent_delegation>` guidance to `base_prompt` idempotently.
pub fn append_subagent_delegation_guidance(
    base_prompt: &str,
    registry: &SubagentRegistry,
) -> String {
    if base_prompt.contains("<subagent_delegation>") {
        return base_prompt.to_string();
    }
    let Some(guidance) = registry.format_delegation_guidance() else {
        return base_prompt.to_string();
    };
    if base_prompt.trim().is_empty() {
        guidance
    } else {
        format!("{base_prompt}\n\n{guidance}")
    }
}

/// Build the default `document` specialist preset (default `deep`, skill `document-office`).
pub fn default_document_preset() -> SubagentPreset {
    SubagentPreset {
        name: DOCUMENT_PRESET_NAME.to_string(),
        description: "Autonomous specialist for creating, modifying, and auditing Excel (.xlsx), Word (.docx), and PDF (.pdf) deliverables and multi-file financial/quantitative models.".to_string(),
        default_mode: SubagentMode::Deep,
        system_prompt: DOCUMENT_PRESET_SYSTEM_PROMPT.to_string(),
        skill_names: vec![DOCUMENT_OFFICE_SKILL_NAME.to_string()],
    }
}

/// Filter out subagent-reserved skills so they are never leaked into a parent session.
pub fn filter_parent_skills(skills: &[Skill], registry: &SubagentRegistry) -> Vec<Skill> {
    let reserved = registry.reserved_skill_names();
    skills
        .iter()
        .filter(|s| !reserved.contains(&s.name))
        .cloned()
        .collect()
}

/// Resolves the child [`Model`] given the requested [`SubagentMode`] and parent [`Model`].
pub type SubagentModelResolver = Arc<dyn Fn(SubagentMode, &Model) -> Model + Send + Sync>;

fn is_standard_deepseek_base_url(url: &str) -> bool {
    let trimmed = url.trim().trim_end_matches('/');
    trimmed.is_empty()
        || trimmed == "https://api.deepseek.com"
        || trimmed == "https://api.deepseek.com/v1"
        || trimmed == DEEPSEEK_ANTHROPIC_BASE_URL
}

/// Default resolver routing DeepSeek parents to Anthropic 400K/128K `deepseek-reasoner` (`Deep`)
/// or `deepseek-chat` (`Fast`), preserving custom proxy `base_url`s, and cloning the parent model
/// for non-DeepSeek providers.
pub fn default_subagent_model_resolver(mode: SubagentMode, parent_model: &Model) -> Model {
    if parent_model.provider == known_provider::DEEPSEEK {
        // Unified DeepSeek reasoning models (e.g. `deepseek-flash`) keep the same model ID;
        // depth is controlled via `ThinkingLevel` -> Anthropic `output_config.effort`.
        if parent_model.id == "deepseek-flash"
            || (parent_model.reasoning && !parent_model.id.contains("reasoner"))
        {
            return parent_model.clone();
        }
        // Legacy split `deepseek-chat` / `deepseek-reasoner` routing.
        let mut child = match mode {
            SubagentMode::Deep => deepseek_anthropic_model("deepseek-reasoner"),
            SubagentMode::Fast => deepseek_anthropic_model("deepseek-chat"),
        };
        if !is_standard_deepseek_base_url(&parent_model.base_url) {
            child.base_url = parent_model.base_url.clone();
        }
        child
    } else {
        parent_model.clone()
    }
}

/// Resolve child [`ThinkingLevel`] from preset default mode, optional explicit mode override,
/// and parent [`ThinkingLevel`] (DSH thinking inheritance).
pub fn resolve_child_thinking_level(
    preset_default_mode: SubagentMode,
    requested_mode: Option<SubagentMode>,
    parent_level: ThinkingLevel,
) -> ThinkingLevel {
    match requested_mode {
        None => {
            if parent_level == ThinkingLevel::Off && preset_default_mode == SubagentMode::Deep {
                ThinkingLevel::High
            } else {
                parent_level
            }
        }
        Some(SubagentMode::Deep) => match parent_level {
            ThinkingLevel::Max | ThinkingLevel::Xhigh => parent_level,
            _ => ThinkingLevel::High,
        },
        Some(SubagentMode::Fast) => match parent_level {
            ThinkingLevel::Off => ThinkingLevel::Off,
            _ => ThinkingLevel::Low,
        },
    }
}

fn thinking_level_str(level: ThinkingLevel) -> &'static str {
    match level {
        ThinkingLevel::Off => "off",
        ThinkingLevel::Minimal => "minimal",
        ThinkingLevel::Low => "low",
        ThinkingLevel::Medium => "medium",
        ThinkingLevel::High => "high",
        ThinkingLevel::Xhigh => "xhigh",
        ThinkingLevel::Max => "max",
    }
}

/// Telemetry & spend report produced for every completed subagent run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentRunReport {
    pub preset: String,
    pub mode: SubagentMode,
    pub thinking_level: ThinkingLevel,
    pub model_id: String,
    pub api: String,
    pub turns: usize,
    pub tool_calls: usize,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub cost_usd: f64,
    pub compaction_stats: CompactionStats,
    pub duration_ms: u64,
    pub is_error: bool,
}

/// Configuration for [`SubagentTool`].
#[derive(Clone)]
pub struct SubagentToolConfig {
    pub cwd: String,
    pub parent_model: Model,
    pub parent_thinking_level: ThinkingLevel,
    pub registry: SubagentRegistry,
    pub base_tools: Vec<Arc<dyn AgentTool>>,
    pub skill_pool: Vec<Skill>,
    pub compaction: CompactionSettings,
    pub after_tool_call: Option<AfterToolCallHook>,
    pub stream_fn: Option<StreamFn>,
    pub api_key: Option<String>,
    pub simple_options: Option<SimpleStreamOptions>,
    pub model_resolver: Option<SubagentModelResolver>,
    pub reports: Option<Arc<Mutex<Vec<SubagentRunReport>>>>,
    pub current_depth: usize,
    pub max_depth: usize,
}

fn build_tool_description(registry: &SubagentRegistry) -> String {
    let mut lines = vec![
        "Delegate a self-contained specialist task to an isolated in-process subagent with its own clean context window.".to_string(),
        String::new(),
        "Available presets:".to_string(),
    ];
    for preset in registry.presets() {
        lines.push(format!(
            "- `{}` (default mode: `{}`): {}",
            preset.name,
            preset.default_mode.as_str(),
            preset.description
        ));
    }
    lines.push(String::new());
    lines.push("Delegation & Mode Selection Policy (2-stage filter):".to_string());
    lines.push("1. Delegate to `document` whenever creating, modifying, or analyzing Excel (.xlsx), Word (.docx), or PDF (.pdf) deliverables, or performing multi-file financial/quantitative modeling and reconciliation.".to_string());
    lines.push("2. Default `mode` is `deep` (high-reasoning `deepseek-reasoner`). NEVER downgrade to `fast` (`deepseek-chat`) unless ALL 3 objective criteria hold simultaneously:".to_string());
    lines.push("   (a) Pure mechanical export or template fill with NO new formula derivation or cross-sheet reconciliation;".to_string());
    lines.push("   (b) Single data source with NO cross-file verification or conflict resolution;".to_string());
    lines.push("   (c) NO analytical conclusions, risk judgments, or compliance/red-line checking required.".to_string());
    lines.push("3. Context isolation: the subagent does NOT see parent conversation history. Never summarize away file paths or requirements when delegating — pass exact workspace paths, target deliverable filenames, numerical rules, and constraints verbatim (and list key files in `files`).".to_string());
    lines.join("\n")
}

fn build_tool_parameters(registry: &SubagentRegistry) -> JsonValue {
    let preset_names: Vec<JsonValue> = registry
        .names()
        .into_iter()
        .map(JsonValue::String)
        .collect();
    json!({
        "type": "object",
        "properties": {
            "preset": {
                "type": "string",
                "enum": preset_names,
                "description": "Registered specialist subagent preset name."
            },
            "task": {
                "type": "string",
                "description": "Complete self-contained task specification with verbatim workspace paths, target deliverable filenames, and all constraints."
            },
            "mode": {
                "type": "string",
                "enum": ["deep", "fast"],
                "description": "Optional reasoning tier override. Omit to use the preset default (`deep` for `document`). Use `fast` ONLY when all 3 mechanical downgrade criteria hold."
            },
            "files": {
                "type": "array",
                "items": { "type": "string" },
                "description": "Optional list of exact workspace file paths relevant to the task."
            }
        },
        "required": ["preset", "task"]
    })
}

/// In-process `subagent` delegation tool implementing [`pi_agent::AgentTool`].
pub struct SubagentTool {
    config: SubagentToolConfig,
    description: String,
    parameters: JsonValue,
}

impl SubagentTool {
    pub fn new(config: SubagentToolConfig) -> Self {
        let description = build_tool_description(&config.registry);
        let parameters = build_tool_parameters(&config.registry);
        Self {
            config,
            description,
            parameters,
        }
    }

    pub fn config(&self) -> &SubagentToolConfig {
        &self.config
    }

    fn build_child_tools(&self, child_thinking: ThinkingLevel) -> Vec<Arc<dyn AgentTool>> {
        let mut child_tools: Vec<Arc<dyn AgentTool>> = self
            .config
            .base_tools
            .iter()
            .filter(|t| t.name() != SUBAGENT_TOOL_NAME)
            .cloned()
            .collect();

        if self.config.current_depth + 1 < self.config.max_depth {
            let mut nested_cfg = self.config.clone();
            nested_cfg.current_depth += 1;
            nested_cfg.parent_thinking_level = child_thinking;
            nested_cfg.base_tools = child_tools.clone();
            child_tools.push(Arc::new(SubagentTool::new(nested_cfg)));
        }

        child_tools
    }

    fn record_report(&self, report: &SubagentRunReport) {
        if let Some(collector) = &self.config.reports {
            collector
                .lock()
                .expect("subagent reports lock")
                .push(report.clone());
        }
    }
}

#[derive(Default)]
struct RunTelemetryAccumulator {
    turns: usize,
    tool_calls: usize,
    input_tokens: u64,
    output_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
    cost_usd: f64,
    last_assistant_text: String,
    last_error_message: Option<String>,
    is_error: bool,
}

fn extract_assistant_text(content: &[ContentBlock]) -> String {
    content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

#[async_trait]
impl AgentTool for SubagentTool {
    fn name(&self) -> &str {
        SUBAGENT_TOOL_NAME
    }

    fn label(&self) -> &str {
        "Subagent"
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> JsonValue {
        self.parameters.clone()
    }

    async fn execute(
        &self,
        _tool_call_id: String,
        params: JsonValue,
        signal: Option<AbortSignal>,
        _on_update: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String> {
        // 1. Recursion depth guard
        if self.config.current_depth >= self.config.max_depth {
            return Err(format!(
                "Subagent recursion depth limit reached (current_depth={}, max_depth={})",
                self.config.current_depth, self.config.max_depth
            ));
        }

        if signal.as_ref().is_some_and(AbortSignal::is_aborted) {
            return Err("Subagent execution aborted before start".to_string());
        }

        // 2. Parse and validate parameters
        let preset_name = params
            .get("preset")
            .and_then(JsonValue::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "Missing required string parameter 'preset'".to_string())?;

        let preset = self.config.registry.get(preset_name).ok_or_else(|| {
            format!(
                "Unknown subagent preset '{preset_name}' (available: {:?})",
                self.config.registry.names()
            )
        })?;

        let task = params
            .get("task")
            .and_then(JsonValue::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "Subagent 'task' must be a non-empty string".to_string())?;

        let requested_mode = match params.get("mode") {
            None | Some(JsonValue::Null) => None,
            Some(JsonValue::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
                "deep" => Some(SubagentMode::Deep),
                "fast" => Some(SubagentMode::Fast),
                other => {
                    return Err(format!(
                        "Invalid subagent mode '{other}' (expected 'deep' or 'fast')"
                    ));
                }
            },
            Some(_) => {
                return Err("Subagent 'mode' must be a string ('deep' or 'fast')".to_string());
            }
        };
        let mode = requested_mode.unwrap_or(preset.default_mode);

        let files: Vec<String> = match params.get("files") {
            None | Some(JsonValue::Null) => Vec::new(),
            Some(JsonValue::Array(arr)) => arr
                .iter()
                .filter_map(JsonValue::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
            Some(_) => {
                return Err("Subagent 'files' must be an array of strings".to_string());
            }
        };

        // 3. Resolve child model
        let child_model = match &self.config.model_resolver {
            Some(resolver) => resolver(mode, &self.config.parent_model),
            None => default_subagent_model_resolver(mode, &self.config.parent_model),
        };

        // 4. Filter isolated skills for this preset ONLY
        let allowed_skills: HashSet<&str> =
            preset.skill_names.iter().map(String::as_str).collect();
        let child_skills: Vec<Skill> = self
            .config
            .skill_pool
            .iter()
            .filter(|s| allowed_skills.contains(s.name.as_str()))
            .cloned()
            .collect();

        // 5. Build isolated child tools & options
        let child_thinking = resolve_child_thinking_level(
            preset.default_mode,
            requested_mode,
            self.config.parent_thinking_level,
        );
        let child_tools = self.build_child_tools(child_thinking);
        let mut child_opts = self.config.simple_options.clone().unwrap_or_default();
        if child_opts.base.cache_retention.is_none() {
            child_opts.base.cache_retention = Some(CacheRetention::Short);
        }
        child_opts.reasoning = pi_ai::ThinkingLevel::try_from(child_thinking).ok();

        // Keep child static system prompt byte-static (no `cwd`); `AgentSession` automatically
        // delivers `Current working directory: "<escaped>".` via its diff-gated `<system-reminder>`.
        let child_session = AgentSession::new(AgentSessionConfig {
            model: child_model.clone(),
            system_prompt: preset.system_prompt.clone(),
            thinking_level: child_thinking,
            tools: child_tools,
            session_manager: SessionManager::in_memory(self.config.cwd.clone()),
            compaction: self.config.compaction,
            skills: child_skills,
            stream_fn: self.config.stream_fn.clone(),
            api_key: self.config.api_key.clone(),
            simple_options: Some(child_opts),
            after_tool_call: self.config.after_tool_call.clone(),
        })
        .map_err(|e| format!("Failed to initialize subagent session: {e}"))?;

        // 6. Subscribe to collect exact per-turn telemetry
        let acc = Arc::new(Mutex::new(RunTelemetryAccumulator::default()));
        let acc_for_sub = Arc::clone(&acc);
        let model_for_cost = child_model.clone();
        let _sub = child_session.subscribe_sync(move |event, _sig| {
            if let AgentEvent::TurnEnd {
                message,
                tool_results,
            } = event
            {
                let mut guard = acc_for_sub.lock().expect("subagent telemetry lock");
                guard.turns += 1;
                guard.tool_calls += tool_results.len();
                if let Some(asst) = message.as_assistant() {
                    guard.input_tokens = guard.input_tokens.saturating_add(asst.usage.input);
                    guard.output_tokens = guard.output_tokens.saturating_add(asst.usage.output);
                    guard.cache_read_tokens = guard
                        .cache_read_tokens
                        .saturating_add(asst.usage.cache_read);
                    guard.cache_write_tokens = guard
                        .cache_write_tokens
                        .saturating_add(asst.usage.cache_write);

                    let turn_cost = if asst.usage.cost.total > 0.0 {
                        asst.usage.cost.total
                    } else {
                        let mut usage_copy = asst.usage.clone();
                        calculate_cost(&model_for_cost, &mut usage_copy).total
                    };
                    guard.cost_usd += turn_cost;

                    let text = extract_assistant_text(&asst.content);
                    if !text.trim().is_empty() {
                        guard.last_assistant_text = text;
                    }
                    if matches!(asst.stop_reason, StopReason::Error | StopReason::Aborted) {
                        guard.is_error = true;
                        guard.last_error_message = asst.error_message.clone();
                    } else {
                        guard.is_error = false;
                        guard.last_error_message = None;
                    }
                }
            }
        });

        // 7. Build child prompt and propagate parent AbortSignal
        let mut child_prompt = task.to_string();
        if !files.is_empty() {
            child_prompt.push_str("\n\nReferenced workspace files:");
            for f in &files {
                child_prompt.push_str(&format!("\n- {f}"));
            }
        }

        let abort_watcher = signal.map(|sig| {
            let child_for_abort = child_session.clone();
            tokio::spawn(async move {
                sig.cancelled().await;
                child_for_abort.abort();
            })
        });

        let started = Instant::now();
        let prompt_res = child_session.prompt(child_prompt).await;
        if let Some(handle) = abort_watcher {
            handle.abort();
        }
        let duration_ms = started.elapsed().as_millis() as u64;

        let compaction_stats = child_session.compaction_stats();
        let snapshot = acc.lock().expect("subagent telemetry lock");
        let is_error = prompt_res.is_err() || snapshot.is_error;

        let report = SubagentRunReport {
            preset: preset.name.clone(),
            mode,
            thinking_level: child_thinking,
            model_id: child_model.id.clone(),
            api: child_model.api.clone(),
            turns: snapshot.turns,
            tool_calls: snapshot.tool_calls,
            input_tokens: snapshot.input_tokens,
            output_tokens: snapshot.output_tokens,
            cache_read_tokens: snapshot.cache_read_tokens,
            cache_write_tokens: snapshot.cache_write_tokens,
            cost_usd: snapshot.cost_usd,
            compaction_stats,
            duration_ms,
            is_error,
        };
        let final_text = snapshot.last_assistant_text.clone();
        let err_detail = snapshot.last_error_message.clone();
        drop(snapshot);

        self.record_report(&report);

        if let Err(err) = prompt_res {
            return Err(format!("Subagent '{}' failed: {err}", preset.name));
        }

        let summary_body = if !final_text.trim().is_empty() {
            final_text
        } else if let Some(err_msg) = err_detail {
            format!("Subagent '{}' ended with error: {err_msg}", preset.name)
        } else {
            format!("Subagent '{}' completed without text output.", preset.name)
        };

        let footer = format!(
            "[subagent telemetry: preset={} mode={} thinking={} model={} turns={} tools={} in={} out={} cache_read={} cache_write={} cost=${:.5} l2_prunes={} l3_compactions={} dur={}ms]",
            report.preset,
            report.mode.as_str(),
            thinking_level_str(report.thinking_level),
            report.model_id,
            report.turns,
            report.tool_calls,
            report.input_tokens,
            report.output_tokens,
            report.cache_read_tokens,
            report.cache_write_tokens,
            report.cost_usd,
            report.compaction_stats.l2_prunes,
            report.compaction_stats.l3_compactions,
            report.duration_ms,
        );

        let details = serde_json::to_value(&report).unwrap_or_else(|_| json!({}));
        let mut result = AgentToolResult::text(format!("{summary_body}\n\n{footer}"))
            .with_details(details);
        if report.is_error {
            result = result.with_is_error(true);
        }
        Ok(result)
    }
}
