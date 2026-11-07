//! CC-11: hook matching, validation and the trust gate.
use harness_core::hooks::{HookEvent, HookSpec, HooksConfig, validate};
use serde_json::json;

fn spec(matcher: Option<&str>, command: &[&str]) -> HookSpec {
    HookSpec {
        matcher: matcher.map(str::to_owned),
        command: command.iter().map(|s| (*s).to_owned()).collect(),
        timeout_seconds: None,
    }
}

#[test]
fn matcher_is_anchored_alternation() {
    let s = spec(Some("Edit|Write"), &["fmt"]);
    assert!(s.matches(Some("Edit")) && s.matches(Some("Write")));
    assert!(!s.matches(Some("MultiEdit")) && !s.matches(Some("Bash")));
    assert!(spec(Some("*"), &["x"]).matches(Some("Bash")));
    assert!(spec(None, &["x"]).matches(None));
}

#[test]
fn invalid_hooks_are_rejected() {
    let mut config = HooksConfig::new();
    config.insert(HookEvent::PreToolUse, vec![spec(None, &[])]);
    assert!(validate(&config).is_err());
    config.insert(HookEvent::PreToolUse, vec![spec(Some("("), &["x"])]);
    assert!(validate(&config).is_err());
    let mut slow = spec(None, &["x"]);
    slow.timeout_seconds = Some(61);
    config.insert(HookEvent::PreToolUse, vec![slow]);
    assert!(validate(&config).is_err());
    let parsed: HooksConfig =
        serde_json::from_value(json!({"Stop":[{"command":["true"]}]})).unwrap();
    assert!(validate(&parsed).is_ok());
}

#[tokio::test]
async fn hooks_disabled_for_untrusted() {
    let dir = tempfile::tempdir().unwrap();
    let flag = dir.path().join("ran");
    let mut config = HooksConfig::new();
    config.insert(
        HookEvent::SessionStart,
        vec![spec(None, &["touch", flag.to_str().unwrap()])],
    );
    let outcome = harness_runtime::hooks::run(
        &config,
        false,
        HookEvent::SessionStart,
        None,
        json!({}),
        dir.path(),
    )
    .await;
    assert!(outcome.records.is_empty() && outcome.blocked.is_none());
    assert!(
        !flag.exists(),
        "an untrusted project's hook must not execute"
    );
    #[cfg(unix)]
    {
        let outcome = harness_runtime::hooks::run(
            &config,
            true,
            HookEvent::SessionStart,
            None,
            json!({}),
            dir.path(),
        )
        .await;
        assert_eq!(outcome.records.len(), 1);
        assert!(flag.exists());
    }
}

#[test]
fn settings_files_load_hooks_in_precedence_order() {
    let dir = tempfile::tempdir().unwrap();
    let (home, repo) = (dir.path().join("home"), dir.path().join("repo"));
    std::fs::create_dir_all(home.join(".nova")).unwrap();
    std::fs::create_dir_all(repo.join(".nova")).unwrap();
    std::fs::write(
        home.join(".nova/settings.json"),
        json!({"hooks":{"Stop":[{"command":["user"]}]}}).to_string(),
    )
    .unwrap();
    std::fs::write(
        repo.join(".nova/settings.json"),
        json!({"hooks":{"Stop":[{"command":["project"]}]}}).to_string(),
    )
    .unwrap();
    std::fs::write(
        repo.join(".nova/settings.local.json"),
        json!({"hooks":{"Stop":[{"command":["local"]}]}}).to_string(),
    )
    .unwrap();
    let (_, hooks) =
        harness_runtime::permissions::load_settings_with_hooks(Some(&home), &repo).unwrap();
    let order: Vec<_> = hooks[&HookEvent::Stop]
        .iter()
        .map(|s| s.command[0].as_str())
        .collect();
    assert_eq!(order, ["user", "project", "local"]);
    std::fs::write(
        repo.join(".nova/settings.local.json"),
        json!({"hooks":{"Nope":[]}}).to_string(),
    )
    .unwrap();
    assert!(harness_runtime::permissions::load_settings_with_hooks(Some(&home), &repo).is_err());
}
