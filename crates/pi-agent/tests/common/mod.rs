//! Shared test helpers mirroring `pi-mono/packages/agent/test/utils/`.
#![allow(dead_code)]

use std::sync::Arc;

use async_trait::async_trait;
use pi_agent::{
    AgentMessage, AgentTool, AgentToolResult, AgentToolUpdateCallback, ConvertToLlmFn,
};
use pi_ai::{
    now_millis, AbortSignal, AssistantMessage, ContentBlock, JsonValue, Message, Model,
    ModelCost, ModelInputModality, StopReason, ToolResultMessage, Usage, UsageCost, UserContent,
    UserContentBlock, UserMessage,
};
use serde_json::json;

pub fn create_usage() -> Usage {
    Usage {
        input: 0,
        output: 0,
        cache_read: 0,
        cache_write: 0,
        cache_write_1h: None,
        reasoning: None,
        image_output: None,
        total_tokens: 0,
        cost: UsageCost {
            input: 0.0,
            output: 0.0,
            cache_read: 0.0,
            cache_write: 0.0,
            total: 0.0,
            total_from_provider: None,
        },
    }
}

pub fn create_model() -> Model {
    Model {
        id: "mock".to_string(),
        name: "mock".to_string(),
        api: "openai-responses".to_string(),
        provider: "openai".to_string(),
        base_url: "https://example.invalid".to_string(),
        reasoning: false,
        input: vec![ModelInputModality::Text],
        cost: ModelCost::default(),
        context_window: 8192,
        max_tokens: 2048,
        ..Model::default()
    }
}

pub fn create_assistant_message(content: Vec<ContentBlock>, stop_reason: StopReason) -> AssistantMessage {
    AssistantMessage {
        content,
        api: "openai-responses".to_string(),
        provider: "openai".to_string(),
        model: "mock".to_string(),
        response_model: None,
        response_id: None,
        provider_thinking_level: None,
        thinking_level: None,
        diagnostics: None,
        usage: create_usage(),
        stop_reason,
        deferred: None,
        error_message: None,
        raw_stop_reason: None,
        end_turn: None,
        timestamp: now_millis(),
        duration_ms: None,
    }
}

pub fn create_user_message(text: &str) -> AgentMessage {
    AgentMessage::Llm(Message::User(UserMessage {
        content: UserContent::Text(text.to_string()),
        timestamp: now_millis(),
    }))
}

pub fn identity_converter() -> ConvertToLlmFn {
    Arc::new(|messages: Vec<AgentMessage>| {
        Box::pin(async move {
            messages
                .into_iter()
                .filter_map(AgentMessage::into_llm)
                .collect()
        })
    })
}

pub fn get_assistant_text(message: &AssistantMessage) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn get_tool_result_text(message: &ToolResultMessage) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            UserContentBlock::Text(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub async fn wait_for_tick() {
    tokio::time::sleep(std::time::Duration::from_millis(0)).await;
}

/// Simple safe arithmetic evaluator supporting `+`, `-`, `*`, `/` and parentheses for `calculateTool`.
fn eval_expr(expr: &str) -> Result<f64, String> {
    let bytes: Vec<char> = expr.chars().filter(|c| !c.is_whitespace()).collect();
    let mut pos = 0usize;

    fn parse_add_sub(chars: &[char], pos: &mut usize) -> Result<f64, String> {
        let mut lhs = parse_mul_div(chars, pos)?;
        while *pos < chars.len() {
            match chars[*pos] {
                '+' => {
                    *pos += 1;
                    lhs += parse_mul_div(chars, pos)?;
                }
                '-' => {
                    *pos += 1;
                    lhs -= parse_mul_div(chars, pos)?;
                }
                _ => break,
            }
        }
        Ok(lhs)
    }

    fn parse_mul_div(chars: &[char], pos: &mut usize) -> Result<f64, String> {
        let mut lhs = parse_atom(chars, pos)?;
        while *pos < chars.len() {
            match chars[*pos] {
                '*' => {
                    *pos += 1;
                    lhs *= parse_atom(chars, pos)?;
                }
                '/' => {
                    *pos += 1;
                    let rhs = parse_atom(chars, pos)?;
                    lhs /= rhs;
                }
                _ => break,
            }
        }
        Ok(lhs)
    }

    fn parse_atom(chars: &[char], pos: &mut usize) -> Result<f64, String> {
        if *pos >= chars.len() {
            return Err("Unexpected end of expression".to_string());
        }
        if chars[*pos] == '(' {
            *pos += 1;
            let val = parse_add_sub(chars, pos)?;
            if *pos >= chars.len() || chars[*pos] != ')' {
                return Err("Missing closing parenthesis".to_string());
            }
            *pos += 1;
            return Ok(val);
        }
        if chars[*pos] == '-' {
            *pos += 1;
            return Ok(-parse_atom(chars, pos)?);
        }
        let start = *pos;
        while *pos < chars.len() && (chars[*pos].is_ascii_digit() || chars[*pos] == '.') {
            *pos += 1;
        }
        if start == *pos {
            return Err(format!("Unexpected token at position {}", *pos));
        }
        let s: String = chars[start..*pos].iter().collect();
        s.parse::<f64>().map_err(|e| e.to_string())
    }

    let value = parse_add_sub(&bytes, &mut pos)?;
    if pos != bytes.len() {
        return Err(format!("Unexpected trailing characters at position {pos}"));
    }
    Ok(value)
}

pub struct CalculateTool {
    pub usage: Option<Usage>,
}

#[async_trait]
impl AgentTool for CalculateTool {
    fn name(&self) -> &str {
        "calculate"
    }

    fn label(&self) -> &str {
        "Calculator"
    }

    fn description(&self) -> &str {
        "Evaluate mathematical expressions"
    }

    fn parameters(&self) -> JsonValue {
        json!({
            "type": "object",
            "properties": {
                "expression": {
                    "type": "string",
                    "description": "The mathematical expression to evaluate"
                }
            },
            "required": ["expression"]
        })
    }

    async fn execute(
        &self,
        _tool_call_id: String,
        params: JsonValue,
        _signal: Option<AbortSignal>,
        _on_update: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String> {
        let expression = params
            .get("expression")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| "Missing expression".to_string())?;
        let val = eval_expr(expression)?;
        let formatted = if val.fract() == 0.0 && val.abs() < (i64::MAX as f64) {
            format!("{}", val as i64)
        } else {
            format!("{val}")
        };
        let mut res = AgentToolResult::text(format!("{expression} = {formatted}"))
            .with_details(JsonValue::Null);
        res.usage = self.usage.clone();
        Ok(res)
    }
}

pub fn calculate_tool() -> Arc<dyn AgentTool> {
    Arc::new(CalculateTool { usage: None })
}

pub fn create_calculate_tool_with_usage(usage: Usage) -> Arc<dyn AgentTool> {
    Arc::new(CalculateTool { usage: Some(usage) })
}
