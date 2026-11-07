//! CC-09: project memory files and TodoWrite validation are owned by Rust.
use harness_runtime::{project_memory, todos};
use serde_json::json;

#[test]
fn project_memory_loaded_root_to_cwd() {
    let dir = tempfile::tempdir().unwrap();
    let (home, root) = (dir.path().join("home"), dir.path().join("repo"));
    let sub = root.join("crates").join("a");
    std::fs::create_dir_all(home.join(".nova")).unwrap();
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::write(home.join(".nova/NOVA.md"), "user prefs").unwrap();
    std::fs::write(root.join("CLAUDE.md"), "root claude").unwrap();
    std::fs::write(root.join("NOVA.md"), "root nova").unwrap();
    std::fs::write(root.join("crates/AGENTS.md"), "crates agents").unwrap();
    std::fs::write(
        sub.join("NOVA.md"),
        "x".repeat(project_memory::MAX_FILE_BYTES + 10),
    )
    .unwrap();
    std::fs::write(root.join("crates/other.md"), "ignored").unwrap();
    let files = project_memory::load(&root, &sub, Some(&home));
    let labels: Vec<_> = files.iter().map(|f| f.label.as_str()).collect();
    assert_eq!(
        labels,
        [
            "~/.nova/NOVA.md",
            "NOVA.md",
            "CLAUDE.md",
            "crates/AGENTS.md",
            "crates/a/NOVA.md"
        ]
    );
    assert!(
        files[4]
            .content
            .ends_with("[truncated: memory file exceeds the size cap]")
    );
    let rendered = project_memory::render(&files);
    assert!(rendered.find("root nova").unwrap() < rendered.find("crates agents").unwrap());
    // Only the root when cwd is not inside it.
    let outside = project_memory::load(&root, dir.path(), None);
    assert_eq!(outside.len(), 2);
}

#[cfg(unix)]
#[test]
fn project_memory_ignores_symlinks_and_redacts() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("secret.txt"), "outside").unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir(&root).unwrap();
    std::os::unix::fs::symlink(dir.path().join("secret.txt"), root.join("NOVA.md")).unwrap();
    let key = "sk-proj-abcdefghijklmnopqrstuvwxyz123456";
    std::fs::write(root.join("AGENTS.md"), format!("key {key}")).unwrap();
    let files = project_memory::load(&root, &root, None);
    assert_eq!(files.len(), 1);
    assert!(!files[0].content.contains(key), "{}", files[0].content);
}

#[test]
fn single_in_progress_enforced() {
    let todo = |status: &str| json!({"content":"step","activeForm":"stepping","status":status});
    let args = |list: Vec<serde_json::Value>| json!({ "todos": list }).as_object().unwrap().clone();
    assert!(todos::validate(&args(vec![todo("in_progress"), todo("pending")])).is_ok());
    let err = todos::validate(&args(vec![todo("in_progress"), todo("in_progress")])).unwrap_err();
    assert!(err.contains("at most one"), "{err}");
    assert!(todos::validate(&args(vec![todo("done")])).is_err());
    assert!(todos::validate(&args(vec![todo("pending"); todos::MAX_TODOS + 1])).is_err());
    assert!(todos::validate(&json!({}).as_object().unwrap().clone()).is_err());
}
