use std::path::PathBuf;
use std::time::{Duration, Instant};

use harness_core::messages::{ToolRequest, ToolResponse};
use harness_runtime::broker::command::*;
use harness_runtime::broker::write::RepoWriteBroker;
use harness_runtime::supervisor::ToolBroker;
use serde_json::{Value, json};
use tempfile::TempDir;

fn python() -> String {
    if let Some(p) = std::env::var_os("HARNESS_PYTHON") {
        return p.to_string_lossy().into_owned();
    }
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../intelligence/.venv");
    let exe = if cfg!(windows) {
        root.join("Scripts/python.exe")
    } else {
        root.join("bin/python")
    };
    assert!(
        exe.exists(),
        "python venv not found; run `uv sync` in intelligence/"
    );
    exe.canonicalize()
        .unwrap()
        .to_string_lossy()
        .trim_start_matches(r"\\?\")
        .to_owned()
}

fn broker(dir: &TempDir, allow_python: bool) -> RepoCommandBroker {
    let tools: Vec<String> = ["repo.read", "repo.patch", "cmd.run"]
        .map(String::from)
        .to_vec();
    let write = RepoWriteBroker::new(dir.path(), &tools, &["src".to_string()]).unwrap();
    let policy = if allow_python {
        CommandPolicy::new(vec![vec![python()]])
    } else {
        CommandPolicy::default()
    };
    RepoCommandBroker::new(write, dir.path(), &tools, policy).unwrap()
}

async fn cmd(b: &mut RepoCommandBroker, args: Value) -> ToolResponse {
    b.handle(&ToolRequest {
        tool: "cmd.run".into(),
        arguments: args.as_object().unwrap().clone(),
    })
    .await
}

fn argv(code: &str, extra: &[&str]) -> Vec<String> {
    let mut v = vec![python(), "-c".to_string(), code.to_string()];
    v.extend(extra.iter().map(|s| s.to_string()));
    v
}

#[tokio::test]
async fn unapproved_command_denied() {
    let dir = TempDir::new().unwrap();
    let marker = dir.path().join("pwned.txt");
    let mut b = broker(&dir, false);
    let code = format!("open(r'{}', 'w').write('x')", marker.display());
    let a = argv(&code, &[]);
    let r = cmd(&mut b, json!({"argv": a})).await;
    assert!(
        r.error.as_deref().unwrap().starts_with("approval_required"),
        "{r:?}"
    );
    assert!(!marker.exists(), "denied command must not run");
    assert_eq!(b.pending_approvals(), std::slice::from_ref(&a));

    // Allowlisting is by argv prefix, so a different program is still denied.
    let mut b2 = broker(&dir, true);
    let r = cmd(&mut b2, json!({"argv": ["definitely-not-allowed"]})).await;
    assert!(r.error.as_deref().unwrap().starts_with("approval_required"));

    // An explicit approval of the exact argv lets it run once approved.
    b.approve(a.clone());
    assert!(b.pending_approvals().is_empty());
    let r = cmd(&mut b, json!({"argv": a})).await;
    assert!(r.ok, "{r:?}");
    assert!(marker.exists());
}

#[tokio::test]
async fn literal_arg_not_shell_expanded() {
    let dir = TempDir::new().unwrap();
    let mut b = broker(&dir, true);
    let nasty = "$HOME `whoami` && echo pwned; *";
    let r = cmd(
        &mut b,
        json!({"argv": argv("import sys; print(sys.argv[1])", &[nasty])}),
    )
    .await;
    assert!(r.ok, "{r:?}");
    let v = r.result.unwrap();
    assert_eq!(v["stdout"].as_str().unwrap().trim(), nasty);
    assert_eq!(v["exit_code"], 0);
}

#[tokio::test]
async fn timeout_kills_child() {
    let dir = TempDir::new().unwrap();
    let mut b = broker(&dir, true);
    let started = Instant::now();
    let r = cmd(
        &mut b,
        json!({"argv": argv("import time; time.sleep(60)", &[]), "timeout_seconds": 1}),
    )
    .await;
    let v = r.result.expect("timeout is reported, not an error");
    assert_eq!(v["timed_out"], true);
    assert!(v["exit_code"].is_null());
    assert!(started.elapsed() < Duration::from_secs(20));
}

#[tokio::test]
async fn timeout_kills_grandchildren_too() {
    let dir = TempDir::new().unwrap();
    let marker = dir.path().join("grandchild.txt");
    let child_code = format!(
        "import time; time.sleep(4); open(r'{}', 'w').write('alive')",
        marker.display()
    );
    let parent_code = format!(
        "import subprocess, sys, time; subprocess.Popen([sys.executable, '-c', {child_code:?}]); time.sleep(60)"
    );
    let mut b = broker(&dir, true);
    let r = cmd(
        &mut b,
        json!({"argv": argv(&parent_code, &[]), "timeout_seconds": 1}),
    )
    .await;
    assert_eq!(r.result.unwrap()["timed_out"], true);
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert!(!marker.exists(), "grandchild survived the timeout");
}

#[tokio::test]
async fn output_is_capped_and_nonzero_exit_reported() {
    let dir = TempDir::new().unwrap();
    let mut b = broker(&dir, true);
    let r = cmd(
        &mut b,
        json!({"argv": argv("import sys; sys.stdout.write('a' * 500000); sys.stderr.write('boom'); sys.exit(3)", &[])}),
    )
    .await;
    let v = r.result.unwrap();
    assert_eq!(v["exit_code"], 3);
    assert_eq!(v["truncated"], true);
    assert!(v["stdout"].as_str().unwrap().len() <= MAX_COMMAND_OUTPUT_BYTES);
    assert_eq!(v["stderr"], "boom");
}

#[tokio::test]
async fn cwd_must_stay_inside_worktree_and_env_is_scrubbed() {
    let dir = TempDir::new().unwrap();
    std::fs::create_dir(dir.path().join("src")).unwrap();
    let mut b = broker(&dir, true);
    for cwd in ["..", "/", "../x"] {
        let r = cmd(&mut b, json!({"argv": argv("print(1)", &[]), "cwd": cwd})).await;
        assert!(!r.ok, "{cwd} should be rejected");
    }
    // SAFETY-free check: a secret in our environment must not reach the child.
    unsafe { std::env::set_var("HARNESS_TEST_SECRET", "s3cret") };
    let r = cmd(
        &mut b,
        json!({"argv": argv("import os; print(os.environ.get('HARNESS_TEST_SECRET'))", &[]), "cwd": "src"}),
    )
    .await;
    assert_eq!(r.result.unwrap()["stdout"].as_str().unwrap().trim(), "None");
}

#[tokio::test]
async fn bad_requests_and_tool_gating() {
    let dir = TempDir::new().unwrap();
    let mut b = broker(&dir, true);
    for args in [
        json!({"argv": []}),
        json!({"argv": [""]}),
        json!({"argv": ["a"], "x": 1}),
        json!({}),
    ] {
        let r = cmd(&mut b, args).await;
        assert!(
            r.error.as_deref().unwrap().starts_with("bad_arguments"),
            "{r:?}"
        );
    }
    let tools = vec!["repo.read".to_string()];
    let write = RepoWriteBroker::new(dir.path(), &tools, &[]).unwrap();
    let mut no_cmd =
        RepoCommandBroker::new(write, dir.path(), &tools, CommandPolicy::default()).unwrap();
    let r = cmd(&mut no_cmd, json!({"argv": ["x"]})).await;
    assert!(r.error.as_deref().unwrap().starts_with("tool_not_allowed"));
}

fn acceptance_broker(dir: &TempDir, command: Vec<String>) -> RepoCommandBroker {
    let tools = vec!["cmd.run".to_string()];
    let write = RepoWriteBroker::new(dir.path(), &tools, &["src".into()]).unwrap();
    let checks = [harness_core::domain::Acceptance::Test { command }];
    RepoCommandBroker::new(
        write,
        dir.path(),
        &tools,
        CommandPolicy::from_approved_acceptance(&checks),
    )
    .unwrap()
}

#[tokio::test]
async fn approved_acceptance_argv_runs_without_prompt() {
    let dir = TempDir::new().unwrap();
    let command = argv("print('checked')", &[]);
    let mut broker = acceptance_broker(&dir, command.clone());
    let response = cmd(&mut broker, json!({"argv": command})).await;
    assert!(response.ok, "{response:?}");
    assert_eq!(response.result.unwrap()["exit_code"], 0);
    assert!(broker.pending_approvals().is_empty());
}

#[tokio::test]
async fn modified_argv_still_requires_approval() {
    let dir = TempDir::new().unwrap();
    let command = argv("print('checked')", &[]);
    let mut broker = acceptance_broker(&dir, command.clone());
    let mut modified = command.clone();
    modified.push("extra".into());
    assert!(
        cmd(&mut broker, json!({"argv": modified}))
            .await
            .error
            .unwrap()
            .contains("approval_required")
    );
    std::fs::create_dir(dir.path().join("subdir")).unwrap();
    assert!(
        cmd(&mut broker, json!({"argv": command, "cwd":"subdir"}))
            .await
            .error
            .unwrap()
            .contains("approval_required")
    );
}

#[tokio::test]
async fn command_cannot_raise_task_timeout() {
    let dir = TempDir::new().unwrap();
    let command = argv("import time; time.sleep(10)", &[]);
    let mut broker =
        acceptance_broker(&dir, command.clone()).with_task_timeout(Duration::from_secs(1));
    let now = Instant::now();
    let response = cmd(&mut broker, json!({"argv": command, "timeout_seconds":100})).await;
    assert!(response.ok);
    assert_eq!(response.result.unwrap()["timed_out"], true);
    assert!(now.elapsed() < Duration::from_secs(5));
}

/// CC-04: agents now run their own checks. Byproducts outside the task scope, and tool
/// caches anywhere, must not survive to the diff gate; in-scope outputs are kept.
#[tokio::test]
async fn command_artifacts_outside_scope_are_removed() {
    let dir = TempDir::new().unwrap();
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["config", "user.name", "T"],
        &["config", "user.email", "t@example.test"],
    ] {
        harness_runtime::git::git(dir.path(), args).await.unwrap();
    }
    std::fs::write(dir.path().join("keep-untracked.txt"), "pre-existing\n").unwrap();
    std::fs::create_dir(dir.path().join("src")).unwrap();
    let mut b = broker(&dir, true);
    let code = "import os\n\
        open('junk.txt','w').write('x')\n\
        open('src/gen.txt','w').write('x')\n\
        os.makedirs('src/__pycache__', exist_ok=True)\n\
        open('src/__pycache__/m.cpython-314.pyc','w').write('x')\n\
        os.makedirs('.pytest_cache', exist_ok=True)\n\
        open('.pytest_cache/v','w').write('x')";
    let r = cmd(&mut b, json!({"argv": argv(code, &[])})).await;
    assert!(r.ok, "{r:?}");
    assert_eq!(r.result.as_ref().unwrap()["removed_artifacts"], 3);
    assert!(!dir.path().join("junk.txt").exists());
    assert!(
        !dir.path()
            .join("src/__pycache__/m.cpython-314.pyc")
            .exists()
    );
    assert!(!dir.path().join(".pytest_cache/v").exists());
    assert!(
        dir.path().join("src/gen.txt").exists(),
        "in-scope output kept"
    );
    assert!(
        dir.path().join("keep-untracked.txt").exists(),
        "pre-existing files are never removed"
    );
}

#[tokio::test]
async fn simple_command_runs_as_argv() {
    let dir = TempDir::new().unwrap();
    let mut b = broker(&dir, true);
    let command = format!("'{}' -c 'print(42)'", python());
    let request = ToolRequest {
        tool: "cmd.run".into(),
        arguments: json!({"command":command}).as_object().unwrap().clone(),
    };
    let normalized = b.normalize_request(&request).unwrap();
    assert_eq!(
        normalized.arguments["argv"],
        json!([python(), "-c", "print(42)"])
    );
    let result = b.handle(&request).await;
    assert!(result.ok, "{result:?}");
    assert_eq!(result.result.unwrap()["stdout"], "42\n");
    let request = ToolRequest {
        tool: "cmd.run".into(),
        arguments: json!({"command":"printf ';|$HOME'"})
            .as_object()
            .unwrap()
            .clone(),
    };
    assert_eq!(
        b.normalize_request(&request).unwrap().arguments["argv"],
        json!(["printf", ";|$HOME"])
    );
    // Shell syntax runs through `sh` (Unix only).
    #[cfg(unix)]
    for command in ["echo $HOME", "echo `id`", "echo $(id)", "printf x > out"] {
        let request = ToolRequest {
            tool: "cmd.run".into(),
            arguments: json!({"command":command}).as_object().unwrap().clone(),
        };
        assert_eq!(
            b.normalize_request(&request).unwrap().arguments["argv"][0],
            "sh"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn pipeline_requires_rule_or_approval() {
    let dir = TempDir::new().unwrap();
    let mut b = broker(&dir, true);
    let request = ToolRequest {
        tool: "cmd.run".into(),
        arguments: json!({"command":"printf hello | cat"})
            .as_object()
            .unwrap()
            .clone(),
    };
    let normalized = b.normalize_request(&request).unwrap();
    assert_eq!(
        normalized.arguments["argv"],
        json!(["sh", "-c", "printf hello | cat"])
    );
    assert!(
        b.handle(&request)
            .await
            .error
            .unwrap()
            .starts_with("approval_required")
    );
    b.approve(vec!["sh".into(), "-c".into(), "printf hello | cat".into()]);
    let r = b.handle(&request).await;
    assert!(r.ok, "{r:?}");
    assert_eq!(r.result.unwrap()["stdout"], "hello");
}

#[tokio::test]
async fn cd_persists_within_worktree_only() {
    let dir = TempDir::new().unwrap();
    std::fs::create_dir(dir.path().join("src")).unwrap();
    let mut b = broker(&dir, true);
    for command in ["cd src", "cd ..", "cd ../../"] {
        b.approve(shlex::split(command).unwrap());
        let r = cmd(&mut b, json!({"command":command})).await;
        if command == "cd ../../" {
            assert!(!r.ok);
        } else {
            assert!(r.ok, "{r:?}");
        }
        if command == "cd src" {
            let r = cmd(&mut b, json!({"command":format!("'{}' -c 'import os; print(os.path.basename(os.getcwd()))'",python())})).await;
            assert_eq!(r.result.unwrap()["stdout"], "src\n");
        }
    }
}

#[tokio::test]
async fn output_elided_in_middle() {
    let dir = TempDir::new().unwrap();
    let mut b = broker(&dir, true);
    let r = cmd(&mut b, json!({"command":format!("'{}' -c 'import sys; print(\"START\" + \"x\"*100000 + \"END\"); print(\"ERR\", file=sys.stderr)'",python())})).await;
    let value = r.result.unwrap();
    let output = value["stdout"].as_str().unwrap();
    assert!(
        output.contains("START") && output.contains("END") && output.contains("ERR"),
        "{output}"
    );
    assert!(output.contains("bytes omitted"));
    assert!(output.len() <= 30_000);
    assert_eq!(value["truncated"], true);
}

#[tokio::test]
async fn git_push_denied_by_default() {
    let dir = TempDir::new().unwrap();
    let mut b = broker(&dir, false);
    assert!(
        cmd(&mut b, json!({"command":"git push"}))
            .await
            .error
            .unwrap()
            .starts_with("approval_required")
    );
}

#[tokio::test]
async fn curl_denied_by_default() {
    let dir = TempDir::new().unwrap();
    let mut b = broker(&dir, false);
    assert!(
        cmd(&mut b, json!({"command":"curl https://example.test"}))
            .await
            .error
            .unwrap()
            .starts_with("approval_required")
    );
}

fn shell_broker(dir: &TempDir) -> RepoCommandBroker {
    let tools: Vec<String> = [
        "repo.read",
        "repo.patch",
        "cmd.run",
        "cmd.output",
        "cmd.kill",
    ]
    .map(String::from)
    .to_vec();
    let write = RepoWriteBroker::new(dir.path(), &tools, &["src".to_string()]).unwrap();
    RepoCommandBroker::new(
        write,
        dir.path(),
        &tools,
        CommandPolicy::new(vec![vec![python()]]),
    )
    .unwrap()
}

async fn shell(b: &mut RepoCommandBroker, tool: &str, id: &str) -> ToolResponse {
    b.handle(&ToolRequest {
        tool: tool.into(),
        arguments: json!({"shell_id": id}).as_object().unwrap().clone(),
    })
    .await
}

fn background(code: &str, extra: &[&str]) -> Value {
    json!({"argv": argv(code, extra), "run_in_background": true, "merged_output": true})
}

#[tokio::test(flavor = "multi_thread")]
async fn background_shell_poll_and_kill() {
    let dir = TempDir::new().unwrap();
    let mut b = shell_broker(&dir);
    let started = cmd(
        &mut b,
        background(
            "import time; print('ready', flush=True); time.sleep(60)",
            &[],
        ),
    )
    .await;
    assert!(started.ok, "{:?}", started.error);
    let id = started.result.unwrap()["shell_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let polled = shell(&mut b, "cmd.output", &id).await.result.unwrap();
        assert_eq!(polled["running"], true);
        if polled["stdout"].as_str().unwrap().contains("ready") {
            break;
        }
        assert!(Instant::now() < deadline, "no background output");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let killed_at = Instant::now();
    let killed = shell(&mut b, "cmd.kill", &id).await.result.unwrap();
    assert!(killed_at.elapsed() < Duration::from_secs(5));
    assert_eq!(killed["running"], false);
    assert_eq!(killed["killed"], true);
    assert!(killed["stdout"].as_str().unwrap().contains("ready"));
    // The final result stays available, and other agents' ids are unknown.
    assert_eq!(
        shell(&mut b, "cmd.output", &id).await.result.unwrap()["killed"],
        true
    );
    assert_eq!(
        shell(&mut b, "cmd.output", "not-a-shell")
            .await
            .error
            .unwrap(),
        "not_found: unknown shell_id for this agent"
    );

    // A short job finishes on its own and reports its exit code.
    let quick = cmd(&mut b, background("print('done')", &[])).await;
    let id = quick.result.unwrap()["shell_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let deadline = Instant::now() + Duration::from_secs(10);
    let finished = loop {
        let polled = shell(&mut b, "cmd.output", &id).await.result.unwrap();
        if polled["running"] == false {
            break polled;
        }
        assert!(Instant::now() < deadline, "background job never finished");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(finished["exit_code"], 0);
    assert!(finished["stdout"].as_str().unwrap().contains("done"));

    // At most four concurrent background shells per agent.
    for _ in 0..4 {
        assert!(
            cmd(&mut b, background("import time; time.sleep(60)", &[]))
                .await
                .ok
        );
    }
    let fifth = cmd(&mut b, background("import time; time.sleep(60)", &[])).await;
    assert!(fifth.error.unwrap().starts_with("shell_limit"));
    b.shutdown_background().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn shells_killed_on_agent_exit() {
    let dir = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    let pids = outside.path().join("pids");
    let mut b = shell_broker(&dir);
    // The background shell starts a grandchild; both must die with the agent.
    let code = "import os, subprocess, sys, time\n\
        child = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(60)'])\n\
        open(sys.argv[1] + '.tmp', 'w').write(f'{os.getpid()} {child.pid}')\n\
        os.replace(sys.argv[1] + '.tmp', sys.argv[1])\n\
        time.sleep(60)";
    let started = cmd(&mut b, background(code, &[pids.to_str().unwrap()])).await;
    assert!(started.ok, "{:?}", started.error);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !pids.exists() {
        assert!(Instant::now() < deadline, "background shell never started");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let pids: Vec<String> = std::fs::read_to_string(&pids)
        .unwrap()
        .split_whitespace()
        .map(String::from)
        .collect();
    let alive = |pid: &str| {
        std::process::Command::new("/bin/kill")
            .args(["-0", pid])
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success()
    };
    assert!(pids.iter().all(|p| alive(p)));
    b.shutdown_background().await;
    let deadline = Instant::now() + Duration::from_secs(5);
    while pids.iter().any(|p| alive(p)) {
        assert!(
            Instant::now() < deadline,
            "background processes survived agent exit"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}
