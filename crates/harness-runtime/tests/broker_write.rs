use harness_core::messages::{ToolRequest, ToolResponse};
use harness_runtime::broker::write::RepoWriteBroker;
use harness_runtime::supervisor::ToolBroker;
use serde_json::{Value, json};
use tempfile::TempDir;

struct Fx {
    outer: TempDir,
    wt: std::path::PathBuf,
    broker: RepoWriteBroker,
}

fn fx() -> Fx {
    let outer = TempDir::new().unwrap();
    let wt = outer.path().join("wt");
    std::fs::create_dir_all(wt.join("src")).unwrap();
    std::fs::create_dir_all(wt.join(".git")).unwrap();
    std::fs::write(wt.join("src/app.py"), "x = 1\nx = 1b\n").unwrap();
    std::fs::write(wt.join("other.py"), "keep\n").unwrap();
    std::fs::write(wt.join(".git/config"), "[core]\n").unwrap();
    let tools = ["repo.read", "repo.patch"].map(String::from);
    let assigned = ["src/", "docs/notes.md", "tests/*.py"].map(String::from);
    let broker = RepoWriteBroker::new(&wt, &tools, &assigned).unwrap();
    Fx { outer, wt, broker }
}

async fn patch(b: &mut RepoWriteBroker, args: Value) -> ToolResponse {
    b.handle(&ToolRequest {
        tool: "repo.patch".into(),
        arguments: args.as_object().unwrap().clone(),
    })
    .await
}

async fn read(b: &mut RepoWriteBroker, args: Value) -> ToolResponse {
    b.handle(&ToolRequest {
        tool: "repo.read".into(),
        arguments: args.as_object().unwrap().clone(),
    })
    .await
}

#[tokio::test]
async fn edit_requires_prior_read() {
    let mut f = fx();
    let r = patch(
        &mut f.broker,
        json!({"path":"src/app.py", "old":"x = 1\n", "new":"y\n"}),
    )
    .await;
    assert!(err(&r).starts_with("not_read"));
    assert!(read(&mut f.broker, json!({"path":"src/app.py"})).await.ok);
    assert!(
        patch(
            &mut f.broker,
            json!({"path":"src/app.py", "old":"x = 1\n", "new":"y\n"})
        )
        .await
        .ok
    );
}

#[tokio::test]
async fn edit_rejects_stale_file() {
    let mut f = fx();
    let timestamp = std::fs::metadata(f.wt.join("src/app.py"))
        .unwrap()
        .modified()
        .unwrap();
    assert!(read(&mut f.broker, json!({"path":"src/app.py"})).await.ok);
    std::fs::write(f.wt.join("src/app.py"), "changed\n").unwrap();
    // Hash comparison must catch a change even if mtime is restored.
    std::fs::File::open(f.wt.join("src/app.py"))
        .unwrap()
        .set_modified(timestamp)
        .unwrap();
    let r = patch(
        &mut f.broker,
        json!({"path":"src/app.py", "old":"changed", "new":"lost"}),
    )
    .await;
    assert!(err(&r).starts_with("stale"));
    assert_eq!(
        std::fs::read_to_string(f.wt.join("src/app.py")).unwrap(),
        "changed\n"
    );
}

#[tokio::test]
async fn read_evidence_is_not_shared_between_agents() {
    let mut f = fx();
    assert!(read(&mut f.broker, json!({"path":"src/app.py"})).await.ok);
    let mut other =
        RepoWriteBroker::new(&f.wt, &["repo.patch".into()], &["src/**".into()]).unwrap();
    let r = patch(
        &mut other,
        json!({"path":"src/app.py", "old":"x = 1\n", "new":"y\n"}),
    )
    .await;
    assert!(err(&r).starts_with("not_read"));
}

#[tokio::test]
async fn overwrite_requires_full_read() {
    let mut f = fx();
    let args = json!({"path":"src/app.py", "content":"replacement"});
    assert!(err(&patch(&mut f.broker, args.clone()).await).starts_with("not_read"));
    assert!(
        read(&mut f.broker, json!({"path":"src/app.py", "max_lines":1}))
            .await
            .ok
    );
    assert!(err(&patch(&mut f.broker, args.clone()).await).starts_with("not_fully_read"));
    assert!(
        read(&mut f.broker, json!({"path":"src/app.py", "start_line":2}))
            .await
            .ok
    );
    assert!(patch(&mut f.broker, args).await.ok);
}

#[tokio::test]
async fn edit_ambiguous_reports_count() {
    let mut f = fx();
    assert!(read(&mut f.broker, json!({"path":"src/app.py"})).await.ok);
    let r = patch(
        &mut f.broker,
        json!({"path":"src/app.py", "old":"x = ", "new":"y = "}),
    )
    .await;
    assert!(err(&r).contains("2 times"));
}

#[tokio::test]
async fn replace_all_replaces_every_occurrence() {
    let mut f = fx();
    assert!(read(&mut f.broker, json!({"path":"src/app.py"})).await.ok);
    let r = patch(
        &mut f.broker,
        json!({"path":"src/app.py", "old":"x = ", "new":"y = ", "replace_all":true}),
    )
    .await;
    assert!(r.ok, "{r:?}");
    assert_eq!(
        std::fs::read_to_string(f.wt.join("src/app.py")).unwrap(),
        "y = 1\ny = 1b\n"
    );
}

#[tokio::test]
async fn multiedit_is_atomic_on_failure() {
    let mut f = fx();
    assert!(read(&mut f.broker, json!({"path":"src/app.py"})).await.ok);
    let r = patch(
        &mut f.broker,
        json!({"path":"src/app.py", "edits":[
            {"old":"x = 1\n", "new":"first\n"}, {"old":"missing", "new":"fail"}
        ]}),
    )
    .await;
    assert!(err(&r).contains("no_match"));
    assert_eq!(
        std::fs::read_to_string(f.wt.join("src/app.py")).unwrap(),
        "x = 1\nx = 1b\n"
    );
    let r = patch(
        &mut f.broker,
        json!({"path":"src/app.py", "edits":[
            {"old":"x = 1\n", "new":"first\n"}, {"old":"first\n", "new":"second\n"}
        ]}),
    )
    .await;
    assert!(r.ok, "{r:?}");
    assert_eq!(
        std::fs::read_to_string(f.wt.join("src/app.py")).unwrap(),
        "second\nx = 1b\n"
    );
}

#[tokio::test]
async fn exact_edit_tools_reject_traversal_and_symlinks() {
    let mut f = fx();
    #[cfg(unix)]
    std::os::unix::fs::symlink(f.outer.path(), f.wt.join("src/link")).unwrap();
    for path in [
        "../escape",
        "src/../app.py",
        ".git/config",
        "src/link/outside",
    ] {
        for edit in [
            json!({"old":"x", "new":"y", "replace_all":true}),
            json!({"edits":[{"old":"x", "new":"y"}]}),
        ] {
            let mut args = edit;
            args["path"] = json!(path);
            assert!(!patch(&mut f.broker, args).await.ok);
        }
    }
}

fn err(r: &ToolResponse) -> &str {
    assert!(!r.ok, "expected failure, got {r:?}");
    r.error.as_deref().unwrap()
}

#[tokio::test]
async fn write_allowed_path() {
    let mut f = fx();
    assert!(read(&mut f.broker, json!({"path":"src/app.py"})).await.ok);
    let r = patch(
        &mut f.broker,
        json!({"path": "src/new/mod.py", "content": "y = 2\n"}),
    )
    .await;
    assert!(r.ok, "{r:?}");
    assert_eq!(
        std::fs::read_to_string(f.wt.join("src/new/mod.py")).unwrap(),
        "y = 2\n"
    );
    let r = patch(
        &mut f.broker,
        json!({"path": "docs/notes.md", "content": "n"}),
    )
    .await;
    assert!(r.ok, "{r:?}");
    let r = patch(
        &mut f.broker,
        json!({"path": "tests/test_a.py", "content": "t"}),
    )
    .await;
    assert!(r.ok, "{r:?}");
    let r = patch(
        &mut f.broker,
        json!({"path": "./src/app.py", "old": "x = 1\n", "new": "x = 9\n"}),
    )
    .await;
    assert!(r.ok, "{r:?}");
    assert_eq!(
        std::fs::read_to_string(f.wt.join("src/app.py")).unwrap(),
        "x = 9\nx = 1b\n"
    );
}

#[tokio::test]
async fn unassigned_path_rejected() {
    let mut f = fx();
    let r = patch(
        &mut f.broker,
        json!({"path": "other.py", "content": "pwned"}),
    )
    .await;
    assert!(err(&r).contains("path_not_assigned"));
    assert_eq!(
        std::fs::read_to_string(f.wt.join("other.py")).unwrap(),
        "keep\n"
    );
    let r = patch(
        &mut f.broker,
        json!({"path": "tests/sub/x.py", "content": "t"}),
    )
    .await;
    assert!(
        err(&r).contains("path_not_assigned"),
        "single * must not cross directories"
    );
}

#[tokio::test]
async fn parent_traversal_rejected() {
    let mut f = fx();
    for path in [
        "../escape.txt",
        "src/../../escape.txt",
        "src/../other.py",
        "/tmp/abs.txt",
    ] {
        let r = patch(&mut f.broker, json!({"path": path, "content": "x"})).await;
        assert!(!r.ok, "{path} should fail");
    }
    assert!(!f.outer.path().join("escape.txt").exists());
    assert_eq!(
        std::fs::read_to_string(f.wt.join("other.py")).unwrap(),
        "keep\n"
    );
}

#[tokio::test]
async fn git_internal_write_rejected() {
    let mut f = fx();
    let mut wide = RepoWriteBroker::new(
        &f.wt,
        &["repo.patch".to_string()],
        &[".git/**".to_string(), "**".to_string(), ".env".to_string()],
    )
    .unwrap();
    for path in [
        ".git/config",
        ".git/hooks/pre-commit",
        "src/.git/x",
        ".env",
        "src/server.pem",
    ] {
        let r = patch(&mut wide, json!({"path": path, "content": "x"})).await;
        assert!(err(&r).contains("path_denied"), "{path}: {r:?}");
    }
    assert_eq!(
        std::fs::read_to_string(f.wt.join(".git/config")).unwrap(),
        "[core]\n"
    );
    assert!(!f.wt.join(".git/hooks").exists());
    let _ = &mut f.broker;
}

#[cfg(unix)]
#[tokio::test]
async fn symlink_write_rejected() {
    let mut f = fx();
    let target = f.outer.path().join("outside.txt");
    std::fs::write(&target, "orig").unwrap();
    std::os::unix::fs::symlink(&target, f.wt.join("src/link.py")).unwrap();
    let r = patch(
        &mut f.broker,
        json!({"path": "src/link.py", "content": "x"}),
    )
    .await;
    assert!(err(&r).contains("path_denied"));
    std::os::unix::fs::symlink(f.outer.path(), f.wt.join("src/dir")).unwrap();
    let r = patch(
        &mut f.broker,
        json!({"path": "src/dir/new.txt", "content": "x"}),
    )
    .await;
    assert!(err(&r).contains("path_denied"));
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "orig");
}

#[tokio::test]
async fn replacement_edge_cases_and_limits() {
    let mut f = fx();
    assert!(read(&mut f.broker, json!({"path":"src/app.py"})).await.ok);
    let r = patch(
        &mut f.broker,
        json!({"path": "src/app.py", "old": "x = ", "new": "z = "}),
    )
    .await;
    assert!(err(&r).starts_with("ambiguous_match"));
    let r = patch(
        &mut f.broker,
        json!({"path": "src/app.py", "old": "nope", "new": "z"}),
    )
    .await;
    assert!(err(&r).starts_with("no_match"));
    let r = patch(
        &mut f.broker,
        json!({"path": "src/app.py", "old": "x", "content": "z"}),
    )
    .await;
    assert!(err(&r).starts_with("bad_arguments"));
    let r = patch(&mut f.broker, json!({"path": "src/app.py"})).await;
    assert!(err(&r).starts_with("bad_arguments"));
    let big = "a".repeat(1024 * 1024 + 1);
    let r = patch(
        &mut f.broker,
        json!({"path": "src/big.txt", "content": big}),
    )
    .await;
    assert!(err(&r).starts_with("too_large"));
    assert!(!f.wt.join("src/big.txt").exists());
    assert_eq!(
        std::fs::read_to_string(f.wt.join("src/app.py")).unwrap(),
        "x = 1\nx = 1b\n"
    );
}

#[tokio::test]
async fn patch_requires_tool_grant_and_reads_still_work() {
    let f = fx();
    let mut ro =
        RepoWriteBroker::new(&f.wt, &["repo.read".to_string()], &["src".to_string()]).unwrap();
    let r = patch(&mut ro, json!({"path": "src/app.py", "content": "x"})).await;
    assert!(err(&r).starts_with("tool_not_allowed"));
    let r = ro
        .handle(&ToolRequest {
            tool: "repo.read".into(),
            arguments: json!({"path": "src/app.py"}).as_object().unwrap().clone(),
        })
        .await;
    assert!(r.ok);
}

#[tokio::test]
async fn large_file_blind_rewrite_denied() {
    let mut f = fx();
    let content = "0123456789abcdef\n".repeat(10000);
    std::fs::write(f.wt.join("src/large.py"), &content).unwrap();
    let r = patch(
        &mut f.broker,
        json!({"path":"src/large.py", "content":"truncated"}),
    )
    .await;
    assert!(err(&r).starts_with("not_read"));
    assert_eq!(
        std::fs::read_to_string(f.wt.join("src/large.py")).unwrap(),
        content
    );
}

#[tokio::test]
async fn rewrite_after_full_read_allowed() {
    let mut f = fx();
    std::fs::write(f.wt.join("src/large.py"), "0123456789abcdef\n".repeat(5000)).unwrap();
    for start in [1, 2001, 4001] {
        let r = f
            .broker
            .handle(&ToolRequest {
                tool: "repo.read".into(),
                arguments: json!({"path":"src/large.py", "start_line":start, "max_lines":2000})
                    .as_object()
                    .unwrap()
                    .clone(),
            })
            .await;
        assert!(r.ok);
    }
    assert!(
        patch(
            &mut f.broker,
            json!({"path":"src/large.py", "content":"replacement"})
        )
        .await
        .ok
    );
}

#[tokio::test]
async fn new_file_content_allowed() {
    let mut f = fx();
    assert!(
        patch(
            &mut f.broker,
            json!({"path":"src/new.py", "content":"x".repeat(100000)})
        )
        .await
        .ok
    );
}

#[tokio::test]
async fn partial_or_stale_reads_do_not_authorize_rewrite() {
    let mut f = fx();
    let path = f.wt.join("src/large.py");
    std::fs::write(&path, "0123456789abcdef\n".repeat(10000)).unwrap();
    for start in [1, 4001] {
        assert!(
            f.broker
                .handle(&ToolRequest {
                    tool: "repo.read".into(),
                    arguments: json!({"path":"src/large.py", "start_line":start, "max_lines":2000})
                        .as_object()
                        .unwrap()
                        .clone()
                })
                .await
                .ok
        );
    }
    assert!(
        !patch(
            &mut f.broker,
            json!({"path":"src/large.py", "content":"lost middle"})
        )
        .await
        .ok
    );
    assert!(
        f.broker
            .handle(&ToolRequest {
                tool: "repo.read".into(),
                arguments: json!({"path":"src/large.py", "start_line":2001, "max_lines":2000})
                    .as_object()
                    .unwrap()
                    .clone()
            })
            .await
            .ok
    );
    std::fs::write(&path, "fedcba9876543210\n".repeat(10000)).unwrap();
    assert!(
        !patch(
            &mut f.broker,
            json!({"path":"src/large.py", "content":"stale"})
        )
        .await
        .ok
    );
}

#[tokio::test]
async fn byte_clipped_read_does_not_authorize_rewrite() {
    let mut f = fx();
    std::fs::write(f.wt.join("src/large.py"), "x".repeat(200000)).unwrap();
    let r = f
        .broker
        .handle(&ToolRequest {
            tool: "repo.read".into(),
            arguments: json!({"path":"src/large.py"}).as_object().unwrap().clone(),
        })
        .await;
    assert!(r.ok);
    assert!(
        !patch(
            &mut f.broker,
            json!({"path":"src/large.py", "content":"clipped"})
        )
        .await
        .ok
    );
}

#[tokio::test]
async fn own_writes_count_as_reads() {
    let mut f = fx();
    // A file the agent created can be edited, and edited again, without a fresh Read.
    assert!(
        patch(
            &mut f.broker,
            json!({"path":"src/new.py", "content":"a = 1\nb = 2\n"})
        )
        .await
        .ok
    );
    for (old, new) in [("a = 1", "a = 10"), ("b = 2", "b = 20")] {
        let r = patch(
            &mut f.broker,
            json!({"path":"src/new.py", "old":old, "new":new}),
        )
        .await;
        assert!(r.ok, "{:?}", r.error);
    }
    assert!(
        patch(
            &mut f.broker,
            json!({"path":"src/new.py", "content":"rewritten\n"})
        )
        .await
        .ok
    );
    // A change made by someone else after the agent's write is still caught.
    std::fs::write(f.wt.join("src/new.py"), "theirs\n").unwrap();
    let r = patch(
        &mut f.broker,
        json!({"path":"src/new.py", "old":"theirs", "new":"mine"}),
    )
    .await;
    assert!(err(&r).starts_with("stale"));
}

#[tokio::test]
async fn editing_a_partly_read_file_does_not_authorize_overwrite() {
    let mut f = fx();
    let path = f.wt.join("src/long.py");
    std::fs::write(
        &path,
        (0..50).map(|n| format!("line{n}\n")).collect::<String>(),
    )
    .unwrap();
    assert!(
        read(&mut f.broker, json!({"path":"src/long.py", "max_lines":5}))
            .await
            .ok
    );
    assert!(
        patch(
            &mut f.broker,
            json!({"path":"src/long.py", "old":"line1\n", "new":"one\n"})
        )
        .await
        .ok
    );
    // The edit itself is fine, but the agent still has not seen the whole file.
    let r = patch(
        &mut f.broker,
        json!({"path":"src/long.py", "content":"lost\n"}),
    )
    .await;
    assert!(err(&r).starts_with("not_fully_read"));
}
