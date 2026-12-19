use std::time::Instant;

use base64::Engine as _;
use pi_ai::{
    parse_streaming_json, parse_tool_call_arguments, JsonChange, JsonPathSegment, JsonValue,
    ReplaceResult, StreamingJsonParser, ToolCallArgumentsStream,
};
use serde_json::{json, Map};

fn final_snapshot(text: &str, chunk_size: usize) -> Option<JsonValue> {
    let mut parser = StreamingJsonParser::new();
    let chars: Vec<char> = text.chars().collect();
    let step = chunk_size.max(1);
    let mut idx = 0;
    while idx < chars.len() {
        let end = (idx + step).min(chars.len());
        let piece: String = chars[idx..end].iter().collect();
        parser.append(&piece);
        idx = end;
    }
    parser.snapshot()
}

struct Mirror {
    value: Option<JsonValue>,
}

impl Mirror {
    fn new() -> Self {
        Self { value: None }
    }

    fn apply(&mut self, changes: &[JsonChange]) {
        for change in changes {
            match change {
                JsonChange::Set { path, value } => {
                    if path.is_empty() {
                        self.value = Some(value.clone());
                    } else {
                        let mut target = self.value.as_mut().expect("mirror root must exist");
                        for seg in &path[..path.len() - 1] {
                            target = match seg {
                                JsonPathSegment::Key(k) => target.as_object_mut().unwrap().get_mut(k).unwrap(),
                                JsonPathSegment::Index(i) => target.as_array_mut().unwrap().get_mut(*i).unwrap(),
                            };
                        }
                        match path.last().unwrap() {
                            JsonPathSegment::Key(k) => {
                                target.as_object_mut().unwrap().insert(k.clone(), value.clone());
                            }
                            JsonPathSegment::Index(i) => {
                                let arr = target.as_array_mut().unwrap();
                                if *i == arr.len() {
                                    arr.push(value.clone());
                                } else {
                                    arr[*i] = value.clone();
                                }
                            }
                        }
                    }
                }
                JsonChange::Append { path, text } => {
                    if path.is_empty() {
                        if let Some(JsonValue::String(s)) = self.value.as_mut() {
                            s.push_str(text);
                        }
                    } else {
                        let mut target = self.value.as_mut().expect("mirror root must exist");
                        for seg in &path[..path.len() - 1] {
                            target = match seg {
                                JsonPathSegment::Key(k) => target.as_object_mut().unwrap().get_mut(k).unwrap(),
                                JsonPathSegment::Index(i) => target.as_array_mut().unwrap().get_mut(*i).unwrap(),
                            };
                        }
                        match path.last().unwrap() {
                            JsonPathSegment::Key(k) => {
                                if let Some(JsonValue::String(s)) = target.as_object_mut().unwrap().get_mut(k) {
                                    s.push_str(text);
                                }
                            }
                            JsonPathSegment::Index(i) => {
                                if let Some(JsonValue::String(s)) = target.as_array_mut().unwrap().get_mut(*i) {
                                    s.push_str(text);
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn holds_escapes_back_until_complete_at_every_split_position() {
    let cases = [
        (r#"{"a":"x\u00e9y"}"#, "xéy"),
        (r#"{"a":"x\ny"}"#, "x\ny"),
        (r#"{"a":"x\\y"}"#, "x\\y"),
        (r#"{"a":"x\"y"}"#, "x\"y"),
        (r#"{"a":"x\/y"}"#, "x/y"),
    ];
    for (text, expected) in cases {
        let chars: Vec<char> = text.chars().collect();
        for split in 0..=chars.len() {
            let mut parser = StreamingJsonParser::new();
            let left: String = chars[..split].iter().collect();
            let right: String = chars[split..].iter().collect();
            parser.append(&left);
            let _ = parser.snapshot();
            parser.append(&right);
            assert_eq!(parser.snapshot(), Some(json!({ "a": expected })), "split={split} text={text}");
        }
    }
}

#[test]
fn joins_surrogate_pairs_split_across_pieces() {
    let escaped = r#"{"a":"\ud83d\ude00!"}"#;
    let raw = r#"{"a":"😀!"}"#;
    for text in [escaped, raw] {
        let chars: Vec<char> = text.chars().collect();
        for split in 0..=chars.len() {
            let mut parser = StreamingJsonParser::new();
            let left: String = chars[..split].iter().collect();
            let right: String = chars[split..].iter().collect();
            parser.append(&left);
            let _ = parser.snapshot();
            parser.append(&right);
            assert_eq!(parser.snapshot(), Some(json!({ "a": "😀!" })), "split={split} text={text}");
        }
    }
}

#[test]
fn keeps_trailing_whitespace_control_chars_and_invalid_escapes_while_streaming() {
    let mut parser = StreamingJsonParser::new();
    parser.append("{\"code\":\"x\t\t  ");
    assert_eq!(parser.snapshot(), Some(json!({ "code": "x\t\t  " })));

    let mut parser = StreamingJsonParser::new();
    parser.append("{\"a\":\"x\ny \\d \\u12\"");
    assert_eq!(parser.snapshot(), Some(json!({ "a": "x\ny \\d \\u12" })));

    assert_eq!(
        final_snapshot(r#"{"path":"a.tex","content":"\usepackage{x}","mode":"w"}"#, 1),
        Some(json!({ "path": "a.tex", "content": "\\usepackage{x}", "mode": "w" }))
    );
    assert_eq!(
        final_snapshot(r#"{"text":"caf\u00e9 \url"}"#, 3),
        Some(json!({ "text": "café \\url" }))
    );
    let mut parser = StreamingJsonParser::new();
    parser.append(r#"{"text":"ab\u00"#);
    assert_eq!(parser.snapshot(), Some(json!({ "text": "ab" })));
}

#[test]
fn supports_proto_key_and_preserves_duplicate_key_order() {
    let proto_text = r#"{"__proto__":{"polluted":true},"b":{"__proto__":"x"}}"#;
    assert_eq!(
        final_snapshot(proto_text, 1),
        Some(serde_json::from_str::<JsonValue>(proto_text).unwrap())
    );

    let dup_text = r#"{"a":1,"b":2,"a":"three"}"#;
    let snap = final_snapshot(dup_text, 1).unwrap();
    let obj = snap.as_object().unwrap();
    let keys: Vec<&str> = obj.keys().map(String::as_str).collect();
    assert_eq!(keys, vec!["a", "b"]);
    assert_eq!(obj.get("a"), Some(&json!("three")));
    assert_eq!(obj.get("b"), Some(&json!(2)));
}

#[test]
fn reads_ported_partial_json_and_fix_json_vectors() {
    let vectors: Vec<(&str, Option<JsonValue>)> = vec![
        ("\"", Some(json!(""))),
        ("[\"", Some(json!([""]))),
        ("{\"\": \"", Some(json!({ "": "" }))),
        ("n", Some(json!(null))),
        ("t", Some(json!(true))),
        ("f", Some(json!(false))),
        ("0", Some(json!(0))),
        ("-1.25e+4", Some(json!(-12500.0))),
        ("-1.25e+", Some(json!(-1.25))),
        ("-1.25e", Some(json!(-1.25))),
        ("\" \\x12", Some(json!(" \\x12"))),
        ("I", None),
        ("-I", None),
        ("N", None),
        ("", None),
        ("nul", Some(json!(null))),
        ("fals", Some(json!(false))),
        ("12.2", Some(json!(12.2))),
        ("-12", Some(json!(-12))),
        ("-", None),
        ("2.5e", Some(json!(2.5))),
        ("2.5e-", Some(json!(2.5))),
        ("2.5e3", Some(json!(2500.0))),
        ("-2.5e3", Some(json!(-2500.0))),
        ("2.5E", Some(json!(2.5))),
        ("2.5E-", Some(json!(2.5))),
        ("12.34e", Some(json!(12.34))),
        ("5e", Some(json!(5))),
        ("\"abc", Some(json!("abc"))),
        ("\"value with \\\"quoted\\\" text and \\\\ escape", Some(json!("value with \"quoted\" text and \\ escape"))),
        ("\"value with \\", Some(json!("value with "))),
        ("\"\\u", Some(json!(""))),
        ("\"\\u12", Some(json!(""))),
        ("\"text \\u00", Some(json!("text "))),
        ("{\"a\":\"\\u12", Some(json!({ "a": "" }))),
        ("[", Some(json!([]))),
        ("[[1], [2", Some(json!([[1], [2]]))),
        ("[[\"1\"], [\"2", Some(json!([["1"], ["2"]]))),
        ("[[false], [nu", Some(json!([[false], [null]]))),
        ("[[[]], [[]", Some(json!([[[]], [[]]]))),
        ("[[{}], [{", Some(json!([[{}], [{}]]))),
        ("[1, ", Some(json!([1]))),
        ("[[], 123", Some(json!([[], 123]))),
        ("{\"key\":", Some(json!({}))),
        ("{\"a\": {\"b\": 1}, \"c\": {\"d\": 2", Some(json!({ "a": { "b": 1 }, "c": { "d": 2 } }))),
        ("{\"ke", Some(json!({}))),
        ("{\"k1\": 1, \"k2", Some(json!({ "k1": 1 }))),
        ("{\"k1\": 1, \"k2\":", Some(json!({ "k1": 1 }))),
        ("{\"key\": \"value\"  ", Some(json!({ "key": "value" }))),
        ("[1, [2, 3, [", Some(json!([1, [2, 3, []]]))),
        ("{\"key\": {\"subKey\":", Some(json!({ "key": {} }))),
        ("{\"key\": [1, 2, {", Some(json!({ "key": [1, 2, {}] }))),
        ("[1, 2, {\"key\": \"value\",", Some(json!([1, 2, { "key": "value" }]))),
        ("{\"a\": 1, \"b\": \"", Some(json!({ "a": 1, "b": "" }))),
        ("12.", None),
        ("12.e", None),
    ];

    for (input, expected) in vectors {
        for size in [input.len().max(1), 1, 2] {
            let actual = final_snapshot(input, size);
            match (&actual, &expected) {
                (Some(JsonValue::Number(a)), Some(JsonValue::Number(e))) => {
                    assert!(
                        (a.as_f64().unwrap() - e.as_f64().unwrap()).abs() < 1e-9,
                        "input={input:?} size={size}: actual={a} expected={e}"
                    );
                }
                _ => {
                    assert_eq!(actual, expected, "input={input:?} size={size}");
                }
            }
        }
    }
}

#[test]
fn reads_json_test_suite_corpus_without_panicking() {
    let raw_suite = include_str!("data/json-test-suite.json");
    let suite: JsonValue = serde_json::from_str(raw_suite).unwrap();
    let files = suite["files"].as_object().unwrap();

    for (name, b64) in files {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(b64.as_str().unwrap())
            .unwrap();
        let text = String::from_utf8_lossy(&bytes);
        let expected = serde_json::from_str::<JsonValue>(&text).ok();
        for size in [text.chars().count().max(1), 1, 3] {
            let snap = final_snapshot(&text, size);
            if let Some(exp) = &expected {
                // Compare via numeric-tolerant equality for float/int JSON equivalence
                assert_json_equiv(snap.as_ref().unwrap(), exp, name);
            }
        }
    }
}

fn assert_json_equiv(a: &JsonValue, b: &JsonValue, label: &str) {
    match (a, b) {
        (JsonValue::Number(na), JsonValue::Number(nb)) => {
            if let (Some(fa), Some(fb)) = (na.as_f64(), nb.as_f64()) {
                assert!(
                    (fa - fb).abs() <= 1e-12 * fa.abs().max(fb.abs()).max(1.0),
                    "{label}: {na} != {nb}"
                );
            } else {
                assert_eq!(na, nb, "{label}");
            }
        }
        (JsonValue::Array(aa), JsonValue::Array(bb)) => {
            assert_eq!(aa.len(), bb.len(), "{label}");
            for (x, y) in aa.iter().zip(bb.iter()) {
                assert_json_equiv(x, y, label);
            }
        }
        (JsonValue::Object(oa), JsonValue::Object(ob)) => {
            assert_eq!(oa.len(), ob.len(), "{label}");
            for (k, v) in ob {
                let va = oa.get(k).unwrap_or_else(|| panic!("{label}: missing key {k}"));
                assert_json_equiv(va, v, label);
            }
        }
        _ => assert_eq!(a, b, "{label}"),
    }
}

#[test]
fn tolerates_malformed_json_and_never_panics() {
    let malformed = [
        r#"{"a":1 "b":2}"#,
        r#"{"a" 1, "b": 2}"#,
        "{a:1, 'b': 2}",
        r#"{"a":1,,"b":2,}"#,
        "[1 2, , 3,]",
        r#"{"a":[1,2}, "b":3]"#,
        "]]]}}}{",
        r#"{"a":NaN,"b":Infinity,"c":-Infinity,"d":undefined,"e":1}"#,
        r#"{"a":01,"b":1.,"c":.5,"d":+1,"e":0x10,"f":1e}"#,
        r#"{"a":"x"} trailing garbage {"b":2}"#,
        r#"{"a": tru, "b": nulll, "c": falsey}"#,
        r#"{"a":{"b":{"c":"#,
        r#"{"a\": 1}"#,
        "\"unterminated \\",
        "// comment\n{\"a\":1}",
        "\u{0000}{\u{0001}\"a\"\u{0002}:\u{0003}1}",
        r#"{"a":"x"}}}]]]"#,
    ];
    for text in malformed {
        let full = final_snapshot(text, text.len().max(1));
        assert_eq!(final_snapshot(text, 1), full, "chunk=1 mismatch for {text:?}");
        assert_eq!(final_snapshot(text, 3), full, "chunk=3 mismatch for {text:?}");
    }

    assert_eq!(final_snapshot(r#"{"a":1 "b":2}"#, 1), Some(json!({ "a": 1, "b": 2 })));
    assert_eq!(final_snapshot(r#"{"a" 1, "b": 2}"#, 1), Some(json!({ "a": 1, "b": 2 })));
    assert_eq!(final_snapshot("[1 2, , 3,]", 1), Some(json!([1, 2, 3])));
    assert_eq!(
        final_snapshot(r#"{"a":NaN,"b":Infinity,"e":1}"#, 1),
        Some(json!({ "e": 1 }))
    );
    assert_eq!(
        final_snapshot(r#"{"a":"x"} trailing garbage {"b":2}"#, 1),
        Some(json!({ "a": "x" }))
    );
}

#[test]
fn reports_incremental_changes_and_depth_32_cutoff() {
    let mut parser = StreamingJsonParser::new();
    assert_eq!(
        parser.append(r#"{"n":1"#),
        vec![JsonChange::Set {
            path: vec![],
            value: json!({})
        }]
    );
    assert_eq!(
        parser.append(r#"2,"s":"ab"#),
        vec![
            JsonChange::Set {
                path: vec![JsonPathSegment::from("n")],
                value: json!(12)
            },
            JsonChange::Set {
                path: vec![JsonPathSegment::from("s")],
                value: json!("ab")
            },
        ]
    );
    assert_eq!(
        parser.append(r#"c","t":tru"#),
        vec![JsonChange::Append {
            path: vec![JsonPathSegment::from("s")],
            text: "c".to_string()
        }]
    );
    assert_eq!(
        parser.append("e}"),
        vec![JsonChange::Set {
            path: vec![JsonPathSegment::from("t")],
            value: json!(true)
        }]
    );
    assert_eq!(parser.append(r#" {"ignored":1}"#), vec![]);

    // Depth-32 cutoff
    let depth = 40;
    let text = format!("{}\"deep\"{}", "{\"a\":".repeat(depth), "}".repeat(depth));
    let mut parser = StreamingJsonParser::new();
    let mut mirror = Mirror::new();
    for chunk in text.as_bytes().chunks(3) {
        let changes = parser.append(std::str::from_utf8(chunk).unwrap());
        mirror.apply(&changes);
    }
    assert_eq!(mirror.value, Some(serde_json::from_str(&text).unwrap()));

    let changes = StreamingJsonParser::new().append(&text);
    assert_eq!(changes.len(), 34);
    match changes.last().unwrap() {
        JsonChange::Set { path, value } => {
            assert_eq!(path.len(), 32);
            let inner_text = &text[32 * 5..text.len() - 32];
            assert_eq!(*value, serde_json::from_str::<JsonValue>(inner_text).unwrap());
        }
        other => panic!("expected final Set at depth 32, got {other:?}"),
    }
}

#[test]
fn reads_deep_nesting_without_recursion_and_large_stream_in_linear_time() {
    let depth = 50_000;
    let text = format!("{}1{}", "[".repeat(depth), "]".repeat(depth));
    let started = Instant::now();
    let mut parser = StreamingJsonParser::new();
    for chunk in text.as_bytes().chunks(7) {
        parser.append(std::str::from_utf8(chunk).unwrap());
        let _ = parser.snapshot_ref();
    }
    let cur_root = parser.snapshot_ref().unwrap();
    let mut cur = cur_root;
    for _ in 0..depth {
        cur = &cur.as_array().unwrap()[0];
    }
    assert_eq!(cur, &json!(1));
    assert!(started.elapsed().as_secs() < 5);

    // Large write-style tool arguments (500KB) in 32-char deltas
    let content: String = (0..10_000)
        .map(|i| format!("const line{i} = \"value {i}\"; // \\ done\n"))
        .collect();
    let payload = serde_json::to_string(&json!({ "path": "/src/file.ts", "content": content })).unwrap();
    let started = Instant::now();
    let mut args = ToolCallArgumentsStream::new();
    for chunk in payload.as_bytes().chunks(32) {
        let _ = args.append(std::str::from_utf8(chunk).unwrap());
    }
    let finished = args.finish();
    assert_eq!(finished.arguments_error, None);
    assert!(started.elapsed().as_secs() < 5);
}

#[test]
fn tool_call_arguments_stream_partial_replace_and_finish() {
    let mut args = ToolCallArgumentsStream::new();
    assert_eq!(args.append("  "), &Map::new());
    assert_eq!(
        JsonValue::Object(args.append(r#"{"path":"a.ts","content":"x"#).clone()),
        json!({ "path": "a.ts", "content": "x" })
    );
    let before = args.append("y").clone();
    assert_eq!(args.append(""), &before);
    assert_eq!(args.text(), r#"  {"path":"a.ts","content":"xy"#);
    assert_eq!(
        args.finish(),
        parse_tool_call_arguments(Some(r#"  {"path":"a.ts","content":"xy"#))
    );
    args.append(r#""}"#);
    assert_eq!(
        args.finish().arguments_error,
        None
    );

    // Non-object root shows as empty object while streaming and errors on finish
    let mut non_obj = ToolCallArgumentsStream::new();
    assert_eq!(non_obj.append("[1,2"), &Map::new());
    non_obj.append("]");
    assert!(non_obj
        .finish()
        .arguments_error
        .unwrap()
        .starts_with("Tool arguments must be a JSON object"));

    // Replace returns missing delta when continuing prefix, None when resetting
    let mut rep = ToolCallArgumentsStream::new();
    rep.append(r#"{"a":"x"#);
    let mut expected_a = Map::new();
    expected_a.insert("a".to_string(), json!("xyz"));
    assert_eq!(
        rep.replace(r#"{"a":"xyz"}"#),
        ReplaceResult {
            delta: Some("yz\"}".to_string()),
            arguments: expected_a,
        }
    );
    let mut expected_b = Map::new();
    expected_b.insert("b".to_string(), json!(2));
    assert_eq!(
        rep.replace(r#"{"b":2}"#),
        ReplaceResult {
            delta: None,
            arguments: expected_b,
        }
    );
    assert_eq!(rep.text(), r#"{"b":2}"#);

    // Also verify parse_streaming_json matches on valid compact JSON
    assert_eq!(parse_streaming_json(Some(r#"{"a":1,"b":"hi"#)), json!({ "a": 1, "b": "hi" }));
}
