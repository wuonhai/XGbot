use std::fs;
use std::path::Path;

use pi_session::{
    find_skill, format_skills_for_prompt, load_skills, load_skills_from_dir, read_skill_body,
    DiagnosticKind, LoadSkillsOptions, Skill,
};
use tempfile::tempdir;

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

#[test]
fn load_skills_from_dir_parses_valid_and_nested_skills() {
    let dir = tempdir().unwrap();

    write_file(
        &dir.path().join("valid-skill/SKILL.md"),
        "---\nname: valid-skill\ndescription: A valid skill for testing.\n---\n\n# Valid Skill\nRun step 1.\n",
    );
    write_file(
        &dir.path().join("nested/sub/child-skill/SKILL.md"),
        "---\nname: child-skill\ndescription: |\n  Line one of description.\n  Line two of description.\n---\nBody text.\n",
    );
    // Root skill preferred over nested SKILL.md inside it
    write_file(
        &dir.path().join("root-wins/SKILL.md"),
        "---\nname: root-wins\ndescription: Root skill wins.\n---\nRoot body.\n",
    );
    write_file(
        &dir.path().join("root-wins/inner/SKILL.md"),
        "---\nname: inner-ignored\ndescription: Should not be scanned.\n---\nInner.\n",
    );
    // Direct root .md file
    write_file(
        &dir.path().join("quick-tip.md"),
        "---\nname: quick-tip\ndescription: Root markdown skill.\n---\nTip body.\n",
    );
    // Ignored directories: .git, node_modules, target
    write_file(
        &dir.path().join(".git/hidden/SKILL.md"),
        "---\nname: hidden-git\ndescription: Must be ignored.\n---\n",
    );
    write_file(
        &dir.path().join("node_modules/pkg/SKILL.md"),
        "---\nname: nm-skill\ndescription: Must be ignored.\n---\n",
    );
    write_file(
        &dir.path().join("target/debug/SKILL.md"),
        "---\nname: target-skill\ndescription: Must be ignored.\n---\n",
    );

    let res = load_skills_from_dir(dir.path(), "project");
    let names: Vec<&str> = res.skills.iter().map(|s| s.name.as_str()).collect();
    assert!(names.contains(&"valid-skill"));
    assert!(names.contains(&"child-skill"));
    assert!(names.contains(&"root-wins"));
    assert!(names.contains(&"quick-tip"));
    assert!(!names.contains(&"inner-ignored"));
    assert!(!names.contains(&"hidden-git"));
    assert!(!names.contains(&"nm-skill"));
    assert!(!names.contains(&"target-skill"));
    assert!(res.diagnostics.is_empty(), "diagnostics: {:?}", res.diagnostics);

    let child = find_skill(&res.skills, "child-skill").unwrap();
    assert!(child.description.contains("Line one"));
    assert!(child.description.contains("Line two"));
    assert_eq!(child.source, "project");
    assert!(!child.disable_model_invocation);

    let body = read_skill_body(find_skill(&res.skills, "valid-skill").unwrap()).unwrap();
    assert_eq!(body, "# Valid Skill\nRun step 1.");
}

#[test]
fn validation_rules_emit_expected_diagnostics() {
    let dir = tempdir().unwrap();

    // Missing description -> Error + skipped
    write_file(
        &dir.path().join("missing-desc/SKILL.md"),
        "---\nname: missing-desc\n---\nNo description here.\n",
    );
    // Invalid chars -> Warning, still loaded
    write_file(
        &dir.path().join("Bad_Name/SKILL.md"),
        "---\nname: Bad_Name\ndescription: Invalid chars in name.\n---\n",
    );
    // Consecutive hyphens -> Warning, still loaded
    write_file(
        &dir.path().join("bad--name/SKILL.md"),
        "---\nname: bad--name\ndescription: Double hyphen.\n---\n",
    );
    // Name > 64 chars -> Warning, still loaded
    let long_name = "a".repeat(65);
    write_file(
        &dir.path().join(format!("{long_name}/SKILL.md")),
        &format!("---\nname: {long_name}\ndescription: Too long name.\n---\n"),
    );
    // Name does not match parent dir -> Warning, still loaded
    write_file(
        &dir.path().join("parent-folder/SKILL.md"),
        "---\nname: other-name\ndescription: Mismatched parent dir.\n---\n",
    );

    let res = load_skills_from_dir(dir.path(), "test");
    assert!(find_skill(&res.skills, "missing-desc").is_none());
    assert!(res
        .diagnostics
        .iter()
        .any(|d| d.kind == DiagnosticKind::Error && d.message.contains("description")));

    assert!(find_skill(&res.skills, "Bad_Name").is_some());
    assert!(res
        .diagnostics
        .iter()
        .any(|d| d.kind == DiagnosticKind::Warning && d.message.contains("invalid characters")));

    assert!(find_skill(&res.skills, "bad--name").is_some());
    assert!(res
        .diagnostics
        .iter()
        .any(|d| d.kind == DiagnosticKind::Warning && d.message.contains("consecutive hyphens")));

    assert!(find_skill(&res.skills, &long_name).is_some());
    assert!(res
        .diagnostics
        .iter()
        .any(|d| d.kind == DiagnosticKind::Warning && d.message.contains("64 characters")));

    assert!(find_skill(&res.skills, "other-name").is_some());
    assert!(res
        .diagnostics
        .iter()
        .any(|d| d.kind == DiagnosticKind::Warning && d.message.contains("parent directory")));
}

#[test]
fn disable_model_invocation_excluded_from_prompt_but_findable_and_readable() {
    let dir = tempdir().unwrap();
    write_file(
        &dir.path().join("visible/SKILL.md"),
        "---\nname: visible\ndescription: A <visible> & \"quoted\" skill.\n---\nVisible instructions.\n",
    );
    write_file(
        &dir.path().join("manual-only/SKILL.md"),
        "---\nname: manual-only\ndescription: Only for explicit /skill:manual-only.\ndisable-model-invocation: true\n---\nSecret manual instructions.\n",
    );

    let res = load_skills_from_dir(dir.path(), "test");
    assert_eq!(res.skills.len(), 2);

    let manual = find_skill(&res.skills, "manual-only").unwrap();
    assert!(manual.disable_model_invocation);
    assert_eq!(
        read_skill_body(manual).unwrap(),
        "Secret manual instructions."
    );

    let xml = format_skills_for_prompt(&res.skills);
    assert!(xml.contains("<available_skills>"));
    assert!(xml.contains("</available_skills>"));
    assert!(xml.contains("<name>visible</name>"));
    assert!(xml.contains("&lt;visible&gt; &amp; &quot;quoted&quot;"));
    assert!(!xml.contains("manual-only"));

    // When all skills disable model invocation, prompt block is empty
    let only_hidden: Vec<Skill> = vec![manual.clone()];
    assert_eq!(format_skills_for_prompt(&only_hidden), "");
    assert_eq!(format_skills_for_prompt(&[]), "");
}

#[test]
fn load_skills_deduplicates_collisions_and_keeps_first_winner() {
    let root = tempdir().unwrap();
    let agent_dir = root.path().join("agent");
    let project_dir = root.path().join("project");

    // User skill (loaded first)
    write_file(
        &agent_dir.join("skills/calendar/SKILL.md"),
        "---\nname: calendar\ndescription: User calendar skill.\n---\nUser body.\n",
    );
    // Project skill with same name (collides!)
    write_file(
        &project_dir.join(".pi/skills/calendar/SKILL.md"),
        "---\nname: calendar\ndescription: Project calendar skill.\n---\nProject body.\n",
    );
    // Project unique skill
    write_file(
        &project_dir.join(".pi/skills/finance/SKILL.md"),
        "---\nname: finance\ndescription: Finance helper.\n---\nFinance body.\n",
    );

    let res = load_skills(&LoadSkillsOptions {
        cwd: project_dir.clone(),
        agent_dir: Some(agent_dir.clone()),
        skill_paths: vec![root.path().join("non-existent-skill-dir")],
        include_defaults: true,
    });

    assert_eq!(res.skills.len(), 2);
    let cal = find_skill(&res.skills, "calendar").unwrap();
    assert_eq!(cal.source, "user");
    assert_eq!(cal.description, "User calendar skill.");

    assert!(res
        .diagnostics
        .iter()
        .any(|d| d.kind == DiagnosticKind::Collision && d.message.contains("calendar")));
    assert!(res
        .diagnostics
        .iter()
        .any(|d| d.kind == DiagnosticKind::Warning && d.message.contains("does not exist")));
}

#[test]
fn invalid_yaml_and_gitignore_are_handled_gracefully() {
    let dir = tempdir().unwrap();
    write_file(&dir.path().join(".gitignore"), "ignored-dir/\n");
    write_file(
        &dir.path().join("ignored-dir/SKILL.md"),
        "---\nname: ignored-dir\ndescription: Should be ignored by .gitignore.\n---\n",
    );
    write_file(
        &dir.path().join("bad-yaml/SKILL.md"),
        "---\nnot a valid yaml line without colon\n---\nBody.\n",
    );
    write_file(
        &dir.path().join("-edge-/SKILL.md"),
        "---\nname: -edge-\ndescription: Leading and trailing hyphen.\n---\n",
    );

    let res = load_skills_from_dir(dir.path(), "project");
    assert!(find_skill(&res.skills, "ignored-dir").is_none());
    assert!(find_skill(&res.skills, "bad-yaml").is_none());
    assert!(res
        .diagnostics
        .iter()
        .any(|d| d.kind == DiagnosticKind::Error && d.message.contains("at line")));
    assert!(find_skill(&res.skills, "-edge-").is_some());
    assert!(res
        .diagnostics
        .iter()
        .any(|d| d.kind == DiagnosticKind::Warning && d.message.contains("start or end with a hyphen")));
}

#[test]
fn load_skills_discovers_xgbot_and_project_skills_directories_by_default() {
    let root = tempdir().unwrap();
    write_file(
        &root.path().join(".xgbot/skills/custom-ops/SKILL.md"),
        "---\nname: custom-ops\ndescription: Workspace .xgbot skill.\n---\nBody.\n",
    );
    write_file(
        &root.path().join("skills/finance-bookkeeping/SKILL.md"),
        "---\nname: finance-bookkeeping\ndescription: Project skills dir bookkeeping skill.\n---\nBody.\n",
    );

    let res = load_skills(&LoadSkillsOptions {
        cwd: root.path().to_path_buf(),
        agent_dir: None,
        skill_paths: Vec::new(),
        include_defaults: true,
    });

    assert!(find_skill(&res.skills, "custom-ops").is_some());
    assert!(find_skill(&res.skills, "finance-bookkeeping").is_some());
    assert_eq!(res.skills.len(), 2);
}
