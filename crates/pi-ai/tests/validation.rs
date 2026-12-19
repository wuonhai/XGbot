use pi_ai::{validate_tool_arguments, validate_tool_call, JsonObject, JsonValue, Tool, ToolCall};
use serde_json::json;

fn create_tool_call_with_plain_schema(schema: JsonValue, value: JsonValue) -> (Tool, ToolCall) {
    let tool = Tool::new(
        "echo",
        "Echo tool",
        json!({
            "type": "object",
            "properties": {
                "value": schema
            },
            "required": ["value"]
        }),
    );

    let mut args = JsonObject::new();
    args.insert("value".to_string(), value);
    let tool_call = ToolCall::new("tool-1", "echo", args);
    (tool, tool_call)
}

#[test]
fn validates_basic_number_coercion() {
    let tool = Tool::new(
        "echo",
        "Echo tool",
        json!({
            "type": "object",
            "properties": { "count": { "type": "number" } },
            "required": ["count"]
        }),
    );
    let mut args = JsonObject::new();
    args.insert("count".to_string(), json!("42"));
    let tool_call = ToolCall::new("tool-1", "echo", args);

    assert_eq!(
        validate_tool_arguments(&tool, &tool_call).unwrap(),
        json!({ "count": 42 })
    );
}

#[test]
fn coerces_serialized_plain_json_schemas_like_typebox() {
    let passing_cases: Vec<(JsonValue, JsonValue, JsonValue)> = vec![
        (json!({ "type": "number" }), json!("42"), json!(42)),
        (json!({ "type": "number" }), json!(true), json!(1)),
        (json!({ "type": "number" }), json!(null), json!(0)),
        (json!({ "type": "integer" }), json!("42"), json!(42)),
        (json!({ "type": "boolean" }), json!("true"), json!(true)),
        (json!({ "type": "boolean" }), json!("false"), json!(false)),
        (json!({ "type": "boolean" }), json!(1), json!(true)),
        (json!({ "type": "boolean" }), json!(0), json!(false)),
        (json!({ "type": "string" }), json!(null), json!("null")),
        (json!({ "type": "string" }), json!(true), json!("true")),
        (json!({ "type": "null" }), json!(""), json!(null)),
        (json!({ "type": "null" }), json!(0), json!(null)),
        (json!({ "type": "null" }), json!(false), json!(null)),
        (
            json!({ "type": ["number", "string"] }),
            json!("1"),
            json!("1"),
        ),
        (
            json!({ "type": ["boolean", "number"] }),
            json!("1"),
            json!(1),
        ),
        (json!({ "type": "boolean" }), json!("1"), json!(true)),
        (json!({ "type": "boolean" }), json!("0"), json!(false)),
        (json!({ "type": "null" }), json!("null"), json!(null)),
        (json!({ "type": "integer" }), json!("42.1"), json!(42)),
        (
            json!({ "type": "array", "items": { "type": "number" } }),
            json!("7"),
            json!([7]),
        ),
    ];

    for (schema, input, expected) in passing_cases {
        let (tool, tool_call) = create_tool_call_with_plain_schema(schema.clone(), input.clone());
        let actual = validate_tool_arguments(&tool, &tool_call)
            .unwrap_or_else(|e| panic!("schema={schema} input={input} failed: {e}"));
        assert_eq!(
            actual,
            json!({ "value": expected }),
            "schema={schema} input={input}"
        );
    }
}

#[test]
fn treats_null_as_omission_for_optional_non_nullable_properties() {
    let tool = Tool::new(
        "echo",
        "Echo tool",
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" },
                "offset": { "type": "number" },
                "nullable": { "anyOf": [{ "type": "string" }, { "type": "null" }] },
                "metadata": {
                    "type": "object",
                    "properties": {
                        "enabled": { "type": "boolean" }
                    }
                }
            },
            "required": ["path", "metadata"]
        }),
    );
    let args = json!({
        "path": "file.txt",
        "offset": null,
        "nullable": null,
        "metadata": { "enabled": null }
    })
    .as_object()
    .unwrap()
    .clone();
    let tool_call = ToolCall::new("tool-1", "echo", args);

    assert_eq!(
        validate_tool_arguments(&tool, &tool_call).unwrap(),
        json!({
            "path": "file.txt",
            "nullable": null,
            "metadata": {}
        })
    );
}

#[test]
fn preserves_optional_nulls_whose_referenced_schema_is_nullable() {
    let tool = Tool::new(
        "echo",
        "Echo tool",
        json!({
            "type": "object",
            "properties": { "value": { "$ref": "#/$defs/value" } },
            "$defs": { "value": { "anyOf": [{ "type": "number" }, { "type": "null" }] } }
        }),
    );
    let mut args = JsonObject::new();
    args.insert("value".to_string(), json!(null));
    let tool_call = ToolCall::new("tool-1", "echo", args);

    assert_eq!(
        validate_tool_arguments(&tool, &tool_call).unwrap(),
        json!({ "value": null })
    );
}

#[test]
fn preserves_value_matching_nullable_any_of_arm() {
    let (tool, tool_call) = create_tool_call_with_plain_schema(
        json!({ "anyOf": [{ "type": "number" }, { "type": "null" }] }),
        json!(null),
    );
    assert_eq!(
        validate_tool_arguments(&tool, &tool_call).unwrap(),
        json!({ "value": null })
    );
}

#[test]
fn preserves_value_matching_nullable_one_of_arm() {
    let (tool, tool_call) = create_tool_call_with_plain_schema(
        json!({ "oneOf": [{ "type": "number" }, { "type": "null" }] }),
        json!(null),
    );
    assert_eq!(
        validate_tool_arguments(&tool, &tool_call).unwrap(),
        json!({ "value": null })
    );
}

#[test]
fn coerces_nullable_unions_when_original_value_does_not_match_any_arm() {
    let (tool, tool_call) = create_tool_call_with_plain_schema(
        json!({ "anyOf": [{ "type": "number" }, { "type": "null" }] }),
        json!("42"),
    );
    assert_eq!(
        validate_tool_arguments(&tool, &tool_call).unwrap(),
        json!({ "value": 42 })
    );
}

#[test]
fn accepts_null_for_nullable_array_schemas_with_items() {
    let (tool, tool_call) = create_tool_call_with_plain_schema(
        json!({ "type": ["array", "null"], "items": { "type": "string" } }),
        json!(null),
    );
    assert_eq!(
        validate_tool_arguments(&tool, &tool_call).unwrap(),
        json!({ "value": null })
    );
}

#[test]
fn rejects_invalid_coercions_for_serialized_plain_json_schemas() {
    let failing_cases = vec![
        (json!({ "type": "boolean" }), json!("yes")),
        (json!({ "type": "number" }), json!("abc")),
        (json!({ "type": "null" }), json!("nil")),
        (json!({ "type": "integer" }), json!("4x")),
    ];

    for (schema, input) in failing_cases {
        let (tool, tool_call) = create_tool_call_with_plain_schema(schema, input);
        let err = validate_tool_arguments(&tool, &tool_call).unwrap_err();
        assert!(
            err.to_string().contains("Validation failed"),
            "unexpected error: {err}"
        );
    }
}

#[test]
fn lists_schema_errors_then_received_arguments() {
    let (tool, tool_call) =
        create_tool_call_with_plain_schema(json!({ "type": "number" }), json!("many"));
    let err = validate_tool_arguments(&tool, &tool_call)
        .unwrap_err()
        .to_string();
    assert_eq!(
        err,
        "Validation failed for tool \"echo\":\n  - value: expected number, got string\n\nReceived arguments:\n{\n  \"value\": \"many\"\n}"
    );
}

#[test]
fn reports_missing_required_property_at_the_property() {
    let (tool, mut tool_call) =
        create_tool_call_with_plain_schema(json!({ "type": "string" }), json!("x"));
    tool_call.arguments = JsonObject::new();
    let err = validate_tool_arguments(&tool, &tool_call)
        .unwrap_err()
        .to_string();
    assert!(err.contains("  - value: missing"), "got: {err}");
}

#[test]
fn returns_cloned_copy_and_does_not_mutate_original() {
    let (tool, tool_call) =
        create_tool_call_with_plain_schema(json!({ "type": "number" }), json!("42"));
    let args = validate_tool_arguments(&tool, &tool_call).unwrap();
    assert_eq!(args, json!({ "value": 42 }));
    assert_eq!(tool_call.arguments.get("value"), Some(&json!("42")));
}

#[test]
fn reports_malformed_arguments_json_instead_of_validating_empty_arguments() {
    let tool = Tool::new(
        "echo",
        "Echo tool",
        json!({
            "type": "object",
            "properties": { "value": { "type": "string" } }
        }),
    );
    let mut tool_call = ToolCall::new("tool-1", "echo", JsonObject::new());
    tool_call.arguments_error = Some("Unexpected token".to_string());

    let err = validate_tool_arguments(&tool, &tool_call)
        .unwrap_err()
        .to_string();
    assert_eq!(err, r#"Invalid arguments for tool "echo": Unexpected token"#);
}

#[test]
fn validate_tool_call_reports_missing_tool() {
    let tool_call = ToolCall::new("tool-1", "missing", JsonObject::new());
    let err = validate_tool_call(&[], &tool_call).unwrap_err().to_string();
    assert_eq!(err, r#"Tool "missing" not found"#);
}
