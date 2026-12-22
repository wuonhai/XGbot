//! Tiered on-demand discoverable tool dispatcher (`tool_hub`), keeping large domain tool catalogs
//! out of the core provider schema prefix to preserve KV cache stability.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use pi_agent::{AgentTool, AgentToolResult, AgentToolUpdateCallback};
use pi_ai::{AbortSignal, JsonValue};
use serde_json::json;

pub const TOOL_HUB_NAME: &str = "tool_hub";

#[derive(Clone)]
pub struct DiscoverableToolEntry {
    pub category: String,
    pub summary: String,
    pub tool: Arc<dyn AgentTool>,
}

#[derive(Clone, Default)]
pub struct DiscoverableToolRegistry {
    entries: BTreeMap<String, DiscoverableToolEntry>,
}

impl DiscoverableToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a tool under the `"general"` category, deriving a one-line summary from its description.
    pub fn register(&mut self, tool: Arc<dyn AgentTool>) -> &mut Self {
        let summary = tool
            .description()
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("")
            .trim()
            .to_string();
        self.register_with_category("general", summary, tool)
    }

    /// Register a tool with an explicit category and concise summary.
    pub fn register_with_category(
        &mut self,
        category: impl Into<String>,
        summary: impl Into<String>,
        tool: Arc<dyn AgentTool>,
    ) -> &mut Self {
        let name = tool.name().to_string();
        self.entries.insert(
            name,
            DiscoverableToolEntry {
                category: category.into(),
                summary: summary.into(),
                tool,
            },
        );
        self
    }

    /// Apply the host's policies to the actual target as well as the dispatcher.
    pub fn map_tools(&mut self, f: impl Fn(Arc<dyn AgentTool>) -> Arc<dyn AgentTool>) {
        for entry in self.entries.values_mut() {
            entry.tool = f(entry.tool.clone());
        }
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn names(&self) -> Vec<String> {
        self.entries.keys().cloned().collect()
    }

    pub fn get(&self, name: &str) -> Option<&DiscoverableToolEntry> {
        self.entries.get(name)
    }

    pub fn list_entries(&self, category: Option<&str>) -> Vec<(&str, &DiscoverableToolEntry)> {
        let filter = category.map(str::trim).filter(|s| !s.is_empty());
        self.entries
            .iter()
            .filter(|(_, entry)| match filter {
                Some(cat) => entry.category.eq_ignore_ascii_case(cat),
                None => true,
            })
            .map(|(name, entry)| (name.as_str(), entry))
            .collect()
    }
}

pub struct ToolHubTool {
    registry: DiscoverableToolRegistry,
}

impl ToolHubTool {
    pub fn new(registry: DiscoverableToolRegistry) -> Self {
        Self { registry }
    }
}

#[async_trait]
impl AgentTool for ToolHubTool {
    fn name(&self) -> &str {
        TOOL_HUB_NAME
    }

    fn label(&self) -> &str {
        TOOL_HUB_NAME
    }

    fn description(&self) -> &str {
        "Discover, inspect schemas for, and invoke on-demand domain tools without bloating the core tool list. Use action='list' to browse tools (optionally by category), action='describe' with name to inspect parameters, and action='run' with name and arguments to execute."
    }

    fn parameters(&self) -> JsonValue {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["list", "describe", "run"],
                    "description": "Operation to perform: 'list' available tools, 'describe' a tool's schema, or 'run' a tool."
                },
                "name": {
                    "type": "string",
                    "description": "Name of the discoverable tool (required for 'describe' and 'run')."
                },
                "arguments": {
                    "type": "object",
                    "description": "Arguments JSON object passed to the target tool (used with 'run'; defaults to {})."
                },
                "category": {
                    "type": "string",
                    "description": "Optional category filter (used with 'list')."
                }
            },
            "required": ["action"]
        })
    }

    async fn execute(
        &self,
        tool_call_id: String,
        params: JsonValue,
        signal: Option<AbortSignal>,
        on_update: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String> {
        if signal.as_ref().is_some_and(AbortSignal::is_aborted) {
            return Err("Operation aborted".to_string());
        }

        let action = params
            .get("action")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| "Missing required string parameter `action` ('list', 'describe', or 'run')".to_string())?;

        match action {
            "list" => {
                let category = params.get("category").and_then(JsonValue::as_str);
                let entries = self.registry.list_entries(category);
                let tools_json: Vec<JsonValue> = entries
                    .iter()
                    .map(|(name, entry)| {
                        json!({
                            "name": name,
                            "category": entry.category,
                            "summary": entry.summary,
                        })
                    })
                    .collect();

                let text = if entries.is_empty() {
                    match category.map(str::trim).filter(|c| !c.is_empty()) {
                        Some(cat) => format!("No discoverable tools found in category '{cat}'."),
                        None => "No discoverable tools registered.".to_string(),
                    }
                } else {
                    entries
                        .iter()
                        .map(|(name, entry)| {
                            format!("- {name} [{}]: {}", entry.category, entry.summary)
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                };

                Ok(AgentToolResult::text(text).with_details(json!({ "tools": tools_json })))
            }
            "describe" => {
                let name = params
                    .get("name")
                    .and_then(JsonValue::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "Missing required string parameter `name` for action='describe'".to_string())?;

                let entry = self
                    .registry
                    .get(name)
                    .ok_or_else(|| format!("Unknown discoverable tool: '{name}'"))?;

                let parameters = entry.tool.parameters();
                let pretty_params = serde_json::to_string_pretty(&parameters)
                    .unwrap_or_else(|_| parameters.to_string());
                let text = format!(
                    "Tool: {name} [{}]\nDescription: {}\nParameters:\n{pretty_params}",
                    entry.category,
                    entry.tool.description()
                );

                Ok(AgentToolResult::text(text).with_details(json!({
                    "name": name,
                    "category": entry.category,
                    "label": entry.tool.label(),
                    "description": entry.tool.description(),
                    "parameters": parameters,
                })))
            }
            "run" => {
                let name = params
                    .get("name")
                    .and_then(JsonValue::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "Missing required string parameter `name` for action='run'".to_string())?;

                let entry = self
                    .registry
                    .get(name)
                    .ok_or_else(|| format!("Unknown discoverable tool: '{name}'"))?;

                let raw_args = match params.get("arguments") {
                    None | Some(JsonValue::Null) => json!({}),
                    Some(v) if v.is_object() => v.clone(),
                    Some(_) => {
                        return Err(
                            "Parameter `arguments` must be a JSON object for action='run'"
                                .to_string(),
                        );
                    }
                };

                let prepared = entry.tool.prepare_arguments(raw_args)?;
                let nested = pi_ai::ToolCall::new(
                    &tool_call_id,
                    name,
                    prepared
                        .as_object()
                        .ok_or("Prepared tool arguments must be an object")?
                        .clone(),
                );
                let prepared = pi_ai::validate_tool_arguments(&entry.tool.to_tool(), &nested)
                    .map_err(|e| e.to_string())?;
                entry
                    .tool
                    .execute(tool_call_id, prepared, signal, on_update)
                    .await
            }
            other => Err(format!(
                "Unknown tool_hub action '{other}'. Expected 'list', 'describe', or 'run'."
            )),
        }
    }
}

pub fn create_tool_hub_tool(registry: DiscoverableToolRegistry) -> Arc<dyn AgentTool> {
    Arc::new(ToolHubTool::new(registry))
}
