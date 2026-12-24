//! Ultra-fast direct `read_dir` + SIMD `regex::bytes` + `memchr` workspace `grep` and `find`.
//! Avoids per-run gitignore globset compilation overhead while skipping VCS/build directories.

use crate::caps::FsCap;
use memchr::{memchr, memrchr};
use regex::bytes::Regex;
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrepMatch {
    pub path: String,
    pub line: u64,
    pub text: String,
}

#[inline]
fn should_skip_dir_name(name: &str) -> bool {
    matches!(
        name,
        ".git" | "node_modules" | "target" | ".blood" | "dist" | "baseline_rust" | ".xgbot"
    )
}

/// Fast zero-glob-overhead workspace regex search using direct `read_dir` + `regex::bytes` (SIMD) + `memchr`.
pub fn grep_workspace(
    _fs: FsCap,
    root: &str,
    pattern: &str,
    limit: usize,
) -> Result<Vec<GrepMatch>, String> {
    let re = Regex::new(pattern).map_err(|e| format!("invalid regex: {e}"))?;
    let cap = if limit == 0 { 500 } else { limit.min(2000) };
    let root_path = Path::new(root);

    let mut results = Vec::with_capacity(cap.min(64));
    let mut read_buf = Vec::with_capacity(64 * 1024);
    let mut stack: Vec<(PathBuf, String)> = vec![(root_path.to_path_buf(), String::new())];

    while let Some((dir_path, rel_prefix)) = stack.pop() {
        if results.len() >= cap {
            break;
        }
        let Ok(entries) = fs::read_dir(&dir_path) else {
            continue;
        };
        for entry in entries.flatten() {
            if results.len() >= cap {
                break;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            let os_name = entry.file_name();
            let Some(name) = os_name.to_str() else {
                continue;
            };

            if ft.is_dir() {
                if should_skip_dir_name(name) {
                    continue;
                }
                let next_rel = if rel_prefix.is_empty() {
                    name.to_string()
                } else {
                    format!("{rel_prefix}/{name}")
                };
                stack.push((entry.path(), next_rel));
                continue;
            }
            if !ft.is_file() {
                continue;
            }

            let path = entry.path();
            if let Ok(meta) = entry.metadata() {
                if meta.len() == 0 || meta.len() > 2 * 1024 * 1024 {
                    continue;
                }
            }

            read_buf.clear();
            let Ok(mut f) = File::open(&path) else {
                continue;
            };
            if f.read_to_end(&mut read_buf).is_err() {
                continue;
            }

            // Fast SIMD NUL-byte binary check
            if memchr(0, &read_buf[..read_buf.len().min(512)]).is_some() {
                continue;
            }

            if !re.is_match(&read_buf) {
                continue;
            }

            let rel = if rel_prefix.is_empty() {
                name.to_string()
            } else {
                format!("{rel_prefix}/{name}")
            };

            let mut prev_off = 0usize;
            let mut prev_line = 1u64;
            let mut last_emitted = 0u64;

            for m in re.find_iter(&read_buf) {
                if results.len() >= cap {
                    break;
                }
                let pos = m.start();
                let mut scan = prev_off;
                while let Some(nl) = memchr(b'\n', &read_buf[scan..pos]) {
                    prev_line += 1;
                    scan += nl + 1;
                }
                prev_off = pos;

                if prev_line == last_emitted {
                    continue;
                }
                last_emitted = prev_line;

                let line_start = memrchr(b'\n', &read_buf[..pos]).map(|i| i + 1).unwrap_or(0);
                let line_end = memchr(b'\n', &read_buf[pos..])
                    .map(|i| pos + i)
                    .unwrap_or(read_buf.len());
                let mut line_bytes = &read_buf[line_start..line_end];
                if line_bytes.ends_with(b"\r") {
                    line_bytes = &line_bytes[..line_bytes.len() - 1];
                }
                results.push(GrepMatch {
                    path: rel.clone(),
                    line: prev_line,
                    text: String::from_utf8_lossy(line_bytes).into_owned(),
                });
            }
        }
    }

    Ok(results)
}

/// Fast zero-glob-overhead workspace file discovery using direct `read_dir`.
pub fn find_workspace(_fs: FsCap, root: &str, needle: &str, limit: usize) -> Vec<String> {
    let cap = if limit == 0 { 10_000 } else { limit };
    let mut out = Vec::with_capacity(cap.min(256));
    let mut stack: Vec<(PathBuf, String)> = vec![(PathBuf::from(root), String::new())];

    while let Some((dir_path, rel_prefix)) = stack.pop() {
        if out.len() >= cap {
            break;
        }
        let Ok(entries) = fs::read_dir(&dir_path) else {
            continue;
        };
        for entry in entries.flatten() {
            if out.len() >= cap {
                break;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            let os_name = entry.file_name();
            let Some(name) = os_name.to_str() else {
                continue;
            };
            if ft.is_dir() {
                if should_skip_dir_name(name) {
                    continue;
                }
                let next_rel = if rel_prefix.is_empty() {
                    name.to_string()
                } else {
                    format!("{rel_prefix}/{name}")
                };
                stack.push((entry.path(), next_rel));
            } else if ft.is_file() {
                let rel = if rel_prefix.is_empty() {
                    name.to_string()
                } else {
                    format!("{rel_prefix}/{name}")
                };
                if needle.is_empty() || rel.contains(needle) {
                    out.push(rel);
                }
            }
        }
    }
    out
}
