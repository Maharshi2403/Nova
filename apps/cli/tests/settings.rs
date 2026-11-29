use harness_runtime::provider_config::ProviderStore;
use std::process::Command;

fn nova(root: &std::path::Path, args: &[&str]) -> serde_json::Value {
    let output = Command::new(env!("CARGO_BIN_EXE_nova"))
        .arg("--daemon-dir")
        .arg(root)
        .arg("--json")
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn config_is_persisted_and_audited() {
    let dir = tempfile::tempdir().unwrap();
    let python = std::env::current_exe().unwrap();
    let saved = nova(
        dir.path(),
        &["config", "set", "python", python.to_str().unwrap()],
    );
    assert_eq!(saved["python"], python.to_str().unwrap());
    let settings = ProviderStore::new(dir.path()).load().unwrap();
    assert_eq!(settings.python.as_deref(), Some(python.as_path()));
    assert_eq!(settings.audit.len(), 1);
    assert_eq!(settings.audit[0].action, "python.set");
}

#[test]
fn spend_caps_are_gone_but_old_settings_still_load() {
    let dir = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_nova"))
        .arg("--daemon-dir")
        .arg(dir.path())
        .args(["budget", "set", "--run", "2", "--daily", "3"])
        .output()
        .unwrap();
    assert!(!output.status.success(), "the budget command was removed");
    std::fs::write(
        dir.path().join("providers.json"),
        r#"{"version":1,"providers":[],"models":[],"routes":{},"python":null,"run_cap_microdollars":2000000,"daily_cap_microdollars":3000000}"#,
    )
    .unwrap();
    let store = ProviderStore::new(dir.path());
    store.load().unwrap();
    store.update(|_| Ok(())).unwrap();
    let saved = std::fs::read_to_string(dir.path().join("providers.json")).unwrap();
    assert!(!saved.contains("cap_microdollars"), "{saved}");
}
