//! JSON repair, streaming JSON parsing, and finished tool-call argument parsing
//! matching `pi-mono/packages/ai/src/utils/json-parse.ts`.

use crate::types::{JsonObject, JsonValue, PiAiError};

pub use crate::streaming_json::{
    JsonChange, JsonPath, JsonPathSegment, ReplaceResult, StreamingJsonParser,
    ToolCallArgumentsStream,
};

#[derive(Debug, Clone, PartialEq)]
pub struct ParsedToolCallArguments {
    pub arguments: JsonObject,
    pub arguments_error: Option<String>,
}

fn is_valid_json_escape(ch: char) -> bool {
    matches!(ch, '"' | '\\' | '/' | 'b' | 'f' | 'n' | 'r' | 't')
}

fn escape_control_char(ch: char) -> String {
    match ch {
        '\u{0008}' => "\\b".to_string(),
        '\u{000C}' => "\\f".to_string(),
        '\n' => "\\n".to_string(),
        '\r' => "\\r".to_string(),
        '\t' => "\\t".to_string(),
        other => format!("\\u{:04x}", other as u32),
    }
}

/// Repairs malformed JSON string literals by escaping raw control characters inside strings
/// and doubling backslashes before invalid escape characters.
pub fn repair_json(json: &str) -> String {
    let chars: Vec<char> = json.chars().collect();
    let mut repaired = String::with_capacity(json.len());
    let mut in_string = false;
    let mut index = 0usize;

    while index < chars.len() {
        let ch = chars[index];
        if !in_string {
            repaired.push(ch);
            if ch == '"' {
                in_string = true;
            }
            index += 1;
            continue;
        }

        if ch == '"' {
            repaired.push(ch);
            in_string = false;
            index += 1;
            continue;
        }

        if ch == '\\' {
            let Some(&next) = chars.get(index + 1) else {
                repaired.push_str("\\\\");
                index += 1;
                continue;
            };

            if next == 'u'
                && index + 5 < chars.len()
                && chars[index + 2..index + 6]
                    .iter()
                    .all(|c| c.is_ascii_hexdigit())
            {
                repaired.push_str("\\u");
                for c in &chars[index + 2..index + 6] {
                    repaired.push(*c);
                }
                index += 6;
                continue;
            }

            if is_valid_json_escape(next) {
                repaired.push('\\');
                repaired.push(next);
                index += 2;
                continue;
            }

            repaired.push_str("\\\\");
            index += 1;
            continue;
        }

        if (ch as u32) <= 0x1F {
            repaired.push_str(&escape_control_char(ch));
        } else {
            repaired.push(ch);
        }
        index += 1;
    }

    repaired
}

/// Parses JSON, falling back to `repair_json` when raw parsing fails.
pub fn parse_json_with_repair(json: &str) -> Result<JsonValue, PiAiError> {
    match serde_json::from_str::<JsonValue>(json) {
        Ok(val) => Ok(val),
        Err(orig_err) => {
            let repaired = repair_json(json);
            if repaired != json {
                if let Ok(val) = serde_json::from_str::<JsonValue>(&repaired) {
                    return Ok(val);
                }
            }
            Err(PiAiError::JsonParse(orig_err.to_string()))
        }
    }
}

/// Parses finished tool-call arguments strictly as a JSON object (with string repair).
pub fn parse_tool_call_arguments(json: Option<&str>) -> ParsedToolCallArguments {
    let Some(raw) = json else {
        return ParsedToolCallArguments {
            arguments: JsonObject::new(),
            arguments_error: None,
        };
    };
    if raw.trim().is_empty() {
        return ParsedToolCallArguments {
            arguments: JsonObject::new(),
            arguments_error: None,
        };
    }

    match parse_json_with_repair(raw) {
        Ok(JsonValue::Object(map)) => ParsedToolCallArguments {
            arguments: map,
            arguments_error: None,
        },
        Ok(_) => ParsedToolCallArguments {
            arguments: JsonObject::new(),
            arguments_error: Some(format!(
                "Tool arguments must be a JSON object\n\nReceived arguments:\n{raw}"
            )),
        },
        Err(err) => ParsedToolCallArguments {
            arguments: JsonObject::new(),
            arguments_error: Some(format!("{err}\n\nReceived arguments:\n{raw}")),
        },
    }
}

/// Attempts to parse potentially incomplete JSON during streaming.
/// Always returns a valid JSON value (defaulting to `{}` if empty or unparseable).
pub fn parse_streaming_json(partial_json: Option<&str>) -> JsonValue {
    let Some(raw) = partial_json else {
        return JsonValue::Object(JsonObject::new());
    };
    if raw.trim().is_empty() {
        return JsonValue::Object(JsonObject::new());
    }
    if let Ok(val) = parse_json_with_repair(raw) {
        return val;
    }
    let mut parser = StreamingJsonParser::new();
    parser.append(raw);
    parser
        .snapshot()
        .unwrap_or_else(|| JsonValue::Object(JsonObject::new()))
}
