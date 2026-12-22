//! File writing tool (`write`) with automatic parent directory creation and mutation queue serialization.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use pi_agent::{AgentTool, AgentToolResult, AgentToolUpdateCallback};
use pi_ai::{AbortSignal, JsonValue};
use serde_json::json;

use crate::file_mutation_queue::with_file_mutation_queue;
use crate::path_utils::resolve_to_cwd;

#[async_trait]
pub trait WriteOperations: Send + Sync {
    async fn mkdir(&self, dir: &Path) -> Result<(), String>;
    async fn write_file(&self, absolute_path: &Path, content: &str) -> Result<(), String>;
}

struct DefaultWriteOperations;

#[async_trait]
impl WriteOperations for DefaultWriteOperations {
    async fn mkdir(&self, dir: &Path) -> Result<(), String> {
        tokio::fs::create_dir_all(dir)
            .await
            .map_err(|e| format!("Failed to create directory {}: {e}", dir.display()))
    }

    async fn write_file(&self, absolute_path: &Path, content: &str) -> Result<(), String> {
        tokio::fs::write(absolute_path, content)
            .await
            .map_err(|e| format!("Failed to write file {}: {e}", absolute_path.display()))
    }
}

#[derive(Default)]
pub struct WriteToolOptions {
    pub operations: Option<Arc<dyn WriteOperations>>,
}

pub struct WriteTool {
    cwd: PathBuf,
    options: WriteToolOptions,
}

impl WriteTool {
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self::with_options(cwd, WriteToolOptions::default())
    }

    pub fn with_options(cwd: impl Into<PathBuf>, options: WriteToolOptions) -> Self {
        Self {
            cwd: cwd.into(),
            options,
        }
    }
}

#[async_trait]
impl AgentTool for WriteTool {
    fn name(&self) -> &str {
        "write"
    }

    fn label(&self) -> &str {
        "write"
    }

    fn description(&self) -> &str {
        "Write content to a file. Creates the file if it doesn't exist, overwrites if it does. Automatically creates parent directories."
    }

    fn parameters(&self) -> JsonValue {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Path to the file to write (relative or absolute)"
                },
                "content": {
                    "type": "string",
                    "description": "Content to write to the file"
                }
            },
            "required": ["path", "content"]
        })
    }

    fn is_pre_effect_error(&self, err: &str) -> bool {
        err.starts_with("Missing required string parameter ")
    }

    async fn execute(
        &self,
        _tool_call_id: String,
        params: JsonValue,
        signal: Option<AbortSignal>,
        _on_update: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String> {
        let path = params
            .get("path")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| "Missing required string parameter `path`".to_string())?
            .to_string();
        let content = params
            .get("content")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| "Missing required string parameter `content`".to_string())?
            .to_string();

        let absolute_path = resolve_to_cwd(&path, &self.cwd);
        let parent_dir = absolute_path.parent().map(Path::to_path_buf);

        let default_ops = DefaultWriteOperations;
        let ops: &dyn WriteOperations = match &self.options.operations {
            Some(custom) => custom.as_ref(),
            None => &default_ops,
        };

        with_file_mutation_queue(absolute_path.clone(), || async move {
            let check_aborted = || -> Result<(), String> {
                if signal.as_ref().is_some_and(AbortSignal::is_aborted) {
                    return Err("Operation aborted".to_string());
                }
                Ok(())
            };

            check_aborted()?;
            if let Some(dir) = parent_dir {
                if !dir.as_os_str().is_empty() {
                    ops.mkdir(&dir).await?;
                }
            }
            check_aborted()?;
            ops.write_file(&absolute_path, &content).await?;
            check_aborted()?;

            Ok(AgentToolResult::text(format!("Successfully wrote to {path}")))
        })
        .await
    }
}

pub fn create_write_tool(cwd: impl Into<PathBuf>) -> Arc<dyn AgentTool> {
    Arc::new(WriteTool::new(cwd))
}
