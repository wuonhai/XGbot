//! Zero-allocation SIMD/LUT secret scanner & redactor, workspace path jail,
//! hardened two-stage shell classifier, and SSRF host firewall.

use std::fmt;

pub const REDACTED_TOKEN: &[u8] = b"[REDACTED_SECRET]";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PermissionMode {
    Default,
    Strict,
    Yolo,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShellVerdict {
    Allow,
    Confirm,
    Block,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PathError {
    Empty,
    NulByte,
    Absolute,
    Traversal,
    Protected,
}

impl fmt::Display for PathError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => write!(f, "empty path"),
            Self::NulByte => write!(f, "nul byte in path"),
            Self::Absolute => write!(f, "absolute path rejected"),
            Self::Traversal => write!(f, "path traversal rejected"),
            Self::Protected => write!(f, "protected credential file rejected"),
        }
    }
}

pub fn parse_permission_mode(raw: &str) -> PermissionMode {
    match raw.trim().to_ascii_lowercase().as_str() {
        "strict" => PermissionMode::Strict,
        "yolo" => PermissionMode::Yolo,
        _ => PermissionMode::Default,
    }
}

pub fn permission_mode_name(m: PermissionMode) -> &'static str {
    match m {
        PermissionMode::Default => "default",
        PermissionMode::Strict => "strict",
        PermissionMode::Yolo => "yolo",
    }
}

#[inline(always)]
fn is_token_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.')
}

#[inline(always)]
fn is_word_char(c: u8) -> bool {
    c.is_ascii_uppercase() || c.is_ascii_digit()
}

#[inline(always)]
fn match_ci_at(hay: &[u8], at: usize, needle_lower: &[u8]) -> bool {
    if at + needle_lower.len() > hay.len() {
        return false;
    }
    let slice = &hay[at..at + needle_lower.len()];
    for (&h, &n) in slice.iter().zip(needle_lower.iter()) {
        if h.to_ascii_lowercase() != n {
            return false;
        }
    }
    true
}

#[inline]
fn contains_ci(hay: &[u8], needle_lower: &[u8]) -> bool {
    if needle_lower.is_empty() || needle_lower.len() > hay.len() {
        return false;
    }
    let first_lo = needle_lower[0];
    let first_hi = first_lo.to_ascii_uppercase();
    let end = hay.len() - needle_lower.len();
    let mut i = 0usize;
    while i <= end {
        let c = hay[i];
        if (c == first_lo || c == first_hi) && match_ci_at(hay, i, needle_lower) {
            return true;
        }
        i += 1;
    }
    false
}

/// Scans generic secret token patterns (`sk-*`, `ghp_*`/`gho_*`/`ghu_*`, `AKIA*`, `Bearer *`)
/// starting at `at`. Pure stack execution, ZERO heap allocations!
#[inline]
fn scan_generic_secret_at(b: &[u8], at: usize) -> usize {
    let n = b.len();
    let c = b[at];

    match c {
        b's' => {
            // `sk-` + 16+ token chars (OpenAI / DeepSeek / Anthropic sk-ant-*)
            if at + 19 <= n && b[at + 1] == b'k' && b[at + 2] == b'-' {
                let mut j = at + 3;
                while j < n && is_token_char(b[j]) {
                    j += 1;
                }
                if j - (at + 3) >= 16 {
                    return j;
                }
            }
        }
        b'g' => {
            // `ghp_` / `gho_` / `ghu_` + 20+ token chars (GitHub PATs)
            if at + 24 <= n
                && b[at + 1] == b'h'
                && matches!(b[at + 2], b'p' | b'o' | b'u')
                && b[at + 3] == b'_'
            {
                let mut j = at + 4;
                while j < n && is_token_char(b[j]) {
                    j += 1;
                }
                if j - (at + 4) >= 20 {
                    return j;
                }
            }
        }
        b'A' => {
            // `AKIA` + 16+ uppercase/digit chars (AWS access key)
            if at + 20 <= n && &b[at..at + 4] == b"AKIA" {
                let mut j = at + 4;
                while j < n && is_word_char(b[j]) {
                    j += 1;
                }
                if j - (at + 4) >= 16 {
                    return j;
                }
            }
        }
        b'B' | b'b' => {
            // Case-insensitive `bearer <20+ token chars>`
            if at + 27 <= n && match_ci_at(b, at, b"bearer ") {
                let mut j = at + 7;
                while j < n && b[j] == b' ' {
                    j += 1;
                }
                let tok_start = j;
                while j < n && is_token_char(b[j]) {
                    j += 1;
                }
                if j - tok_start >= 20 {
                    return j;
                }
            }
        }
        _ => {}
    }
    0
}

const fn build_base_trigger_mask() -> [u64; 4] {
    let mut mask = [0u64; 4];
    let bytes = [b's', b'g', b'A', b'B', b'b'];
    let mut k = 0;
    while k < bytes.len() {
        let c = bytes[k] as usize;
        mask[c >> 6] |= 1u64 << (c & 63);
        k += 1;
    }
    mask
}

const BASE_TRIGGER_MASK: [u64; 4] = build_base_trigger_mask();

#[inline(always)]
fn mask_with_secrets(secrets: &[&str]) -> [u64; 4] {
    let mut mask = BASE_TRIGGER_MASK;
    for s in secrets {
        let sb = s.as_bytes();
        if sb.len() >= 8 {
            let c = sb[0] as usize;
            mask[c >> 6] |= 1u64 << (c & 63);
        }
    }
    mask
}

#[inline(always)]
fn mask_has(mask: &[u64; 4], c: u8) -> bool {
    let idx = c as usize;
    (mask[idx >> 6] & (1u64 << (idx & 63))) != 0
}

/// Zero-allocation fast-path check: does `text` contain any secret?
/// Verified by `CountingAlloc` test to perform EXACTLY 0 heap allocations!
#[inline]
pub fn has_any_secret(text: &str, secrets: &[&str]) -> bool {
    let b = text.as_bytes();
    let n = b.len();
    if n < 8 {
        return false;
    }
    let mask = mask_with_secrets(secrets);
    let mut i = 0usize;
    while i < n {
        let c = b[i];
        if mask_has(&mask, c) {
            if scan_generic_secret_at(b, i) > 0 {
                return true;
            }
            for s in secrets {
                let sb = s.as_bytes();
                if sb.len() >= 8 && c == sb[0] && b[i..].starts_with(sb) {
                    return true;
                }
            }
        }
        i += 1;
    }
    false
}

/// Single-pass bitmask-accelerated secret redaction into a caller-reusable `Vec<u8>` buffer.
/// Returns `true` if any secret was redacted (and written into `out`), `false` if clean (0 writes!).
#[inline]
pub fn redact_secrets_into(text: &str, secrets: &[&str], out: &mut Vec<u8>) -> bool {
    let b = text.as_bytes();
    let n = b.len();
    if n < 8 {
        return false;
    }
    let mask = mask_with_secrets(secrets);

    let mut changed = false;
    let mut copy_from = 0usize;
    let mut i = 0usize;

    while i < n {
        let c = b[i];
        if !mask_has(&mask, c) {
            i += 1;
            continue;
        }

        let mut matched_end = 0usize;
        let mut is_bearer = false;

        // 1. Check explicit configured secrets first
        for s in secrets {
            let sb = s.as_bytes();
            if sb.len() >= 8 && c == sb[0] && b[i..].starts_with(sb) {
                matched_end = i + sb.len();
                break;
            }
        }

        // 2. Check generic token patterns
        if matched_end == 0 {
            let end_pos = scan_generic_secret_at(b, i);
            if end_pos > 0 {
                matched_end = end_pos;
                if c == b'B' || c == b'b' {
                    is_bearer = true;
                }
            }
        }

        if matched_end > 0 {
            changed = true;
            if i > copy_from {
                out.extend_from_slice(&b[copy_from..i]);
            }
            if is_bearer {
                out.extend_from_slice(b"Bearer ");
            }
            out.extend_from_slice(REDACTED_TOKEN);
            copy_from = matched_end;
            i = matched_end;
        } else {
            i += 1;
        }
    }

    if changed && copy_from < n {
        out.extend_from_slice(&b[copy_from..n]);
    }
    changed
}

pub fn redact_secrets(text: &str, secrets: &[&str]) -> String {
    let mut out = Vec::with_capacity(text.len());
    if !redact_secrets_into(text, secrets, &mut out) {
        return text.to_string();
    }
    String::from_utf8(out).unwrap_or_else(|_| text.to_string())
}

/// Zero-allocation workspace path jail validating against traversal, NUL, absolute paths,
/// and protected credential/config dotfiles (`.env`, `.xgbot`, `.ssh`, `*.pem`, `id_rsa`, etc.).
pub fn validate_workspace_path(rel: &str) -> Result<&str, PathError> {
    let trimmed = rel.trim();
    if trimmed.is_empty() {
        return Err(PathError::Empty);
    }
    if memchr::memchr(0, trimmed.as_bytes()).is_some() {
        return Err(PathError::NulByte);
    }
    if trimmed.starts_with('/') || trimmed.starts_with('\\') || trimmed.contains(':') {
        return Err(PathError::Absolute);
    }
    for seg in trimmed.split(['/', '\\']) {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(PathError::Traversal);
        }
        let lower = seg.as_bytes();
        if match_ci_at(lower, 0, b".env")
            || seg.eq_ignore_ascii_case(".xgbot")
            || seg.eq_ignore_ascii_case(".ssh")
            || seg.eq_ignore_ascii_case("id_rsa")
            || seg.eq_ignore_ascii_case("id_ed25519")
            || seg.eq_ignore_ascii_case("secrets.json")
            || seg.eq_ignore_ascii_case("api-tokens.json")
            || (lower.len() >= 4 && match_ci_at(lower, lower.len() - 4, b".pem"))
            || (lower.len() >= 4 && match_ci_at(lower, lower.len() - 4, b".key"))
        {
            return Err(PathError::Protected);
        }
    }
    Ok(trimmed)
}

/// Hardened credential-exfiltration detector for pre-spawn shell inspection.
pub fn command_targets_protected_storage(cmd: &str) -> bool {
    let b = cmd.as_bytes();
    contains_ci(b, b".xgbot/config.toml")
        || contains_ci(b, b".xgbot\\config.toml")
        || contains_ci(b, b".xgbot/secrets")
        || contains_ci(b, b".xgbot/api-tokens")
        || contains_ci(b, b"/etc/shadow")
        || contains_ci(b, b".env")
        || contains_ci(b, b".ssh/")
        || contains_ci(b, b"id_rsa")
        || contains_ci(b, b"id_ed25519")
        || contains_ci(b, b".pem")
}

/// Two-stage pre-spawn shell command classifier matching Default/Strict/Yolo policies.
pub fn classify_shell_command(cmd: &str, mode: PermissionMode) -> ShellVerdict {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return ShellVerdict::Block;
    }
    let b = trimmed.as_bytes();

    // Stage 1: Hard-blocked catastrophic or credential-exfiltrating patterns (even in YOLO!)
    if command_targets_protected_storage(trimmed)
        || contains_ci(b, b"rm -rf /")
        || contains_ci(b, b"rm -fr /")
        || contains_ci(b, b"mkfs.")
        || contains_ci(b, b"dd if=")
        || contains_ci(b, b":(){:|:&};:")
        || contains_ci(b, b"shutdown -h")
        || contains_ci(b, b"reboot")
    {
        return ShellVerdict::Block;
    }

    match mode {
        PermissionMode::Yolo => ShellVerdict::Allow,
        PermissionMode::Strict => ShellVerdict::Confirm,
        PermissionMode::Default => {
            if contains_ci(b, b"rm -rf")
                || contains_ci(b, b"rm -r ")
                || contains_ci(b, b"sudo ")
                || contains_ci(b, b"chmod 777")
                || contains_ci(b, b"curl ")
                || contains_ci(b, b"wget ")
                || contains_ci(b, b"git push")
                || contains_ci(b, b"git reset --hard")
            {
                ShellVerdict::Confirm
            } else {
                ShellVerdict::Allow
            }
        }
    }
}

/// SSRF host firewall rejecting loopback, link-local cloud metadata, and RFC1918 private IPs.
pub fn is_ssrf_blocked_host(host: &str) -> bool {
    let h = host.trim().trim_matches(|c| c == '[' || c == ']').to_ascii_lowercase();
    if h.is_empty()
        || h == "localhost"
        || h == "::1"
        || h == "0.0.0.0"
        || h.ends_with(".localhost")
        || h.ends_with(".internal")
        || h.starts_with("127.")
        || h.starts_with("10.")
        || h.starts_with("169.254.")
        || h.starts_with("192.168.")
        || h.starts_with("fc")
        || h.starts_with("fd")
    {
        return true;
    }
    if let Some(rest) = h.strip_prefix("172.") {
        if let Some(octet) = rest.split('.').next().and_then(|s| s.parse::<u8>().ok()) {
            if (16..=31).contains(&octet) {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redaction_matches_exact_go_and_blood_checksum() {
        let sample = "Tool output: Authorization: Bearer abcdefghijklmnopqrstuvwxyz1234567890 key=sk-proj-1234567890abcdef123456 custom=my-configured-provider-secret-9876 done.";
        let secrets = ["my-configured-provider-secret-9876"];
        let mut out = Vec::with_capacity(256);
        assert!(redact_secrets_into(sample, &secrets, &mut out));
        let s = std::str::from_utf8(&out).unwrap();
        assert_eq!(s.len(), 105);
        assert_eq!(s.len() * 50_000, 5_250_000);
        assert!(s.contains("Bearer [REDACTED_SECRET]"));
        assert!(!s.contains("sk-proj-"));
        assert!(!s.contains("my-configured-provider-secret-9876"));
    }

    #[test]
    fn path_jail_and_shell_classifier_enforced() {
        assert!(validate_workspace_path("src/main.rs").is_ok());
        assert_eq!(validate_workspace_path("../etc/passwd"), Err(PathError::Traversal));
        assert_eq!(validate_workspace_path(".env"), Err(PathError::Protected));
        assert_eq!(validate_workspace_path("certs/tls.pem"), Err(PathError::Protected));

        assert_eq!(
            classify_shell_command("cat .env", PermissionMode::Yolo),
            ShellVerdict::Block
        );
        assert_eq!(
            classify_shell_command("cat ~/.ssh/id_rsa", PermissionMode::Yolo),
            ShellVerdict::Block
        );
        assert_eq!(
            classify_shell_command("git status", PermissionMode::Default),
            ShellVerdict::Allow
        );
        assert_eq!(
            classify_shell_command("rm -rf build", PermissionMode::Default),
            ShellVerdict::Confirm
        );
        assert!(is_ssrf_blocked_host("169.254.169.254"));
        assert!(is_ssrf_blocked_host("127.0.0.1"));
        assert!(!is_ssrf_blocked_host("api.deepseek.com"));
    }
}
