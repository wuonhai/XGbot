//! Pi `SKILL.md` discovery, YAML frontmatter parsing, validation, and `<available_skills>` prompt formatting.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::SessionError;

pub const MAX_NAME_LENGTH: usize = 64;
pub const MAX_DESCRIPTION_LENGTH: usize = 1024;
const IGNORE_FILE_NAMES: &[&str] = &[".gitignore", ".ignore", ".fdignore"];
const SKIPPED_DIRS: &[&str] = &[".git", "node_modules", "target"];

/// A discovered Pi skill parsed from `SKILL.md` (or a root `.md` skill file).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub file_path: PathBuf,
    pub base_dir: PathBuf,
    pub source: String,
    pub disable_model_invocation: bool,
}

/// Diagnostic severity emitted during skill discovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DiagnosticKind {
    Warning,
    Error,
    Collision,
}

/// Validation or collision diagnostic emitted while loading skills.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillDiagnostic {
    pub kind: DiagnosticKind,
    pub message: String,
    pub path: PathBuf,
}

/// Combined result of loading skills from one or more locations.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LoadSkillsResult {
    pub skills: Vec<Skill>,
    pub diagnostics: Vec<SkillDiagnostic>,
}

/// Options for [`load_skills`].
#[derive(Debug, Clone, Default)]
pub struct LoadSkillsOptions {
    pub cwd: PathBuf,
    pub agent_dir: Option<PathBuf>,
    pub skill_paths: Vec<PathBuf>,
    pub include_defaults: bool,
}

fn strip_bom(content: &str) -> &str {
    content.strip_prefix('\u{feff}').unwrap_or(content)
}

fn parse_scalar(raw: &str) -> Result<Value, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "~" || trimmed == "null" {
        return Ok(Value::Null);
    }
    if trimmed == "true" {
        return Ok(Value::Bool(true));
    }
    if trimmed == "false" {
        return Ok(Value::Bool(false));
    }
    if trimmed.starts_with('"') {
        if !trimmed.ends_with('"') || trimmed.len() < 2 {
            return Err("unterminated double-quoted string".to_string());
        }
        return serde_json::from_str::<String>(trimmed)
            .map(Value::String)
            .map_err(|e| format!("invalid double-quoted string: {e}"));
    }
    if trimmed.starts_with('\'') {
        if !trimmed.ends_with('\'') || trimmed.len() < 2 {
            return Err("unterminated single-quoted string".to_string());
        }
        let inner = &trimmed[1..trimmed.len() - 1];
        return Ok(Value::String(inner.replace("''", "'")));
    }
    if let Ok(n) = trimmed.parse::<i64>() {
        return Ok(Value::Number(n.into()));
    }
    Ok(Value::String(trimmed.to_string()))
}

/// Parse YAML frontmatter (`--- ... ---`) and markdown body from a skill file.
pub fn parse_frontmatter(content: &str) -> Result<(HashMap<String, Value>, String), String> {
    let normalized = strip_bom(content).replace("\r\n", "\n").replace('\r', "\n");

    let Some(rest) = normalized.strip_prefix("---") else {
        return Ok((HashMap::new(), normalized.trim().to_string()));
    };

    // Opening fence must be followed by a newline (optionally with trailing spaces)
    let Some(first_nl) = rest.find('\n') else {
        return Ok((HashMap::new(), normalized.trim().to_string()));
    };
    if !rest[..first_nl].trim().is_empty() {
        return Ok((HashMap::new(), normalized.trim().to_string()));
    }

    let after_open = &rest[first_nl + 1..];
    let mut yaml_lines: Vec<&str> = Vec::new();
    let mut closing_byte_offset: Option<usize> = None;
    let mut offset = 0usize;

    for line in after_open.split_inclusive('\n') {
        let stripped = line.trim_end_matches('\n');
        if stripped.trim() == "---" {
            closing_byte_offset = Some(offset + line.len());
            break;
        }
        yaml_lines.push(stripped);
        offset += line.len();
    }

    let Some(body_start) = closing_byte_offset else {
        return Ok((HashMap::new(), normalized.trim().to_string()));
    };

    let body = after_open[body_start..].trim().to_string();
    let mut map = HashMap::new();
    let mut i = 0usize;

    while i < yaml_lines.len() {
        let line = yaml_lines[i];
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            i += 1;
            continue;
        }

        // Top-level YAML frontmatter entries must not be indented unexpectedly
        let indent = line.len() - line.trim_start_matches(' ').len();
        if indent > 0 {
            return Err(format!("unexpected indentation at line {}", i + 2));
        }

        let Some(colon_pos) = line.find(':') else {
            return Err(format!("invalid YAML mapping entry at line {}", i + 2));
        };

        let key = line[..colon_pos].trim();
        if key.is_empty() {
            return Err(format!("empty YAML key at line {}", i + 2));
        }
        let val_part = line[colon_pos + 1..].trim();

        // Handle block scalars (|, |-, |+, >, >-, >+)
        if matches!(val_part, "|" | "|-" | "|+" | ">" | ">-" | ">+") {
            let folded = val_part.starts_with('>');
            let chomp_strip = val_part.ends_with('-');
            let mut block_lines: Vec<String> = Vec::new();
            let mut block_indent: Option<usize> = None;
            i += 1;
            while i < yaml_lines.len() {
                let bl = yaml_lines[i];
                if bl.trim().is_empty() {
                    block_lines.push(String::new());
                    i += 1;
                    continue;
                }
                let ind = bl.len() - bl.trim_start_matches(' ').len();
                if ind == 0 {
                    break;
                }
                let bi = *block_indent.get_or_insert(ind);
                let cut = bi.min(ind);
                block_lines.push(bl[cut..].to_string());
                i += 1;
            }
            while block_lines.last().is_some_and(|l| l.is_empty()) {
                block_lines.pop();
            }
            let mut text = if folded {
                block_lines.join(" ")
            } else {
                block_lines.join("\n")
            };
            if !chomp_strip && !text.is_empty() && !folded {
                text.push('\n');
            }
            map.insert(key.to_string(), Value::String(text));
            continue;
        }

        // Handle empty value followed by nested YAML block (sequence or nested mapping -> store as string/skip cleanly)
        if val_part.is_empty() {
            let mut nested = Vec::new();
            i += 1;
            while i < yaml_lines.len() {
                let nl = yaml_lines[i];
                if nl.trim().is_empty() {
                    i += 1;
                    continue;
                }
                let ind = nl.len() - nl.trim_start_matches(' ').len();
                if ind == 0 {
                    break;
                }
                nested.push(nl.trim().to_string());
                i += 1;
            }
            if nested.is_empty() {
                map.insert(key.to_string(), Value::Null);
            } else {
                map.insert(
                    key.to_string(),
                    Value::Array(nested.into_iter().map(Value::String).collect()),
                );
            }
            continue;
        }

        let value = parse_scalar(val_part).map_err(|e| format!("{e} at line {}", i + 2))?;
        map.insert(key.to_string(), value);
        i += 1;
    }

    Ok((map, body))
}

fn validate_name(name: &str, parent_dir_name: Option<&str>, is_declared_skill: bool) -> Vec<String> {
    let mut warnings = Vec::new();
    if name.len() > MAX_NAME_LENGTH {
        warnings.push(format!(
            "name exceeds {MAX_NAME_LENGTH} characters ({})",
            name.len()
        ));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        warnings.push(
            "name contains invalid characters (must be lowercase a-z, 0-9, hyphens only)"
                .to_string(),
        );
    }
    if name.starts_with('-') || name.ends_with('-') {
        warnings.push("name must not start or end with a hyphen".to_string());
    }
    if name.contains("--") {
        warnings.push("name must not contain consecutive hyphens".to_string());
    }
    if is_declared_skill {
        if let Some(parent) = parent_dir_name {
            if name != parent {
                warnings.push(format!(
                    "name \"{name}\" does not match parent directory \"{parent}\""
                ));
            }
        }
    }
    warnings
}

fn load_skill_from_file(file_path: &Path, source: &str) -> (Option<Skill>, Vec<SkillDiagnostic>) {
    let mut diagnostics = Vec::new();
    let is_declared_skill = file_path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n == "SKILL.md");

    let raw = match fs::read_to_string(file_path) {
        Ok(s) => s,
        Err(e) => {
            diagnostics.push(SkillDiagnostic {
                kind: DiagnosticKind::Warning,
                message: format!("failed to read skill file: {e}"),
                path: file_path.to_path_buf(),
            });
            return (None, diagnostics);
        }
    };

    let (frontmatter, _body) = match parse_frontmatter(&raw) {
        Ok(parsed) => parsed,
        Err(err) => {
            if is_declared_skill {
                diagnostics.push(SkillDiagnostic {
                    kind: DiagnosticKind::Error,
                    message: err,
                    path: file_path.to_path_buf(),
                });
            }
            return (None, diagnostics);
        }
    };

    let description = frontmatter
        .get("description")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    if description.is_none() {
        if is_declared_skill {
            diagnostics.push(SkillDiagnostic {
                kind: DiagnosticKind::Error,
                message: "description is required".to_string(),
                path: file_path.to_path_buf(),
            });
        }
        return (None, diagnostics);
    }

    let description = description.expect("checked above");
    if description.len() > MAX_DESCRIPTION_LENGTH {
        diagnostics.push(SkillDiagnostic {
            kind: DiagnosticKind::Warning,
            message: format!(
                "description exceeds {MAX_DESCRIPTION_LENGTH} characters ({})",
                description.len()
            ),
            path: file_path.to_path_buf(),
        });
    }

    let base_dir = file_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let parent_dir_name = base_dir
        .file_name()
        .and_then(|n| n.to_str())
        .map(ToString::to_string);

    let fallback_name = if is_declared_skill {
        parent_dir_name.clone().unwrap_or_default()
    } else {
        file_path
            .file_stem()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_string()
    };

    let name = frontmatter
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or(fallback_name);

    for warn in validate_name(&name, parent_dir_name.as_deref(), is_declared_skill) {
        diagnostics.push(SkillDiagnostic {
            kind: DiagnosticKind::Warning,
            message: warn,
            path: file_path.to_path_buf(),
        });
    }

    let disable_model_invocation = frontmatter
        .get("disable-model-invocation")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let skill = Skill {
        name,
        description,
        file_path: file_path.to_path_buf(),
        base_dir,
        source: source.to_string(),
        disable_model_invocation,
    };

    (Some(skill), diagnostics)
}

fn build_dir_gitignore(dir: &Path) -> Option<Gitignore> {
    let mut builder = GitignoreBuilder::new(dir);
    let mut added = false;
    for name in IGNORE_FILE_NAMES {
        let p = dir.join(name);
        if p.is_file() {
            let _ = builder.add(&p);
            added = true;
        }
    }
    if added {
        builder.build().ok()
    } else {
        None
    }
}

fn is_ignored_by_stack(ignores: &[Gitignore], path: &Path, is_dir: bool) -> bool {
    for ig in ignores.iter().rev() {
        let m = ig.matched_path_or_any_parents(path, is_dir);
        if m.is_ignore() {
            return true;
        }
        if m.is_whitelist() {
            return false;
        }
    }
    false
}

fn scan_skills_dir(
    dir: &Path,
    source: &str,
    include_root_files: bool,
    ignores: &mut Vec<Gitignore>,
    out: &mut LoadSkillsResult,
) {
    if !dir.exists() || !dir.is_dir() {
        return;
    }

    let pushed_ig = if let Some(ig) = build_dir_gitignore(dir) {
        ignores.push(ig);
        true
    } else {
        false
    };

    let Ok(read_dir) = fs::read_dir(dir) else {
        if pushed_ig {
            ignores.pop();
        }
        return;
    };

    let mut entries: Vec<fs::DirEntry> = read_dir.flatten().collect();
    entries.sort_by_key(|e| e.file_name());

    // First pass: check if this directory itself is a skill root (contains SKILL.md)
    for entry in &entries {
        if entry.file_name() == "SKILL.md" {
            let full_path = entry.path();
            if full_path.is_file() && !is_ignored_by_stack(ignores, &full_path, false) {
                let (skill, diags) = load_skill_from_file(&full_path, source);
                if let Some(s) = skill {
                    out.skills.push(s);
                }
                out.diagnostics.extend(diags);
                if pushed_ig {
                    ignores.pop();
                }
                return;
            }
        }
    }

    // Second pass: recurse into subdirectories and optionally load direct root *.md files
    for entry in entries {
        let name_os = entry.file_name();
        let Some(name) = name_os.to_str() else {
            continue;
        };
        if name.starts_with('.') || SKIPPED_DIRS.contains(&name) {
            continue;
        }

        let full_path = entry.path();
        let is_dir = full_path.is_dir();
        let is_file = full_path.is_file();

        if is_ignored_by_stack(ignores, &full_path, is_dir) {
            continue;
        }

        if is_dir {
            scan_skills_dir(&full_path, source, false, ignores, out);
        } else if is_file && include_root_files && name.ends_with(".md") {
            let (skill, diags) = load_skill_from_file(&full_path, source);
            if let Some(s) = skill {
                out.skills.push(s);
            }
            out.diagnostics.extend(diags);
        }
    }

    if pushed_ig {
        ignores.pop();
    }
}

/// Scan a directory for `SKILL.md` skills (and direct root `.md` files).
pub fn load_skills_from_dir(dir: impl AsRef<Path>, source: impl Into<String>) -> LoadSkillsResult {
    let source = source.into();
    let mut out = LoadSkillsResult::default();
    let mut ignores = Vec::new();
    scan_skills_dir(dir.as_ref(), &source, true, &mut ignores, &mut out);
    out
}

/// Load skills from configured default directories and explicit paths, deduplicating by name.
pub fn load_skills(options: &LoadSkillsOptions) -> LoadSkillsResult {
    let mut by_name: HashMap<String, Skill> = HashMap::new();
    let mut ordered_names: Vec<String> = Vec::new();
    let mut seen_real_paths: HashSet<PathBuf> = HashSet::new();
    let mut diagnostics: Vec<SkillDiagnostic> = Vec::new();
    let mut collision_diagnostics: Vec<SkillDiagnostic> = Vec::new();

    let mut add_result = |res: LoadSkillsResult| {
        diagnostics.extend(res.diagnostics);
        for skill in res.skills {
            let real_path = fs::canonicalize(&skill.file_path).unwrap_or_else(|_| skill.file_path.clone());
            if seen_real_paths.contains(&real_path) {
                continue;
            }
            if let Some(existing) = by_name.get(&skill.name) {
                collision_diagnostics.push(SkillDiagnostic {
                    kind: DiagnosticKind::Collision,
                    message: format!(
                        "name \"{}\" collision: already loaded from {}",
                        skill.name,
                        existing.file_path.display()
                    ),
                    path: skill.file_path,
                });
            } else {
                ordered_names.push(skill.name.clone());
                by_name.insert(skill.name.clone(), skill);
                seen_real_paths.insert(real_path);
            }
        }
    };

    if options.include_defaults {
        if let Some(agent_dir) = &options.agent_dir {
            add_result(load_skills_from_dir(agent_dir.join("skills"), "user"));
        }
        add_result(load_skills_from_dir(
            options.cwd.join(".xgbot").join("skills"),
            "project",
        ));
        add_result(load_skills_from_dir(
            options.cwd.join("skills"),
            "project",
        ));
        add_result(load_skills_from_dir(
            options.cwd.join(".pi").join("skills"),
            "project",
        ));
    }

    for raw_path in &options.skill_paths {
        let resolved = if raw_path.is_absolute() {
            raw_path.clone()
        } else {
            options.cwd.join(raw_path)
        };
        if !resolved.exists() {
            add_result(LoadSkillsResult {
                skills: Vec::new(),
                diagnostics: vec![SkillDiagnostic {
                    kind: DiagnosticKind::Warning,
                    message: "skill path does not exist".to_string(),
                    path: resolved,
                }],
            });
            continue;
        }
        if resolved.is_dir() {
            add_result(load_skills_from_dir(&resolved, "path"));
        } else if resolved.is_file()
            && resolved.extension().and_then(|e| e.to_str()) == Some("md")
        {
            let (skill, diags) = load_skill_from_file(&resolved, "path");
            add_result(LoadSkillsResult {
                skills: skill.into_iter().collect(),
                diagnostics: diags,
            });
        } else {
            add_result(LoadSkillsResult {
                skills: Vec::new(),
                diagnostics: vec![SkillDiagnostic {
                    kind: DiagnosticKind::Warning,
                    message: "skill path is not a markdown file".to_string(),
                    path: resolved,
                }],
            });
        }
    }

    diagnostics.extend(collision_diagnostics);
    let skills = ordered_names
        .into_iter()
        .filter_map(|name| by_name.remove(&name))
        .collect();

    LoadSkillsResult {
        skills,
        diagnostics,
    }
}

fn escape_xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// Format visible skills into Pi's `<available_skills>` XML prompt block, excluding `disable_model_invocation == true`.
pub fn format_skills_for_prompt(skills: &[Skill]) -> String {
    let visible: Vec<&Skill> = skills
        .iter()
        .filter(|s| !s.disable_model_invocation)
        .collect();
    if visible.is_empty() {
        return String::new();
    }

    let mut lines = vec![
        "\n\nThe following skills provide specialized instructions for specific tasks.".to_string(),
        "Use the read tool to load a skill's file when the task matches its description."
            .to_string(),
        "Resolve relative paths against the skill's directory (parent of SKILL.md). Use absolute paths in tool calls.".to_string(),
        String::new(),
        "<available_skills>".to_string(),
    ];

    for skill in visible {
        lines.push("  <skill>".to_string());
        lines.push(format!("    <name>{}</name>", escape_xml(&skill.name)));
        lines.push(format!(
            "    <description>{}</description>",
            escape_xml(&skill.description)
        ));
        lines.push(format!(
            "    <location>{}</location>",
            escape_xml(&skill.file_path.to_string_lossy())
        ));
        lines.push("  </skill>".to_string());
    }

    lines.push("</available_skills>".to_string());
    lines.join("\n")
}

/// Find a skill by exact name (including skills with `disable_model_invocation == true`).
pub fn find_skill<'a>(skills: &'a [Skill], name: &str) -> Option<&'a Skill> {
    skills.iter().find(|s| s.name == name)
}

/// Read a skill's markdown body (stripping YAML frontmatter) for explicit `/skill:<name>` invocation.
pub fn read_skill_body(skill: &Skill) -> Result<String, SessionError> {
    let raw = fs::read_to_string(&skill.file_path)?;
    let (_fm, body) = parse_frontmatter(&raw).map_err(SessionError::Skill)?;
    Ok(body)
}
