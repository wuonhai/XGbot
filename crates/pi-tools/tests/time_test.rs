use pi_agent::AgentToolResult;
use pi_ai::{AbortController, UserContentBlock};
use pi_tools::time::{create_current_time_tool, current_date_utc, CURRENT_TIME_TOOL_NAME};
use serde_json::json;

fn get_text(result: &AgentToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|b| match b {
            UserContentBlock::Text(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn current_date_utc_returns_yyyy_mm_dd() {
    let date = current_date_utc();
    assert_eq!(date.len(), 10, "expected YYYY-MM-DD, got: {date}");
    let bytes = date.as_bytes();
    assert_eq!(bytes[4], b'-');
    assert_eq!(bytes[7], b'-');
    assert!(bytes[0..4].iter().all(u8::is_ascii_digit));
    assert!(bytes[5..7].iter().all(u8::is_ascii_digit));
    assert!(bytes[8..10].iter().all(u8::is_ascii_digit));
}

#[tokio::test]
async fn current_time_tool_schema_and_structured_details() {
    let tool = create_current_time_tool();
    assert_eq!(tool.name(), CURRENT_TIME_TOOL_NAME);
    assert_eq!(tool.name(), "current_time");

    let schema = tool.parameters();
    assert_eq!(schema["type"], json!("object"));
    assert_eq!(schema["properties"], json!({}));

    let res = tool
        .execute("time-1".into(), json!({}), None, None)
        .await
        .expect("current_time should succeed");

    let text = get_text(&res);
    assert!(text.contains("UTC:"), "expected UTC line in text: {text}");
    assert!(text.contains("Local:"), "expected Local line in text: {text}");

    let d = &res.details;
    let utc_iso = d["utcIso8601"].as_str().expect("utcIso8601 string");
    let local_iso = d["localIso8601"].as_str().expect("localIso8601 string");
    let utc_offset = d["utcOffset"].as_str().expect("utcOffset string");
    let unix_secs = d["unixEpochSecs"].as_i64().expect("unixEpochSecs i64");
    let date = d["date"].as_str().expect("date string");
    let weekday = d["weekday"].as_str().expect("weekday string");
    let iso_week = d["isoWeek"].as_str().expect("isoWeek string");

    assert!(utc_iso.ends_with('Z'), "expected Z suffix: {utc_iso}");
    assert!(!local_iso.is_empty());
    assert!(
        utc_offset.starts_with('+') || utc_offset.starts_with('-'),
        "expected signed offset: {utc_offset}"
    );
    assert!(unix_secs > 1_700_000_000);
    assert_eq!(date, current_date_utc());
    assert!(!weekday.is_empty());
    assert!(iso_week.contains("-W"), "expected YYYY-Www: {iso_week}");
}

#[tokio::test]
async fn current_time_tool_respects_abort_signal() {
    let tool = create_current_time_tool();
    let ctrl = AbortController::new();
    ctrl.abort();
    let err = tool
        .execute("time-abort".into(), json!({}), Some(ctrl.signal()), None)
        .await
        .unwrap_err();
    assert!(err.to_lowercase().contains("abort"), "got: {err}");
}
