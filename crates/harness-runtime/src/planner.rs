//! Agentic main planner (HANDOVER_V3 §3.5, CC-15a).
//!
//! `nova goal` runs the main agent as a tool-use loop in plan mode on the project
//! checkout. It can read, search and run read-only inspection commands, keep todos, and
//! finish with ExitPlanMode. ExitPlanMode carries a markdown plan and a fan-out
//! decomposition, which Python converts with `to_proposal`. Rust re-validates it, and the
//! caller persists it for the existing human plan approval. Nothing can be written:
//! there is no write broker, and Bash runs only allowlisted read-only argv, without a
//! shell and without the task brokers' artifact cleanup (this is the user's checkout).

use crate::{
    broker::{command::run_command, read::RepoReadBroker},
    live::LiveBroker,
    supervisor::{self, Outcome, ToolBroker},
    worker::{Worker, WorkerSpec},
};
use harness_core::{
    agent::AgentMessage,
    domain::{
        Acceptance, Complexity, Priority, Project, Risk, RunId, Task, TaskId, TaskLimits, TaskSpec,
        UseCase,
    },
    messages::{AssignmentSession, ModelRef, StartTask, ToolRequest, ToolResponse, Usage},
    plan::PlanProposal,
};
use serde_json::{Value, json};
use std::{path::PathBuf, time::Duration};

/// Planner limits: model turns/tool calls and wall clock.
pub const PLANNER_MAX_CALLS: u32 = 120;
pub const PLANNER_TIMEOUT_SECONDS: u32 = 900;
const PLANNER_OUTPUT_TOKENS: u32 = 200_000;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(60);
const COMMAND_OUTPUT_BYTES: usize = 30_000;

/// Broker tools granted to the planning agent.
pub fn planner_tools() -> Vec<String> {
    [
        "task.describe",
        "repo.read",
        "repo.glob",
        "repo.search",
        "cmd.run",
        "model.turn",
        "model.compact",
        "todo.write",
        "plan.exit",
    ]
    .iter()
    .map(|t| (*t).to_owned())
    .collect()
}

/// What the planning conversation produced.
pub struct PlanSubmission {
    pub plan: PlanProposal,
    pub markdown: String,
    /// The planner's system prompt and transcript (for single-stream continuation).
    pub system: String,
    pub transcript: Vec<AgentMessage>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cost_usd: Option<f64>,
}

pub struct PlanContext {
    pub project: Project,
    pub goal: String,
    pub runners: Vec<String>,
    pub max_tasks: usize,
    pub task_cost_cap_usd: f64,
    pub repository: Value,
    pub project_memory: String,
}

struct PlannerBroker {
    read: RepoReadBroker,
    root: PathBuf,
    live: LiveBroker,
    context: PlanContext,
    submitted: Option<(PlanProposal, String)>,
    usage: (Option<u64>, Option<u64>, Option<f64>),
}

fn fail(message: impl Into<String>) -> ToolResponse {
    ToolResponse {
        ok: false,
        result: None,
        error: Some(message.into()),
    }
}

fn add(total: &mut Option<u64>, value: Option<u64>) {
    *total = total.zip(value).map(|(a, b)| a + b);
}

impl PlannerBroker {
    async fn command(&self, request: &ToolRequest) -> ToolResponse {
        let argv = match (
            request.arguments.get("command"),
            request.arguments.get("argv"),
        ) {
            (Some(Value::String(command)), _) => match shlex::split(command) {
                Some(argv) => argv,
                None => return fail("invalid_arguments: unbalanced quotes in command"),
            },
            (None, Some(argv)) => match serde_json::from_value::<Vec<String>>(argv.clone()) {
                Ok(argv) => argv,
                Err(_) => return fail("invalid_arguments: argv must be a string list"),
            },
            _ => return fail("invalid_arguments: command is required"),
        };
        if request.arguments.get("run_in_background") == Some(&Value::Bool(true)) {
            return fail("permission_denied: plan mode cannot start background shells");
        }
        if !crate::subagents::is_read_only_command(&argv) {
            return fail(
                "permission_denied: plan mode is read-only; only inspection commands (ls, cat, \
                 grep, find, git status/log/diff/show, ...) may run. Implementation happens after \
                 the plan is approved.",
            );
        }
        match run_command(&self.root, &argv, COMMAND_TIMEOUT, COMMAND_OUTPUT_BYTES).await {
            Ok(output) => ToolResponse {
                ok: true,
                result: Some(json!({
                    "argv": argv,
                    "cwd": ".",
                    "exit_code": output.exit_code,
                    "timed_out": output.timed_out,
                    "stdout": output.stdout,
                    "stderr": output.stderr,
                    "truncated": output.truncated,
                })),
                error: None,
            },
            Err(e) => fail(format!("command_failed: {e}")),
        }
    }

    fn exit_plan(&mut self, request: &ToolRequest) -> ToolResponse {
        let markdown = request
            .arguments
            .get("plan_markdown")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        if markdown.is_empty() || markdown.len() > 64 * 1024 {
            return fail("invalid_plan: plan_markdown must be 1..=64 KiB");
        }
        let Some(proposal) = request
            .arguments
            .get("proposal")
            .and_then(|p| serde_json::from_value::<PlanProposal>(p.clone()).ok())
        else {
            return fail("invalid_plan: proposal is not a valid plan");
        };
        if proposal.project_id != self.context.project.id.as_str()
            || proposal.tasks.is_empty()
            || proposal.tasks.len() > self.context.max_tasks
        {
            return fail(format!(
                "invalid_plan: the plan must target this project with 1..={} subtasks",
                self.context.max_tasks
            ));
        }
        if let Err(reason) =
            crate::orchestrator::validate(&proposal, &self.context.project, &self.context.runners)
        {
            return fail(format!("invalid_plan: {reason}"));
        }
        let subtasks = proposal.tasks.len();
        self.submitted = Some((
            proposal,
            harness_core::redaction::redact_sensitive(&markdown),
        ));
        ToolResponse {
            ok: true,
            result: Some(json!({
                "status": "submitted",
                "subtasks": subtasks,
                "message": "The plan was submitted for the user's approval. Stop now.",
            })),
            error: None,
        }
    }
}

impl ToolBroker for PlannerBroker {
    async fn handle(&mut self, request: &ToolRequest) -> ToolResponse {
        match request.tool.as_str() {
            "task.describe" => {
                let mut description = json!({
                    "planner": {
                        "goal": self.context.goal,
                        "project_id": self.context.project.id.as_str(),
                        "test_runners": self.context.runners,
                        "max_tasks": self.context.max_tasks,
                        "task_cost_cap_usd": self.context.task_cost_cap_usd,
                        "repository": self.context.repository,
                    },
                    "runtime": self.live.runtime_context(),
                });
                if !self.context.project_memory.is_empty() {
                    description["project_memory"] = self.context.project_memory.clone().into();
                }
                ToolResponse {
                    ok: true,
                    result: Some(description),
                    error: None,
                }
            }
            "repo.read" | "repo.glob" | "repo.search" => self.read.handle(request).await,
            "cmd.run" => self.command(request).await,
            "todo.write" => match crate::todos::validate(&request.arguments) {
                Ok(todos) => ToolResponse {
                    ok: true,
                    result: Some(todos),
                    error: None,
                },
                Err(reason) => fail(format!("invalid_todos: {reason}")),
            },
            "plan.exit" => self.exit_plan(request),
            "model.turn" | "model.compact" => {
                let (response, usage) = if request.tool == "model.turn" {
                    self.live.turn(request).await
                } else {
                    self.live.compact(request).await
                };
                if let Some(Usage {
                    input_tokens,
                    output_tokens,
                    cost_usd,
                    ..
                }) = usage
                {
                    add(&mut self.usage.0, input_tokens);
                    add(&mut self.usage.1, output_tokens);
                    self.usage.2 = self.usage.2.zip(cost_usd).map(|(a, b)| a + b);
                }
                response
            }
            other => fail(format!("tool_not_allowed: {other}")),
        }
    }
}

/// A synthetic task giving the planner's LiveBroker its identity and limits.
fn planning_task(run: &str, goal: &str, cap: f64) -> Result<Task, String> {
    let spec = TaskSpec {
        use_case: UseCase::Planning,
        id: TaskId::new("main-agent").map_err(|e| e.to_string())?,
        title: "Plan the user's goal".into(),
        description: format!("Plan this goal: {goal}")
            .chars()
            .take(8000)
            .collect(),
        complexity: Complexity::High,
        risk: Risk::Medium,
        agent_priority: Priority::new(50).map_err(|e| e.to_string())?,
        manual_priority: None,
        dependencies: Vec::new(),
        candidate_paths: Vec::new(),
        acceptance: vec![Acceptance::Assertion {
            description: "the user approves the plan".into(),
        }],
        limits: TaskLimits {
            max_tool_calls: PLANNER_MAX_CALLS,
            max_output_tokens: PLANNER_OUTPUT_TOKENS,
            timeout_seconds: PLANNER_TIMEOUT_SECONDS,
            cost_cap_usd: cap,
        },
    };
    let mut task =
        Task::new(RunId::new(run).map_err(|e| e.to_string())?, spec).map_err(|e| e.to_string())?;
    task.attempt = 1;
    Ok(task)
}

/// Run the planning conversation to an ExitPlanMode submission.
pub async fn run_planner(
    python: PathBuf,
    run_id: &str,
    context: PlanContext,
    make_live: impl FnOnce(&Task) -> LiveBroker,
    planning_cap: f64,
) -> Result<PlanSubmission, String> {
    let root = PathBuf::from(&context.project.repo_path);
    let task = planning_task(run_id, &context.goal, planning_cap)?;
    let live = make_live(&task);
    let model = ModelRef {
        provider: live.model.provider.clone(),
        model_id: live.model.model_id.clone(),
    };
    let tools = planner_tools();
    let read = RepoReadBroker::new(&root, &tools).map_err(|e| e.to_string())?;
    let mut broker = PlannerBroker {
        read,
        root: root.clone(),
        live,
        context,
        submitted: None,
        usage: (Some(0), Some(0), Some(0.0)),
    };
    let start = StartTask {
        role: "agent".into(),
        worktree_id: "plan".into(),
        model,
        context_manifest_hash: "planner".into(),
        allowed_tools: tools,
        max_tool_calls: PLANNER_MAX_CALLS,
        max_model_turns: Some(PLANNER_MAX_CALLS),
        max_output_tokens: PLANNER_OUTPUT_TOKENS,
        timeout_seconds: PLANNER_TIMEOUT_SECONDS,
        cost_cap_usd: planning_cap,
    };
    let mut spec = WorkerSpec::python_worker(python);
    spec.cwd = Some(root);
    let mut worker = Worker::spawn(&spec).map_err(|e| e.to_string())?;
    let (_cancel_tx, cancel) = tokio::sync::watch::channel(false);
    let result = async {
        worker
            .handshake(Duration::from_secs(10))
            .await
            .map_err(|e| e.to_string())?;
        let mut session = AssignmentSession::new(run_id, "main-agent", 1, start.max_tool_calls);
        let limits = supervisor::Limits {
            idle_timeout: Duration::from_secs(10),
            deadline: Duration::from_secs(u64::from(PLANNER_TIMEOUT_SECONDS)),
            max_messages: PLANNER_MAX_CALLS.saturating_mul(4).saturating_add(20),
        };
        match supervisor::supervise(
            &mut worker,
            &mut session,
            &start,
            limits,
            &mut broker,
            cancel,
        )
        .await
        .map_err(|e| e.to_string())?
        {
            Outcome::Completed(_) => Ok(()),
            Outcome::Failed(f) => Err(f.reason),
        }
    }
    .await;
    worker.shutdown(Duration::from_millis(500)).await;
    result.map_err(|e| format!("main agent: {e}"))?;
    let (plan, markdown) = broker
        .submitted
        .take()
        .ok_or("main agent finished without submitting a plan (ExitPlanMode)")?;
    Ok(PlanSubmission {
        plan,
        markdown,
        system: broker.live.system_prompt().unwrap_or_default(),
        transcript: broker.live.transcript().to_vec(),
        input_tokens: broker.usage.0,
        output_tokens: broker.usage.1,
        cost_usd: broker.usage.2,
    })
}
