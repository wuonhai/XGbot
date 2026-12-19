//! Live multi-step coding-agent tool loop mounting `pi-tools` (`read`, `grep`, `find`, `ls`)
//! onto `pi-agent::Agent` talking to DeepSeek's official Responses API
//! (`https://api.deepseek.com/responses`, `api: "openai-responses"`, `model: "deepseek-chat"`).
//!
//! Run with:
//! ```powershell
//! $env:DEEPSEEK_API_KEY = [Environment]::GetEnvironmentVariable('DEEPSEEK_API_KEY','Machine')
//! cargo run -p pi-tools --example deepseek_coding_loop
//! ```

use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use pi_agent::{
    stream_simple_fn, Agent, AgentEvent, AgentInitialState, AgentOptions, ThinkingLevel,
};
use pi_ai::{
    known_api, known_provider, AssistantMessageEvent, Model, ModelCost, ModelInputModality,
    StopReason, UserContentBlock,
};
use pi_tools::create_read_only_tools;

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

fn preview_text(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in s.chars().enumerate() {
        if idx >= max_chars {
            out.push_str("...");
            break;
        }
        if ch == '\n' || ch == '\r' {
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    out
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let api_key = std::env::var("DEEPSEEK_API_KEY").map_err(|_| {
        "DEEPSEEK_API_KEY environment variable is not set. Set it before running this example."
    })?;
    if api_key.trim().is_empty() {
        return Err("DEEPSEEK_API_KEY is empty.".into());
    }

    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let repo_root = manifest_dir
        .parent()
        .and_then(|p| p.parent())
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or(manifest_dir));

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
                "你是一个严谨的 Rust 代码库探索助手。请始终使用提供的 ls、find、grep、read 工具直接检查仓库中的真实文件，不要臆测，并用简洁准确的中文作答。".to_string(),
            ),
            model: Some(model),
            thinking_level: Some(ThinkingLevel::Off),
            tools: Some(create_read_only_tools(&repo_root)),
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
                println!(
                    "[AgentStart] DeepSeek /responses coding loop started (cwd={})",
                    repo_root.display()
                );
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
                let preview = preview_text(&text, 160);
                println!(
                    "[ToolExecutionEnd] id={tool_call_id} tool={tool_name} is_error={is_error} duration_ms={duration_ms:?} preview=\"{preview}\""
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

        let prompt = "请使用 find、grep 和 read 工具探索当前 Rust 仓库：1) 列出 crates 目录下的各个 crate；2) 找到 AgentEvent 枚举定义在哪个文件以及具体有哪些变体；3) 用中文简洁总结。";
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
