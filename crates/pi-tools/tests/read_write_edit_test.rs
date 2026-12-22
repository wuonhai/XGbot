use std::fs;

use pi_ai::{AbortController, UserContentBlock};
use pi_tools::edit::{
    apply_edits_to_normalized_content, apply_replacements_to_original, create_edit_tool,
    generate_diff_string, generate_edit_diff, generate_unified_patch, normalize_to_lf, Edit,
};
use pi_tools::read::create_read_tool;
use pi_tools::write::create_write_tool;
use serde_json::json;
use tempfile::TempDir;

fn get_text(result: &pi_agent::AgentToolResult) -> String {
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

// ---------- READ TOOL TESTS ----------

#[tokio::test]
async fn read_fits_within_limits() {
    let tmp = TempDir::new().unwrap();
    let file = tmp.path().join("test.txt");
    let content = "Hello, world!\nLine 2\nLine 3";
    fs::write(&file, content).unwrap();

    let tool = create_read_tool(tmp.path());
    let res = tool
        .execute("call-1".into(), json!({ "path": "test.txt" }), None, None)
        .await
        .unwrap();

    assert_eq!(get_text(&res), content);
    assert!(!get_text(&res).contains("Use offset="));
    assert_eq!(res.structured_content, Some(json!(content)));
}

#[tokio::test]
async fn read_nonexistent_file_errors() {
    let tmp = TempDir::new().unwrap();
    let tool = create_read_tool(tmp.path());
    let err = tool
        .execute(
            "call-2".into(),
            json!({ "path": "nonexistent.txt" }),
            None,
            None,
        )
        .await
        .unwrap_err();
    assert!(
        err.to_lowercase().contains("not found") || err.contains("ENOENT") || err.contains("os error"),
        "unexpected error: {err}"
    );
}

#[tokio::test]
async fn read_truncates_files_exceeding_line_limit() {
    let tmp = TempDir::new().unwrap();
    let file = tmp.path().join("large.txt");
    let lines: Vec<String> = (1..=2500).map(|i| format!("Line {i}")).collect();
    fs::write(&file, lines.join("\n")).unwrap();

    let tool = create_read_tool(tmp.path());
    let res = tool
        .execute("call-3".into(), json!({ "path": "large.txt" }), None, None)
        .await
        .unwrap();
    let out = get_text(&res);
    assert!(out.contains("Line 1"));
    assert!(out.contains("Line 2000"));
    assert!(!out.contains("Line 2001"));
    assert!(out.contains("[Showing lines 1-2000 of 2500. Use offset=2001 to continue.]"));
    assert_eq!(res.details["truncation"]["truncated"], json!(true));
    assert_eq!(res.details["truncation"]["truncatedBy"], json!("lines"));
    assert_eq!(res.details["truncation"]["totalLines"], json!(2500));
    assert_eq!(res.details["truncation"]["outputLines"], json!(2000));
}

#[tokio::test]
async fn read_truncates_when_byte_limit_exceeded() {
    let tmp = TempDir::new().unwrap();
    let file = tmp.path().join("large-bytes.txt");
    let lines: Vec<String> = (1..=500)
        .map(|i| format!("Line {i}: {}", "x".repeat(200)))
        .collect();
    fs::write(&file, lines.join("\n")).unwrap();

    let tool = create_read_tool(tmp.path());
    let res = tool
        .execute(
            "call-4".into(),
            json!({ "path": "large-bytes.txt" }),
            None,
            None,
        )
        .await
        .unwrap();
    let out = get_text(&res);
    assert!(out.contains("Line 1:"));
    assert!(out.contains("50.0KB limit). Use offset="));
    assert_eq!(res.details["truncation"]["truncatedBy"], json!("bytes"));
}

#[tokio::test]
async fn read_supports_offset_and_limit_pagination() {
    let tmp = TempDir::new().unwrap();
    let file = tmp.path().join("paged.txt");
    let lines: Vec<String> = (1..=100).map(|i| format!("Line {i}")).collect();
    fs::write(&file, lines.join("\n")).unwrap();

    let tool = create_read_tool(tmp.path());

    // offset only
    let res1 = tool
        .execute(
            "c1".into(),
            json!({ "path": "paged.txt", "offset": 51 }),
            None,
            None,
        )
        .await
        .unwrap();
    let out1 = get_text(&res1);
    assert!(!out1.contains("Line 50"));
    assert!(out1.contains("Line 51"));
    assert!(out1.contains("Line 100"));
    assert!(!out1.contains("Use offset="));

    // limit only
    let res2 = tool
        .execute(
            "c2".into(),
            json!({ "path": "paged.txt", "limit": 10 }),
            None,
            None,
        )
        .await
        .unwrap();
    let out2 = get_text(&res2);
    assert!(out2.contains("Line 1"));
    assert!(out2.contains("Line 10"));
    assert!(!out2.contains("Line 11"));
    assert!(out2.contains("[90 more lines in file. Use offset=11 to continue.]"));

    // offset + limit
    let res3 = tool
        .execute(
            "c3".into(),
            json!({ "path": "paged.txt", "offset": 41, "limit": 20 }),
            None,
            None,
        )
        .await
        .unwrap();
    let out3 = get_text(&res3);
    assert!(!out3.contains("Line 40"));
    assert!(out3.contains("Line 41"));
    assert!(out3.contains("Line 60"));
    assert!(!out3.contains("Line 61"));
    assert!(out3.contains("[40 more lines in file. Use offset=61 to continue.]"));

    // offset beyond EOF
    let err = tool
        .execute(
            "c4".into(),
            json!({ "path": "paged.txt", "offset": 200 }),
            None,
            None,
        )
        .await
        .unwrap_err();
    assert!(err.contains("Offset 200 is beyond end of file (100 lines total)"));
}

#[tokio::test]
async fn read_respects_abort_signal() {
    let tmp = TempDir::new().unwrap();
    fs::write(tmp.path().join("a.txt"), "hello").unwrap();

    let ctrl = AbortController::new();
    ctrl.abort();
    let tool = create_read_tool(tmp.path());
    let err = tool
        .execute(
            "c-abort".into(),
            json!({ "path": "a.txt" }),
            Some(ctrl.signal()),
            None,
        )
        .await
        .unwrap_err();
    assert!(err.to_lowercase().contains("aborted"));
}

#[tokio::test]
async fn read_detects_png_image_from_magic_bytes() {
    use base64::Engine;
    let tmp = TempDir::new().unwrap();
    let png_b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGNgYGD4DwABBAEAX+XDSwAAAABJRU5ErkJggg==";
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(png_b64)
        .unwrap();
    // Intentionally `.txt` extension to prove magic-byte detection
    fs::write(tmp.path().join("image.txt"), bytes).unwrap();

    let tool = create_read_tool(tmp.path());
    let res = tool
        .execute("img-1".into(), json!({ "path": "image.txt" }), None, None)
        .await
        .unwrap();
    assert!(get_text(&res).contains("Read image file [image/png]"));
    let img = res.content.iter().find_map(|b| match b {
        UserContentBlock::Image(i) => Some(i),
        _ => None,
    });
    assert!(img.is_some());
    assert_eq!(img.unwrap().mime_type, "image/png");
}

// ---------- WRITE TOOL TESTS ----------

#[tokio::test]
async fn write_creates_parent_directories_and_writes_content() {
    let tmp = TempDir::new().unwrap();
    let tool = create_write_tool(tmp.path());
    let res = tool
        .execute(
            "w1".into(),
            json!({ "path": "nested/dir/test.txt", "content": "Nested content\n" }),
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(get_text(&res), "Successfully wrote to nested/dir/test.txt");
    assert_eq!(
        fs::read_to_string(tmp.path().join("nested/dir/test.txt")).unwrap(),
        "Nested content\n"
    );
}

#[tokio::test]
async fn write_respects_abort_signal() {
    let tmp = TempDir::new().unwrap();
    let ctrl = AbortController::new();
    ctrl.abort();
    let tool = create_write_tool(tmp.path());
    let err = tool
        .execute(
            "w-abort".into(),
            json!({ "path": "aborted.txt", "content": "nope" }),
            Some(ctrl.signal()),
            None,
        )
        .await
        .unwrap_err();
    assert!(err.to_lowercase().contains("aborted"));
    assert!(!tmp.path().join("aborted.txt").exists());
}

// ---------- EDIT TOOL TESTS ----------

#[tokio::test]
async fn edit_replaces_text_and_returns_structured_diff() {
    let tmp = TempDir::new().unwrap();
    let file = tmp.path().join("edit-test.txt");
    fs::write(&file, "Hello, world!").unwrap();

    let tool = create_edit_tool(tmp.path());
    let res = tool
        .execute(
            "e1".into(),
            json!({
                "path": "edit-test.txt",
                "edits": [{ "oldText": "world", "newText": "testing" }]
            }),
            None,
            None,
        )
        .await
        .unwrap();

    assert!(get_text(&res).contains("Successfully replaced 1 block(s)"));
    assert_eq!(fs::read_to_string(&file).unwrap(), "Hello, testing!");
    let diff = res.details["diff"].as_str().unwrap();
    let patch = res.details["patch"].as_str().unwrap();
    assert!(diff.contains("testing"));
    assert!(patch.contains("--- "));
    assert!(patch.contains("+++ "));
    assert!(patch.contains("@@"));
    assert!(patch.contains("-Hello, world!"));
    assert!(patch.contains("+Hello, testing!"));
    assert_eq!(res.details["firstChangedLine"], json!(1));
}

#[tokio::test]
async fn edit_rejects_not_found_and_ambiguous_and_overlapping_and_empty() {
    let tmp = TempDir::new().unwrap();
    let file = tmp.path().join("checks.txt");
    fs::write(&file, "foo foo foo\none\ntwo\nthree\n").unwrap();
    let tool = create_edit_tool(tmp.path());

    // 0 matches
    let e_missing = tool
        .execute(
            "e-miss".into(),
            json!({ "path": "checks.txt", "edits": [{ "oldText": "nonexistent", "newText": "x" }] }),
            None,
            None,
        )
        .await
        .unwrap_err();
    assert!(e_missing.contains("Could not find the exact text"));

    // >1 matches
    let e_dup = tool
        .execute(
            "e-dup".into(),
            json!({ "path": "checks.txt", "edits": [{ "oldText": "foo", "newText": "bar" }] }),
            None,
            None,
        )
        .await
        .unwrap_err();
    assert!(e_dup.contains("Found 3 occurrences"));

    // empty edits
    let e_empty = tool
        .execute(
            "e-empty".into(),
            json!({ "path": "checks.txt", "edits": [] }),
            None,
            None,
        )
        .await
        .unwrap_err();
    assert!(e_empty.contains("edits must contain at least one replacement"));

    // overlapping edits
    let e_overlap = tool
        .execute(
            "e-overlap".into(),
            json!({
                "path": "checks.txt",
                "edits": [
                    { "oldText": "one\ntwo\n", "newText": "ONE\nTWO\n" },
                    { "oldText": "two\nthree\n", "newText": "TWO\nTHREE\n" }
                ]
            }),
            None,
            None,
        )
        .await
        .unwrap_err();
    assert!(e_overlap.contains("overlap"));
}

#[tokio::test]
async fn edit_supports_legacy_old_text_new_text_and_stringified_edits() {
    let tmp = TempDir::new().unwrap();
    let file = tmp.path().join("legacy.txt");
    fs::write(&file, "before\nsecond\n").unwrap();

    let tool = create_edit_tool(tmp.path());
    // Schema must NOT expose legacy top-level oldText/newText
    let schema = tool.parameters();
    assert!(schema["properties"].get("oldText").is_none());
    assert!(schema["properties"].get("newText").is_none());

    // prepare_arguments folds legacy top-level fields into edits
    let prepared = tool
        .prepare_arguments(json!({
            "path": "legacy.txt",
            "oldText": "before",
            "newText": "after"
        }))
        .unwrap();
    assert_eq!(
        prepared,
        json!({
            "path": "legacy.txt",
            "edits": [{ "oldText": "before", "newText": "after" }]
        })
    );

    // prepare_arguments parses JSON-stringified edits
    let stringified = tool
        .prepare_arguments(json!({
            "path": "legacy.txt",
            "edits": "[{\"oldText\":\"a\",\"newText\":\"b\"}]"
        }))
        .unwrap();
    assert_eq!(
        stringified,
        json!({
            "path": "legacy.txt",
            "edits": [{ "oldText": "a", "newText": "b" }]
        })
    );

    // Execute directly with legacy top-level fields too
    let res = tool
        .execute(
            "e-legacy".into(),
            json!({
                "path": "legacy.txt",
                "oldText": "before",
                "newText": "after"
            }),
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(get_text(&res), "Successfully replaced 1 block(s) in legacy.txt.");
    assert_eq!(fs::read_to_string(&file).unwrap(), "after\nsecond\n");
}

#[tokio::test]
async fn edit_fuzzy_matching_handles_whitespace_smart_quotes_dashes_nfkc() {
    let tmp = TempDir::new().unwrap();
    let tool = create_edit_tool(tmp.path());

    // Trailing whitespace
    let f1 = tmp.path().join("trailing.txt");
    fs::write(&f1, "line one   \nline two  \nline three\n").unwrap();
    tool.execute(
        "f1".into(),
        json!({ "path": "trailing.txt", "edits": [{ "oldText": "line one\nline two\n", "newText": "replaced\n" }] }),
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(fs::read_to_string(&f1).unwrap(), "replaced\nline three\n");

    // Smart quotes, en-dash/em-dash, NBSP
    let f2 = tmp.path().join("smart.txt");
    fs::write(
        &f2,
        "console.log(\u{2018}hello\u{2019});\nconst msg = \u{201C}Hi\u{201D};\nrange: 1\u{2013}5\nhello\u{00A0}world\n",
    )
    .unwrap();
    tool.execute(
        "f2".into(),
        json!({
            "path": "smart.txt",
            "edits": [
                { "oldText": "console.log('hello');", "newText": "console.log('world');" },
                { "oldText": "const msg = \"Hi\";", "newText": "const msg = \"Bye\";" },
                { "oldText": "range: 1-5", "newText": "range: 10-50" },
                { "oldText": "hello world", "newText": "hello universe" }
            ]
        }),
        None,
        None,
    )
    .await
    .unwrap();
    let content2 = fs::read_to_string(&f2).unwrap();
    assert!(content2.contains("console.log('world');"));
    assert!(content2.contains("const msg = \"Bye\";"));
    assert!(content2.contains("range: 10-50"));
    assert!(content2.contains("hello universe"));

    // Untouched lines keep their original trailing spaces even when fuzzy match runs
    let f3 = tmp.path().join("preserve-untouched.txt");
    fs::write(&f3, "keep before  \nfirst target  \nkeep after  \n").unwrap();
    tool.execute(
        "f3".into(),
        json!({ "path": "preserve-untouched.txt", "edits": [{ "oldText": "first target\n", "newText": "FIRST\n" }] }),
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        fs::read_to_string(&f3).unwrap(),
        "keep before  \nFIRST\nkeep after  \n"
    );

    // Fuzzy duplicate detection
    let f4 = tmp.path().join("fuzzy-dup.txt");
    fs::write(&f4, "hello world   \nhello world\n").unwrap();
    let err = tool
        .execute(
            "f4".into(),
            json!({ "path": "fuzzy-dup.txt", "edits": [{ "oldText": "hello world", "newText": "x" }] }),
            None,
            None,
        )
        .await
        .unwrap_err();
    assert!(err.contains("Found 2 occurrences"));
}

#[tokio::test]
async fn edit_preserves_crlf_lf_mixed_endings_and_utf8_bom() {
    let tmp = TempDir::new().unwrap();
    let tool = create_edit_tool(tmp.path());

    // CRLF + UTF-8 BOM
    let bom_file = tmp.path().join("bom-crlf.txt");
    fs::write(&bom_file, "\u{FEFF}first\r\nsecond\r\nthird\r\n").unwrap();
    tool.execute(
        "b1".into(),
        json!({ "path": "bom-crlf.txt", "edits": [{ "oldText": "second\n", "newText": "REPLACED\n" }] }),
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        fs::read(&bom_file).unwrap(),
        "\u{FEFF}first\r\nREPLACED\r\nthird\r\n".as_bytes()
    );

    // Mixed LF + CRLF preserves each line's own ending
    let mixed = tmp.path().join("mixed.txt");
    fs::write(&mixed, "lf1\nlf2\ncr1\r\ncr2\r\n").unwrap();
    tool.execute(
        "m1".into(),
        json!({
            "path": "mixed.txt",
            "edits": [
                { "oldText": "lf1\n", "newText": "A\nB\n" },
                { "oldText": "cr1\n", "newText": "C\nD\n" }
            ]
        }),
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        fs::read(&mixed).unwrap(),
        b"A\nB\nlf2\nC\r\nD\r\ncr2\r\n"
    );

    // Lone CR seam does not merge into CRLF
    let cr_seam = tmp.path().join("cr-seam.txt");
    fs::write(&cr_seam, "a\rb\nc").unwrap();
    tool.execute(
        "cr1".into(),
        json!({ "path": "cr-seam.txt", "edits": [{ "oldText": "b", "newText": "" }] }),
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(fs::read(&cr_seam).unwrap(), b"a\r\n\nc");
}

#[test]
fn edit_diff_helpers_match_whole_file_diff() {
    let lines: Vec<String> = (1..=600).map(|i| format!("line {i:03}")).collect();
    let old = format!("{}\n", lines.join("\n"));
    let applied = apply_edits_to_normalized_content(
        &old,
        &[
            Edit {
                old_text: "line 100\n".into(),
                new_text: "LINE 100\n".into(),
            },
            Edit {
                old_text: "line 500\n".into(),
                new_text: "LINE 500\n".into(),
            },
        ],
        "big.txt",
    )
    .unwrap();

    let edit_diff = generate_edit_diff(
        "big.txt",
        &applied.base_content,
        &applied.new_content,
        &applied.replacements,
        4,
    );
    let (whole_diff, first_line) =
        generate_diff_string(&applied.base_content, &applied.new_content, 4);
    let whole_patch = generate_unified_patch("big.txt", &applied.base_content, &applied.new_content, 4);

    assert_eq!(edit_diff.first_changed_line, first_line);
    assert_eq!(edit_diff.first_changed_line, Some(100));
    assert!(edit_diff.diff.contains("LINE 100"));
    assert!(edit_diff.diff.contains("LINE 500"));
    assert!(edit_diff.diff.contains("..."));
    assert!(!edit_diff.diff.contains("line 300"));
    assert_eq!(edit_diff.diff, whole_diff);
    assert!(whole_patch.contains("-line 100"));
    assert!(whole_patch.contains("+LINE 100"));

    // Verify apply_replacements_to_original normalizes identically
    let crlf_old = old.replace('\n', "\r\n");
    let crlf_new = apply_replacements_to_original(&crlf_old, &applied.replacements);
    assert_eq!(normalize_to_lf(&crlf_new), applied.new_content);
}

#[test]
fn toolset_constructors_expose_expected_tools() {
    let tmp = TempDir::new().unwrap();
    let expected_shell = pi_tools::ShellKind::platform_default().tool_name();

    let coding: Vec<String> = pi_tools::create_coding_tools(tmp.path())
        .iter()
        .map(|t| t.name().to_string())
        .collect();
    assert_eq!(coding, vec!["read", "write", "edit", expected_shell]);

    let ro: Vec<String> = pi_tools::create_read_only_tools(tmp.path())
        .iter()
        .map(|t| t.name().to_string())
        .collect();
    assert_eq!(ro, vec!["read", "grep", "find", "ls", "current_time"]);

    let all: Vec<String> = pi_tools::create_all_tools(tmp.path())
        .iter()
        .map(|t| t.name().to_string())
        .collect();
    assert_eq!(
        all,
        vec![
            "read",
            "write",
            "edit",
            expected_shell,
            "grep",
            "find",
            "ls",
            "current_time"
        ]
    );
}

#[test]
fn edit_and_write_classify_pre_effect_vs_uncertain_errors() {
    use pi_agent::AgentTool;
    let tmp = TempDir::new().unwrap();
    let edit = pi_tools::EditTool::new(tmp.path());
    assert!(edit.is_pre_effect_error(
        "Could not find the exact text in foo.rs. The old text must match exactly."
    ));
    assert!(edit.is_pre_effect_error("Could not edit file: foo.rs. File not found."));
    assert!(edit.is_pre_effect_error(
        "Found 3 occurrences of the text in foo.rs. The text must be unique."
    ));
    assert!(edit.is_pre_effect_error("No changes made to foo.rs."));
    assert!(edit.is_pre_effect_error("Edit tool input is invalid. edits must contain at least one replacement."));
    // Post-write or abort errors MUST remain uncertain (false)
    assert!(!edit.is_pre_effect_error("Failed to write file foo.rs: disk full"));
    assert!(!edit.is_pre_effect_error("Operation aborted"));

    let write = pi_tools::WriteTool::new(tmp.path());
    assert!(write.is_pre_effect_error("Missing required string parameter `path`"));
    assert!(!write.is_pre_effect_error("Failed to write file foo.rs: disk full"));
    assert!(!write.is_pre_effect_error("Failed to create directory sub: access denied"));
    assert!(!write.is_pre_effect_error("Operation aborted"));
}
