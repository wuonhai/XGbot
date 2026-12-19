//! Tool call argument coercion and JSON Schema validation matching `pi-mono/packages/ai/src/utils/validation.ts`.

use std::collections::HashSet;

use jsonschema::error::ValidationErrorKind;

use crate::types::{JsonValue, PiAiError, Tool, ToolCall};

fn resolve_ref<'a>(root: &'a JsonValue, schema: &'a JsonValue) -> &'a JsonValue {
    let mut current = schema;
    for _ in 0..16 {
        let Some(ref_str) = current.get("$ref").and_then(JsonValue::as_str) else {
            break;
        };
        let Some(pointer) = ref_str.strip_prefix('#') else {
            break;
        };
        let Some(target) = root.pointer(pointer) else {
            break;
        };
        current = target;
    }
    current
}

fn schema_allows_null(root: &JsonValue, schema: &JsonValue) -> bool {
    let schema = resolve_ref(root, schema);
    if let Some(t) = schema.get("type") {
        if t.as_str() == Some("null") {
            return true;
        }
        if let Some(arr) = t.as_array() {
            if arr.iter().any(|v| v.as_str() == Some("null")) {
                return true;
            }
        }
    }
    if schema.get("const").is_some_and(JsonValue::is_null) {
        return true;
    }
    if let Some(en) = schema.get("enum").and_then(JsonValue::as_array) {
        if en.iter().any(JsonValue::is_null) {
            return true;
        }
    }
    for kw in ["anyOf", "oneOf"] {
        if let Some(arms) = schema.get(kw).and_then(JsonValue::as_array) {
            if arms.iter().any(|arm| schema_allows_null(root, arm)) {
                return true;
            }
        }
    }
    false
}

fn value_matches_type(value: &JsonValue, ty: &str) -> bool {
    match ty {
        "null" => value.is_null(),
        "boolean" => value.is_boolean(),
        "string" => value.is_string(),
        "number" => value.is_number(),
        "integer" => {
            if value.is_i64() || value.is_u64() {
                true
            } else if let Some(f) = value.as_f64() {
                f.is_finite() && f.fract() == 0.0
            } else {
                false
            }
        }
        "array" => value.is_array(),
        "object" => value.is_object(),
        _ => false,
    }
}

fn coerce_to_number(value: &JsonValue) -> Option<JsonValue> {
    match value {
        JsonValue::Number(_) => Some(value.clone()),
        JsonValue::Bool(b) => Some(JsonValue::from(if *b { 1 } else { 0 })),
        JsonValue::Null => Some(JsonValue::from(0)),
        JsonValue::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return None;
            }
            if let Ok(i) = trimmed.parse::<i64>() {
                return Some(JsonValue::from(i));
            }
            if let Ok(f) = trimmed.parse::<f64>() {
                if f.is_finite() {
                    if f.fract() == 0.0 && f >= (i64::MIN as f64) && f <= (i64::MAX as f64) {
                        return Some(JsonValue::from(f as i64));
                    }
                    return serde_json::Number::from_f64(f).map(JsonValue::Number);
                }
            }
            None
        }
        _ => None,
    }
}

fn coerce_to_integer(value: &JsonValue) -> Option<JsonValue> {
    match value {
        JsonValue::Number(n) => {
            if n.is_i64() || n.is_u64() {
                Some(value.clone())
            } else {
                n.as_f64()
                    .filter(|f| f.is_finite())
                    .map(|f| JsonValue::from(f.trunc() as i64))
            }
        }
        JsonValue::Bool(b) => Some(JsonValue::from(if *b { 1 } else { 0 })),
        JsonValue::Null => Some(JsonValue::from(0)),
        JsonValue::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return None;
            }
            if let Ok(i) = trimmed.parse::<i64>() {
                return Some(JsonValue::from(i));
            }
            if let Ok(f) = trimmed.parse::<f64>() {
                if f.is_finite() {
                    return Some(JsonValue::from(f.trunc() as i64));
                }
            }
            None
        }
        _ => None,
    }
}

fn coerce_to_boolean(value: &JsonValue) -> Option<JsonValue> {
    match value {
        JsonValue::Bool(_) => Some(value.clone()),
        JsonValue::Number(n) => {
            if let Some(i) = n.as_i64() {
                match i {
                    1 => Some(JsonValue::Bool(true)),
                    0 => Some(JsonValue::Bool(false)),
                    _ => None,
                }
            } else if let Some(u) = n.as_u64() {
                match u {
                    1 => Some(JsonValue::Bool(true)),
                    0 => Some(JsonValue::Bool(false)),
                    _ => None,
                }
            } else {
                None
            }
        }
        JsonValue::String(s) => match s.as_str() {
            "true" | "1" => Some(JsonValue::Bool(true)),
            "false" | "0" => Some(JsonValue::Bool(false)),
            _ => None,
        },
        _ => None,
    }
}

fn coerce_to_string(value: &JsonValue) -> Option<JsonValue> {
    match value {
        JsonValue::String(_) => Some(value.clone()),
        JsonValue::Null => Some(JsonValue::String("null".to_string())),
        JsonValue::Bool(b) => Some(JsonValue::String(b.to_string())),
        JsonValue::Number(n) => Some(JsonValue::String(n.to_string())),
        _ => None,
    }
}

fn coerce_to_null(value: &JsonValue) -> Option<JsonValue> {
    match value {
        JsonValue::Null => Some(JsonValue::Null),
        JsonValue::String(s) if s.is_empty() || s == "null" => Some(JsonValue::Null),
        JsonValue::Number(n) if n.as_f64() == Some(0.0) => Some(JsonValue::Null),
        JsonValue::Bool(false) => Some(JsonValue::Null),
        _ => None,
    }
}

fn matches_subschema(root: &JsonValue, subschema: &JsonValue, value: &JsonValue) -> bool {
    let mut wrapped = subschema.clone();
    if let Some(obj) = wrapped.as_object_mut() {
        if let Some(defs) = root.get("$defs") {
            obj.entry("$defs".to_string()).or_insert_with(|| defs.clone());
        }
        if let Some(defs) = root.get("definitions") {
            obj.entry("definitions".to_string())
                .or_insert_with(|| defs.clone());
        }
    }
    jsonschema::validator_for(&wrapped)
        .map(|v| v.is_valid(value))
        .unwrap_or(false)
}

fn coerce_single_type(root: &JsonValue, schema: &JsonValue, ty: &str, value: &JsonValue) -> Option<JsonValue> {
    match ty {
        "number" => coerce_to_number(value),
        "integer" => coerce_to_integer(value),
        "boolean" => coerce_to_boolean(value),
        "string" => coerce_to_string(value),
        "null" => coerce_to_null(value),
        "array" => {
            let mut arr = match value {
                JsonValue::Array(items) => items.clone(),
                other => vec![other.clone()],
            };
            if let Some(item_schema) = schema.get("items") {
                if item_schema.is_object() {
                    for item in &mut arr {
                        *item = coerce_value(root, item_schema, item);
                    }
                }
            }
            Some(JsonValue::Array(arr))
        }
        "object" => {
            if let JsonValue::Object(map) = value {
                let mut out = map.clone();
                coerce_object_properties(root, schema, &mut out);
                Some(JsonValue::Object(out))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn coerce_object_properties(
    root: &JsonValue,
    schema: &JsonValue,
    map: &mut serde_json::Map<String, JsonValue>,
) {
    let required: HashSet<&str> = schema
        .get("required")
        .and_then(JsonValue::as_array)
        .map(|arr| arr.iter().filter_map(JsonValue::as_str).collect())
        .unwrap_or_default();

    let Some(props) = schema.get("properties").and_then(JsonValue::as_object) else {
        return;
    };

    let keys: Vec<String> = props.keys().cloned().collect();
    for key in keys {
        let prop_schema = &props[&key];
        if let Some(val) = map.get(&key) {
            if val.is_null() && !required.contains(key.as_str()) && !schema_allows_null(root, prop_schema) {
                map.remove(&key);
                continue;
            }
            let coerced = coerce_value(root, prop_schema, val);
            map.insert(key, coerced);
        }
    }
}

fn coerce_value(root: &JsonValue, schema: &JsonValue, value: &JsonValue) -> JsonValue {
    let schema = resolve_ref(root, schema);

    for kw in ["anyOf", "oneOf"] {
        if let Some(arms) = schema.get(kw).and_then(JsonValue::as_array) {
            if arms.iter().any(|arm| matches_subschema(root, arm, value)) {
                return value.clone();
            }
            for arm in arms {
                let candidate = coerce_value(root, arm, value);
                if matches_subschema(root, arm, &candidate) {
                    return candidate;
                }
            }
            return value.clone();
        }
    }

    if let Some(ty_val) = schema.get("type") {
        if let Some(ty) = ty_val.as_str() {
            if let Some(coerced) = coerce_single_type(root, schema, ty, value) {
                return coerced;
            }
            return value.clone();
        }
        if let Some(types) = ty_val.as_array() {
            let type_names: Vec<&str> = types.iter().filter_map(JsonValue::as_str).collect();
            for &ty in &type_names {
                if value_matches_type(value, ty) {
                    if ty == "array" || ty == "object" {
                        if let Some(coerced) = coerce_single_type(root, schema, ty, value) {
                            return coerced;
                        }
                    }
                    return value.clone();
                }
            }
            // Prefer number/integer before boolean for numeric strings like "1"
            let ordered_priority = ["number", "integer", "boolean", "string", "null", "array", "object"];
            for &preferred in &ordered_priority {
                if type_names.contains(&preferred) {
                    if let Some(coerced) = coerce_single_type(root, schema, preferred, value) {
                        return coerced;
                    }
                }
            }
            return value.clone();
        }
    }

    if schema.get("properties").is_some() {
        if let JsonValue::Object(map) = value {
            let mut out = map.clone();
            coerce_object_properties(root, schema, &mut out);
            return JsonValue::Object(out);
        }
    }

    value.clone()
}

fn format_validation_path(pointer: &str) -> String {
    if pointer.is_empty() {
        return "root".to_string();
    }
    pointer
        .strip_prefix('/')
        .unwrap_or(pointer)
        .split('/')
        .map(|seg| seg.replace("~1", "/").replace("~0", "~"))
        .collect::<Vec<_>>()
        .join(".")
}

fn json_type_name(val: &JsonValue) -> &'static str {
    match val {
        JsonValue::Null => "null",
        JsonValue::Bool(_) => "boolean",
        JsonValue::Number(_) => "number",
        JsonValue::String(_) => "string",
        JsonValue::Array(_) => "array",
        JsonValue::Object(_) => "object",
    }
}

fn format_schema_error(err: &jsonschema::ValidationError<'_>) -> String {
    let instance_path = err.instance_path.as_str();
    match &err.kind {
        ValidationErrorKind::Required { property } => {
            let prop_name = property.as_str().unwrap_or_default();
            let path = if instance_path.is_empty() {
                prop_name.to_string()
            } else {
                format!("{}.{}", format_validation_path(instance_path), prop_name)
            };
            format!("  - {path}: missing")
        }
        ValidationErrorKind::Type { kind } => {
            let path = format_validation_path(instance_path);
            let expected = match kind {
                jsonschema::error::TypeKind::Single(single) => single.to_string(),
                jsonschema::error::TypeKind::Multiple(multi) => {
                    multi.into_iter().map(|t| t.to_string()).collect::<Vec<_>>().join(" | ")
                }
            };
            format!(
                "  - {path}: expected {expected}, got {}",
                json_type_name(err.instance.as_ref())
            )
        }
        _ => {
            let path = format_validation_path(instance_path);
            format!("  - {path}: {err}")
        }
    }
}

/// Finds a tool by name and validates the tool call arguments against its JSON Schema.
pub fn validate_tool_call(tools: &[Tool], tool_call: &ToolCall) -> Result<JsonValue, PiAiError> {
    let tool = tools
        .iter()
        .find(|t| t.name == tool_call.name)
        .ok_or_else(|| PiAiError::ToolNotFound(tool_call.name.clone()))?;
    validate_tool_arguments(tool, tool_call)
}

/// Validates (and coerces) tool call arguments against the tool's JSON Schema.
pub fn validate_tool_arguments(tool: &Tool, tool_call: &ToolCall) -> Result<JsonValue, PiAiError> {
    if let Some(arg_err) = &tool_call.arguments_error {
        return Err(PiAiError::InvalidToolArguments {
            tool_name: tool_call.name.clone(),
            message: arg_err.clone(),
        });
    }

    let original = JsonValue::Object(tool_call.arguments.clone());
    let coerced = coerce_value(&tool.parameters, &tool.parameters, &original);

    let validator = jsonschema::validator_for(&tool.parameters)
        .map_err(|e| PiAiError::ValidationFailed(format!("Invalid tool schema: {e}")))?;

    let errors: Vec<String> = validator
        .iter_errors(&coerced)
        .map(|e| format_schema_error(&e))
        .collect();

    if errors.is_empty() {
        return Ok(coerced);
    }

    let received = serde_json::to_string_pretty(&tool_call.arguments).unwrap_or_else(|_| "{}".to_string());
    Err(PiAiError::ValidationFailed(format!(
        "Validation failed for tool \"{}\":\n{}\n\nReceived arguments:\n{}",
        tool_call.name,
        errors.join("\n"),
        received
    )))
}
