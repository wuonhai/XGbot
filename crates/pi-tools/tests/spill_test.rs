use std::fs;

use pi_agent::{AfterToolCallContext, AgentContext, AgentToolCall, AgentToolResult};
use pi_ai::{AssistantMessage, JsonObject, StopReason, TextContent, Usage, UserContentBlock};
use pi_tools::spill::{
    estimate_text_tokens, SpillPolicy, DEFAULT_MAX_INLINE_TOKENS, SPILL_GAP,
};
use serde_json::json;
use tempfile::TempDir;

fn dummy_assistant_message() -> AssistantMessage {
    AssistantMessage {
        content: Vec::new(),
        api: "openai-responses".into(),
        provider: "deepseek".into(),
        model: "deepseek-chat".into(),
        response_model: None,
        response_id: None,
        provider_thinking_level: None,
        thinking_level: None,
        diagnostics: None,
        usage: Usage::default(),
        stop_reason: StopReason::ToolUse,
        deferred: None,
        error_message: None,
        raw_stop_reason: None,
        end_turn: None,
        timestamp: 0,
        duration_ms: None,
    }
}

fn json_obj(val: serde_json::Value) -> JsonObject {
    val.as_object().cloned().unwrap_or_default()
}

#[test]
fn spill_defaults_match_deepseek_harness() {
    let policy = SpillPolicy::default();
    assert_eq!(policy.max_inline_tokens, DEFAULT_MAX_INLINE_TOKENS);
    assert_eq!(DEFAULT_MAX_INLINE_TOKENS, 12_500);
    assert_eq!(policy.skip_tools, vec!["read".to_string()]);
}

#[test]
fn spill_passes_through_small_output_and_skipped_tools() {
    let tmp = TempDir::new().unwrap();
    let policy = SpillPolicy::new(tmp.path()).with_max_inline_tokens(100);

    // Within inline budget -> untouched
    let small = "hello world\n".repeat(10);
    let out = policy.apply_spill("bash", &small);
    assert!(!out.spilled);
    assert_eq!(out.spill_path, None);
    assert_eq!(out.omitted_bytes, 0);
    assert_eq!(out.text, small);

    // Oversized output from skipped tool (`read`) -> untouched
    let huge = "line of content\n".repeat(500);
    let read_out = policy.apply_spill("read", &huge);
    assert!(!read_out.spilled);
    assert_eq!(read_out.spill_path, None);
    assert_eq!(read_out.text, huge);
}

#[test]
fn spill_writes_full_output_to_disk_and_returns_50_50_head_tail_preview() {
    let tmp = TempDir::new().unwrap();
    let policy = SpillPolicy::new(tmp.path()).with_max_inline_tokens(150);

    let head_marker = "HEAD_START_MARKER_0001\n";
    let middle = "middle_payload_line_0123456789\n".repeat(300);
    let tail_marker = "\nTAIL_END_MARKER_9999";
    let full = format!("{head_marker}{middle}{tail_marker}");

    let outcome = policy.apply_spill("bash", &full);
    assert!(outcome.spilled);
    assert_eq!(outcome.original_bytes, full.len());
    assert!(outcome.omitted_bytes > 0);

    let spill_path = outcome.spill_path.as_ref().expect("spill file path");
    assert!(spill_path.exists());
    assert!(spill_path.starts_with(tmp.path()));
    assert!(spill_path
        .file_name()
        .unwrap()
        .to_string_lossy()
        .ends_with("-bash.txt"));

    // Full content persisted verbatim on disk
    let on_disk = fs::read_to_string(spill_path).unwrap();
    assert_eq!(on_disk, full);

    // Preview preserves head, gap, tail, and clear pointer notice
    assert!(outcome.text.starts_with(head_marker));
    assert!(outcome.text.contains(SPILL_GAP));
    assert!(outcome.text.contains(tail_marker));
    assert!(outcome.text.contains(&format!(
        "(Omitted {} bytes. Full formatted result stored at: {}. Use read with offset/limit or grep to inspect.)",
        outcome.omitted_bytes,
        spill_path.display()
    )));
    assert!(
        estimate_text_tokens(&outcome.text) <= 150,
        "preview tokens {} should fit within max_inline_tokens=150",
        estimate_text_tokens(&outcome.text)
    );
}

#[test]
fn spill_is_utf8_char_boundary_safe_on_chinese_and_emoji() {
    let tmp = TempDir::new().unwrap();
    let policy = SpillPolicy::new(tmp.path()).with_max_inline_tokens(120);

    let full = format!(
        "开头中文🚀{}\n结尾中文🎯",
        "测试数据😀你好世界".repeat(300)
    );
    let outcome = policy.apply_spill("grep", &full);
    assert!(outcome.spilled);
    assert!(outcome.text.starts_with("开头中文🚀"));
    assert!(outcome.text.contains("结尾中文🎯"));
    assert_eq!(
        fs::read_to_string(outcome.spill_path.as_ref().unwrap()).unwrap(),
        full
    );
}

#[tokio::test]
async fn spill_after_tool_call_hook_spills_oversized_results_and_skips_read() {
    let tmp = TempDir::new().unwrap();
    let hook = SpillPolicy::new(tmp.path())
        .with_max_inline_tokens(120)
        .into_after_tool_call_hook();

    let big_text = format!("START\n{}\nEND", "x".repeat(4000));

    // 1. `bash` tool result exceeding budget -> rewritten by hook
    let bash_ctx = AfterToolCallContext {
        assistant_message: dummy_assistant_message(),
        tool_call: AgentToolCall::new("tc-1", "bash", json_obj(json!({ "command": "cat big.log" }))),
        args: json!({ "command": "cat big.log" }),
        result: AgentToolResult::text(big_text.clone()),
        is_error: false,
        context: AgentContext::default(),
    };
    let patched = hook(bash_ctx, None)
        .await
        .expect("hook ok")
        .expect("oversized bash output should be spilled");
    let content = patched.content.expect("content override");
    assert_eq!(content.len(), 1);
    let UserContentBlock::Text(TextContent { text, .. }) = &content[0] else {
        panic!("expected text block");
    };
    assert!(text.starts_with("START\n"));
    assert!(text.contains("END"));
    assert!(text.contains("Full formatted result stored at:"));

    // 2. `read` tool result exceeding budget -> skipped (returns None)
    let read_ctx = AfterToolCallContext {
        assistant_message: dummy_assistant_message(),
        tool_call: AgentToolCall::new("tc-2", "read", json_obj(json!({ "path": "big.log" }))),
        args: json!({ "path": "big.log" }),
        result: AgentToolResult::text(big_text),
        is_error: false,
        context: AgentContext::default(),
    };
    let skipped = hook(read_ctx, None).await.expect("hook ok");
    assert!(skipped.is_none(), "read tool must be skipped by default");
}
