//! Main orchestration agent: one user goal -> a validated, approval-gated subtask plan.
//!
//! Rust chooses the planning model, supplies bounded repository context and the exact
//! set of test runners, holds credentials, and re-validates everything the model
//! proposes. The resulting plan is only *proposed*: a human approves it (including the
//! exact test commands) before any subagent runs, and each subtask is then routed to a
//! model by its complexity and risk.
use crate::{git::git, provider_config::ProviderStore};
use harness_core::{
    approval::{Operation, classify},
    domain::{Acceptance, Complexity, Project, Risk, UseCase},
    plan::PlanProposal,
    routing::route,
};
use std::path::{Path, PathBuf};

/// Upper bound on subtasks a single goal may expand into.
pub const MAX_SUBTASKS: usize = 8;
const MAX_LISTED_FILES: usize = 300;
const MAX_FILE_LIST_BYTES: usize = 8 * 1024;
const MAX_README_BYTES: usize = 6 * 1024;
/// Largest single model response; about 120 KB of text, enough for any one file write.
pub const MAX_RESPONSE_TOKENS: u32 = 32_000;
const RUNNER_NAMES: &[&str] = &[
    "python3",
    "python",
    "pytest",
    "node",
    "npm",
    "pnpm",
    "yarn",
    "bun",
    "deno",
    "cargo",
    "go",
    "make",
    "swift",
    "xcodebuild",
    "ruby",
    "bundle",
    "php",
    "java",
    "mvn",
    "gradle",
    "dotnet",
];
const EXTRA_BIN_DIRS: &[&str] = &["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin"];

#[derive(Debug, Clone, serde::Serialize)]
pub struct PlannedGoal {
    pub plan: PlanProposal,
    /// The main agent's markdown plan shown at approval (CC-15).
    pub plan_markdown: String,
    /// The planning conversation (system prompt + transcript), kept for single-stream
    /// continuation and the final synthesis.
    #[serde(skip)]
    pub system: String,
    #[serde(skip)]
    pub tools: Vec<harness_core::agent::ToolSpec>,
    #[serde(skip)]
    pub transcript: Vec<harness_core::agent::AgentMessage>,
    /// Registry id (`provider/model`) of the planning model.
    pub model: String,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cost_usd: Option<f64>,
}

/// Absolute paths of common test runners found on this machine, in a stable order.
pub fn test_runners() -> Vec<String> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    dirs.extend(EXTRA_BIN_DIRS.iter().map(PathBuf::from));
    let mut found = Vec::new();
    for name in RUNNER_NAMES {
        let exe = if cfg!(windows) {
            format!("{name}.exe")
        } else {
            (*name).to_owned()
        };
        if let Some(path) = dirs
            .iter()
            .filter(|d| d.is_absolute())
            .map(|d| d.join(&exe))
            .find(|p| p.is_file())
        {
            let path = path.to_string_lossy().into_owned();
            if !found.contains(&path) {
                found.push(path);
            }
        }
    }
    found
}

/// Tracked file names (bounded) and a README excerpt. Never other file contents.
async fn repository_context(repo: &Path) -> serde_json::Value {
    let listing = git(repo, &["ls-files", "-z"]).await.unwrap_or_default();
    let mut files = String::new();
    let mut total = 0;
    for path in listing.split('\0').filter(|p| !p.is_empty()) {
        total += 1;
        if total <= MAX_LISTED_FILES && files.len() + path.len() < MAX_FILE_LIST_BYTES {
            files.push_str(path);
            files.push('\n');
        }
    }
    if total > MAX_LISTED_FILES || files.len() + 64 >= MAX_FILE_LIST_BYTES {
        files.push_str(&format!("... ({total} tracked files in total)\n"));
    }
    let readme = std::fs::read(repo.join("README.md"))
        .map(|bytes| {
            let end = bytes.len().min(MAX_README_BYTES);
            String::from_utf8_lossy(&bytes[..end]).into_owned()
        })
        .unwrap_or_default();
    serde_json::json!({ "files": files, "readme": readme })
}

/// Ask the configured planning model to decompose `goal`. `settings_root` holds
/// `providers.json`. Nothing is persisted here.
pub async fn plan_goal(
    settings_root: &Path,
    project: &Project,
    goal: &str,
    run_id: &str,
) -> Result<PlannedGoal, String> {
    let store = ProviderStore::new(settings_root);
    let settings = store.load()?;
    let python = store.python(None)?;
    let live = settings.live_config()?;
    let policy = live.roles.get(&UseCase::Planning).unwrap_or(&live.routing);
    let selected =
        route(&live.registry, policy, Complexity::High, Risk::Medium).map_err(|e| e.to_string())?;
    let model = live
        .registry
        .require(&selected.model_id, None, true)
        .map_err(|e| e.to_string())?
        .clone();
    let run_cap = live.run_cap_microdollars as f64 / 1_000_000.0;
    // The planning conversation may use a quarter of the run cap; live grants settle to
    // measured cost, and the rest stays for the subtasks.
    let planning_cap = run_cap / 4.0;
    if !planning_cap.is_finite() || planning_cap <= 0.0 {
        return Err("planning needs a positive run spend cap".into());
    }
    let runners = test_runners();
    if runners.is_empty() {
        return Err("no test runner (python3, node, cargo, ...) found on this machine".into());
    }
    let connections = store.connections(&live)?;
    let connection = connections
        .get(&model.provider)
        .ok_or("planning model provider is not connected")?;
    // Two subtasks may run at once; each may use its share of the run cap. Live grants
    // settle to measured cost, so this bounds spend without shrinking responses.
    let task_cap = (run_cap / 2.0).max(0.01);
    let repo = Path::new(&project.repo_path);
    let context = crate::planner::PlanContext {
        project: project.clone(),
        goal: goal.to_owned(),
        runners: runners.clone(),
        max_tasks: MAX_SUBTASKS,
        task_cost_cap_usd: task_cap,
        repository: repository_context(repo).await,
        project_memory: crate::project_memory::render(&crate::project_memory::load(
            repo,
            repo,
            std::env::var_os("HOME").map(PathBuf::from).as_deref(),
        )),
    };
    let decision = harness_core::routing_tiers::RoutingDecision {
        role: "planner".into(),
        tier: harness_core::routing_tiers::ModelTier::Strong,
        model: model.id.clone(),
        reason: format!("planning routes as {}", selected.reason),
        score: 0,
    };
    let submission = crate::planner::run_planner(
        python.clone(),
        run_id,
        context,
        |task| {
            crate::live::LiveBroker::new(
                model.clone(),
                task,
                python.clone(),
                connection.key.clone(),
            )
            .with_profile(connection.profile.clone())
            .with_routing(policy.clone(), live.registry.clone(), &decision)
        },
        planning_cap,
    )
    .await?;
    validate(&submission.plan, project, &runners)?;
    Ok(PlannedGoal {
        plan: submission.plan,
        plan_markdown: submission.markdown,
        system: submission.system,
        tools: submission.tools,
        transcript: submission.transcript,
        model: model.id,
        input_tokens: submission.input_tokens,
        output_tokens: submission.output_tokens,
        cost_usd: submission.cost_usd,
    })
}

/// Rust-side checks independent of the Python conversion.
pub fn validate(plan: &PlanProposal, project: &Project, runners: &[String]) -> Result<(), String> {
    if plan.project_id != project.id.as_str() {
        return Err("main agent plan targets a different project".into());
    }
    if plan.tasks.is_empty() || plan.tasks.len() > MAX_SUBTASKS {
        return Err(format!(
            "main agent must propose 1..{MAX_SUBTASKS} subtasks"
        ));
    }
    plan.validate()
        .map_err(|e| format!("main agent plan: {e}"))?;
    for task in &plan.tasks {
        if task.candidate_paths.is_empty() || task.acceptance.is_empty() {
            return Err(format!("subtask {} lacks scope or a test", task.id));
        }
        for path in &task.candidate_paths {
            let candidate = Path::new(path);
            if path.is_empty()
                || path.contains('\\')
                || candidate.is_absolute()
                || candidate.components().any(|component| {
                    matches!(
                        component,
                        std::path::Component::ParentDir
                            | std::path::Component::RootDir
                            | std::path::Component::Prefix(_)
                    )
                })
            {
                return Err(format!("subtask {} has an unsafe file scope", task.id));
            }
        }
        for acceptance in &task.acceptance {
            match acceptance {
                Acceptance::Test { command }
                    if command.first().is_some_and(|p| {
                        Path::new(p).is_absolute() && runners.contains(p) && program(p) != "git"
                    }) =>
                {
                    if matches!(
                        classify(command),
                        Some(
                            Operation::Network
                                | Operation::Push
                                | Operation::Deploy
                                | Operation::Destructive
                                | Operation::Command
                        )
                    ) {
                        return Err(format!(
                            "subtask {} test command requires separate approval",
                            task.id
                        ));
                    }
                    if attention_runner(command) && !named_script_or_target(command) {
                        return Err(format!(
                            "subtask {} package test needs a script or target",
                            task.id
                        ));
                    }
                }
                _ => {
                    return Err(format!(
                        "subtask {} test must start with an available test runner",
                        task.id
                    ));
                }
            }
        }
    }
    Ok(())
}

fn program(path: &str) -> &str {
    path.rsplit(['/', '\\'])
        .next()
        .unwrap_or(path)
        .trim_end_matches(".exe")
}

fn attention_runner(command: &[String]) -> bool {
    command
        .first()
        .is_some_and(|path| matches!(program(path), "make" | "npm" | "pnpm" | "yarn"))
}

fn named_script_or_target(command: &[String]) -> bool {
    let Some(action) = command.get(1) else {
        return false;
    };
    if action.starts_with('-') {
        return false;
    }
    match program(&command[0]) {
        "make" => true,
        "npm" | "pnpm" | "yarn" => match action.as_str() {
            "test" => true,
            "run" | "run-script" => command
                .get(2)
                .is_some_and(|script| !script.starts_with('-')),
            _ => false,
        },
        _ => false,
    }
}

/// Task IDs whose test runner executes a repository script or target.
pub fn attention_tasks(plan: &PlanProposal) -> Vec<String> {
    plan.tasks
        .iter()
        .filter(|task| {
            task.acceptance.iter().any(|acceptance| {
                matches!(acceptance, Acceptance::Test { command } if attention_runner(command))
            })
        })
        .map(|task| task.id.to_string())
        .collect()
}
