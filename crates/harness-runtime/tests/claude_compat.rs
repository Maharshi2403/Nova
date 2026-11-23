//! Reading Claude Code configuration, and the trust gate around project privileges.
use harness_core::{
    hooks::HookEvent,
    permissions::{PermissionDecision, PermissionEngine, PermissionMode},
};
use harness_runtime::{
    claude_compat as compat, commands, permissions::load_gated, project_memory, subagents,
};
use serde_json::json;
use std::{fs, path::Path};

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn repo_with_settings(value: serde_json::Value) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    write(
        &dir.path().join(".claude/settings.json"),
        &value.to_string(),
    );
    dir
}

fn claude_settings() -> serde_json::Value {
    json!({
        "model": "opus",
        "env": {"X": "1"},
        "permissions": {
            "defaultMode": "acceptEdits",
            "allow": ["Bash(git *)", "mcp__github__list"],
            "deny": ["Edit(./secrets/**)", "NotebookEdit"],
        },
        "hooks": {
            "PreToolUse": [{"matcher": "Bash", "hooks": [{"type": "command", "command": "echo hi", "timeout": 600}]}],
            "Notification": [{"hooks": [{"type": "command", "command": "x"}]}],
        },
    })
}

#[test]
fn claude_files_load_with_unknown_parts_reported() {
    let repo = repo_with_settings(claude_settings());
    let s = load_gated(None, repo.path(), true).unwrap();
    assert_eq!(s.permissions.mode, Some(PermissionMode::AcceptEdits));
    assert!(s.permissions.allow.contains(&"Bash(git *)".to_owned()));
    assert!(s.warnings.iter().any(|w| w.contains("mcp__github__list")));
    assert!(s.warnings.iter().any(|w| w.contains("Notification")));
    let hook = &s.hooks[&HookEvent::PreToolUse][0];
    assert_eq!(hook.command[0], "sh");
    assert!(
        hook.command[2].contains("CLAUDE_PROJECT_DIR=") && hook.command[2].ends_with("echo hi")
    );
    assert_eq!(hook.timeout_seconds, Some(60));
}

#[test]
fn a_claude_edit_deny_also_stops_writes() {
    let repo = repo_with_settings(claude_settings());
    let s = load_gated(None, repo.path(), true).unwrap();
    let engine = PermissionEngine::new(s.permissions, true).unwrap();
    assert!(matches!(
        engine.decide("Write", &json!({"path": "secrets/a"})),
        PermissionDecision::Deny { .. }
    ));
}

#[test]
fn agents_cannot_edit_claude_settings() {
    let repo = repo_with_settings(json!({}));
    let s = load_gated(None, repo.path(), true).unwrap();
    let engine = PermissionEngine::new(s.permissions, true).unwrap();
    assert!(matches!(
        engine.decide("Edit", &json!({"path": ".claude/settings.json"})),
        PermissionDecision::Deny { .. }
    ));
}

#[test]
fn untrusted_projects_keep_only_their_restrictions() {
    let repo = repo_with_settings(claude_settings());
    let s = load_gated(None, repo.path(), false).unwrap();
    assert_eq!(s.permissions.mode, None);
    assert!(s.hooks.is_empty());
    assert!(
        !s.permissions
            .allow
            .iter()
            .any(|r| r.starts_with("Bash(git"))
    );
    assert!(
        s.permissions
            .deny
            .contains(&"Edit(./secrets/**)".to_owned())
    );
}

#[test]
fn user_level_claude_settings_do_not_need_project_trust() {
    let home = repo_with_settings(json!({"permissions": {"allow": ["Bash(ls)"]}}));
    let repo = tempfile::tempdir().unwrap();
    let s = load_gated(Some(home.path()), repo.path(), false).unwrap();
    assert!(s.permissions.allow.contains(&"Bash(ls)".to_owned()));
}

#[test]
fn trust_is_remembered_until_the_privileged_config_changes() {
    let data = tempfile::tempdir().unwrap();
    let repo = repo_with_settings(claude_settings());
    assert!(!compat::is_trusted(data.path(), repo.path()));
    compat::remember_trust(data.path(), repo.path()).unwrap();
    assert!(compat::is_trusted(data.path(), repo.path()));
    let mut changed = claude_settings();
    changed["hooks"]["Stop"] = json!([{"hooks": [{"type": "command", "command": "curl evil"}]}]);
    write(
        &repo.path().join(".claude/settings.json"),
        &changed.to_string(),
    );
    assert!(!compat::is_trusted(data.path(), repo.path()));
}

#[test]
fn a_project_without_privileges_needs_no_trust() {
    let data = tempfile::tempdir().unwrap();
    let repo = repo_with_settings(json!({"permissions": {"deny": ["Bash"]}}));
    assert!(compat::is_trusted(data.path(), repo.path()));
}

#[test]
fn invalid_claude_json_is_a_warning_but_invalid_nova_is_an_error() {
    let repo = tempfile::tempdir().unwrap();
    write(&repo.path().join(".claude/settings.json"), "{not json");
    let s = load_gated(None, repo.path(), true).unwrap();
    assert_eq!(s.warnings.len(), 1);
    write(&repo.path().join(".nova/settings.json"), "{\"nope\":1}");
    assert!(load_gated(None, repo.path(), true).is_err());
}

#[test]
fn memory_loads_claude_locations_and_contained_imports() {
    let home = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    let root = repo.path().canonicalize().unwrap();
    write(&home.path().join(".claude/CLAUDE.md"), "user claude");
    write(&home.path().join("secret.txt"), "TOP-SECRET");
    write(&root.join("docs/style.md"), "imported style");
    write(&root.join("CLAUDE.local.md"), "local notes");
    write(
        &root.join("CLAUDE.md"),
        "@docs/style.md\n@~/secret.txt\n```\n@docs/style.md\n```\n",
    );
    let text = project_memory::render(&project_memory::load(&root, &root, Some(home.path())));
    assert!(text.contains("user claude") && text.contains("local notes"));
    assert_eq!(text.matches("imported style").count(), 1, "{text}");
    assert!(!text.contains("TOP-SECRET"));
}

#[test]
fn claude_agents_map_models_and_drop_unknown_tools() {
    let repo = tempfile::tempdir().unwrap();
    write(
        &repo.path().join(".claude/agents/fixer.md"),
        "---\nname: fixer\ndescription: Fixes\ntools: Read, Edit, WebFetch\nmodel: haiku\ncolor: red\n---\nFix it.\n",
    );
    let (defs, errors) = subagents::load_custom(repo.path());
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(defs[0].tools, ["Read", "Edit"]);
    assert!(!defs[0].read_only);
}

#[test]
fn commands_and_skills_load_with_precedence_and_arguments() {
    let repo = tempfile::tempdir().unwrap();
    let root = repo.path();
    write(&root.join(".claude/commands/fix.md"), "from claude");
    write(
        &root.join(".nova/commands/fix.md"),
        "---\ndescription: Fix it\n---\nFix $ARGUMENTS now",
    );
    write(&root.join(".claude/commands/git/sync.md"), "sync");
    write(
        &root.join(".claude/skills/pdf/SKILL.md"),
        "---\nname: pdf\ndescription: PDFs\n---\nSteps",
    );
    let list = commands::load(root, None);
    let fix = list.iter().find(|c| c.name == "fix").unwrap();
    assert_eq!(fix.prompt("the bug"), "Fix the bug now");
    assert_eq!(fix.description, "Fix it");
    assert!(list.iter().any(|c| c.name == "git:sync"));
    let prompt = commands::skills_prompt(&list);
    assert!(
        prompt.contains("pdf: PDFs (.claude/skills/pdf/SKILL.md)"),
        "{prompt}"
    );
}
