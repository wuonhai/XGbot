//! Live multi-step `pi-agent` tool loop against DeepSeek's official Responses API
//! (`https://api.deepseek.com/responses`, `api: "openai-responses"`, `model: "deepseek-chat"`).
//!
//! Run with:
//! ```powershell
//! $env:DEEPSEEK_API_KEY = [Environment]::GetEnvironmentVariable('DEEPSEEK_API_KEY','Machine')
//! cargo run -p pi-agent --example deepseek_responses_loop
//! ```

use std::io::{self, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use pi_agent::{
    stream_simple_fn, Agent, AgentEvent, AgentInitialState, AgentOptions, AgentTool,
    AgentToolResult, AgentToolUpdateCallback, ThinkingLevel,
};
use pi_ai::{
    known_api, known_provider, AbortSignal, AssistantMessageEvent, JsonValue, Model, ModelCost,
    ModelInputModality, StopReason, UserContentBlock,
};
use serde_json::json;

/// Deterministic catalog price lookup tool.
struct LookupItemPriceTool;

#[async_trait]
impl AgentTool for LookupItemPriceTool {
    fn name(&self) -> &str {
        "lookup_item_price"
    }

    fn label(&self) -> &str {
        "Item Price Lookup"
    }

    fn description(&self) -> &str {
        "Look up the unit price (in CNY) of a store item by name (e.g., 苹果/apple, 咖啡/coffee, 面包/bread)."
    }

    fn parameters(&self) -> JsonValue {
        json!({
            "type": "object",
            "properties": {
                "item": {
                    "type": "string",
                    "description": "The item name to look up"
                }
            },
            "required": ["item"]
        })
    }

    async fn execute(
        &self,
        _tool_call_id: String,
        params: JsonValue,
        _signal: Option<AbortSignal>,
        _on_update: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String> {
        let item = params
            .get("item")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| "Missing required string parameter `item`".to_string())?;
        let normalized = item.trim().to_lowercase();
        let price = match normalized.as_str() {
            "苹果" | "apple" | "apples" => 12.50,
            "咖啡" | "coffee" => 28.00,
            "面包" | "bread" => 15.00,
            "牛奶" | "milk" => 9.50,
            _ => return Err(format!("Unknown item: {item}")),
        };
        let payload = json!({
            "item": item,
            "unitPrice": price,
            "currency": "CNY"
        });
        Ok(
            AgentToolResult::text(format!("{item} 单价为 {price:.2} 元 (CNY)"))
                .with_details(payload.clone())
                .with_structured_content(payload),
        )
    }
}

/// Safe deterministic arithmetic evaluator supporting +, -, *, / and parentheses.
fn eval_expr(expr: &str) -> Result<f64, String> {
    let chars: Vec<char> = expr.chars().filter(|c| !c.is_whitespace()).collect();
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
                    if rhs == 0.0 {
                        return Err("Division by zero".to_string());
                    }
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
        let num_str: String = chars[start..*pos].iter().collect();
        num_str.parse::<f64>().map_err(|e| e.to_string())
    }

    let val = parse_add_sub(&chars, &mut pos)?;
    if pos != chars.len() {
        return Err(format!("Unexpected trailing characters at position {pos}"));
    }
    Ok(val)
}

/// Deterministic calculator tool supporting arithmetic expressions.
struct CalculateTool;

#[async_trait]
impl AgentTool for CalculateTool {
    fn name(&self) -> &str {
        "calculate"
    }

    fn label(&self) -> &str {
        "Calculator"
    }

    fn description(&self) -> &str {
        "Evaluate an arithmetic expression supporting +, -, *, / and parentheses (e.g., '(3 * 12.5 + 2 * 28) * 0.85')."
    }

    fn parameters(&self) -> JsonValue {
        json!({
            "type": "object",
            "properties": {
                "expression": {
                    "type": "string",
                    "description": "Mathematical expression to evaluate"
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
            .ok_or_else(|| "Missing required string parameter `expression`".to_string())?;
        let value = eval_expr(expression)?;
        // Format cleanly without floating-point noise.
        let formatted = format!("{:.6}", value)
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_string();
        let details = json!({
            "expression": expression,
            "result": value,
            "formatted": formatted
        });
        Ok(
            AgentToolResult::text(format!("{expression} = {formatted}"))
                .with_details(details.clone())
                .with_structured_content(details),
        )
    }
}

fn deepseek_responses_model() -> Model {
    Model {
        id: "deepseek-chat".to_string(),
        name: "DeepSeek Chat (Responses API)".to_string(),
        api: known_api::OPENAI_RESPONSES.to_string(),
        provider: known_provider::DEEPSEEK.to_string(),
        base_url: "https://api.deepseek.com".to_string(),
        reasoning: false,
        input: vec![ModelInputModality::Text],
        cost: ModelCost {
            input: 0.27,
            output: 1.10,
            cache_read: 0.07,
            cache_write: 0.0,
            image_output: None,
            tiers: None,
        },
        context_window: 65_536,
        max_tokens: 8_192,
        ..Model::default()
    }
}

#[derive(Default)]
struct RunSummary {
    turns: usize,
    total_input: u64,
    total_output: u64,
    total_tokens: u64,
    total_cost: f64,
    tool_calls: usize,
    final_stop_reason: Option<StopReason>,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let api_key = std::env::var("DEEPSEEK_API_KEY").map_err(|_| {
        "DEEPSEEK_API_KEY environment variable is not set. Set it before running this example."
    })?;
    if api_key.trim().is_empty() {
        return Err("DEEPSEEK_API_KEY is empty.".into());
    }

    let model = deepseek_responses_model();
    let api_key_for_hook = api_key.clone();

    let agent = Agent::new(AgentOptions {
        stream_fn: Some(stream_simple_fn()),
        get_api_key: Some(Arc::new(move |_provider| {
            let key = api_key_for_hook.clone();
            Box::pin(async move { Some(key) })
        })),
        initial_state: Some(AgentInitialState {
            system_prompt: Some(
                "你是一个严谨的购物计算助手。查询单价必须调用 lookup_item_price 工具，所有数值计算必须调用 calculate 工具，最后用简洁中文给出分项明细、原价和 85 折后总价。".to_string(),
            ),
            model: Some(model),
            thinking_level: Some(ThinkingLevel::Off),
            tools: Some(vec![
                Arc::new(LookupItemPriceTool),
                Arc::new(CalculateTool),
            ]),
            ..Default::default()
        }),
        ..Default::default()
    })?;

    let turn_counter = Arc::new(AtomicUsize::new(0));
    let summary = Arc::new(Mutex::new(RunSummary::default()));
    let streaming_text = Arc::new(Mutex::new(false));

    {
        let tc = Arc::clone(&turn_counter);
        let sum = Arc::clone(&summary);
        let st = Arc::clone(&streaming_text);
        let _sub = agent.subscribe_sync(move |event, _signal| match event {
            AgentEvent::AgentStart => {
                println!("[AgentStart] DeepSeek /responses multi-step loop started");
            }
            AgentEvent::TurnStart => {
                let turn = tc.fetch_add(1, Ordering::SeqCst) + 1;
                println!("\n[TurnStart] Turn #{turn}");
            }
            AgentEvent::MessageUpdate {
                assistant_message_event: AssistantMessageEvent::TextDelta { delta, .. },
                ..
            } => {
                let mut active = st.lock().unwrap();
                if !*active {
                    print!("[Assistant] ");
                    *active = true;
                }
                print!("{delta}");
                let _ = io::stdout().flush();
            }
            AgentEvent::MessageEnd { message } => {
                let mut active = st.lock().unwrap();
                if *active && message.role() == "assistant" {
                    println!();
                    *active = false;
                }
            }
            AgentEvent::ToolExecutionStart {
                tool_call_id,
                tool_name,
                args,
            } => {
                sum.lock().unwrap().tool_calls += 1;
                println!(
                    "[ToolExecutionStart] id={tool_call_id} tool={tool_name} args={args}"
                );
            }
            AgentEvent::ToolExecutionEnd {
                tool_call_id,
                tool_name,
                result,
                is_error,
                duration_ms,
            } => {
                let text = result
                    .content
                    .iter()
                    .filter_map(|b| match b {
                        UserContentBlock::Text(t) => Some(t.text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join(" | ");
                println!(
                    "[ToolExecutionEnd] id={tool_call_id} tool={tool_name} is_error={is_error} duration_ms={duration_ms:?} result=\"{text}\""
                );
            }
            AgentEvent::TurnEnd {
                message,
                tool_results,
            } => {
                if let Some(asst) = message.as_assistant() {
                    let mut s = sum.lock().unwrap();
                    s.turns += 1;
                    s.total_input += asst.usage.input;
                    s.total_output += asst.usage.output;
                    s.total_tokens += asst.usage.total_tokens;
                    s.total_cost += asst.usage.cost.total;
                    s.final_stop_reason = Some(asst.stop_reason);
                    println!(
                        "[TurnEnd] stop_reason={:?} tool_results={} usage=(in={}, out={}, total={})",
                        asst.stop_reason,
                        tool_results.len(),
                        asst.usage.input,
                        asst.usage.output,
                        asst.usage.total_tokens,
                    );
                }
            }
            AgentEvent::AgentEnd { messages } => {
                let s = sum.lock().unwrap();
                println!(
                    "\n[AgentEnd] new_messages={} total_turns={} total_tool_calls={} final_stop_reason={:?}",
                    messages.len(),
                    s.turns,
                    s.tool_calls,
                    s.final_stop_reason,
                );
                println!(
                    "[Usage] input={} output={} total_tokens={} est_cost=${:.6}",
                    s.total_input, s.total_output, s.total_tokens, s.total_cost,
                );
            }
            _ => {}
        });

        let prompt = "查一下苹果和咖啡的单价，然后用计算器算一下买 3 份苹果和 2 杯咖啡一共多少钱，再按 85 折算折后总价";
        println!("[User] {prompt}\n");
        agent.prompt(prompt).await?;
    }

    let final_state = agent.state();
    let final_summary = summary.lock().unwrap();
    if final_summary.final_stop_reason != Some(StopReason::Stop) {
        return Err(format!(
            "Expected StopReason::Stop, got {:?} (error={:?})",
            final_summary.final_stop_reason, final_state.error_message
        )
        .into());
    }
    if final_summary.turns < 2 || final_summary.tool_calls < 2 {
        return Err(format!(
            "Expected multi-turn tool loop (>=2 turns, >=2 tool calls), got turns={} tool_calls={}",
            final_summary.turns, final_summary.tool_calls
        )
        .into());
    }
    Ok(())
}
