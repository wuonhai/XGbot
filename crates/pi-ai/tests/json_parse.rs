use pi_ai::{
    parse_streaming_json, parse_tool_call_arguments, ParsedToolCallArguments,
    ToolCallArgumentsStream,
};
use serde_json::{json, Map};

#[test]
fn parse_streaming_json_keeps_invalid_u_escapes_without_dropping_fields() {
    assert_eq!(
        parse_streaming_json(Some(r#"{"text":"\url{x}"}"#)),
        json!({ "text": "\\url{x}" })
    );
    assert_eq!(
        parse_streaming_json(Some(
            r#"{"path":"a.tex","content":"\usepackage{x}","mode":"w"}"#
        )),
        json!({
            "path": "a.tex",
            "content": "\\usepackage{x}",
            "mode": "w"
        })
    );
}

#[test]
fn parse_streaming_json_decodes_valid_u_escapes() {
    assert_eq!(
        parse_streaming_json(Some(r#"{"text":"caf\u00e9 \url"}"#)),
        json!({ "text": "café \\url" })
    );
}

#[test]
fn parse_streaming_json_omits_cut_off_u_escape() {
    assert_eq!(
        parse_streaming_json(Some(r#"{"text":"ab\u00"#)),
        json!({ "text": "ab" })
    );
}

#[test]
fn parse_tool_call_arguments_parses_complete_json_and_repairs_invalid_escapes() {
    let parsed = parse_tool_call_arguments(Some(r#"{"kind":"seek","note":"\url"}"#));
    assert_eq!(parsed.arguments_error, None);
    assert_eq!(
        serde_json::Value::Object(parsed.arguments),
        json!({ "kind": "seek", "note": "\\url" })
    );
}

#[test]
fn parse_tool_call_arguments_uses_empty_arguments_for_empty_text() {
    assert_eq!(
        parse_tool_call_arguments(Some("")),
        ParsedToolCallArguments {
            arguments: Map::new(),
            arguments_error: None,
        }
    );
    assert_eq!(
        parse_tool_call_arguments(None),
        ParsedToolCallArguments {
            arguments: Map::new(),
            arguments_error: None,
        }
    );
}

#[test]
fn parse_tool_call_arguments_does_not_keep_valid_prefix_of_malformed_json() {
    let raw = r#"{"action":"apply","actions":[{"kind":"seek","time":.5}]}"#;
    let result = parse_tool_call_arguments(Some(raw));
    assert!(result.arguments.is_empty());
    let err = result.arguments_error.expect("expected arguments_error");
    assert!(err.contains("\n\nReceived arguments:\n"));
    assert!(err.ends_with(raw));
}

#[test]
fn parse_tool_call_arguments_does_not_complete_cut_off_json() {
    let raw = r#"{"kind":"seek","clipId":"clip-fl"#;
    let result = parse_tool_call_arguments(Some(raw));
    assert!(result.arguments.is_empty());
    let err = result.arguments_error.expect("expected arguments_error");
    assert!(err.ends_with(raw));
}

#[test]
fn parse_tool_call_arguments_rejects_non_object_json() {
    assert_eq!(
        parse_tool_call_arguments(Some("[1,2]")),
        ParsedToolCallArguments {
            arguments: Map::new(),
            arguments_error: Some(
                "Tool arguments must be a JSON object\n\nReceived arguments:\n[1,2]".to_string()
            ),
        }
    );
}

#[test]
fn streaming_tool_arguments_grows_partially_and_finishes_cleanly() {
    let mut stream = ToolCallArgumentsStream::new();
    let payload = r#"{"path":"src/main.rs","content":"fn main() {\n    println!(\"hi\");\n}\n"}"#;
    let mut last_len = 0usize;
    for chunk in payload.as_bytes().chunks(8) {
        let piece = std::str::from_utf8(chunk).unwrap();
        let partial = stream.append(piece);
        if let Some(content) = partial.get("content").and_then(|v| v.as_str()) {
            assert!(content.len() >= last_len);
            last_len = content.len();
        }
        // Raw stream text is never leaked as a key on the partial arguments object.
        assert!(!partial.contains_key("partialJson"));
    }
    let finished = stream.finish();
    assert_eq!(finished.arguments_error, None);
    assert_eq!(
        finished.arguments.get("path").and_then(|v| v.as_str()),
        Some("src/main.rs")
    );
    assert!(finished
        .arguments
        .get("content")
        .and_then(|v| v.as_str())
        .unwrap()
        .contains("fn main()"));
}
