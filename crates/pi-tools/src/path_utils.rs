//! Path expansion, cwd resolution, and Unicode/macOS filename fallback utilities.

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

use unicode_normalization::UnicodeNormalization;

const NARROW_NO_BREAK_SPACE: char = '\u{202F}';

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathCandidate {
    pub spelling: String,
    pub absolute_path: PathBuf,
}

fn is_unicode_space(ch: char) -> bool {
    matches!(
        ch,
        '\u{00A0}' | '\u{2000}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}'
    )
}

/// Replace special Unicode spaces (NBSP, thin spaces, U+202F, U+3000, etc.) with plain ASCII space.
pub fn normalize_unicode_spaces(input: &str) -> String {
    input
        .chars()
        .map(|c| if is_unicode_space(c) { ' ' } else { c })
        .collect()
}

fn home_dir() -> Option<PathBuf> {
    if cfg!(windows) {
        std::env::var_os("USERPROFILE")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                let drive = std::env::var_os("HOMEDRIVE")?;
                let path = std::env::var_os("HOMEPATH")?;
                let mut buf = PathBuf::from(drive);
                buf.push(path);
                Some(buf)
            })
            .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
    } else {
        std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    }
}

/// Convert Git Bash / MSYS / Cygwin / WSL drive paths (`/c/...`, `/C/...`, `/mnt/c/...`, `/cygdrive/c/...`)
/// and `/tmp` / `/tmp/...` paths into native Windows paths using `temp_dir`.
///
/// Leaves normal Windows paths (`C:\...`), UNC paths (`\\server\share`, `//server/share`),
/// relative paths, and unrelated Unix paths (`/usr/bin/env`) untouched.
pub fn normalize_msys_path(path: &str, temp_dir: &Path) -> String {
    if !path.starts_with('/') || path.starts_with("//") || path.contains('\\') {
        return path.to_string();
    }

    // Handle `/tmp`, `/tmp/`, and `/tmp/...`
    if path == "/tmp" || path == "/tmp/" {
        let base = temp_dir.to_string_lossy().replace('/', "\\");
        let trimmed = base.trim_end_matches('\\');
        return if trimmed.is_empty() {
            base
        } else {
            trimmed.to_string()
        };
    }
    if let Some(sub) = path.strip_prefix("/tmp/") {
        let base = temp_dir.to_string_lossy().replace('/', "\\");
        let trimmed = base.trim_end_matches('\\');
        let sub_win = sub.replace('/', "\\");
        return if sub_win.is_empty() {
            trimmed.to_string()
        } else {
            format!("{trimmed}\\{sub_win}")
        };
    }

    let rest = path.strip_prefix('/').unwrap_or(path);
    let after_prefix = rest
        .strip_prefix("mnt/")
        .or_else(|| rest.strip_prefix("cygdrive/"))
        .unwrap_or(rest);

    let mut chars = after_prefix.chars();
    let Some(drive) = chars.next() else {
        return path.to_string();
    };
    if !drive.is_ascii_alphabetic() {
        return path.to_string();
    }
    let tail = chars.as_str();
    if tail.is_empty() {
        return format!("{}:\\", drive.to_ascii_uppercase());
    }
    if let Some(suffix) = tail.strip_prefix('/') {
        return format!(
            "{}:\\{}",
            drive.to_ascii_uppercase(),
            suffix.replace('/', "\\")
        );
    }
    path.to_string()
}

fn normalize_windows_shell_path(file_path: &str) -> String {
    if !cfg!(windows) {
        return file_path.to_string();
    }
    normalize_msys_path(file_path, &std::env::temp_dir())
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn file_url_to_path(url: &str) -> Option<String> {
    let rest = url.strip_prefix("file://")?;
    let path_part = if let Some(after_localhost) = rest.strip_prefix("localhost/") {
        format!("/{after_localhost}")
    } else if rest.starts_with('/') {
        rest.to_string()
    } else {
        // UNC host: file://host/share
        if cfg!(windows) {
            return Some(format!("\\\\{}", percent_decode(rest).replace('/', "\\")));
        }
        return None;
    };
    let decoded = percent_decode(&path_part);
    if cfg!(windows) {
        // Strip leading `/` before drive letter: `/C:/foo` -> `C:\foo`
        let stripped = decoded.strip_prefix('/').unwrap_or(&decoded);
        if stripped.len() >= 2
            && stripped.as_bytes()[0].is_ascii_alphabetic()
            && stripped.as_bytes()[1] == b':'
        {
            return Some(stripped.replace('/', "\\"));
        }
    }
    Some(decoded)
}

/// Expand leading `~` / `~/` (and `~\` on Windows), `file://` URLs, and Windows shell drive paths.
/// Preserves literal `@` prefixes (e.g. `@types/global.d.ts`) and Unicode spaces as written.
pub fn expand_path(file_path: &str) -> String {
    let normalized = normalize_windows_shell_path(file_path);

    if normalized == "~" {
        if let Some(home) = home_dir() {
            return home.to_string_lossy().into_owned();
        }
    }
    if let Some(rest) = normalized
        .strip_prefix("~/")
        .or_else(|| cfg!(windows).then(|| normalized.strip_prefix("~\\")).flatten())
    {
        if let Some(home) = home_dir() {
            return home.join(rest).to_string_lossy().into_owned();
        }
    }

    if normalized.starts_with("file://") {
        if let Some(decoded) = file_url_to_path(&normalized) {
            return decoded;
        }
    }

    normalized
}

/// Lexically normalize `.` and `..` components without touching the filesystem.
fn lexical_clean(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                } else if !matches!(
                    out.components().next_back(),
                    Some(Component::RootDir | Component::Prefix(_))
                ) {
                    out.push(comp);
                }
            }
            other => out.push(other),
        }
    }
    out
}

/// Resolve a path relative to `cwd`, expanding `~` and handling absolute paths verbatim.
pub fn resolve_to_cwd(file_path: &str, cwd: impl AsRef<Path>) -> PathBuf {
    let expanded = expand_path(file_path);
    let expanded_path = PathBuf::from(&expanded);
    if expanded_path.is_absolute() {
        lexical_clean(&expanded_path)
    } else {
        let base_str = cwd.as_ref().to_string_lossy();
        let expanded_base = PathBuf::from(expand_path(&base_str));
        let base = if expanded_base.is_absolute() {
            expanded_base
        } else if let Ok(proc_cwd) = std::env::current_dir() {
            proc_cwd.join(expanded_base)
        } else {
            expanded_base
        };
        lexical_clean(&base.join(expanded_path))
    }
}

/// Replace ` AM.` / ` PM.` (case-insensitive) with `\u{202F}AM.` / `\u{202F}PM.`.
fn replace_am_pm_narrow_space(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len() + 8);
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b' ' && i + 3 < bytes.len() && bytes[i + 3] == b'.' {
            let a = bytes[i + 1].to_ascii_uppercase();
            let b = bytes[i + 2].to_ascii_uppercase();
            if (a == b'A' || a == b'P') && b == b'M' {
                out.push(NARROW_NO_BREAK_SPACE);
                out.push(bytes[i + 1] as char);
                out.push(bytes[i + 2] as char);
                out.push('.');
                i += 4;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn variants(path: &str) -> [String; 5] {
    let decomposed: String = path.nfd().collect();
    [
        path.to_string(),
        replace_am_pm_narrow_space(path),
        decomposed.clone(),
        path.replace('\'', "\u{2019}"),
        decomposed.replace('\'', "\u{2019}"),
    ]
}

fn forms(path: &str) -> Vec<String> {
    let plain = normalize_unicode_spaces(path);
    let mut all = Vec::with_capacity(10);
    all.extend(variants(path));
    all.extend(variants(&plain));
    all
}

/// Return deduplicated path candidates in Pi's lookup order:
/// path as written, its macOS/Unicode variants (U+202F AM/PM, NFD, curly apostrophe),
/// then the same with Unicode spaces normalized to plain ASCII spaces.
pub fn read_candidates(file_path: &str, cwd: impl AsRef<Path>) -> Vec<PathCandidate> {
    let cwd = cwd.as_ref();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut out = Vec::new();
    for spelling in forms(file_path) {
        let absolute_path = resolve_to_cwd(&spelling, cwd);
        if seen.insert(absolute_path.clone()) {
            out.push(PathCandidate {
                spelling,
                absolute_path,
            });
        }
    }
    out
}

/// Return the first candidate path in `cwd` that names an existing filesystem entry (using `symlink_metadata`),
/// falling back to the path as written when none match.
pub fn resolve_read_path(file_path: &str, cwd: impl AsRef<Path>) -> PathBuf {
    let candidates = read_candidates(file_path, cwd);
    for candidate in &candidates {
        match std::fs::symlink_metadata(&candidate.absolute_path) {
            Ok(_) => return candidate.absolute_path.clone(),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return candidate.absolute_path.clone(),
        }
    }
    candidates
        .into_iter()
        .next()
        .map(|c| c.absolute_path)
        .unwrap_or_else(|| PathBuf::from(file_path))
}

/// Async existence check matching Pi's `pathExists`.
pub async fn path_exists(path: impl AsRef<Path>) -> bool {
    tokio::fs::metadata(path.as_ref()).await.is_ok()
}

/// Platform-aware path comparison key (lexically resolved, case-folded on Windows).
pub fn get_path_comparison_key(path: impl AsRef<Path>) -> String {
    let p = path.as_ref();
    let resolved = if p.is_absolute() {
        lexical_clean(p)
    } else if let Ok(cwd) = std::env::current_dir() {
        lexical_clean(&cwd.join(p))
    } else {
        lexical_clean(p)
    };
    let s = resolved.to_string_lossy();
    if cfg!(windows) {
        // Strip extended-length prefix `\\?\` for consistent comparison with lexical paths
        let stripped = s.strip_prefix(r"\\?\").unwrap_or(&s);
        stripped.to_lowercase()
    } else {
        s.into_owned()
    }
}
