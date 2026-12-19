use pi_tools::truncate::{
    format_size, slice_head, slice_tail, truncate_head, truncate_line, truncate_tail, TruncatedBy,
    TruncationOptions, DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES, GREP_MAX_LINE_LENGTH,
};

#[test]
fn constants_match_pi() {
    assert_eq!(DEFAULT_MAX_LINES, 2000);
    assert_eq!(DEFAULT_MAX_BYTES, 50 * 1024);
    assert_eq!(GREP_MAX_LINE_LENGTH, 500);
}

#[test]
fn format_size_formats_b_kb_mb() {
    assert_eq!(format_size(0), "0B");
    assert_eq!(format_size(512), "512B");
    assert_eq!(format_size(1023), "1023B");
    assert_eq!(format_size(1024), "1.0KB");
    assert_eq!(format_size(50 * 1024), "50.0KB");
    assert_eq!(format_size(1024 * 1024), "1.0MB");
    assert_eq!(format_size(3 * 1024 * 1024 / 2), "1.5MB");
}

#[test]
fn truncate_head_no_truncation_within_limits() {
    let content = "line 1\nline 2\nline 3";
    let res = truncate_head(content, TruncationOptions::default());
    assert!(!res.truncated);
    assert_eq!(res.truncated_by, None);
    assert_eq!(res.content, content);
    assert_eq!(res.total_lines, 3);
    assert_eq!(res.output_lines, 3);
    assert_eq!(res.total_bytes, content.len());
    assert_eq!(res.output_bytes, content.len());
    assert!(!res.first_line_exceeds_limit);
    assert!(!res.last_line_partial);
}

#[test]
fn truncate_head_respects_line_limit() {
    let lines: Vec<String> = (1..=2500).map(|i| format!("Line {i}")).collect();
    let content = lines.join("\n");
    let res = truncate_head(&content, TruncationOptions::default());
    assert!(res.truncated);
    assert_eq!(res.truncated_by, Some(TruncatedBy::Lines));
    assert_eq!(res.total_lines, 2500);
    assert_eq!(res.output_lines, 2000);
    assert!(res.content.starts_with("Line 1\n"));
    assert!(res.content.ends_with("Line 2000"));
    assert!(!res.content.contains("Line 2001"));
}

#[test]
fn truncate_head_respects_byte_limit_without_partial_lines() {
    let lines: Vec<String> = (1..=100)
        .map(|i| format!("Line {i}: {}", "x".repeat(100)))
        .collect();
    let content = lines.join("\n");
    let res = truncate_head(
        &content,
        TruncationOptions {
            max_lines: Some(2000),
            max_bytes: Some(500),
        },
    );
    assert!(res.truncated);
    assert_eq!(res.truncated_by, Some(TruncatedBy::Bytes));
    assert!(res.output_bytes <= 500);
    assert!(!res.first_line_exceeds_limit);
    assert!(res.output_lines > 0);
}

#[test]
fn truncate_head_first_line_exceeds_limit() {
    let content = format!("{}\nsecond", "a".repeat(200));
    let res = truncate_head(
        &content,
        TruncationOptions {
            max_lines: Some(100),
            max_bytes: Some(50),
        },
    );
    assert!(res.truncated);
    assert_eq!(res.truncated_by, Some(TruncatedBy::Bytes));
    assert!(res.first_line_exceeds_limit);
    assert_eq!(res.content, "");
    assert_eq!(res.output_lines, 0);
    assert_eq!(res.output_bytes, 0);
}

#[test]
fn truncate_tail_respects_line_limit_and_ignores_trailing_newline() {
    let mut content = String::new();
    for i in 1..=4000 {
        content.push_str(&format!("line-{i:04}\n"));
    }
    let res = truncate_tail(&content, TruncationOptions::default());
    assert!(res.truncated);
    assert_eq!(res.truncated_by, Some(TruncatedBy::Lines));
    assert_eq!(res.total_lines, 4000);
    assert_eq!(res.output_lines, 2000);
    assert!(res.content.starts_with("line-2001\n"));
    assert!(res.content.ends_with("line-4000"));
}

#[test]
fn truncate_tail_handles_overlong_last_line_with_multibyte_utf8() {
    // Mix Chinese characters and emoji to ensure UTF-8 boundary safety
    let long_line = "中文😀".repeat(50);
    let content = format!("short\n{long_line}");
    let res = truncate_tail(
        &content,
        TruncationOptions {
            max_lines: Some(100),
            max_bytes: Some(64),
        },
    );
    assert!(res.truncated);
    assert_eq!(res.truncated_by, Some(TruncatedBy::Bytes));
    assert!(res.last_line_partial);
    assert!(res.output_bytes <= 64);
    assert!(long_line.ends_with(&res.content));
}

#[test]
fn truncate_tail_handles_overlong_line_followed_by_blank_line() {
    let long_line = format!("{}END", "y".repeat(6000));
    let content = format!("first line\n{long_line}\n\n");
    let res = truncate_tail(
        &content,
        TruncationOptions {
            max_lines: Some(2000),
            max_bytes: Some(1024),
        },
    );
    assert!(res.truncated);
    assert!(res.last_line_partial);
    assert!(res.content.contains("END"));
    assert!(res.output_bytes <= 1024);
}

#[test]
fn truncate_line_is_surrogate_and_multibyte_safe() {
    let emoji = "\u{1F600}";
    // 499 'a' + 1 emoji (2 UTF-16 code units = 501 > 500) -> drops emoji cleanly
    let line1 = format!("{}{}tail", "a".repeat(499), emoji);
    let res1 = truncate_line(&line1, 500);
    assert!(res1.was_truncated);
    assert_eq!(res1.text, format!("{}... [truncated]", "a".repeat(499)));

    // 498 'a' + 1 emoji (2 UTF-16 code units = 500 <= 500) -> keeps emoji cleanly
    let line2 = format!("{}{}tail", "a".repeat(498), emoji);
    let res2 = truncate_line(&line2, 500);
    assert!(res2.was_truncated);
    assert_eq!(
        res2.text,
        format!("{}{}... [truncated]", "a".repeat(498), emoji)
    );

    // Chinese multibyte text never panics at any cut point
    let zh = "你好世界🚀测试文本";
    for limit in 0..=20 {
        let out = truncate_line(zh, limit);
        assert!(out.text.is_char_boundary(out.text.len()));
    }
}

#[test]
fn slice_head_and_slice_tail_match_pi_surrogate_tests() {
    let emoji = "\u{1F600}";
    let text = format!("{emoji}x{emoji}");
    let total_units: usize = text.chars().map(char::len_utf16).sum();
    for units in 0..=total_units + 1 {
        let head = slice_head(&text, units);
        let tail = slice_tail(&text, units);
        assert!(text.starts_with(head));
        assert!(text.ends_with(tail));
        let head_units: usize = head.chars().map(char::len_utf16).sum();
        let tail_units: usize = tail.chars().map(char::len_utf16).sum();
        assert!(head_units <= units);
        assert!(tail_units <= units);
        let expected_min = units.min(total_units).saturating_sub(1);
        assert!(head_units >= expected_min);
        assert!(tail_units >= expected_min);
    }

    assert_eq!(slice_head("abcdef", 3), "abc");
    assert_eq!(slice_tail("abcdef", 3), "def");
    assert_eq!(slice_head("abc", 10), "abc");
    assert_eq!(slice_tail("abc", 10), "abc");
    assert_eq!(slice_head("abc", 0), "");
    assert_eq!(slice_tail("abc", 0), "");
}
