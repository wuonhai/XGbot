use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use pi_agent::AgentTool;
use pi_ai::{AbortController, UserContentBlock};
use pi_tools::find::{create_find_tool, FindOperations, FindTool, FindToolOptions};
use pi_tools::grep::{create_grep_tool, GrepOperations, GrepTool, GrepToolOptions};
use pi_tools::ls::create_ls_tool;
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

// ---------- GREP TOOL TESTS ----------

#[tokio::test]
async fn grep_single_file_and_context_and_limit() {
    let tmp = TempDir::new().unwrap();
    let file = tmp.path().join("context.txt");
    fs::write(
        &file,
        "before\nmatch one\nafter\nmiddle\nmatch two\nafter two\n",
    )
    .unwrap();

    let tool = create_grep_tool(tmp.path());
    let res = tool
        .execute(
            "g1".into(),
            json!({ "pattern": "match", "path": "context.txt", "limit": 1, "context": 1 }),
            None,
            None,
        )
        .await
        .unwrap();

    let out = get_text(&res);
    assert!(out.contains("context.txt-1- before"));
    assert!(out.contains("context.txt:2: match one"));
    assert!(out.contains("context.txt-3- after"));
    assert!(out.contains("[1 matches limit reached. Use limit=2 for more, or refine pattern]"));
    assert!(!out.contains("match two"));
    assert_eq!(res.details["matchLimitReached"], json!(1));
}

#[tokio::test]
async fn grep_overlapping_context_printed_once_and_exact_limit_not_reported() {
    let tmp = TempDir::new().unwrap();
    let file = tmp.path().join("rg-context.txt");
    fs::write(
        &file,
        "a\nmatch one\nb\nmatch two\nmatch three\nc\nmatch four\n",
    )
    .unwrap();

    let tool = create_grep_tool(tmp.path());
    let res = tool
        .execute(
            "g2".into(),
            json!({ "pattern": "match", "path": "rg-context.txt", "context": 1, "limit": 2 }),
            None,
            None,
        )
        .await
        .unwrap();

    let body = get_text(&res).split("\n\n").next().unwrap().to_string();
    assert_eq!(
        body,
        [
            "rg-context.txt-1- a",
            "rg-context.txt:2: match one",
            "rg-context.txt-3- b",
            "rg-context.txt:4: match two",
            "rg-context.txt-5- match three",
        ]
        .join("\n")
    );

    // Exact match count == limit should NOT report limit reached
    let exact_file = tmp.path().join("exact.txt");
    fs::write(&exact_file, "match one\nx\nmatch two\ny\n").unwrap();
    let exact = tool
        .execute(
            "g3".into(),
            json!({ "pattern": "match", "path": "exact.txt", "limit": 2, "context": 1 }),
            None,
            None,
        )
        .await
        .unwrap();
    assert!(!get_text(&exact).contains("limit reached"));
    assert!(exact.details.get("matchLimitReached").is_none());
}

#[tokio::test]
async fn grep_honors_gitignore_glob_ignore_case_and_literal() {
    let tmp = TempDir::new().unwrap();
    fs::write(tmp.path().join(".gitignore"), "ignored.txt\n").unwrap();
    fs::write(tmp.path().join("ignored.txt"), "needle\n").unwrap();
    fs::create_dir_all(tmp.path().join("migrations/main")).unwrap();
    fs::create_dir_all(tmp.path().join("nested/migrations/main")).unwrap();
    fs::write(tmp.path().join("migrations/main/a.js"), "Hello a.b\n").unwrap();
    fs::write(
        tmp.path().join("nested/migrations/main/b.js"),
        "hello aXb\n",
    )
    .unwrap();

    let tool = create_grep_tool(tmp.path());

    // Respects .gitignore
    let r_ign = tool
        .execute("g-ign".into(), json!({ "pattern": "needle" }), None, None)
        .await
        .unwrap();
    assert_eq!(get_text(&r_ign), "No matches found");

    // Anchored glob (drops leading ./)
    let r_glob = tool
        .execute(
            "g-glob".into(),
            json!({ "pattern": "hello", "ignoreCase": true, "glob": "./migrations/main/*.js" }),
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(get_text(&r_glob), "migrations/main/a.js:1: Hello a.b");

    // Negated glob
    let r_neg = tool
        .execute(
            "g-neg".into(),
            json!({ "pattern": "hello", "ignoreCase": true, "glob": "!./migrations/**" }),
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(get_text(&r_neg), "nested/migrations/main/b.js:1: hello aXb");

    // Literal vs regex
    let r_lit = tool
        .execute(
            "g-lit".into(),
            json!({ "pattern": "a.b", "literal": true }),
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(get_text(&r_lit), "migrations/main/a.js:1: Hello a.b");

    let r_re = tool
        .execute(
            "g-re".into(),
            json!({ "pattern": "a.b", "literal": false }),
            None,
            None,
        )
        .await
        .unwrap();
    let out_re = get_text(&r_re);
    let mut lines: Vec<&str> = out_re.lines().collect();
    lines.sort();
    assert_eq!(
        lines,
        vec![
            "migrations/main/a.js:1: Hello a.b",
            "nested/migrations/main/b.js:1: hello aXb",
        ]
    );
}

#[tokio::test]
async fn grep_truncates_long_lines_and_caps_50kb_bytes() {
    let tmp = TempDir::new().unwrap();
    let long_file = tmp.path().join("long.txt");
    fs::write(&long_file, format!("needle {}\n", "x".repeat(700))).unwrap();

    let tool = create_grep_tool(tmp.path());
    let res = tool
        .execute(
            "g-long".into(),
            json!({ "pattern": "needle", "path": "long.txt" }),
            None,
            None,
        )
        .await
        .unwrap();
    let out = get_text(&res);
    assert!(out.contains("... [truncated]"));
    assert!(out.contains("Some lines truncated to 500 chars. Use read tool to see full lines"));
    assert_eq!(res.details["linesTruncated"], json!(true));

    // 50KB byte cap + match limit
    let cap_file = tmp.path().join("byte-cap.txt");
    let line = format!("match {}", "x".repeat(400));
    let content = vec![line; 200].join("\n");
    fs::write(&cap_file, content).unwrap();
    let res_cap = tool
        .execute(
            "g-cap".into(),
            json!({ "pattern": "match", "path": "byte-cap.txt", "limit": 150 }),
            None,
            None,
        )
        .await
        .unwrap();
    let out_cap = get_text(&res_cap);
    assert!(out_cap.contains("150 matches limit reached"));
    assert!(out_cap.contains("50.0KB limit reached"));
    assert_eq!(res_cap.details["matchLimitReached"], json!(150));
}

#[tokio::test]
async fn grep_pre_aborts_before_walking() {
    struct CountingOps {
        calls: Arc<AtomicUsize>,
    }
    #[async_trait::async_trait]
    impl GrepOperations for CountingOps {
        async fn is_directory(&self, _absolute_path: &Path) -> Result<bool, std::io::Error> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(true)
        }
    }

    let tmp = TempDir::new().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let tool = GrepTool::with_options(
        tmp.path(),
        GrepToolOptions {
            operations: Some(Arc::new(CountingOps {
                calls: Arc::clone(&calls),
            })),
        },
    );

    let ctrl = AbortController::new();
    ctrl.abort();
    let err = tool
        .execute(
            "g-abort".into(),
            json!({ "pattern": "anything" }),
            Some(ctrl.signal()),
            None,
        )
        .await
        .unwrap_err();
    assert!(err.contains("Operation aborted"));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

// ---------- FIND TOOL TESTS ----------

#[tokio::test]
async fn find_respects_gitignore_includes_hidden_and_marks_directories() {
    let tmp = TempDir::new().unwrap();
    fs::write(tmp.path().join(".gitignore"), "ignored.txt\n").unwrap();
    fs::write(tmp.path().join("ignored.txt"), "ignored").unwrap();
    fs::write(tmp.path().join("visible.txt"), "visible").unwrap();
    fs::create_dir_all(tmp.path().join(".secret")).unwrap();
    fs::write(tmp.path().join(".secret/hidden.txt"), "hidden").unwrap();
    fs::create_dir_all(tmp.path().join("src")).unwrap();
    fs::write(tmp.path().join("src/a.rs"), "fn main() {}").unwrap();

    let tool = create_find_tool(tmp.path());

    let res = tool
        .execute("f1".into(), json!({ "pattern": "**/*.txt" }), None, None)
        .await
        .unwrap();
    let out_res = get_text(&res);
    let mut lines: Vec<&str> = out_res.lines().collect();
    lines.sort();
    assert_eq!(lines, vec![".secret/hidden.txt", "visible.txt"]);

    // Directory gets `/` suffix
    let dirs = tool
        .execute("f-dir".into(), json!({ "pattern": "src" }), None, None)
        .await
        .unwrap();
    assert_eq!(get_text(&dirs), "src/");

    // Leading `./` stripped
    let dot = tool
        .execute("f-dot".into(), json!({ "pattern": "./src/*.rs" }), None, None)
        .await
        .unwrap();
    assert_eq!(get_text(&dot), "src/a.rs");
}

#[tokio::test]
async fn find_reports_limit_only_when_exceeded_and_pre_aborts() {
    let tmp = TempDir::new().unwrap();
    for name in ["a.txt", "b.txt", "c.txt"] {
        fs::write(tmp.path().join(name), name).unwrap();
    }

    let tool = create_find_tool(tmp.path());
    let exact = tool
        .execute(
            "f-exact".into(),
            json!({ "pattern": "*.txt", "limit": 3 }),
            None,
            None,
        )
        .await
        .unwrap();
    let out_exact = get_text(&exact);
    let mut lines: Vec<&str> = out_exact.lines().collect();
    lines.sort();
    assert_eq!(lines, vec!["a.txt", "b.txt", "c.txt"]);
    assert!(exact.details.get("resultLimitReached").is_none());

    let over = tool
        .execute(
            "f-over".into(),
            json!({ "pattern": "*.txt", "limit": 2 }),
            None,
            None,
        )
        .await
        .unwrap();
    let out = get_text(&over);
    assert!(out.contains("[2 results limit reached. Use limit=4 for more, or refine pattern]"));
    assert_eq!(over.details["resultLimitReached"], json!(2));

    // Pre-abort check before walking
    struct NeverCalledFindOps {
        calls: Arc<AtomicUsize>,
    }
    #[async_trait::async_trait]
    impl FindOperations for NeverCalledFindOps {
        async fn exists(&self, _absolute_path: &Path) -> Result<bool, std::io::Error> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(true)
        }
        async fn glob(
            &self,
            _pattern: &str,
            _search_path: &Path,
            _limit: usize,
        ) -> Result<Vec<String>, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(vec![])
        }
    }

    let calls = Arc::new(AtomicUsize::new(0));
    let custom_find = FindTool::with_options(
        tmp.path(),
        FindToolOptions {
            operations: Some(Arc::new(NeverCalledFindOps {
                calls: Arc::clone(&calls),
            })),
        },
    );
    let ctrl = AbortController::new();
    ctrl.abort();
    let err = custom_find
        .execute(
            "f-abort".into(),
            json!({ "pattern": "*.txt" }),
            Some(ctrl.signal()),
            None,
        )
        .await
        .unwrap_err();
    assert!(err.contains("Operation aborted"));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

// ---------- LS TOOL TESTS ----------

#[tokio::test]
async fn ls_lists_dotfiles_dirs_sorted_case_insensitively_and_handles_limits() {
    let tmp = TempDir::new().unwrap();
    fs::write(tmp.path().join(".hidden-file"), "secret").unwrap();
    fs::create_dir(tmp.path().join(".hidden-dir")).unwrap();
    fs::write(tmp.path().join("Beta.txt"), "b").unwrap();
    fs::write(tmp.path().join("alpha.txt"), "a").unwrap();
    fs::create_dir(tmp.path().join("SubDir")).unwrap();

    let tool = create_ls_tool(tmp.path());
    let res = tool.execute("ls1".into(), json!({}), None, None).await.unwrap();
    let out_ls = get_text(&res);
    let lines: Vec<&str> = out_ls.lines().collect();
    assert_eq!(
        lines,
        vec![".hidden-dir/", ".hidden-file", "alpha.txt", "Beta.txt", "SubDir/"]
    );

    // Exact limit has no notice
    let exact = tool
        .execute("ls-exact".into(), json!({ "limit": 5 }), None, None)
        .await
        .unwrap();
    assert!(!get_text(&exact).contains("limit reached"));

    // Over limit includes notice
    let limited = tool
        .execute("ls-lim".into(), json!({ "limit": 2 }), None, None)
        .await
        .unwrap();
    assert_eq!(
        get_text(&limited),
        ".hidden-dir/\n.hidden-file\n\n[2 entries limit reached. Use limit=4 for more]"
    );
    assert_eq!(limited.details["entryLimitReached"], json!(2));

    // Empty directory
    let empty_dir = tmp.path().join("empty");
    fs::create_dir(&empty_dir).unwrap();
    let empty_res = tool
        .execute("ls-empty".into(), json!({ "path": "empty" }), None, None)
        .await
        .unwrap();
    assert_eq!(get_text(&empty_res), "(empty directory)");
}
