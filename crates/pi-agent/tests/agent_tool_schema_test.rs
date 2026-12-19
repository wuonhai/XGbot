//! Port of `pi-mono/packages/agent/test/agent-tool-typebox.test.ts` plus Rust JSON Schema validation checks.

mod common;

use std::sync::Arc;

use pi_agent::{
    run_tool_call, AgentContext, AgentTool, AgentToolResult, RunToolCallOptions, TypedAgentTool,
};
use pi_ai::{JsonObject, JsonValue, StopReason, ToolCall};
use serde::{Deserialize, Serialize};
use serde_json::json;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum BashMode {
    Fast,
    Deep,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct BashParams {
    command: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    mode: Option<BashMode>,
}

fn bash_parameters_schema() -> JsonValue {
    json!({
        "type": "object",
        "properties": {
            "command": { "type": "string" },
            "mode": {
                "anyOf": [
                    { "const": "fast" },
                    { "const": "deep" }
                ]
            }
        },
        "required": ["command"]
    })
}

#[tokio::test]
async fn are_typed_by_the_schema_in_execute_and_prepare_arguments() {
    let tool = TypedAgentTool::<BashParams>::new(
        "bash",
        "Bash",
        "Runs a command",
        bash_parameters_schema(),
        |_tool_call_id, params: BashParams, _signal, _on_update| async move {
            let mode_str = match params.mode {
                Some(BashMode::Fast) => "fast",
                Some(BashMode::Deep) => "deep",
                None => "default",
            };
            Ok(AgentToolResult::text(format!("{}:{mode_str}", params.command))
                .with_details(JsonValue::Null))
        },
    )
    .with_prepare_arguments(|raw| -> Result<BashParams, String> {
        let cmd = raw
            .get("command")
            .or_else(|| raw.get("cmd"))
            .and_then(JsonValue::as_str)
            .ok_or_else(|| "missing command".to_string())?
            .to_string();
        let mode = match raw.get("mode").and_then(JsonValue::as_str) {
            Some("fast") => Some(BashMode::Fast),
            Some("deep") => Some(BashMode::Deep),
            None => None,
            Some(other) => return Err(format!("unsupported mode: {other}")),
        };
        Ok(BashParams { command: cmd, mode })
    });

    // Compile-time type check on execute_typed and prepare_typed
    let prepared: BashParams = tool
        .prepare_typed(json!({ "cmd": "ls -la", "mode": "fast" }))
        .expect("prepare_typed should return BashParams");
    assert_eq!(
        prepared,
        BashParams {
            command: "ls -la".to_string(),
            mode: Some(BashMode::Fast),
        }
    );

    let direct_res = tool
        .execute_typed("call-direct".to_string(), prepared, None, None)
        .await
        .expect("execute_typed should succeed");
    assert_eq!(direct_res.content.len(), 1);

    // Runtime execution via AgentTool trait & run_tool_call with schema validation
    let tool_arc: Arc<dyn AgentTool> = Arc::new(tool);
    let mut args = JsonObject::new();
    args.insert("cmd".to_string(), json!("echo hi"));
    args.insert("mode".to_string(), json!("deep"));

    let outcome = run_tool_call(
        ToolCall::new("call-1", "bash", args),
        RunToolCallOptions {
            tools: vec![Arc::clone(&tool_arc)],
            assistant_message: common::create_assistant_message(vec![], StopReason::ToolUse),
            context: AgentContext::default(),
            signal: None,
            before_tool_call: None,
            after_tool_call: None,
            missing_tool_error: None,
            on_update: None,
        },
    )
    .await;
    assert!(!outcome.is_error);
    assert_eq!(
        outcome.result.content,
        vec![pi_ai::UserContentBlock::text("echo hi:deep")]
    );
}

#[tokio::test]
async fn rejects_invalid_schema_arguments_through_run_tool_call() {
    let tool: Arc<dyn AgentTool> = Arc::new(TypedAgentTool::<BashParams>::new(
        "bash",
        "Bash",
        "Runs a command",
        bash_parameters_schema(),
        |_id, _params: BashParams, _sig, _upd| async move {
            Ok(AgentToolResult::text("should not run"))
        },
    ));

    // Missing required `command` and invalid `mode`
    let mut bad_args = JsonObject::new();
    bad_args.insert("mode".to_string(), json!("turbo"));

    let outcome = run_tool_call(
        ToolCall::new("call-bad", "bash", bad_args),
        RunToolCallOptions {
            tools: vec![tool],
            assistant_message: common::create_assistant_message(vec![], StopReason::ToolUse),
            context: AgentContext::default(),
            signal: None,
            before_tool_call: None,
            after_tool_call: None,
            missing_tool_error: None,
            on_update: None,
        },
    )
    .await;
    assert!(outcome.is_error);
    assert!(outcome.duration_ms.is_none());
}
