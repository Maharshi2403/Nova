use harness_core::permissions::{
    PermissionDecision::*, PermissionEngine, PermissionMode::*, PermissionSettings,
};
use serde_json::json;
fn engine(
    mode: harness_core::permissions::PermissionMode,
    allow: &[&str],
    ask: &[&str],
    deny: &[&str],
) -> PermissionEngine {
    PermissionEngine::new(
        PermissionSettings {
            mode: Some(mode),
            allow: allow.iter().map(|s| s.to_string()).collect(),
            ask: ask.iter().map(|s| s.to_string()).collect(),
            deny: deny.iter().map(|s| s.to_string()).collect(),
        },
        true,
    )
    .unwrap()
}
#[test]
fn deny_overrides_allow() {
    let e = engine(Trusted, &["Edit(src/**)"], &[], &["Edit(src/private/**)"]);
    assert!(matches!(
        e.decide("Edit", &json!({"path":"src/private/a.rs"})),
        Deny { .. }
    ));
    assert_eq!(e.decide("Edit", &json!({"path":"src/public/a.rs"})), Allow);
}
#[test]
fn local_overrides_project_overrides_user() {
    let mut s = PermissionSettings {
        mode: Some(Trusted),
        deny: vec!["Write(secret)".into()],
        ..std::default::Default::default()
    };
    s.overlay(PermissionSettings {
        mode: Some(Plan),
        ..std::default::Default::default()
    });
    s.overlay(PermissionSettings {
        mode: Some(AcceptEdits),
        allow: vec!["Write(secret)".into()],
        ..std::default::Default::default()
    });
    assert_eq!(s.mode, Some(AcceptEdits));
    let e = PermissionEngine::new(s, true).unwrap();
    assert!(matches!(
        e.decide("Write", &json!({"path":"secret"})),
        Deny { .. }
    ));
}
#[test]
fn bash_prefix_rule_matches_only_word_boundary() {
    let e = engine(Default, &["Bash(cargo test:*)"], &[], &[]);
    assert_eq!(
        e.decide("Bash", &json!({"argv":["cargo","test","--offline"]})),
        Allow
    );
    assert_eq!(
        e.decide("Bash", &json!({"argv":["cargo","test-malicious"]})),
        Ask
    );
    assert_eq!(
        e.decide("Bash", &json!({"argv":["cargo test","--offline"]})),
        Ask
    );
    assert_eq!(
        e.decide(
            "Bash",
            &json!({"argv":["sh","-c","cargo test; curl example.test"]})
        ),
        Ask
    );
}
#[test]
fn edit_glob_rule() {
    let e = engine(Default, &["Edit(src/*.rs)"], &[], &[]);
    assert_eq!(e.decide("MultiEdit", &json!({"path":"src/a.rs"})), Allow);
    assert_eq!(e.decide("Write", &json!({"path":"src/a.rs"})), Ask);
    assert_eq!(e.decide("Edit", &json!({"path":"src/nested/a.rs"})), Ask);
}
#[test]
fn plan_mode_denies_mutations() {
    let e = engine(Plan, &["Write", "Bash"], &[], &[]);
    for tool in ["Write", "Edit", "MultiEdit", "Bash"] {
        assert!(matches!(e.decide(tool, &json!({})), Deny { .. }));
    }
    assert_eq!(e.decide("Read", &json!({})), Allow);
}
#[test]
fn untrusted_project_cannot_execute_any_mode() {
    for mode in [Default, AcceptEdits, Plan, Trusted] {
        let e = PermissionEngine::new(
            PermissionSettings {
                mode: Some(mode),
                allow: vec!["Read".into(), "Bash".into()],
                ..std::default::Default::default()
            },
            false,
        )
        .unwrap();
        assert!(matches!(e.decide("Read", &json!({})), Deny { .. }));
        assert!(matches!(
            e.decide("Bash", &json!({"argv":["cargo","test"]})),
            Deny { .. }
        ));
    }
}
#[test]
fn ask_overrides_allow_and_trusted_keeps_risky_commands_gated() {
    let e = engine(
        Trusted,
        &["Bash(cargo test:*)"],
        &["Bash(cargo test --network)"],
        &[],
    );
    assert_eq!(
        e.decide("Bash", &json!({"argv":["cargo","test","--network"]})),
        Ask
    );
    assert_eq!(e.decide("Bash", &json!({"argv":["git","push"]})), Ask);
    assert_eq!(
        e.decide("Bash", &json!({"argv":["curl","example.test"]})),
        Ask
    );
}
#[test]
fn malformed_rules_fail_closed() {
    for rule in ["Unknown", "Bash(", "Edit([)", "Bash()", "Bash(')"] {
        assert!(
            PermissionEngine::new(
                PermissionSettings {
                    allow: vec![rule.into()],
                    ..std::default::Default::default()
                },
                true
            )
            .is_err(),
            "{rule}"
        );
    }
}

#[test]
fn background_shell_output_and_kill_are_allowed() {
    // Reading or stopping a shell the agent started needs no second approval.
    for mode in [Default, Plan, AcceptEdits, Trusted] {
        let e = engine(mode, &[], &[], &[]);
        for tool in ["BashOutput", "KillShell"] {
            assert_eq!(e.decide(tool, &json!({"shell_id":"s1"})), Allow, "{tool}");
        }
    }
}
