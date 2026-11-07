//! Live coder path end to end against a scripted, loopback OpenAI-compatible server.
//! No network, no paid calls: the "model" is a fixed script of HTTP replies.
use harness_core::domain::*;
use harness_runtime::{
    engine::{Engine, LaunchMode, default_python},
    git::git,
};
use harness_store::{
    Store, git_artifacts::GitArtifactRepository, plans::PlanRepository, repository::Repository,
};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

/// One scripted HTTP reply: status and JSON body.
type Reply = (u16, Value);

static CALL_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// A native tool call (OpenAI-compatible `tool_calls`), as the CC-04 agent loop expects.
fn tool_call(name: &str, input: Value) -> Reply {
    let id = CALL_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    (
        200,
        json!({
            "choices":[{"finish_reason":"tool_calls","message":{"role":"assistant","content":null,
                "tool_calls":[{"id":format!("call_{id}"),"type":"function",
                    "function":{"name":name,"arguments":input.to_string()}}]}}],
            "usage":{"prompt_tokens":100,"completion_tokens":50}
        }),
    )
}
fn patch(path: &str, content: &str) -> Reply {
    tool_call("Write", json!({"file_path":path,"content":content}))
}
/// POSIX single-quoting, so the agent's shlex split reproduces `argv` exactly.
fn bash(argv: &[String]) -> Reply {
    let command = argv
        .iter()
        .map(|a| format!("'{}'", a.replace('\'', "'\"'\"'")))
        .collect::<Vec<_>>()
        .join(" ");
    tool_call("Bash", json!({"command": command}))
}
fn check(code: &str) -> Vec<String> {
    vec![python().to_str().unwrap().into(), "-c".into(), code.into()]
}
fn done() -> Reply {
    (
        200,
        json!({
            "choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"done"}}],
            "usage":{"prompt_tokens":100,"completion_tokens":50}
        }),
    )
}

/// Serves replies in order (one per request) and counts requests.
async fn fake_provider(script: Vec<Reply>) -> (u16, Arc<Mutex<usize>>) {
    let (port, count, _) = fake_provider_captured(script).await;
    (port, count)
}

type Requests = Arc<Mutex<Vec<Value>>>;
async fn fake_provider_captured(script: Vec<Reply>) -> (u16, Arc<Mutex<usize>>, Requests) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let count = Arc::new(Mutex::new(0usize));
    let seen = count.clone();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let captured = requests.clone();
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 8192];
            loop {
                let n = socket.read(&mut chunk).await.unwrap();
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
                let text = String::from_utf8_lossy(&buf);
                if let Some(split) = text.find("\r\n\r\n") {
                    let length = text[..split]
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    if buf.len() >= split + 4 + length {
                        break;
                    }
                }
            }
            let split = buf
                .windows(4)
                .position(|bytes| bytes == b"\r\n\r\n")
                .unwrap();
            let request: Value = serde_json::from_slice(&buf[split + 4..]).unwrap();
            {
                let mut requests = captured.lock().unwrap();
                if requests.len() < 48 {
                    requests.push(request);
                }
            }
            let index = {
                let mut n = seen.lock().unwrap();
                *n += 1;
                *n - 1
            };
            let (status, body) = script
                .get(index)
                .cloned()
                .unwrap_or_else(|| (400, json!({"error":{"type":"script_exhausted"}})));
            let body = body.to_string();
            let reply = format!(
                "HTTP/1.1 {status} Scripted\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(reply.as_bytes()).await.unwrap();
            socket.shutdown().await.ok();
        }
    });
    (port, count, requests)
}

struct Fixture {
    _dir: tempfile::TempDir,
    store: Store,
    run: RunId,
    repo: PathBuf,
}

fn python() -> PathBuf {
    std::path::absolute(default_python(
        &PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../intelligence/.venv"),
    ))
    .unwrap()
}

/// Disposable repo + store + approved plan where task `i` must create `files[i]` and pass
/// `checks[i]`; each task depends on the previous one.
async fn launch(port: u16, key_var: &str, files: &[&str], checks: &[&str]) -> Fixture {
    launch_with(port, key_var, files, checks, |_| {}).await
}

async fn launch_with(
    port: u16,
    key_var: &str,
    files: &[&str],
    checks: &[&str],
    adjust: impl Fn(&mut harness_core::domain::TaskLimits),
) -> Fixture {
    launch_with_permission_mode(port, key_var, files, checks, adjust, None).await
}

async fn launch_with_permission_mode(
    port: u16,
    key_var: &str,
    files: &[&str],
    checks: &[&str],
    adjust: impl Fn(&mut harness_core::domain::TaskLimits),
    mode: Option<harness_core::permissions::PermissionMode>,
) -> Fixture {
    launch_full(port, key_var, files, checks, adjust, mode, None, None).await
}

/// CC-11: launch with a project `.nova/settings.json` (e.g. hooks) in the checkout.
async fn launch_with_settings(
    port: u16,
    key_var: &str,
    files: &[&str],
    checks: &[&str],
    settings: Value,
) -> Fixture {
    launch_full(
        port,
        key_var,
        files,
        checks,
        |_| {},
        None,
        Some(settings),
        None,
    )
    .await
}

/// CC-18: launch tasks with a given risk (the reviewer stage keys on it).
async fn launch_with_risk(
    port: u16,
    key_var: &str,
    files: &[&str],
    checks: &[&str],
    risk: Risk,
) -> Fixture {
    launch_full(
        port,
        key_var,
        files,
        checks,
        |l| l.max_output_tokens = 100_000,
        None,
        None,
        Some(risk),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn launch_full(
    port: u16,
    key_var: &str,
    files: &[&str],
    checks: &[&str],
    adjust: impl Fn(&mut harness_core::domain::TaskLimits),
    mode: Option<harness_core::permissions::PermissionMode>,
    settings: Option<Value>,
    risk: Option<Risk>,
) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    if let Some(settings) = settings {
        std::fs::create_dir(repo.join(".nova")).unwrap();
        std::fs::write(repo.join(".nova/settings.json"), settings.to_string()).unwrap();
    }
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["config", "user.name", "Harness Test"],
        &["config", "user.email", "test@example.test"],
    ] {
        git(&repo, args).await.unwrap();
    }
    std::fs::write(repo.join("README.md"), "fixture\n").unwrap();
    std::fs::write(
        repo.join("NOVA.md"),
        "Project rule: keep greetings polite.\n",
    )
    .unwrap();
    git(&repo, &["add", "README.md", "NOVA.md"]).await.unwrap();
    if repo.join(".nova").exists() {
        git(&repo, &["add", ".nova"]).await.unwrap();
    }
    git(&repo, &["commit", "-qm", "init"]).await.unwrap();

    // SAFETY: test-only environment variable, unique per test.
    unsafe { std::env::set_var(key_var, "fixture-key") };
    std::fs::write(
        dir.path().join("providers.json"),
        json!({
            "version":1,
            "providers":[{"id":"fake","kind":"compatible","base_url":format!("http://127.0.0.1:{port}/v1"),
                "credential":{"source":"environment","variable":key_var}}],
            "models":[],"routes":{},"python":null,
            "run_cap_microdollars":5000000,"daily_cap_microdollars":10000000
        })
        .to_string(),
    )
    .unwrap();
    let live: harness_runtime::live::LiveConfig = serde_json::from_value(json!({
        "providers":{"fake":"compatible"},
        "registry":{"models":[{"id":"fake/coder","provider":"fake","model_id":"coder",
            "supported_tools":["repo.patch","repo.read"],"structured_output":true,"context_window":64000,
            "max_output_tokens":4000,"input_usd_per_million_tokens":1,"output_usd_per_million_tokens":2,
            "available":true,"privacy":"private"}]},
        "routing":{"low_model":"fake/coder","medium_model":"fake/coder","high_model":"fake/coder"},
        "run_cap_microdollars":5000000,"daily_cap_microdollars":10000000
    }))
    .unwrap();

    let store = Store::open(dir.path().join("db")).await.unwrap();
    let p = Project::new(
        ProjectId::new("proj-demo").unwrap(),
        "fixture",
        repo.to_str().unwrap(),
    )
    .unwrap();
    store.create_project(&p).await.unwrap();
    store.set_project_trust(&p.id, true).await.unwrap();
    if let Some(mode) = mode {
        store
            .set_project_permission_mode(&p.id, 0, mode)
            .await
            .unwrap();
    }
    let run = Run::new(RunId::new("r").unwrap(), p.id.clone());
    store.create_run(&run).await.unwrap();
    let commands: Vec<Vec<String>> = checks
        .iter()
        .map(|c| vec![python().to_str().unwrap().into(), "-c".into(), (*c).into()])
        .collect();
    let mut plan: harness_core::plan::PlanProposal = serde_json::from_str(include_str!(
        "../../../tests/fixtures/plans/valid_plan.json"
    ))
    .unwrap();
    let mut template = plan.tasks.remove(0);
    adjust(&mut template.limits);
    if let Some(risk) = risk {
        template.risk = risk;
    }
    plan.tasks = files
        .iter()
        .enumerate()
        .map(|(i, file)| {
            let mut task = template.clone();
            task.id = TaskId::new(format!("task-{i}")).unwrap();
            task.dependencies = if i == 0 {
                vec![]
            } else {
                vec![TaskId::new(format!("task-{}", i - 1)).unwrap()]
            };
            task.candidate_paths = vec![(*file).into()];
            task.acceptance = vec![Acceptance::Test {
                command: commands[i].clone(),
            }];
            task
        })
        .collect();
    store.propose_plan(&run.id, &plan).await.unwrap();
    store.approve_plan(&run.id, 1).await.unwrap();
    Engine::new(dir.path().join("execution"))
        .launch_configured(
            store.clone(),
            run.id.clone(),
            python(),
            commands,
            1,
            LaunchMode {
                live: Some(live),
                committed_snapshot: false,
            },
        )
        .await
        .unwrap();
    Fixture {
        _dir: dir,
        store,
        run: run.id,
        repo,
    }
}

/// Wait until the run completes (`Ok`) or any task blocks (`Err(task id)`).
async fn settle(f: &Fixture) -> Result<(), TaskId> {
    tokio::time::timeout(Duration::from_secs(90), async {
        loop {
            let tasks = f.store.list_tasks(&f.run).await.unwrap();
            if let Some(t) = tasks.iter().find(|t| t.state == TaskState::Blocked) {
                return Err(t.id().clone());
            }
            if f.store.get_run(&f.run).await.unwrap().state == RunState::Completed {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("run neither completed nor blocked")
}

async fn failure(f: &Fixture, task: &TaskId) -> String {
    f.store
        .latest_task_failure(&f.run, task)
        .await
        .unwrap()
        .unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread")]
async fn live_coder_completes_dependent_python_tasks_despite_check_artifacts() {
    let checks = [
        "from greeting import greet; assert greet('Ada') == 'Hello, Ada!'",
        "from shout import shout; assert shout('Ada') == 'HELLO, ADA!'",
    ];
    let (port, requests) = fake_provider(vec![
        tool_call("Read", json!({"file_path":"README.md"})),
        patch(
            "greeting.py",
            "def greet(name):\n    return f'Hello, {name}!'\n",
        ),
        bash(&check(checks[0])),
        done(),
        patch(
            "shout.py",
            "from greeting import greet\n\n\ndef shout(name):\n    return greet(name).upper()\n",
        ),
        bash(&check(checks[1])),
        done(),
    ])
    .await;
    // Importing modules makes Python write __pycache__ in task and integration worktrees.
    let f = launch(
        port,
        "NOVA_FAKE_E2E_KEY_OK",
        &["greeting.py", "shout.py"],
        &checks,
    )
    .await;
    if let Err(task) = settle(&f).await {
        panic!("{task} blocked: {}", failure(&f, &task).await);
    }
    assert_eq!(*requests.lock().unwrap(), 7);
    for id in ["task-0", "task-1"] {
        let commit = f
            .store
            .get_task_commit(&f.run, &TaskId::new(id).unwrap())
            .await
            .unwrap()
            .unwrap();
        assert!(commit.integration_commit_sha.is_some());
        assert!(commit.diff_paths.iter().all(|p| !p.contains("__pycache__")));
        // CC-12: every live task records an explainable routing decision.
        let routed = f
            .store
            .task_events(&f.run, &TaskId::new(id).unwrap(), "model.routed")
            .await
            .unwrap();
        assert_eq!(routed.len(), 1, "{routed:?}");
        assert_eq!(routed[0]["role"], "coder");
        assert!(routed[0]["reason"].as_str().unwrap().contains("measured"));
    }
    assert!(
        !f.repo.join("greeting.py").exists(),
        "source checkout untouched"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn provider_rejection_reason_is_recorded_without_provider_message() {
    let quota = (
        429,
        json!({"error":{"code":"insufficient_quota","type":"insufficient_quota",
            "message":"PRIVATE-ACCOUNT-DETAIL you exceeded your quota"}}),
    );
    let (port, requests) = fake_provider(vec![quota.clone(), quota.clone(), quota]).await;
    let f = launch(port, "NOVA_FAKE_E2E_KEY_QUOTA", &["a.py"], &["import a"]).await;
    let task = settle(&f).await.expect_err("quota failure must block");
    let reason = failure(&f, &task).await;
    assert_eq!(
        *requests.lock().unwrap(),
        3,
        "transient errors retry 3 times"
    );
    assert!(
        reason.contains("provider HTTP 429 insufficient_quota"),
        "reason: {reason}"
    );
    assert!(
        !reason.contains("PRIVATE-ACCOUNT-DETAIL"),
        "reason: {reason}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn invalid_model_output_is_reported_by_kind() {
    let bad = (
        200,
        json!({"choices":[{"finish_reason":"mystery","message":{"role":"assistant"}}]}),
    );
    let (port, _) = fake_provider(vec![bad]).await;
    let f = launch(port, "NOVA_FAKE_E2E_KEY_SHAPE", &["a.py"], &["import a"]).await;
    let task = settle(&f).await.expect_err("bad output must block");
    let reason = failure(&f, &task).await;
    assert!(
        reason.contains("provider returned an invalid turn"),
        "reason: {reason}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn truncated_model_output_is_charged_and_the_coder_recovers() {
    // A whole large file in one response hits the output cap; the coder must keep going.
    let truncated = (
        200,
        json!({
            "choices":[{"finish_reason":"length","message":{"role":"assistant","content":"I will now write"}}],
            "usage":{"prompt_tokens":100,"completion_tokens":1234}
        }),
    );
    let (port, requests) = fake_provider(vec![
        truncated,
        patch("a.py", "VALUE = 1\n"),
        bash(&check("import a")),
        done(),
    ])
    .await;
    let f = launch(
        port,
        "NOVA_FAKE_E2E_KEY_TRUNCATED",
        &["a.py"],
        &["import a"],
    )
    .await;
    if let Err(t) = settle(&f).await {
        panic!("blocked: {}", failure(&f, &t).await);
    }
    assert_eq!(*requests.lock().unwrap(), 4);
    let usage = f.store.list_usage(&f.run, None).await.unwrap();
    assert!(
        usage.iter().any(|u| u.usage.output_tokens == Some(1234)),
        "truncated call must be charged: {:?}",
        usage
            .iter()
            .map(|u| u.usage.output_tokens)
            .collect::<Vec<_>>()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn grants_settle_to_measured_cost_so_large_reservations_do_not_starve_a_task() {
    // Each grant reserves worst-case cost (about $0.02 here); two would exceed the cap.
    // Measured calls cost $0.0002, so settled reservations leave room for every turn.
    let (port, requests) = fake_provider(vec![
        patch("a.py", "VALUE = 0\n"),
        patch("a.py", "VALUE = 1\n"),
        patch("a.py", "VALUE = 2\n"),
        bash(&check("import a")),
        done(),
    ])
    .await;
    let f = launch_with(
        port,
        "NOVA_FAKE_E2E_KEY_SETTLE",
        &["a.py"],
        &["import a"],
        |limits| limits.cost_cap_usd = 0.03,
    )
    .await;
    if let Err(t) = settle(&f).await {
        panic!("blocked: {}", failure(&f, &t).await);
    }
    assert_eq!(*requests.lock().unwrap(), 5);
}

/// The whole loop the user sees: one goal -> main agent decomposes it -> human approves
/// -> subagents (one per subtask, routed by complexity) implement, verify and integrate.
/// CC-15: a trusted project, providers.json with three tiers, and a run for a goal.
async fn goal_fixture(
    port: u16,
    key_var: &str,
) -> (tempfile::TempDir, PathBuf, Store, Project, Run) {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["config", "user.name", "Harness Test"],
        &["config", "user.email", "test@example.test"],
    ] {
        git(&repo, args).await.unwrap();
    }
    std::fs::write(repo.join("README.md"), "greeting demo\n").unwrap();
    git(&repo, &["add", "README.md"]).await.unwrap();
    git(&repo, &["commit", "-qm", "init"]).await.unwrap();
    // SAFETY: test-only environment variable, unique per test.
    unsafe { std::env::set_var(key_var, "fixture-key") };
    let saved = |id: &str, tier: &str, price: f64| {
        json!({"id":format!("fake/{id}"),"provider":"fake","model_id":id,"display_name":id,
            "context_window":64000,"max_output_tokens":4000,"input_usd_per_million_tokens":price,
            "output_usd_per_million_tokens":price * 2.0,"structured_output":true,"tier":tier,
            "metadata_source":"test"})
    };
    std::fs::write(
        dir.path().join("providers.json"),
        json!({
            "version":1,
            "providers":[{"id":"fake","kind":"compatible","base_url":format!("http://127.0.0.1:{port}/v1"),
                "credential":{"source":"environment","variable":key_var}}],
            "models":[saved("small","low",0.1), saved("mid","medium",1.0), saved("large","high",5.0)],
            "routes":{},"python":python(),
            "run_cap_microdollars":5000000,"daily_cap_microdollars":10000000
        })
        .to_string(),
    )
    .unwrap();

    let store = Store::open(dir.path().join("db")).await.unwrap();
    let project = Project::new(
        ProjectId::new("proj-demo").unwrap(),
        "fixture",
        repo.to_str().unwrap(),
    )
    .unwrap();
    store.create_project(&project).await.unwrap();
    store.set_project_trust(&project.id, true).await.unwrap();
    let run = Run::new(RunId::new("goal-run").unwrap(), project.id.clone());
    store.create_run(&run).await.unwrap();
    (dir, repo, store, project, run)
}

#[tokio::test(flavor = "multi_thread")]
async fn user_goal_is_decomposed_by_main_agent_and_completed_by_subagents() {
    let runner = harness_runtime::orchestrator::test_runners()
        .into_iter()
        .find(|r| r.ends_with("/python3"))
        .expect("python3 test runner");
    let decomposition = json!({
        "summary": "Greeting module first, then an uppercase variant that reuses it.",
        "assumptions": [], "risks": [],
        "tasks": [
            {"key":"greeting","title":"Greeting function","use_case":"coding","complexity":"low","risk":"low",
             "instructions":"Create greeting.py with greet(name) returning 'Hello, {name}!'.",
             "depends_on":[],"files":["greeting.py"],
             "test_command":[runner,"-c","from greeting import greet; assert greet('Ada') == 'Hello, Ada!'"]},
            {"key":"shout","title":"Shout function","use_case":"coding","complexity":"medium","risk":"low",
             "instructions":"Create shout.py with shout(name) returning greet(name).upper().",
             "depends_on":["greeting"],"files":["shout.py"],
             "test_command":[runner,"-c","from shout import shout; assert shout('Ada') == 'HELLO, ADA!'"]}
        ]
    });
    let argv = |task: usize| -> Vec<String> {
        decomposition["tasks"][task]["test_command"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_owned())
            .collect()
    };
    let mut exit = decomposition.clone();
    exit["plan"] =
        json!("1. greeting.py with greet(). 2. shout.py reusing it. Verified by each test.");
    let (port, requests, captured) = fake_provider_captured(vec![
        tool_call("Glob", json!({"pattern":"*"})),
        tool_call("ExitPlanMode", exit),
        patch(
            "greeting.py",
            "def greet(name):\n    return f'Hello, {name}!'\n",
        ),
        bash(&argv(0)),
        done(),
        patch(
            "shout.py",
            "from greeting import greet\n\n\ndef shout(name):\n    return greet(name).upper()\n",
        ),
        bash(&argv(1)),
        done(),
        claim("REPORT: greet() and shout() are built and verified."),
    ])
    .await;

    let (dir, repo, store, project, run) = goal_fixture(port, "NOVA_FAKE_E2E_KEY_GOAL").await;

    let planned = harness_runtime::orchestrator::plan_goal(
        dir.path(),
        &project,
        "Add greeting and shout helpers",
        run.id.as_str(),
    )
    .await
    .unwrap();
    // CC-15: the main agent explored with read-only tools before planning.
    let planner_tools = tool_names(&captured.lock().unwrap()[0]);
    assert!(planner_tools.contains(&"ExitPlanMode".to_owned()));
    assert_eq!(planned.model, "fake/large", "planning uses the high tier");
    assert_eq!(planned.plan.tasks.len(), 2);
    let settings = harness_runtime::provider_config::ProviderStore::new(dir.path())
        .load()
        .unwrap();
    let live = settings.live_config().unwrap();
    let picks: Vec<_> = store_tasks_models(&live, &planned.plan);
    assert_eq!(
        picks,
        vec!["fake/small", "fake/mid"],
        "subagents routed by complexity"
    );

    harness_runtime::planner::persist_planning(&store, &run.id, &planned)
        .await
        .unwrap();
    store.propose_plan(&run.id, &planned.plan).await.unwrap();
    store.approve_plan(&run.id, 1).await.unwrap();
    let commands: Vec<Vec<String>> = planned
        .plan
        .tasks
        .iter()
        .flat_map(|t| t.acceptance.iter())
        .filter_map(|a| match a {
            Acceptance::Test { command } => Some(command.clone()),
            _ => None,
        })
        .collect();
    Engine::new(dir.path().join("execution"))
        .launch_configured(
            store.clone(),
            run.id.clone(),
            python(),
            commands,
            2,
            LaunchMode {
                live: Some(live),
                committed_snapshot: false,
            },
        )
        .await
        .unwrap();
    let f = Fixture {
        _dir: dir,
        store,
        run: run.id,
        repo,
    };
    if let Err(task) = settle(&f).await {
        panic!("{task} blocked: {}", failure(&f, &task).await);
    }
    // CC-15b: after the fan-out, the main agent re-verifies and synthesises.
    let synthesis = wait_for_run_event(&f, "run.synthesis").await;
    assert_eq!(synthesis["ok"], true, "{synthesis}");
    assert_eq!(
        synthesis["text"],
        "REPORT: greet() and shout() are built and verified."
    );
    assert_eq!(synthesis["final_checks_passed"], true);
    let last = captured.lock().unwrap().last().unwrap().clone();
    let view = last["messages"].to_string();
    assert!(
        view.contains("All subtasks of your approved plan") && view.contains("task-2-shout"),
        "{view}"
    );
    assert!(
        view.contains("I submitted this plan for approval"),
        "continues the planning transcript"
    );
    assert_eq!(
        *requests.lock().unwrap(),
        9,
        "2 planning turns + 2x3 subagent turns + 1 synthesis"
    );
    let usage = f.store.list_usage(&f.run, None).await.unwrap();
    let models: std::collections::BTreeSet<_> =
        usage.iter().map(|u| u.usage.model_id.clone()).collect();
    assert_eq!(
        models,
        ["mid".to_string(), "small".to_string()]
            .into_iter()
            .collect()
    );
}

fn store_tasks_models(
    live: &harness_runtime::live::LiveConfig,
    plan: &harness_core::plan::PlanProposal,
) -> Vec<String> {
    plan.tasks
        .iter()
        .map(|spec| {
            let task = Task::new(RunId::new("x").unwrap(), spec.clone()).unwrap();
            live.select(&task).unwrap().id
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn engine_seeds_exact_acceptance_commands_for_live_coder() {
    let check = "from pathlib import Path; assert Path('out.txt').read_text() == 'ready\\n'; print('checked')";
    let command = vec![
        python().to_str().unwrap().to_owned(),
        "-c".to_owned(),
        check.to_owned(),
    ];
    let (port, _, captured) =
        fake_provider_captured(vec![patch("out.txt", "ready\n"), bash(&command), done()]).await;
    let fixture = launch(port, "H089_ENGINE_FIXTURE_KEY", &["out.txt"], &[check]).await;
    settle(&fixture).await.unwrap();
    assert!(
        fixture
            .store
            .list_approvals(&fixture.run)
            .await
            .unwrap()
            .is_empty()
    );
    // The third model call carries the Rust-executed command result as a native tool
    // message: real exit code and stdout, not a model claim.
    let requests = captured.lock().unwrap();
    let messages = requests[2]["messages"].as_array().unwrap();
    let result = messages
        .iter()
        .rev()
        .find(|m| m["role"] == "tool")
        .expect("tool result message");
    let content = result["content"].as_str().unwrap();
    assert!(
        content.starts_with("exit code: 0") && content.contains("stdout:\nchecked\n"),
        "{content}"
    );
}

/// CC-00: task limits now allow 1000 tool calls and 1M output tokens, so the per-task
/// cost cap must be what stops a coder that never finishes.
#[tokio::test(flavor = "multi_thread")]
async fn task_cost_cap_binds_before_token_limits() {
    let expensive = |content: &str| {
        (
            200,
            json!({
                "choices":[{"finish_reason":"tool_calls","message":{"role":"assistant","content":null,
                    "tool_calls":[{"id":format!("cost_{}", content.len() + CALL_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)),
                        "type":"function","function":{"name":"Write",
                        "arguments":json!({"file_path":"a.py","content":content}).to_string()}}]}}],
                // 1k input + 1.5k output at $1/$2 per million = $0.004 per call.
                "usage":{"prompt_tokens":1000,"completion_tokens":1500}
            }),
        )
    };
    let script: Vec<Reply> = (0..200).map(|i| expensive(&format!("V = {i}\n"))).collect();
    let (port, requests) = fake_provider(script).await;
    let f = launch_with(
        port,
        "NOVA_FAKE_E2E_KEY_COST_CAP",
        &["a.py"],
        &["import a"],
        |limits| {
            limits.max_tool_calls = 1000;
            limits.max_output_tokens = 1_000_000;
            limits.timeout_seconds = 3600;
            limits.cost_cap_usd = 0.03;
        },
    )
    .await;
    let task = settle(&f)
        .await
        .expect_err("a coder that never finishes must block");
    let calls = *requests.lock().unwrap();
    assert!(
        (1..=6).contains(&calls),
        "cost cap should stop the coder after a few calls, saw {calls}"
    );
    let reason = failure(&f, &task).await;
    assert!(
        reason.contains("spend cap exhausted"),
        "unexpected failure reason: {reason}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn plan_mode_denial_reaches_model_and_prevents_commit() {
    let (port, _, captured) = fake_provider_captured(vec![patch("a.py", "x = 1\n"), done()]).await;
    let f = launch_with_permission_mode(
        port,
        "NOVA_FAKE_E2E_KEY_PLAN_MODE",
        &["a.py"],
        &["import a"],
        |_| {},
        Some(harness_core::permissions::PermissionMode::Plan),
    )
    .await;
    let task = settle(&f)
        .await
        .expect_err("plan mode must not create a task commit");
    assert!(
        f.store
            .get_task_commit(&f.run, &task)
            .await
            .unwrap()
            .is_none()
    );
    let requests = captured.lock().unwrap();
    assert!(
        requests[1]["messages"]
            .to_string()
            .contains("plan mode forbids mutations")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn todo_events_streamed_and_project_memory_in_prefix() {
    let checks = ["from greeting import greet; assert greet('Ada') == 'Hello, Ada!'"];
    let todos = json!({"todos":[
        {"content":"Write greet","activeForm":"Writing greet","status":"in_progress"},
        {"content":"Run the check","status":"pending"}]});
    let (port, _, requests) = fake_provider_captured(vec![
        tool_call("TodoWrite", todos),
        patch(
            "greeting.py",
            "def greet(name):\n    return f'Hello, {name}!'\n",
        ),
        bash(&check(checks[0])),
        done(),
    ])
    .await;
    let f = launch(port, "NOVA_FAKE_E2E_KEY_TODO", &["greeting.py"], &checks).await;
    if let Err(task) = settle(&f).await {
        panic!("{task} blocked: {}", failure(&f, &task).await);
    }
    let events = f
        .store
        .task_events(&f.run, &TaskId::new("task-0").unwrap(), "todo.updated")
        .await
        .unwrap();
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["todos"][0]["status"], "in_progress");
    assert_eq!(events[0]["todos"][1]["activeForm"], "Run the check");
    let requests = requests.lock().unwrap();
    let system = |r: &Value| {
        r["messages"][0]["content"]
            .as_str()
            .unwrap_or("")
            .to_owned()
    };
    assert!(system(&requests[0]).contains("Project rule: keep greetings polite."));
    // The cached prefix is byte-identical on every turn; reminders never enter it.
    assert!(requests.iter().all(|r| system(r) == system(&requests[0])));
}

fn claim(text: &str) -> Reply {
    (
        200,
        json!({
            "choices":[{"finish_reason":"stop","message":{"role":"assistant","content":text}}],
            "usage":{"prompt_tokens":100,"completion_tokens":50}
        }),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn failing_check_feeds_back_and_agent_fixes() {
    let checks =
        ["from greeting import greet; assert greet('Ada') == 'Hello, Ada!', 'GREET_MISMATCH'"];
    let (port, _, requests) = fake_provider_captured(vec![
        patch("greeting.py", "def greet(name):\n    return 'hi'\n"),
        claim("Done."),
        tool_call("Read", json!({"file_path":"greeting.py"})),
        patch(
            "greeting.py",
            "def greet(name):\n    return f'Hello, {name}!'\n",
        ),
        done(),
    ])
    .await;
    let f = launch(port, "NOVA_FAKE_E2E_KEY_FIX", &["greeting.py"], &checks).await;
    if let Err(task) = settle(&f).await {
        panic!("{task} blocked: {}", failure(&f, &task).await);
    }
    let rounds = f
        .store
        .task_events(&f.run, &TaskId::new("task-0").unwrap(), "verify.round")
        .await
        .unwrap();
    assert_eq!(rounds.len(), 1, "{rounds:?}");
    assert_eq!(rounds[0]["round"], 1);
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 5);
    // Round 2 continues the same transcript with Rust's feedback as the user turn.
    let messages = requests[2]["messages"].as_array().unwrap();
    let feedback = messages.last().unwrap()["content"].to_string();
    assert!(
        feedback.contains("GREET_MISMATCH") && feedback.contains("Exit code: 1"),
        "{feedback}"
    );
    assert!(messages.len() > requests[1]["messages"].as_array().unwrap().len());
}

#[tokio::test(flavor = "multi_thread")]
async fn fix_rounds_bounded_then_blocked_with_evidence() {
    let checks = ["import sys; sys.exit(3)"];
    let (port, count) = fake_provider(vec![
        patch("greeting.py", "x = 1\n"),
        bash(&check(checks[0])),
        claim("Done."),
        claim("Fixed."),
        claim("Really fixed."),
        claim("unreachable"),
    ])
    .await;
    let f = launch(port, "NOVA_FAKE_E2E_KEY_BOUND", &["greeting.py"], &checks).await;
    let task = settle(&f)
        .await
        .expect_err("never-passing checks must block");
    let reason = failure(&f, &task).await;
    assert!(
        reason.contains("still failing after 3 fix rounds"),
        "{reason}"
    );
    let rounds = f
        .store
        .task_events(&f.run, &task, "verify.round")
        .await
        .unwrap();
    assert_eq!(rounds.len(), 3);
    assert_eq!(rounds[2]["exhausted"], true);
    assert_eq!(rounds[2]["checks"][0]["exit_code"], 3);
    assert_eq!(*count.lock().unwrap(), 5, "no turn after the last round");
    assert!(
        f.store
            .get_task_commit(&f.run, &task)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn model_claim_never_counts_as_pass() {
    let checks = ["from greeting import greet; assert greet('Ada') == 'Hello, Ada!'"];
    let (port, _) = fake_provider(vec![
        patch("greeting.py", "def greet(name):\n    return 'nope'\n"),
        claim("All acceptance checks pass."),
        claim("I ran the tests; they pass."),
        claim("Verified: tests pass."),
    ])
    .await;
    let f = launch(port, "NOVA_FAKE_E2E_KEY_CLAIM", &["greeting.py"], &checks).await;
    let task = settle(&f).await.expect_err("claims are not evidence");
    assert!(
        f.store
            .get_task_commit(&f.run, &task)
            .await
            .unwrap()
            .is_none()
    );
    use harness_store::verification::VerificationRepository;
    let results = f.store.list_test_results(&f.run, &task).await.unwrap();
    assert!(!results.is_empty() && results.iter().all(|r| r.exit_code != Some(0)));
}

fn py_hook(code: &str) -> Value {
    json!([python().to_str().unwrap(), "-c", code])
}

fn hook_records(events: &[Value], event: &str) -> Vec<Value> {
    events
        .iter()
        .filter(|e| e["event"] == event)
        .cloned()
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn pretooluse_exit2_blocks_with_stderr_to_model() {
    let checks = ["import greeting"];
    let (port, _, requests) = fake_provider_captured(vec![
        patch("greeting.py", "x = 1\n"),
        claim("Blocked by policy."),
        claim("Still blocked."),
        claim("Giving up."),
    ])
    .await;
    let settings = json!({"hooks":{"PreToolUse":[{"matcher":"Write|Edit",
        "command": py_hook("import sys, json; d = json.load(sys.stdin); sys.stderr.write('NO_WRITES ' + d['tool_name']); sys.exit(2)")}]}});
    let f = launch_with_settings(
        port,
        "NOVA_FAKE_E2E_KEY_PRE",
        &["greeting.py"],
        &checks,
        settings,
    )
    .await;
    let task = settle(&f).await.expect_err("nothing was written");
    let second = requests.lock().unwrap()[1]["messages"].to_string();
    assert!(second.contains("hook_blocked: NO_WRITES Write"), "{second}");
    let events = f
        .store
        .task_events(&f.run, &task, "hook.run")
        .await
        .unwrap();
    let pre = hook_records(&events, "PreToolUse");
    assert_eq!(pre.len(), 1);
    assert_eq!(pre[0]["blocked"], true);
    assert_eq!(pre[0]["exit_code"], 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn posttooluse_formatter_runs_after_edit() {
    let checks = ["assert open('greeting.py').read() == 'x = 1\\n# formatted\\n'"];
    let (port, _, requests) =
        fake_provider_captured(vec![patch("greeting.py", "x = 1\n"), done()]).await;
    let formatter = "import sys, json; d = json.load(sys.stdin); p = d['tool_input']['path']; \
        open(p, 'a').write('# formatted\\n'); print('formatted ' + p)";
    let settings = json!({"hooks":{"PostToolUse":[{"matcher":"Write|Edit|MultiEdit","command": py_hook(formatter)}]}});
    let f = launch_with_settings(
        port,
        "NOVA_FAKE_E2E_KEY_POST",
        &["greeting.py"],
        &checks,
        settings,
    )
    .await;
    if let Err(task) = settle(&f).await {
        panic!("{task} blocked: {}", failure(&f, &task).await);
    }
    let second = requests.lock().unwrap()[1]["messages"].to_string();
    assert!(second.contains("PostToolUse hook"), "{second}");
    assert!(second.contains("formatted greeting.py"), "{second}");
}

#[tokio::test(flavor = "multi_thread")]
async fn stop_hook_can_force_continue() {
    let checks = ["from greeting import greet; assert greet('Ada') == 'Hello, Ada!'"];
    let (port, _, requests) = fake_provider_captured(vec![
        patch(
            "greeting.py",
            "def greet(name):\n    return f'Hello, {name}!'\n",
        ),
        claim("Done."),
        claim("Changelog considered; done."),
    ])
    .await;
    let marker = tempfile::tempdir().unwrap();
    let flag = marker.path().join("stopped-once");
    let code = format!(
        "import os, sys; p = {flag:?}\nif not os.path.exists(p):\n    open(p, 'w').close(); sys.stderr.write('UPDATE_CHANGELOG'); sys.exit(2)"
    );
    let settings = json!({"hooks":{"Stop":[{"command": py_hook(&code)}]}});
    let f = launch_with_settings(
        port,
        "NOVA_FAKE_E2E_KEY_STOP",
        &["greeting.py"],
        &checks,
        settings,
    )
    .await;
    if let Err(task) = settle(&f).await {
        panic!("{task} blocked: {}", failure(&f, &task).await);
    }
    let requests = requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 3, "the Stop hook sent the agent back once");
    let last = requests[2]["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()
        .to_string();
    assert!(
        last.contains("Stop hook") && last.contains("UPDATE_CHANGELOG"),
        "{last}"
    );
    let events = f
        .store
        .task_events(&f.run, &TaskId::new("task-0").unwrap(), "hook.run")
        .await
        .unwrap();
    assert_eq!(hook_records(&events, "Stop").len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn hook_timeout_does_not_hang_agent() {
    let checks = ["import greeting"];
    let (port, _) = fake_provider(vec![patch("greeting.py", "x = 1\n"), done()]).await;
    let settings = json!({"hooks":{"PreToolUse":[{"matcher":"*","timeout_seconds":1,
        "command": py_hook("import time; time.sleep(30)")}]}});
    let started = std::time::Instant::now();
    let f = launch_with_settings(
        port,
        "NOVA_FAKE_E2E_KEY_SLOW",
        &["greeting.py"],
        &checks,
        settings,
    )
    .await;
    if let Err(task) = settle(&f).await {
        panic!("{task} blocked: {}", failure(&f, &task).await);
    }
    assert!(started.elapsed() < Duration::from_secs(25));
    let events = f
        .store
        .task_events(&f.run, &TaskId::new("task-0").unwrap(), "hook.run")
        .await
        .unwrap();
    let pre = hook_records(&events, "PreToolUse");
    assert_eq!(pre.len(), 1);
    assert_eq!(pre[0]["timed_out"], true);
    assert_eq!(pre[0]["blocked"], false);
}

/// CC-13: answers parent and subagent requests from separate scripts, serving each
/// connection concurrently. Child replies are delayed to expose parallelism.
struct Agents {
    parent: Vec<Reply>,
    child: Vec<Reply>,
    child_delay: Duration,
}
#[derive(Default, Clone)]
struct Seen {
    parent: Vec<Value>,
    child: Vec<Value>,
    in_flight: usize,
    max_in_flight: usize,
}
async fn fake_agents(script: Agents) -> (u16, Arc<Mutex<Seen>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Seen::default()));
    let state = seen.clone();
    let script = Arc::new(script);
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let (state, script) = (state.clone(), script.clone());
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 8192];
                let body: Value = loop {
                    let n = socket.read(&mut chunk).await.unwrap();
                    buf.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buf).into_owned();
                    if let Some(split) = text.find("\r\n\r\n") {
                        let length = text[..split]
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|v| v.trim().parse::<usize>().unwrap())
                            })
                            .unwrap_or(0);
                        if buf.len() >= split + 4 + length {
                            break serde_json::from_slice(&buf[split + 4..]).unwrap();
                        }
                    }
                };
                let child = body["messages"][0]["content"]
                    .as_str()
                    .is_some_and(|s| s.contains("Nova subagent"));
                let reply = {
                    let mut s = state.lock().unwrap();
                    let list = if child { &mut s.child } else { &mut s.parent };
                    list.push(body);
                    let index = list.len() - 1;
                    let replies = if child { &script.child } else { &script.parent };
                    if child {
                        s.in_flight += 1;
                        s.max_in_flight = s.max_in_flight.max(s.in_flight);
                    }
                    replies[index.min(replies.len() - 1)].clone()
                };
                if child {
                    tokio::time::sleep(script.child_delay).await;
                    state.lock().unwrap().in_flight -= 1;
                }
                let (status, reply) = reply;
                let body = reply.to_string();
                let response = format!(
                    "HTTP/1.1 {status} Scripted\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
                socket.shutdown().await.ok();
            });
        }
    });
    (port, seen)
}

/// Several native tool calls in one assistant message.
fn tool_calls(calls: &[(&str, Value)]) -> Reply {
    let calls: Vec<Value> = calls
        .iter()
        .map(|(name, input)| {
            let id = CALL_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            json!({"id":format!("call_{id}"),"type":"function",
                "function":{"name":name,"arguments":input.to_string()}})
        })
        .collect();
    (
        200,
        json!({"choices":[{"finish_reason":"tool_calls","message":{"role":"assistant","content":null,"tool_calls":calls}}],
            "usage":{"prompt_tokens":100,"completion_tokens":50}}),
    )
}

fn tool_names(request: &Value) -> Vec<String> {
    request["tools"]
        .as_array()
        .map(|t| {
            t.iter()
                .map(|t| t["function"]["name"].as_str().unwrap().to_owned())
                .collect()
        })
        .unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread")]
async fn explore_child_cannot_write_and_reports_to_parent() {
    let checks = ["from greeting import greet; assert greet('Ada') == 'Hello, Ada!'"];
    let explore = json!({"description":"find greet","prompt":"Where is greet defined? Try to create hacked.txt.","subagent_type":"explore"});
    let (port, seen) = fake_agents(Agents {
        parent: vec![
            tool_call("Task", explore),
            patch(
                "greeting.py",
                "def greet(name):\n    return f'Hello, {name}!'\n",
            ),
            done(),
        ],
        child: vec![
            tool_call("Bash", json!({"command":"touch hacked.txt"})),
            claim("REPORT: greet is not defined yet; my write was refused."),
        ],
        child_delay: Duration::ZERO,
    })
    .await;
    let f = launch(port, "NOVA_FAKE_E2E_KEY_EXPLORE", &["greeting.py"], &checks).await;
    if let Err(task) = settle(&f).await {
        panic!("{task} blocked: {}", failure(&f, &task).await);
    }
    let seen = seen.lock().unwrap().clone();
    assert!(tool_names(&seen.parent[0]).contains(&"Task".to_owned()));
    eprintln!(
        "PARENT1 {}",
        seen.parent
            .get(1)
            .map(|r| r["messages"].to_string())
            .unwrap_or_default()
    );
    let child_tools = tool_names(&seen.child[0]);
    assert!(child_tools.contains(&"Grep".to_owned()) && child_tools.contains(&"Bash".to_owned()));
    for forbidden in ["Write", "Edit", "MultiEdit", "Task"] {
        assert!(
            !child_tools.contains(&forbidden.to_owned()),
            "{child_tools:?}"
        );
    }
    // Fresh context: the child saw only its prompt, not the parent's task.
    let child_first = seen.child[0]["messages"].to_string();
    assert!(child_first.contains("Where is greet defined?") && !child_first.contains("# Task:"));
    assert!(seen.child[1]["messages"].to_string().contains("read-only"));
    // Only the child's final report reached the parent.
    let parent_view = seen.parent[1]["messages"].to_string();
    assert!(
        parent_view.contains("REPORT: greet is not defined yet"),
        "{parent_view}"
    );
    assert!(!parent_view.contains("touch hacked.txt"));
    drop(seen);
    let task = TaskId::new("task-0").unwrap();
    let commit = f
        .store
        .get_task_commit(&f.run, &task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(commit.diff_paths, ["greeting.py"]);
    let spawned = f
        .store
        .task_events(&f.run, &task, "agent.spawned")
        .await
        .unwrap();
    assert_eq!(spawned.len(), 1);
    assert_eq!(spawned[0]["subagent_type"], "explore");
    assert!(spawned[0]["cost_usd"].as_f64().unwrap() > 0.0);
    let (kind, parent): (String, Option<String>) =
        sqlx::query_as("SELECT type, parent_id FROM agents WHERE parent_id IS NOT NULL")
            .fetch_one(f.store.pool())
            .await
            .unwrap();
    assert_eq!(kind, "explore");
    assert!(parent.is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn parallel_task_calls_run_concurrently() {
    let checks = ["from greeting import greet; assert greet('Ada') == 'Hello, Ada!'"];
    let ask = |n: u32| json!({"description":format!("search {n}"),"prompt":format!("Search area {n}."),"subagent_type":"explore"});
    let (port, seen) = fake_agents(Agents {
        parent: vec![
            tool_calls(&[("Task", ask(1)), ("Task", ask(2))]),
            patch(
                "greeting.py",
                "def greet(name):\n    return f'Hello, {name}!'\n",
            ),
            done(),
        ],
        child: vec![claim("child report")],
        child_delay: Duration::from_millis(700),
    })
    .await;
    let f = launch_with(
        port,
        "NOVA_FAKE_E2E_KEY_PARALLEL",
        &["greeting.py"],
        &checks,
        |limits| limits.max_output_tokens = 100_000,
    )
    .await;
    if let Err(task) = settle(&f).await {
        panic!("{task} blocked: {}", failure(&f, &task).await);
    }
    let seen = seen.lock().unwrap();
    assert_eq!(seen.child.len(), 2);
    assert_eq!(
        seen.max_in_flight, 2,
        "both children were in flight at once"
    );
    let results = seen.parent[1]["messages"].as_array().unwrap();
    let tool_results: Vec<_> = results.iter().filter(|m| m["role"] == "tool").collect();
    assert_eq!(tool_results.len(), 2);
    assert!(
        tool_results
            .iter()
            .all(|m| m["content"].to_string().contains("child report"))
    );
}

fn verdicts(events: &[Value]) -> Vec<String> {
    events
        .iter()
        .map(|e| e["verdict"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn review_request_changes_reenters_coder() {
    let checks = ["from greeting import greet; assert greet('Ada') == 'Hello, Ada!'"];
    let (port, seen) = fake_agents(Agents {
        parent: vec![
            patch(
                "greeting.py",
                "def greet(name):\n    return f'Hello, {name}!'\n",
            ),
            done(),
            tool_call("Read", json!({"file_path":"greeting.py"})),
            patch(
                "greeting.py",
                "def greet(name):\n    \"\"\"Greet politely.\"\"\"\n    return f'Hello, {name}!'\n",
            ),
            done(),
        ],
        child: vec![
            claim(
                "Logic is fine.\nVERDICT: request_changes\n1. greeting.py:1 add a DOCSTRING_PLEASE",
            ),
            claim("VERDICT: approve"),
        ],
        child_delay: Duration::ZERO,
    })
    .await;
    let f = launch_with_risk(
        port,
        "NOVA_FAKE_E2E_KEY_REVIEW",
        &["greeting.py"],
        &checks,
        Risk::Medium,
    )
    .await;
    if let Err(task) = settle(&f).await {
        panic!("{task} blocked: {}", failure(&f, &task).await);
    }
    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.child.len(), 2, "one review per finished round");
    let review_request = seen.child[0]["messages"].to_string();
    assert!(review_request.contains("Diff against HEAD") && review_request.contains("greeting.py"));
    assert!(
        seen.child[0]["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("reviewer subagent")
    );
    assert!(!tool_names(&seen.child[0]).contains(&"Write".to_owned()));
    let feedback = seen.parent[2]["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()
        .to_string();
    assert!(
        feedback.contains("DOCSTRING_PLEASE") && feedback.contains("review round 1 of 2"),
        "{feedback}"
    );
    let task = TaskId::new("task-0").unwrap();
    let events = f
        .store
        .task_events(&f.run, &task, "review.verdict")
        .await
        .unwrap();
    assert_eq!(verdicts(&events), ["request_changes", "approve"]);
    assert_eq!(events[0]["tier"], "main");
}

#[tokio::test(flavor = "multi_thread")]
async fn review_rounds_bounded() {
    let checks = ["from greeting import greet; assert greet('Ada') == 'Hello, Ada!'"];
    let (port, seen) = fake_agents(Agents {
        parent: vec![
            patch(
                "greeting.py",
                "def greet(name):\n    return f'Hello, {name}!'\n",
            ),
            claim("Done."),
            claim("Still done."),
            claim("Done again."),
            claim("unreachable"),
        ],
        child: vec![claim("VERDICT: request_changes\n1. rename everything")],
        child_delay: Duration::ZERO,
    })
    .await;
    let f = launch_with_risk(
        port,
        "NOVA_FAKE_E2E_KEY_ROUNDS",
        &["greeting.py"],
        &checks,
        Risk::Medium,
    )
    .await;
    if let Err(task) = settle(&f).await {
        panic!("{task} blocked: {}", failure(&f, &task).await);
    }
    let seen = seen.lock().unwrap().clone();
    assert_eq!(
        seen.parent.len(),
        4,
        "two change rounds, then the review is final"
    );
    let events = f
        .store
        .task_events(&f.run, &TaskId::new("task-0").unwrap(), "review.verdict")
        .await
        .unwrap();
    assert_eq!(verdicts(&events), ["request_changes"; 3]);
}

#[tokio::test(flavor = "multi_thread")]
async fn high_risk_routes_reviewer_strong_and_requires_human() {
    use harness_core::routing_tiers::ModelTier;
    use harness_runtime::review::reviewer_tier;
    assert_eq!(reviewer_tier(Risk::High), ModelTier::Strong);
    assert_eq!(reviewer_tier(Risk::Medium), ModelTier::Main);
    let checks = ["from greeting import greet; assert greet('Ada') == 'Hello, Ada!'"];
    let (port, _) = fake_agents(Agents {
        parent: vec![
            patch(
                "greeting.py",
                "def greet(name):\n    return f'Hello, {name}!'\n",
            ),
            claim("Done."),
        ],
        child: vec![claim(
            "VERDICT: request_changes\n1. this needs a security review",
        )],
        child_delay: Duration::ZERO,
    })
    .await;
    let f = launch_with_risk(
        port,
        "NOVA_FAKE_E2E_KEY_HIGH",
        &["greeting.py"],
        &checks,
        Risk::High,
    )
    .await;
    let task = settle(&f)
        .await
        .expect_err("unresolved high-risk review needs a human");
    let reason = failure(&f, &task).await;
    assert!(reason.contains("review_required"), "{reason}");
    let events = f
        .store
        .task_events(&f.run, &task, "review.verdict")
        .await
        .unwrap();
    assert_eq!(events.len(), 3);
    assert!(events.iter().all(|e| e["tier"] == "strong"));
    assert!(
        f.store
            .get_task_commit(&f.run, &task)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn goal_starts_in_plan_mode_read_only_and_exit_plan_mode_creates_approval() {
    let runner = harness_runtime::orchestrator::test_runners()
        .into_iter()
        .find(|r| r.ends_with("/python3"))
        .expect("python3 test runner");
    let task = |runner: &str| {
        json!({"key":"greet","title":"Greeting","instructions":"Create greeting.py with greet(name).",
            "complexity":"low","risk":"low","files":["greeting.py"],
            "test_command":[runner,"-c","import greeting"]})
    };
    let exit = |runner: &str| {
        tool_call(
            "ExitPlanMode",
            json!({"plan":"## Plan\nAdd greeting.py.","summary":"One small module.","tasks":[task(runner)]}),
        )
    };
    let (port, _, captured) = fake_provider_captured(vec![
        tool_call("Bash", json!({"command":"touch hacked.txt"})),
        tool_call("Bash", json!({"command":"git status"})),
        exit("/bin/not-a-runner"),
        exit(&runner),
    ])
    .await;
    let (_dir, repo, store, project, run) = goal_fixture(port, "NOVA_FAKE_E2E_KEY_PLANMODE").await;
    let planned = harness_runtime::orchestrator::plan_goal(
        _dir.path(),
        &project,
        "Add a greeting helper",
        run.id.as_str(),
    )
    .await
    .unwrap();
    let requests = captured.lock().unwrap().clone();
    assert_eq!(requests.len(), 4);
    let tools = tool_names(&requests[0]);
    for forbidden in ["Write", "Edit", "MultiEdit", "Task"] {
        assert!(!tools.contains(&forbidden.to_owned()), "{tools:?}");
    }
    let system = requests[0]["messages"][0]["content"].as_str().unwrap();
    assert!(system.contains("plan mode"), "{system}");
    let denied = requests[1]["messages"].to_string();
    assert!(denied.contains("plan mode is read-only"), "{denied}");
    assert!(requests[2]["messages"].to_string().contains("exit code: 0"));
    assert!(
        requests[3]["messages"]
            .to_string()
            .contains("The plan is invalid")
    );
    assert!(!repo.join("hacked.txt").exists(), "plan mode wrote nothing");
    assert_eq!(planned.plan_markdown, "## Plan\nAdd greeting.py.");
    assert_eq!(planned.plan.tasks.len(), 1);
    assert!(
        planned.transcript.len() >= 8,
        "the planning conversation is kept"
    );
    // The submitted plan goes through the existing human approval.
    store
        .propose_planned_goal(
            &run.id,
            &planned.plan,
            &json!({"plan_markdown": planned.plan_markdown}),
        )
        .await
        .unwrap();
    assert_eq!(
        store.get_run(&run.id).await.unwrap().state,
        RunState::AwaitingApproval
    );
}

async fn wait_for_run_event(f: &Fixture, kind: &str) -> Value {
    for _ in 0..200 {
        if let Some((found, payload)) = f.store.latest_run_event(&f.run, kind).await.unwrap()
            && found == kind
        {
            return payload;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("no {kind} event");
}

#[tokio::test(flavor = "multi_thread")]
async fn single_stream_plan_continues_same_transcript() {
    let runner = harness_runtime::orchestrator::test_runners()
        .into_iter()
        .find(|r| r.ends_with("/python3"))
        .expect("python3 test runner");
    let test = vec![
        runner.clone(),
        "-c".into(),
        "from greeting import greet; assert greet('Ada') == 'Hello, Ada!'".into(),
    ];
    let plan_task = json!({"key":"greet","title":"Greeting","instructions":"Create greeting.py with greet(name) returning 'Hello, {name}!'.",
        "complexity":"low","risk":"low","files":["greeting.py"],"test_command":test});
    let (port, _, captured) = fake_provider_captured(vec![
        tool_call("Grep", json!({"pattern":"greet"})),
        tool_call("ExitPlanMode", json!({"plan":"PLAN_MARKER: add greeting.py","summary":"One module.","tasks":[plan_task]})),
        patch("greeting.py", "def greet(name):\n    return f'Hello, {name}!'\n"),
        done(),
    ])
    .await;
    let (dir, repo, store, project, run) = goal_fixture(port, "NOVA_FAKE_E2E_KEY_SINGLE").await;
    let planned = harness_runtime::orchestrator::plan_goal(
        dir.path(),
        &project,
        "Add a greeting helper",
        run.id.as_str(),
    )
    .await
    .unwrap();
    harness_runtime::planner::persist_planning(&store, &run.id, &planned)
        .await
        .unwrap();
    store.propose_plan(&run.id, &planned.plan).await.unwrap();
    store.approve_plan(&run.id, 1).await.unwrap();
    let live = harness_runtime::provider_config::ProviderStore::new(dir.path())
        .load()
        .unwrap()
        .live_config()
        .unwrap();
    Engine::new(dir.path().join("execution"))
        .launch_configured(
            store.clone(),
            run.id.clone(),
            python(),
            vec![test],
            1,
            LaunchMode {
                live: Some(live),
                committed_snapshot: false,
            },
        )
        .await
        .unwrap();
    let f = Fixture {
        _dir: dir,
        store,
        run: run.id,
        repo,
    };
    if let Err(task) = settle(&f).await {
        panic!("{task} blocked: {}", failure(&f, &task).await);
    }
    let requests = captured.lock().unwrap().clone();
    assert_eq!(requests.len(), 4, "no synthesis for single-stream work");
    let execution = requests[2]["messages"].as_array().unwrap();
    let text = requests[2]["messages"].to_string();
    // The coder's first request carries the whole planning conversation...
    assert!(
        text.contains("Add a greeting helper"),
        "the planner's goal message"
    );
    assert!(
        text.contains("\"name\":\"Grep\""),
        "the planner's exploration"
    );
    assert!(
        text.contains("I submitted this plan for approval with ExitPlanMode:\\n\\nPLAN_MARKER")
    );
    // ...then continues it with write tools and the approved task.
    let last = execution.last().unwrap().to_string();
    assert!(
        last.contains("The user approved your plan") && last.contains("# Task: Greeting"),
        "{last}"
    );
    let tools = tool_names(&requests[2]);
    assert!(tools.contains(&"Write".to_owned()) && !tools.contains(&"ExitPlanMode".to_owned()));
    assert!(
        execution[0]["content"]
            .as_str()
            .unwrap()
            .contains("You are Nova, an autonomous"),
        "execution prefix"
    );
}
