//! Browser tool (Ego Lite): safe scripts, URL policy, permissions.
use harness_core::permissions::{
    PermissionDecision, PermissionEngine, PermissionMode, PermissionSettings,
};
use harness_runtime::browser::{Action, domain_of, page_url, script};
use serde_json::json;
use std::path::Path;

fn parse(v: serde_json::Value) -> Result<Action, String> {
    Action::parse(v.as_object().unwrap())
}

#[test]
fn only_http_pages_open() {
    assert_eq!(page_url("docs.rs/serde").unwrap(), "https://docs.rs/serde");
    assert_eq!(
        page_url("http://localhost:3000/").unwrap(),
        "http://localhost:3000/"
    );
    for bad in [
        "javascript:alert(1)",
        "file:///etc/passwd",
        "data:text/html,x",
        "chrome://settings",
        "https://user:pw@example.com/",
    ] {
        assert!(page_url(bad).is_err(), "{bad}");
    }
    assert_eq!(
        domain_of("https://Docs.Example.com/x").as_deref(),
        Some("docs.example.com")
    );
}

#[test]
fn model_values_cannot_escape_the_generated_script() {
    let evil = "\"); process.exit(1); cliLog(\"";
    let action = parse(json!({"action":"type","ref":"12","text":evil})).unwrap();
    let source = script("nova chat abc", &action, Path::new("/tmp/s.png"));
    assert!(
        source.contains("await fillInput(\"@12\", \"\\\"); process.exit(1); cliLog(\\\"\")"),
        "{source}"
    );
    assert!(source.starts_with("const task = await useOrCreateTaskSpace(\"nova chat abc\")"));
    let open = parse(json!({"action":"open","url":"https://example.com/a\"b"})).unwrap();
    let source = script("s", &open, Path::new("/tmp/s.png"));
    assert!(
        source.contains("openOrReuseTab(\"https://example.com/a%22b\""),
        "{source}"
    );
    assert!(parse(json!({"action":"press","key":"Enter'); x('"})).is_err());
    assert!(
        parse(json!({"action":"eval","code":"x"})).is_err(),
        "no arbitrary JavaScript"
    );
    assert!(parse(json!({"action":"click"})).is_err());
}

#[test]
fn browser_needs_a_rule_or_the_user_even_when_trusted() {
    let engine = |mode: PermissionMode, allow: Vec<&str>| {
        PermissionEngine::new(
            PermissionSettings {
                mode: Some(mode),
                allow: allow.into_iter().map(String::from).collect(),
                ..Default::default()
            },
            true,
        )
        .unwrap()
    };
    let docs = json!({"action":"open","domain":"docs.example.com"});
    assert_eq!(
        engine(PermissionMode::Trusted, vec![]).decide_with_grant("Browser", &docs, false),
        PermissionDecision::Ask
    );
    assert_eq!(
        engine(PermissionMode::AcceptEdits, vec![]).decide_with_grant("Browser", &docs, false),
        PermissionDecision::Ask
    );
    let ruled = engine(PermissionMode::Default, vec!["Browser(domain:example.com)"]);
    assert_eq!(
        ruled.decide_with_grant("Browser", &docs, false),
        PermissionDecision::Allow,
        "subdomains match"
    );
    assert_eq!(
        ruled.decide_with_grant("Browser", &json!({"domain":"notexample.com"}), false),
        PermissionDecision::Ask,
        "suffix lookalikes do not match"
    );
    assert!(matches!(
        engine(PermissionMode::Plan, vec!["Browser(domain:example.com)"])
            .decide_with_grant("Browser", &docs, false),
        PermissionDecision::Deny { .. }
    ));
    assert!(
        PermissionEngine::new(
            PermissionSettings {
                allow: vec!["Browser(domain:bad host)".into()],
                ..Default::default()
            },
            true
        )
        .is_err()
    );
}

#[test]
fn closing_a_task_space_tells_ego_lite_whether_to_keep_pages() {
    // Ego Lite 0.6.3 rejects completeTaskSpace without { keep } (checked on the real app).
    let script = harness_runtime::browser::script(
        "nova chat test",
        &harness_runtime::browser::Action::Close,
        std::path::Path::new("/tmp/x.png"),
    );
    assert!(
        script.contains("await completeTaskSpace(task.name, { keep: false })"),
        "{script}"
    );
}
