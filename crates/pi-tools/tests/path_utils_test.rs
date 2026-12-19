use std::fs;
use std::path::{Path, PathBuf};

use pi_tools::path_utils::{
    expand_path, get_path_comparison_key, normalize_msys_path, normalize_unicode_spaces,
    read_candidates, resolve_read_path, resolve_to_cwd,
};
use tempfile::TempDir;

#[test]
fn expand_path_expands_tilde_and_preserves_literal_names() {
    let home = expand_path("~");
    assert!(!home.contains('~'));
    assert!(!home.is_empty());

    let sub = expand_path("~/Documents/file.txt");
    assert!(!sub.contains("~/"));
    assert!(sub.ends_with("file.txt"));

    // Tilde-prefixed filenames stay literal
    assert_eq!(expand_path("~draft.md"), "~draft.md");

    // #12758: leading @ is part of path (e.g. @types/global.d.ts)
    assert_eq!(expand_path("@types/global.d.ts"), "@types/global.d.ts");

    // Unicode spaces stay as written in expand_path (written verbatim by `write`)
    assert_eq!(expand_path("file\u{00A0}name.txt"), "file\u{00A0}name.txt");
    assert_eq!(expand_path("会議\u{3000}メモ.md"), "会議\u{3000}メモ.md");
}

#[test]
fn normalize_unicode_spaces_converts_all_special_spaces() {
    assert_eq!(
        normalize_unicode_spaces("my\u{00A0}notes\u{3000}10\u{202F}AM\u{2003}x"),
        "my notes 10 AM x"
    );
}

#[test]
fn resolve_to_cwd_handles_absolute_and_relative_paths() {
    let tmp = TempDir::new().unwrap();
    let cwd = tmp.path();

    let abs = cwd.join("abs").join("file.txt");
    assert_eq!(resolve_to_cwd(abs.to_str().unwrap(), cwd), abs);

    let rel = resolve_to_cwd("relative/file.txt", cwd);
    assert_eq!(rel, cwd.join("relative").join("file.txt"));

    assert_eq!(resolve_to_cwd("~draft.md", cwd), cwd.join("~draft.md"));
    assert_eq!(
        resolve_to_cwd("@types/global.d.ts", cwd),
        cwd.join("@types").join("global.d.ts")
    );
    assert_eq!(
        resolve_to_cwd("会議\u{3000}メモ.md", cwd),
        cwd.join("会議\u{3000}メモ.md")
    );
}

#[test]
fn resolve_read_path_handles_macos_variants_and_unicode_spaces() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();

    // Existing normal file
    let plain = dir.join("test-file.txt");
    fs::write(&plain, "content").unwrap();
    assert_eq!(resolve_read_path("test-file.txt", dir), plain);

    // Curly quote fallback
    let curly_name = "Capture d\u{2019}cran.txt";
    fs::write(dir.join(curly_name), "content").unwrap();
    assert_eq!(
        resolve_read_path("Capture d'cran.txt", dir),
        dir.join(curly_name)
    );

    // NFD fallback (file on disk is NFD, user provides NFC)
    let nfd_name = "filee\u{0301}.txt";
    let nfc_name = "file\u{00e9}.txt";
    fs::write(dir.join(nfd_name), "content").unwrap();
    let resolved_nfd = resolve_read_path(nfc_name, dir);
    assert!(resolved_nfd.exists());

    // macOS screenshot AM/PM with U+202F (both uppercase and lowercase)
    let am_name = "Screenshot 2024-01-01 at 10.00.00\u{202F}AM.png";
    fs::write(dir.join(am_name), "content").unwrap();
    assert_eq!(
        resolve_read_path("Screenshot 2024-01-01 at 10.00.00 AM.png", dir),
        dir.join(am_name)
    );

    let lower_am = "Screenshot 2024-01-01 at 10.00.00\u{202F}am.png";
    fs::write(dir.join(lower_am), "content").unwrap();
    assert_eq!(
        resolve_read_path("Screenshot 2024-01-01 at 10.00.00 am.png", dir),
        dir.join(lower_am)
    );

    // Written Unicode-space name wins over plain-space sibling
    let cjk = "会議\u{3000}メモ.md";
    let cjk_plain = "会議 メモ.md";
    fs::write(dir.join(cjk), "real").unwrap();
    fs::write(dir.join(cjk_plain), "sibling").unwrap();
    assert_eq!(resolve_read_path(cjk, dir), dir.join(cjk));

    // Plain-space file found from NBSP input when NBSP file doesn't exist
    let plain_notes = "my notes.md";
    fs::write(dir.join(plain_notes), "notes").unwrap();
    assert_eq!(resolve_read_path("my\u{00A0}notes.md", dir), dir.join(plain_notes));

    // Returns written path when nothing exists
    assert_eq!(
        resolve_read_path("nonexistent\u{3000}file.md", dir),
        dir.join("nonexistent\u{3000}file.md")
    );
}

#[test]
fn read_candidates_varies_only_given_spelling_not_cwd() {
    let tmp = TempDir::new().unwrap();
    let cwd = tmp.path().join("O'Brien caf\u{00e9} 10 AM.d");
    fs::create_dir_all(&cwd).unwrap();

    let candidates = read_candidates("plan.md", &cwd);
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].spelling, "plan.md");
    assert_eq!(candidates[0].absolute_path, cwd.join("plan.md"));

    let home_candidates = read_candidates("~/plan\u{00A0}b.md", &cwd);
    let spellings: Vec<&str> = home_candidates.iter().map(|c| c.spelling.as_str()).collect();
    assert_eq!(spellings, vec!["~/plan\u{00A0}b.md", "~/plan b.md"]);
}

#[test]
fn comparison_key_case_folds_on_windows() {
    let a = PathBuf::from("C:\\Temp\\TestFile.txt");
    let b = PathBuf::from("c:\\temp\\testfile.txt");
    if cfg!(windows) {
        assert_eq!(get_path_comparison_key(&a), get_path_comparison_key(&b));
    } else {
        assert_ne!(get_path_comparison_key(&a), get_path_comparison_key(&b));
    }
}

#[test]
fn normalize_msys_path_converts_drive_and_tmp_paths() {
    let temp = Path::new(r"C:\Users\dev\AppData\Local\Temp");

    // Drive letter paths (/c/... and /C/... and /c)
    assert_eq!(
        normalize_msys_path("/c/Users/foo/bar.txt", temp),
        r"C:\Users\foo\bar.txt"
    );
    assert_eq!(
        normalize_msys_path("/C/Users/foo", temp),
        r"C:\Users\foo"
    );
    assert_eq!(normalize_msys_path("/d", temp), r"D:\");
    assert_eq!(normalize_msys_path("/d/", temp), r"D:\");
    assert_eq!(
        normalize_msys_path("/mnt/c/work/repo", temp),
        r"C:\work\repo"
    );
    assert_eq!(
        normalize_msys_path("/cygdrive/e/data.csv", temp),
        r"E:\data.csv"
    );

    // /tmp and /tmp/foo/bar
    assert_eq!(
        normalize_msys_path("/tmp", temp),
        r"C:\Users\dev\AppData\Local\Temp"
    );
    assert_eq!(
        normalize_msys_path("/tmp/", temp),
        r"C:\Users\dev\AppData\Local\Temp"
    );
    assert_eq!(
        normalize_msys_path("/tmp/foo/bar.log", temp),
        r"C:\Users\dev\AppData\Local\Temp\foo\bar.log"
    );
    // /tmpfile should NOT be treated as /tmp
    assert_eq!(normalize_msys_path("/tmpfile", temp), "/tmpfile");

    // Normal Windows paths, UNC paths, and relative paths stay untouched
    assert_eq!(
        normalize_msys_path(r"C:\Users\foo\bar.txt", temp),
        r"C:\Users\foo\bar.txt"
    );
    assert_eq!(
        normalize_msys_path(r"\\server\share\file.txt", temp),
        r"\\server\share\file.txt"
    );
    assert_eq!(
        normalize_msys_path("//server/share/file.txt", temp),
        "//server/share/file.txt"
    );
    assert_eq!(
        normalize_msys_path("relative/path.rs", temp),
        "relative/path.rs"
    );
    assert_eq!(normalize_msys_path("/usr/bin/env", temp), "/usr/bin/env");
}

#[test]
fn expand_path_normalizes_tmp_on_windows() {
    if !cfg!(windows) {
        return;
    }
    let expected = std::env::temp_dir().join("xgbot-check").join("a.txt");
    let expanded = expand_path("/tmp/xgbot-check/a.txt");
    assert_eq!(PathBuf::from(expanded), expected);
}
