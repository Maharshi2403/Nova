//! CC-18: reviewer verdict parsing and the `review` setting.
use harness_core::domain::Risk;
use harness_runtime::review::{ReviewMode, Verdict, parse_verdict};
use serde_json::json;

#[test]
fn verdict_parsing_uses_last_verdict_line() {
    assert_eq!(parse_verdict("ok\nVERDICT: approve"), Verdict::Approve);
    assert_eq!(
        parse_verdict("VERDICT: approve?\nOn reflection:\nverdict: request_changes\n1. fix a.rs:3"),
        Verdict::RequestChanges("1. fix a.rs:3".into())
    );
    assert_eq!(
        parse_verdict("1. fix b.rs\nVERDICT: request_changes"),
        Verdict::RequestChanges("1. fix b.rs\nVERDICT: request_changes".into())
    );
    assert_eq!(parse_verdict("looks fine to me"), Verdict::Inconclusive);
    assert_eq!(parse_verdict("VERDICT: maybe"), Verdict::Inconclusive);
}

#[test]
fn review_mode_defaults_to_risky_and_local_settings_win() {
    assert!(ReviewMode::Risky.applies(Risk::Medium) && !ReviewMode::Risky.applies(Risk::Low));
    assert!(ReviewMode::Always.applies(Risk::Low) && !ReviewMode::Off.applies(Risk::High));
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(repo.join(".nova")).unwrap();
    let load = || {
        harness_runtime::permissions::load_all_settings(None, &repo)
            .unwrap()
            .review
    };
    assert_eq!(load(), ReviewMode::Risky);
    std::fs::write(
        repo.join(".nova/settings.json"),
        json!({"review":"always"}).to_string(),
    )
    .unwrap();
    assert_eq!(load(), ReviewMode::Always);
    std::fs::write(
        repo.join(".nova/settings.local.json"),
        json!({"review":"off"}).to_string(),
    )
    .unwrap();
    assert_eq!(load(), ReviewMode::Off);
}
