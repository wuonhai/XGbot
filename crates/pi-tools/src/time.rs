//! Cache-safe `current_time` tool so system prompts only need a static daily date (`YYYY-MM-DD`).

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{Datelike, Local, SecondsFormat, Utc};
use pi_agent::{AgentTool, AgentToolResult, AgentToolUpdateCallback};
use pi_ai::{AbortSignal, JsonValue};
use serde_json::json;

pub const CURRENT_TIME_TOOL_NAME: &str = "current_time";

/// Return today's UTC date formatted as `YYYY-MM-DD` (safe for byte-static system prompt prefixes).
pub fn current_date_utc() -> String {
    Utc::now().format("%Y-%m-%d").to_string()
}

#[derive(Debug, Clone, Default)]
pub struct CurrentTimeTool;

impl CurrentTimeTool {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl AgentTool for CurrentTimeTool {
    fn execution_mode(&self) -> Option<pi_agent::ToolExecutionMode> {
        Some(pi_agent::ToolExecutionMode::Parallel)
    }

    fn replay(&self) -> Option<pi_agent::ToolReplayPolicy> {
        Some(pi_agent::ToolReplayPolicy::Safe)
    }

    fn name(&self) -> &str {
        CURRENT_TIME_TOOL_NAME
    }

    fn label(&self) -> &str {
        CURRENT_TIME_TOOL_NAME
    }

    fn description(&self) -> &str {
        "Return the current UTC and local date, time-of-day, timezone offset, Unix epoch timestamp, weekday, and ISO week number."
    }

    fn parameters(&self) -> JsonValue {
        json!({
            "type": "object",
            "properties": {}
        })
    }

    async fn execute(
        &self,
        _tool_call_id: String,
        _params: JsonValue,
        signal: Option<AbortSignal>,
        _on_update: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String> {
        if signal.as_ref().is_some_and(AbortSignal::is_aborted) {
            return Err("Operation aborted".to_string());
        }

        let now_utc = Utc::now();
        let now_local = now_utc.with_timezone(&Local);

        let utc_iso8601 = now_utc.to_rfc3339_opts(SecondsFormat::Secs, true);
        let local_iso8601 = now_local.to_rfc3339_opts(SecondsFormat::Secs, false);
        let utc_offset = now_local.offset().to_string();
        let unix_epoch_secs = now_utc.timestamp();
        let date = now_utc.format("%Y-%m-%d").to_string();
        let weekday = now_utc.format("%A").to_string();
        let iso = now_utc.iso_week();
        let iso_week = format!("{}-W{:02}", iso.year(), iso.week());

        let text = format!(
            "UTC: {utc_iso8601}\nLocal: {local_iso8601} (offset {utc_offset})\nDate: {date} ({weekday}, {iso_week})\nUnix epoch: {unix_epoch_secs}"
        );
        let details = json!({
            "utcIso8601": utc_iso8601,
            "localIso8601": local_iso8601,
            "utcOffset": utc_offset,
            "unixEpochSecs": unix_epoch_secs,
            "date": date,
            "weekday": weekday,
            "isoWeek": iso_week,
        });

        Ok(AgentToolResult::text(text)
            .with_details(details.clone())
            .with_structured_content(details))
    }
}

pub fn create_current_time_tool() -> Arc<dyn AgentTool> {
    Arc::new(CurrentTimeTool::new())
}
