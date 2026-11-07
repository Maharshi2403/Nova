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
    /// The planner's prefix and transcript (for single-stream continuation and synthesis).
    pub system: String,
    pub tools: Vec<harness_core::agent::ToolSpec>,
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
pub(crate) fn planning_task(run: &str, goal: &str, cap: f64) -> Result<Task, String> {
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
        tools: broker.live.tool_specs().unwrap_or_default(),
        transcript: broker.live.transcript().to_vec(),
        input_tokens: broker.usage.0,
        output_tokens: broker.usage.1,
        cost_usd: broker.usage.2,
    })
}

/// Run event holding the planning conversation (CC-15b).
pub const PLANNING_TRANSCRIPT_EVENT: &str = "planning.transcript";

/// Persist the planning conversation so execution can continue it (single-stream) and
/// the main agent can synthesise fan-out results. Content was redacted on entry.
pub async fn persist_planning(
    store: &harness_store::Store,
    run: &RunId,
    planned: &crate::orchestrator::PlannedGoal,
) -> Result<(), String> {
    store
        .record_run_event(
            run,
            PLANNING_TRANSCRIPT_EVENT,
            &json!({
                "system": planned.system,
                "tools": planned.tools,
                "messages": planned.transcript,
                "model": planned.model,
            }),
        )
        .await
        .map_err(|e| e.to_string())
}

/// The stored planning conversation, if any: (system, tools, messages, model id).
pub async fn load_planning(
    store: &harness_store::Store,
    run: &RunId,
) -> Option<(
    String,
    Vec<harness_core::agent::ToolSpec>,
    Vec<AgentMessage>,
    String,
)> {
    let (kind, payload) = store
        .latest_run_event(run, PLANNING_TRANSCRIPT_EVENT)
        .await
        .ok()??;
    if kind != PLANNING_TRANSCRIPT_EVENT {
        return None;
    }
    Some((
        payload["system"].as_str()?.to_owned(),
        serde_json::from_value(payload["tools"].clone()).ok()?,
        serde_json::from_value(payload["messages"].clone()).ok()?,
        payload["model"].as_str().unwrap_or("").to_owned(),
    ))
}

/// The planning transcript as a continuation seed: the final assistant turn's tool calls
/// (ExitPlanMode and anything beside it) become text, so the seed ends cleanly and
/// needs no tool results.
pub fn continuation_seed(messages: &[AgentMessage]) -> Option<Vec<AgentMessage>> {
    use harness_core::agent::{ContentBlock, Role};
    let mut seed = messages.to_vec();
    let last = seed.last_mut()?;
    if last.role != Role::Assistant {
        return None;
    }
    last.content = last
        .content
        .iter()
        .map(|block| match block {
            ContentBlock::ToolUse { name, input, .. } if name == "ExitPlanMode" => {
                ContentBlock::Text {
                    text: format!(
                        "I submitted this plan for approval with ExitPlanMode:\n\n{}",
                        input.get("plan").and_then(Value::as_str).unwrap_or("")
                    ),
                }
            }
            ContentBlock::ToolUse { name, .. } => ContentBlock::Text {
                text: format!("[{name} call not run: planning ended]"),
            },
            other => other.clone(),
        })
        .collect();
    harness_core::agent::validate_transcript(&seed).ok()?;
    Some(seed)
}

/// After a fan-out run completes (CC-15b): re-run every task's checks on the
/// integration branch, then give the main agent one tool-free turn, continuing its
/// planning conversation, with a summary per task. Records `run.final_checks` and
/// `run.synthesis`. Best effort: failures are recorded, never fatal to the run.
pub async fn synthesize(
    store: &harness_store::Store,
    run: &RunId,
    integration: &std::path::Path,
    live: &crate::live::LiveConfig,
    connections: &crate::provider_config::Connections,
    python: PathBuf,
) -> Result<(), String> {
    use harness_core::agent::{AgentMessage, ContentBlock, Role};
    use harness_store::{
        git_artifacts::GitArtifactRepository, repository::Repository,
        verification::VerificationRepository,
    };
    let tasks = store.list_tasks(run).await.map_err(|e| e.to_string())?;
    if tasks.len() < 2 {
        return Ok(()); // Single-stream work already finished in the main transcript.
    }
    let Some((system, tools, messages, model_id)) = load_planning(store, run).await else {
        return Ok(());
    };
    let mut checks = Vec::new();
    let mut summary = String::from(
        "All subtasks of your approved plan have finished and were integrated. Results:\n",
    );
    for task in &tasks {
        let commit = store.get_task_commit(run, task.id()).await.ok().flatten();
        let results = store
            .list_test_results(run, task.id())
            .await
            .unwrap_or_default();
        let last = results.last().map(|r| r.exit_code);
        summary.push_str(&format!(
            "\n## {} ({:?})\n- {}\n- changed: {}\n- last verified check exit code: {}\n",
            task.id(),
            task.state,
            task.spec.title,
            commit
                .as_ref()
                .map(|c| c.diff_paths.join(", "))
                .unwrap_or_else(|| "(no commit)".into()),
            last.flatten().map_or("none".into(), |c| c.to_string()),
        ));
        for acceptance in &task.spec.acceptance {
            if let Acceptance::Test { command } = acceptance {
                let output =
                    run_command(integration, command, Duration::from_secs(600), 8192).await;
                let (code, tail) = match output {
                    Ok(o) => (o.exit_code, format!("{}{}", o.stdout, o.stderr)),
                    Err(e) => (None, e.to_string()),
                };
                checks.push(json!({
                    "task": task.id().as_str(),
                    "argv": command,
                    "exit_code": code,
                    "output_tail": crate::feedback::tail(&tail, 2048),
                }));
            }
        }
    }
    let passed = checks.iter().all(|c| c["exit_code"] == 0);
    summary.push_str(&format!(
        "\nFinal verification on the integrated branch: {}.\n{}",
        if passed {
            "every check passed"
        } else {
            "SOME CHECKS FAILED"
        },
        checks
            .iter()
            .map(|c| format!("- {} {} -> exit {}", c["task"], c["argv"], c["exit_code"]))
            .collect::<Vec<_>>()
            .join("\n")
    ));
    summary.push_str(
        "\n\nWrite the final report for the user: what was built, how it was verified, and \
         anything left to do. Reply with text only; do not call tools.",
    );
    store
        .record_run_event(
            run,
            "run.final_checks",
            &json!({"passed": passed, "checks": checks}),
        )
        .await
        .map_err(|e| e.to_string())?;
    let Some(seed) = continuation_seed(&messages) else {
        return Ok(());
    };
    let model = live
        .registry
        .model(&model_id)
        .map_err(|e| e.to_string())?
        .clone();
    let connection = connections
        .get(&model.provider)
        .ok_or("planning model provider is not connected")?;
    let cap = (live.run_cap_microdollars as f64 / 1_000_000.0) / 10.0;
    let task = planning_task(
        run.as_str(),
        "Summarise the completed plan for the user",
        cap,
    )?;
    let mut broker = LiveBroker::new(model.clone(), &task, python, connection.key.clone())
        .with_profile(connection.profile.clone())
        .with_seed(seed.clone());
    let append = vec![AgentMessage {
        role: Role::User,
        content: vec![ContentBlock::Text { text: summary }],
    }];
    let request = ToolRequest {
        tool: "model.turn".into(),
        arguments: json!({
            "model_id": model.model_id,
            "expect_seq": seed.len(),
            "append": append,
            "system": system,
            "tools": tools,
            "max_output_tokens": model.max_output_tokens.min(4000),
            "timeout_seconds": 300.0,
            "retry_attempt": 1,
        })
        .as_object()
        .cloned()
        .unwrap_or_default(),
    };
    let (response, usage) = broker.turn(&request).await;
    let text = response
        .result
        .as_ref()
        .and_then(|r| serde_json::from_value::<harness_core::agent::TurnResult>(r.clone()).ok())
        .map(|t| {
            t.content
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    store
        .record_run_event(
            run,
            "run.synthesis",
            &json!({
                "ok": response.ok && !text.trim().is_empty(),
                "text": harness_core::redaction::redact_sensitive(&text),
                "error": response.error,
                "model": model.id,
                "cost_usd": usage.and_then(|u| u.cost_usd),
                "final_checks_passed": passed,
            }),
        )
        .await
        .map_err(|e| e.to_string())
}
