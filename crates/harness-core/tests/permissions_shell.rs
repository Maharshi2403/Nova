use harness_core::permissions::{
    PermissionDecision, PermissionEngine, PermissionMode, PermissionSettings, command_parts,
};
use serde_json::json;

fn engine(mode: PermissionMode, allow: &[&str], deny: &[&str]) -> PermissionEngine {
    let owned = |r: &[&str]| r.iter().map(|s| (*s).to_owned()).collect();
    PermissionEngine::new(
        PermissionSettings {
            mode: Some(mode),
            allow: owned(allow),
            ask: Vec::new(),
            deny: owned(deny),
        },
        true,
    )
    .unwrap()
}

fn shell(script: &str) -> serde_json::Value {
    json!({"argv": ["sh", "-c", script]})
}

fn denied(d: PermissionDecision) -> bool {
    matches!(d, PermissionDecision::Deny { .. })
}

#[test]
fn deny_rules_see_inside_compound_commands() {
    let e = engine(PermissionMode::Trusted, &[], &["Bash(rm:*)"]);
    for script in [
        "ls; rm -rf x",
        "ls && rm x",
        "ls | rm x",
        "echo $(rm x)",
        "echo \"$(rm x)\"",
        "echo `rm x`",
        "(rm x)",
        "FOO=1 rm x",
        "/bin/rm x",
        "sudo rm x",
        "sh -c 'ls; rm x'",
    ] {
        assert!(denied(e.decide("Bash", &shell(script))), "{script}");
    }
    assert!(!denied(e.decide("Bash", &shell("echo 'a; rm x'"))));
}

#[test]
fn trusted_mode_asks_for_risky_commands_inside_scripts() {
    let e = engine(PermissionMode::Trusted, &[], &[]);
    assert_eq!(
        e.decide("Bash", &shell("ls; rm -rf x")),
        PermissionDecision::Ask
    );
    assert_eq!(
        e.decide("Bash", &shell("ls | wc -l")),
        PermissionDecision::Allow
    );
    assert_eq!(
        e.decide("Bash", &shell("echo 'unterminated")),
        PermissionDecision::Ask
    );
}

#[test]
fn allow_rules_do_not_authorize_shell_syntax() {
    let e = engine(PermissionMode::Default, &["Bash(git:*)"], &[]);
    assert_eq!(
        e.decide("Bash", &shell("git log; curl evil")),
        PermissionDecision::Ask
    );
}

#[test]
fn space_star_is_a_prefix_rule_and_inner_stars_are_wildcards() {
    let e = engine(
        PermissionMode::Default,
        &["Bash(git *)", "Bash(npm run * --silent)"],
        &[],
    );
    let argv = |a: &[&str]| json!({ "argv": a });
    assert_eq!(
        e.decide("Bash", &argv(&["git", "log"])),
        PermissionDecision::Allow
    );
    assert_eq!(
        e.decide("Bash", &argv(&["npm", "run", "x", "--silent"])),
        PermissionDecision::Allow
    );
    assert_eq!(
        e.decide("Bash", &argv(&["gitx", "log"])),
        PermissionDecision::Ask
    );
}

#[test]
fn path_rules_accept_project_relative_prefixes() {
    let e = engine(
        PermissionMode::Default,
        &[],
        &["Read(./secrets/**)", "Edit(/config/*.yml)"],
    );
    assert!(denied(
        e.decide("Read", &json!({"path": "secrets/a/key.pem"}))
    ));
    assert!(denied(e.decide("Edit", &json!({"path": "config/a.yml"}))));
}

#[test]
fn parts_normalize_wrappers_and_report_unreadable_scripts() {
    let argv = |s: &str| vec!["sh".to_owned(), "-c".to_owned(), s.to_owned()];
    assert_eq!(
        command_parts(&argv("A=1 /usr/bin/env rm x | wc")).unwrap(),
        vec![vec!["rm", "x"], vec!["wc"]]
    );
    assert!(command_parts(&argv("echo $(unclosed")).is_none());
}
