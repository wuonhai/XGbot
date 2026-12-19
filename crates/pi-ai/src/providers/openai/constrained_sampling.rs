//! Constrained sampling (strict JSON Schema and grammar tools) matching
//! `pi-mono/packages/ai/src/api/constrained-sampling.ts`.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Value};

use crate::types::{
    ConstrainedSamplingConfig, JsonObject, JsonValue, StrictMode, Tool, ToolConstrainedSampling,
};

pub type UnsupportedStrictSchemaKeywordCheck<'a> = &'a dyn Fn(&str, &JsonValue) -> bool;

const UNSUPPORTED_STRICT_SCHEMA_KEYS: [&str; 17] = [
    "$ref",
    "$defs",
    "definitions",
    "allOf",
    "oneOf",
    "patternProperties",
    "dependentSchemas",
    "dependencies",
    "unevaluatedProperties",
    "propertyNames",
    "contains",
    "prefixItems",
    "not",
    "if",
    "then",
    "else",
    "dependentRequired",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrammarConstrainedSampling {
    pub format: String,
    pub definition: String,
    pub input_property: String,
}

#[derive(Debug, Clone, Default)]
pub struct GrammarToolInputJsonBuffer {
    pub input: String,
    pub started: bool,
    pub closed: bool,
}

fn is_structured_schema(schema: &JsonValue) -> bool {
    let Some(obj) = schema.as_object() else {
        return false;
    };
    let has_struct_type = match obj.get("type") {
        Some(Value::String(s)) => s == "object" || s == "array",
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(Value::as_str)
            .any(|s| s == "object" || s == "array"),
        _ => false,
    };
    has_struct_type || obj.contains_key("properties") || obj.contains_key("items")
}

fn schema_allows_null(schema: &JsonValue) -> bool {
    let Some(obj) = schema.as_object() else {
        return false;
    };
    match obj.get("type") {
        Some(Value::String(s)) if s == "null" => return true,
        Some(Value::Array(arr)) if arr.iter().any(|v| v.as_str() == Some("null")) => return true,
        _ => {}
    }
    if obj.get("const").is_some_and(Value::is_null) {
        return true;
    }
    if obj
        .get("enum")
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().any(Value::is_null))
    {
        return true;
    }
    obj.get("anyOf")
        .and_then(Value::as_array)
        .is_some_and(|variants| variants.iter().any(schema_allows_null))
}

fn make_json_schema_node_strict(
    schema: &mut JsonValue,
    is_unsupported_keyword: Option<UnsupportedStrictSchemaKeywordCheck<'_>>,
) -> Result<(), String> {
    let Some(obj) = schema.as_object_mut() else {
        return Err("boolean schemas are unsupported".to_string());
    };

    for key in UNSUPPORTED_STRICT_SCHEMA_KEYS {
        if key != "dependentRequired" && obj.contains_key(key) {
            return Err(format!("{key} schemas are unsupported"));
        }
    }

    if let Some(check) = is_unsupported_keyword {
        for (key, value) in obj.iter() {
            if check(key, value) {
                return Err(format!("{key}: {value} is unsupported"));
            }
        }
    }

    if !obj.contains_key("type") && !obj.contains_key("anyOf") && !obj.contains_key("enum") {
        return Err("schemas without a type are unsupported".to_string());
    }

    if let Some(any_of) = obj.get_mut("anyOf") {
        let Some(arr) = any_of.as_array_mut() else {
            return Err("anyOf must contain at least one schema".to_string());
        };
        if arr.is_empty() {
            return Err("anyOf must contain at least one schema".to_string());
        }
        for variant in arr.iter_mut() {
            if is_structured_schema(variant) {
                return Err("object and array unions are unsupported".to_string());
            }
            make_json_schema_node_strict(variant, is_unsupported_keyword)?;
        }
    }

    if let Some(items) = obj.get_mut("items") {
        if items.is_array() {
            return Err("tuple schemas are unsupported".to_string());
        }
        make_json_schema_node_strict(items, is_unsupported_keyword)?;
    }

    let is_object_schema = obj.get("type").and_then(Value::as_str) == Some("object");
    if obj.contains_key("properties") && !is_object_schema {
        return Err("properties require type object".to_string());
    }
    if !is_object_schema {
        return Ok(());
    }

    if let Some(ap) = obj.get("additionalProperties") {
        if *ap != Value::Bool(false) {
            return Err("schema-valued or true additionalProperties is unsupported".to_string());
        }
    }

    if let Some(props) = obj.get("properties") {
        if !props.is_object() {
            return Err("object properties must be a schema map".to_string());
        }
    }

    let required_set: HashSet<String> = match obj.get("required") {
        None => HashSet::new(),
        Some(Value::Array(arr)) => {
            let mut set = HashSet::new();
            for item in arr {
                let Some(s) = item.as_str() else {
                    return Err("object required must be a string array".to_string());
                };
                set.insert(s.to_string());
            }
            set
        }
        Some(_) => return Err("object required must be a string array".to_string()),
    };

    let mut properties = obj
        .remove("properties")
        .and_then(|v| match v {
            Value::Object(m) => Some(m),
            _ => None,
        })
        .unwrap_or_default();

    let property_names: Vec<String> = properties.keys().cloned().collect();
    if required_set.iter().any(|k| !property_names.contains(k)) {
        return Err("required contains an unknown property".to_string());
    }

    for key in &property_names {
        if let Some(prop) = properties.get_mut(key) {
            make_json_schema_node_strict(prop, is_unsupported_keyword)?;
            if !required_set.contains(key) && !schema_allows_null(prop) {
                let original = prop.clone();
                *prop = json!({ "anyOf": [original, { "type": "null" }] });
            }
        }
    }

    obj.insert("properties".to_string(), Value::Object(properties));
    obj.insert(
        "required".to_string(),
        Value::Array(property_names.into_iter().map(Value::String).collect()),
    );
    obj.insert("additionalProperties".to_string(), Value::Bool(false));
    Ok(())
}

/// Converts a tool schema to the strict subset expected by provider constrained sampling.
pub fn make_strict_json_schema(
    schema: &JsonValue,
    is_unsupported_keyword: Option<UnsupportedStrictSchemaKeywordCheck<'_>>,
) -> Result<JsonValue, String> {
    let mut cloned = schema.clone();
    if !cloned.is_object() {
        return Err("root schema must have type object".to_string());
    }
    make_json_schema_node_strict(&mut cloned, is_unsupported_keyword)?;
    if cloned.get("type").and_then(Value::as_str) != Some("object") {
        return Err("root schema must have type object".to_string());
    }
    Ok(cloned)
}

/// Returns true for a tool that asks for strict JSON-schema sampling only when possible (`strict: "prefer"`).
pub fn prefers_json_schema_strict_sampling(tool: &Tool) -> bool {
    matches!(
        tool.constrained_sampling,
        Some(ToolConstrainedSampling::Config(
            ConstrainedSamplingConfig::JsonSchema {
                strict: StrictMode::Prefer
            }
        ))
    )
}

pub fn get_json_schema_tool_parameters(
    tool: &Tool,
    strict: Option<bool>,
) -> Result<JsonValue, String> {
    if strict == Some(true) {
        make_strict_json_schema(&tool.parameters, None)
    } else {
        Ok(tool.parameters.clone())
    }
}

/// Decides whether a JSON-schema tool is sent in strict mode.
pub fn resolve_json_schema_strict_sampling(
    tool: &Tool,
    supports_strict_mode: bool,
    is_unsupported_keyword: Option<UnsupportedStrictSchemaKeywordCheck<'_>>,
) -> Result<Option<bool>, String> {
    let Some(ToolConstrainedSampling::Config(ConstrainedSamplingConfig::JsonSchema { strict })) =
        &tool.constrained_sampling
    else {
        return Ok(None);
    };

    if supports_strict_mode {
        match make_strict_json_schema(&tool.parameters, is_unsupported_keyword) {
            Ok(_) => Ok(Some(true)),
            Err(msg) => {
                if *strict != StrictMode::Require {
                    Ok(None)
                } else {
                    Err(format!(
                        "Tool \"{}\" requires JSON-schema constrained sampling, but {msg}.",
                        tool.name
                    ))
                }
            }
        }
    } else if *strict == StrictMode::Require {
        Err(format!(
            "Tool \"{}\" requires JSON-schema constrained sampling, but strict tools are unsupported.",
            tool.name
        ))
    } else {
        Ok(None)
    }
}

fn infer_grammar_input_property(tool: &Tool) -> Result<String, String> {
    let Some(obj) = tool.parameters.as_object() else {
        return Err("grammar constrained sampling requires an object parameter schema".to_string());
    };
    if obj.get("type").and_then(Value::as_str) != Some("object") {
        return Err("grammar constrained sampling requires an object parameter schema".to_string());
    }
    let Some(required) = obj.get("required").and_then(Value::as_array) else {
        return Err(
            "grammar constrained sampling requires exactly one required string property"
                .to_string(),
        );
    };
    if required.len() != 1 {
        return Err(
            "grammar constrained sampling requires exactly one required string property"
                .to_string(),
        );
    }
    let Some(input_property) = required[0].as_str() else {
        return Err(
            "grammar constrained sampling requires exactly one required string property"
                .to_string(),
        );
    };
    let Some(prop) = obj
        .get("properties")
        .and_then(Value::as_object)
        .and_then(|p| p.get(input_property))
    else {
        return Err(format!(
            "grammar constrained sampling requires a properties entry for {input_property}"
        ));
    };
    if prop.get("type").and_then(Value::as_str) != Some("string") {
        return Err(format!(
            "grammar constrained sampling property {input_property} must have type string"
        ));
    }
    Ok(input_property.to_string())
}

pub fn resolve_grammar_constrained_sampling(
    tool: &Tool,
    supports_openai_grammar_tools: bool,
) -> Result<Option<GrammarConstrainedSampling>, String> {
    let Some(ToolConstrainedSampling::Config(ConstrainedSamplingConfig::Grammar { variants })) =
        &tool.constrained_sampling
    else {
        return Ok(None);
    };
    if !supports_openai_grammar_tools {
        return Ok(None);
    }

    let lark = variants
        .openai_lark
        .as_deref()
        .filter(|s| !s.trim().is_empty());
    let regex = variants
        .openai_regex
        .as_deref()
        .filter(|s| !s.trim().is_empty());

    let (format, definition) = if let Some(def) = lark {
        ("lark".to_string(), def.to_string())
    } else if let Some(def) = regex {
        ("regex".to_string(), def.to_string())
    } else {
        return Err(format!(
            "Tool \"{}\" cannot use grammar constrained sampling: no supported grammar variant was provided.",
            tool.name
        ));
    };

    let input_property = infer_grammar_input_property(tool).map_err(|msg| {
        format!(
            "Tool \"{}\" cannot use grammar constrained sampling: {msg}.",
            tool.name
        )
    })?;

    Ok(Some(GrammarConstrainedSampling {
        format,
        definition,
        input_property,
    }))
}

pub fn create_grammar_tool_input_properties(
    tools: &[Tool],
    supports_openai_grammar_tools: bool,
) -> Result<HashMap<String, String>, String> {
    let mut map = HashMap::new();
    for tool in tools {
        if let Some(grammar) =
            resolve_grammar_constrained_sampling(tool, supports_openai_grammar_tools)?
        {
            map.insert(tool.name.clone(), grammar.input_property);
        }
    }
    Ok(map)
}

pub fn get_grammar_tool_input(
    tool_name: &str,
    arguments: &JsonObject,
    input_property: &str,
) -> Result<String, String> {
    arguments
        .get(input_property)
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .ok_or_else(|| {
            format!(
                "Grammar tool call \"{tool_name}\" requires argument \"{input_property}\" to be a string."
            )
        })
}

fn json_escape_inner(s: &str) -> String {
    let encoded = serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string());
    encoded[1..encoded.len() - 1].to_string()
}

fn grammar_tool_input_json_start(
    buffer: &mut GrammarToolInputJsonBuffer,
    input_property: &str,
) -> String {
    if buffer.started {
        return String::new();
    }
    buffer.started = true;
    let key = serde_json::to_string(input_property).unwrap_or_else(|_| "\"input\"".to_string());
    format!("{{{key}:\"")
}

pub fn append_grammar_tool_input_json_delta(
    buffer: &mut GrammarToolInputJsonBuffer,
    input_property: &str,
    input_delta: &str,
) -> Result<Option<String>, String> {
    if buffer.closed {
        return Err(format!(
            "grammar tool input for property \"{input_property}\" changed after it was closed"
        ));
    }
    if input_delta.is_empty() {
        return Ok(None);
    }
    buffer.input.push_str(input_delta);
    let prefix = grammar_tool_input_json_start(buffer, input_property);
    Ok(Some(format!("{prefix}{}", json_escape_inner(input_delta))))
}

pub fn close_grammar_tool_input_json(
    buffer: &mut GrammarToolInputJsonBuffer,
    input_property: &str,
    final_input: Option<&str>,
) -> Result<Option<String>, String> {
    if buffer.closed {
        if final_input.is_none() || final_input == Some(buffer.input.as_str()) {
            return Ok(None);
        }
        return Err(format!(
            "grammar tool input for property \"{input_property}\" changed after it was closed"
        ));
    }
    let rest = match final_input {
        None => "",
        Some(final_str) => {
            let Some(tail) = final_str.strip_prefix(buffer.input.as_str()) else {
                return Err(format!(
                    "grammar tool input for property \"{input_property}\" changed non-monotonically"
                ));
            };
            tail
        }
    };
    if let Some(final_str) = final_input {
        buffer.input = final_str.to_string();
    }
    buffer.closed = true;
    let prefix = grammar_tool_input_json_start(buffer, input_property);
    Ok(Some(format!("{prefix}{}\"}}", json_escape_inner(rest))))
}
