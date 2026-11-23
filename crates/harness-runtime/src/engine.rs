//! Explicit offline execution: Python IPC -> broker -> verifier -> task commit -> integration.
use crate::{
    broker::{
        command::{CommandPolicy, RepoCommandBroker},
        write::RepoWriteBroker,
    },
    committer::TaskCommitter,
    diff_gate::DiffGate,
    git::{TrustedRepo, git, inspect_repo, register_repo},
    integration::Integrator,
    locks::ResourceLocks,
    pool::WorkerPool,
    supervisor::{self, Outcome, ToolBroker},
    verifier::Verifier,
    worker::{Worker, WorkerSpec},
    worktree::WorktreeManager,
};
use harness_core::{
    domain::{RunId, RunState, Task, TaskState},
    messages::{AssignmentSession, ModelRef, StartTask, ToolRequest, ToolResponse, Usage},
};
use harness_store::{Store, budgets::BudgetRequest, repository::Repository};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::{Semaphore, watch};

#[derive(Default)]
pub struct LaunchMode {
    pub live: Option<crate::live::LiveConfig>,
    pub committed_snapshot: bool,
}

#[derive(Clone)]
pub struct Engine {
    root: PathBuf,
    locks: ResourceLocks,
    running: Arc<Mutex<HashSet<String>>>,
    capacity: Arc<Semaphore>,
    /// Concurrent subagents across this engine's runs (CC-13).
    subagent_slots: Arc<Semaphore>,
    stopping: Arc<std::sync::atomic::AtomicBool>,
}
#[derive(Clone)]
struct ExecutionOptions {
    python: PathBuf,
    commands: Vec<Vec<String>>,
    concurrency: usize,
    live: Option<(
        crate::live::LiveConfig,
        Arc<crate::provider_config::Connections>,
    )>,
}
struct RunGuard {
    running: Arc<Mutex<HashSet<String>>>,
    id: String,
}
impl Drop for RunGuard {
    fn drop(&mut self) {
        self.running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.id);
    }
}

impl Engine {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            locks: ResourceLocks::default(),
            running: Default::default(),
            capacity: Arc::new(Semaphore::new(2)),
            subagent_slots: Arc::new(Semaphore::new(crate::subagents::MAX_CONCURRENT)),
            stopping: Default::default(),
        }
    }
    /// Reserve an idle engine for shutdown without racing a new execution launch.
    pub fn prepare_shutdown(&self) -> bool {
        let active = self.running.lock().unwrap_or_else(|e| e.into_inner());
        if !active.is_empty() {
            return false;
        }
        self.stopping
            .store(true, std::sync::atomic::Ordering::SeqCst);
        true
    }
    pub async fn launch(
        &self,
        store: Store,
        run: RunId,
        python: PathBuf,
        commands: Vec<Vec<String>>,
        concurrency: usize,
    ) -> Result<(), String> {
        self.launch_with_live(store, run, python, commands, concurrency, None)
            .await
    }
    pub async fn launch_with_live(
        &self,
        store: Store,
        run: RunId,
        python: PathBuf,
        commands: Vec<Vec<String>>,
        concurrency: usize,
        live: Option<crate::live::LiveConfig>,
    ) -> Result<(), String> {
        self.launch_configured(
            store,
            run,
            python,
            commands,
            concurrency,
            LaunchMode {
                live,
                committed_snapshot: false,
            },
        )
        .await
    }
    pub async fn launch_configured(
        &self,
        store: Store,
        run: RunId,
        python: PathBuf,
        commands: Vec<Vec<String>>,
        concurrency: usize,
        mode: LaunchMode,
    ) -> Result<(), String> {
        let live = mode.live;
        if !python.is_absolute()
            || !python.is_file()
            || !(1..=2).contains(&concurrency)
            || commands.is_empty()
            || commands.iter().any(|c| c.is_empty())
        {
            return Err("absolute Python executable, exact test argv approvals and concurrency 1..2 required".into());
        }
        let record = store.get_run(&run).await.map_err(|e| e.to_string())?;
        let trust = if store
            .project_is_trusted(&record.project_id)
            .await
            .map_err(|e| e.to_string())?
        {
            crate::sandbox::Trust::TrustedLocal
        } else {
            crate::sandbox::Trust::Untrusted
        };
        crate::sandbox::authorize(trust, None).map_err(str::to_owned)?;
        if record.state != RunState::Running {
            return Err("run is not approved and running".into());
        }
        let project = store
            .get_project(&record.project_id)
            .await
            .map_err(|e| e.to_string())?;
        let mut repo = if mode.committed_snapshot {
            inspect_repo(&project.repo_path).await
        } else {
            register_repo(&project.repo_path).await
        }
        .map_err(|e| e.to_string())?;
        for task in store.list_tasks(&run).await.map_err(|e| e.to_string())? {
            if let Some(config) = &live {
                config.select(&task)?;
            }
            for criterion in &task.spec.acceptance {
                match criterion {
                    harness_core::domain::Acceptance::Test { command }
                        if commands.contains(command) => {}
                    _ => {
                        return Err(
                            "each acceptance must be an explicitly approved executable test argv"
                                .into(),
                        );
                    }
                }
            }
        }
        let live = if let Some(config) = live {
            let root = self
                .root
                .parent()
                .ok_or("missing provider settings directory")?;
            let connections =
                crate::provider_config::ProviderStore::new(root).connections(&config)?;
            Some((config, Arc::new(connections)))
        } else {
            None
        };
        let options = ExecutionOptions {
            python,
            commands,
            concurrency,
            live,
        };
        {
            let mut active = self.running.lock().unwrap_or_else(|e| e.into_inner());
            if self.stopping.load(std::sync::atomic::Ordering::SeqCst) {
                return Err("Nova is shutting down".into());
            }
            if !active.insert(run.to_string()) {
                return Err("run already executing".into());
            }
        }
        let guard = RunGuard {
            running: self.running.clone(),
            id: run.to_string(),
        };
        let source = store
            .pin_execution_source(
                &run,
                &harness_store::execution::ExecutionSource {
                    base_sha: repo.head_sha.clone(),
                    committed_snapshot: mode.committed_snapshot,
                },
            )
            .await
            .map_err(|e| e.to_string())?;
        git(
            &repo.root,
            &[
                "rev-parse",
                "--verify",
                &format!("{}^{{commit}}", source.base_sha),
            ],
        )
        .await
        .map_err(|_| "the run's pinned source commit is no longer available")?;
        repo.head_sha = source.base_sha;
        store
            .record_execution_launch(
                &run,
                &harness_store::execution::ExecutionSource {
                    base_sha: repo.head_sha.clone(),
                    committed_snapshot: mode.committed_snapshot,
                },
            )
            .await
            .map_err(|e| e.to_string())?;
        let engine = self.clone();
        tokio::spawn(async move {
            let _guard = guard;
            // Failure details remain in task state/evidence. No prompts or private data are logged.
            if engine.drive(&store, &run, repo, options).await.is_err() {
                eprintln!("harness: execution stopped; inspect task state and verifier evidence");
            }
        });
        Ok(())
    }
    async fn drive(
        &self,
        store: &Store,
        run: &RunId,
        repo: TrustedRepo,
        options: ExecutionOptions,
    ) -> Result<(), String> {
        let manager = Arc::new(
            WorktreeManager::new(&repo, &self.root.join("tasks").join(run.as_str()))
                .map_err(|e| e.to_string())?,
        );
        let integrator = Arc::new(
            Integrator::new(
                &repo.root,
                &self.root.join("integration"),
                run.as_str(),
                &repo.head_sha,
                options.commands.clone(),
            )
            .map_err(|e| e.to_string())?,
        );
        let mut pool = WorkerPool::new(options.concurrency, 2, 2, self.locks.clone())
            .map_err(str::to_owned)?;
        loop {
            let state = store.get_run(run).await.map_err(|e| e.to_string())?.state;
            if state == RunState::Cancelled {
                pool.cancel_run(run);
            }
            if state == RunState::Running {
                let now = unix_seconds();
                pool.dispatch(
                    store,
                    run,
                    now,
                    |task| {
                        options.live.as_ref().map_or(
                            BudgetRequest {
                                estimated_microdollars: 0,
                                // Mock calls reserve no spend. Existing live reservations
                                // must not strand offline demonstrations in Ready.
                                run_cap_microdollars: u64::MAX,
                                daily_cap_microdollars: u64::MAX,
                            },
                            |(config, _)| BudgetRequest {
                                estimated_microdollars: (task.spec.limits.cost_cap_usd
                                    * 1_000_000.0)
                                    .floor()
                                    as u64,
                                run_cap_microdollars: config.run_cap_microdollars,
                                daily_cap_microdollars: config.daily_cap_microdollars,
                            },
                        )
                    },
                    |task, lease, cancel| {
                        let context = Execution {
                            store: store.clone(),
                            repo: repo.clone(),
                            python: options.python.clone(),
                            commands: options.commands.clone(),
                            live: options.live.clone(),
                            manager: manager.clone(),
                            integrator: integrator.clone(),
                            capacity: self.capacity.clone(),
                            subagent_slots: self.subagent_slots.clone(),
                        };
                        async move { context.execute(task, lease, cancel).await }
                    },
                )
                .await
                .map_err(|e| e.to_string())?;
            }
            if pool.active() == 0 {
                explain_idle_run(store, run, pool.dispatch_denial)
                    .await
                    .map_err(|e| e.to_string())?;
                // CC-15b: the main agent verifies and summarises a completed fan-out.
                if let Some((config, connections)) = &options.live
                    && store.get_run(run).await.map_err(|e| e.to_string())?.state
                        == RunState::Completed
                    && let Err(reason) = crate::planner::synthesize(
                        store,
                        run,
                        integrator.worktree(),
                        config,
                        connections,
                        options.python.clone(),
                    )
                    .await
                {
                    let _ = store
                        .record_run_event(
                            run,
                            "run.synthesis",
                            &serde_json::json!({"ok": false, "error": harness_core::redaction::redact(&reason)}),
                        )
                        .await;
                }
                // Paused runs are restarted explicitly via execute after resume.
                return Ok(());
            }
            tokio::select! {
                _ = pool.join_next() => {},
                _ = tokio::time::sleep(Duration::from_millis(100)) => {},
            }
        }
    }
}

struct Execution {
    store: Store,
    repo: TrustedRepo,
    python: PathBuf,
    commands: Vec<Vec<String>>,
    manager: Arc<WorktreeManager>,
    integrator: Arc<Integrator>,
    capacity: Arc<Semaphore>,
    subagent_slots: Arc<Semaphore>,
    live: Option<(
        crate::live::LiveConfig,
        Arc<crate::provider_config::Connections>,
    )>,
}
struct Broker {
    inner: RepoCommandBroker,
    task: Task,
    store: Store,
    lease: String,
    live: Option<crate::live::LiveBroker>,
    permissions: harness_core::permissions::PermissionSettings,
    project: harness_core::domain::ProjectId,
    worktree: PathBuf,
    /// Rendered NOVA.md/CLAUDE.md/AGENTS.md for the pinned prefix (CC-09).
    project_memory: String,
    /// Verifier allowlist and failed closed-loop rounds this attempt (CC-14).
    verify_commands: Vec<Vec<String>>,
    failed_rounds: u32,
    /// Lifecycle hooks (CC-11) and whether this project may run them.
    hooks: harness_core::hooks::HooksConfig,
    hooks_trusted: bool,
    stop_blocks: u32,
    /// Subagents (CC-13): what children need, this agent's depth, the child task
    /// description served by `task.describe`, and whether this agent is read-only.
    spawn: Option<SpawnContext>,
    depth: u32,
    subagent: Option<serde_json::Value>,
    read_only: bool,
    worktree_id: String,
    children: u32,
    /// Reviewer stage (CC-18): when it runs and change rounds used.
    review: crate::review::ReviewMode,
    review_rounds: u32,
}

#[derive(Clone)]
struct SpawnContext {
    connections: Arc<crate::provider_config::Connections>,
    python: PathBuf,
    slots: Arc<Semaphore>,
    custom: Arc<Vec<crate::subagents::AgentDefinition>>,
    cancel: watch::Receiver<bool>,
}

/// Release a whole children reservation when a batch cannot start.
fn live_release(live: &mut Option<crate::live::LiveBroker>, reserved: (f64, u64)) {
    if let Some(live) = live {
        live.settle_children(reserved, (0.0, 0));
    }
}

/// What one child returns to its parent.
struct ChildReport {
    description: String,
    agent_type: String,
    agent_id: String,
    outcome: Result<String, String>,
    used: (f64, u64),
}

type ChildFuture = std::pin::Pin<Box<dyn std::future::Future<Output = ChildReport> + Send>>;

/// Poll every child future to completion on the current task (no `Send` + `'static`
/// spawn needed), returning results in input order.
async fn join_all(mut futures: Vec<ChildFuture>) -> Vec<ChildReport> {
    let mut done: Vec<Option<ChildReport>> = futures.iter().map(|_| None).collect();
    std::future::poll_fn(|cx| {
        let mut pending = false;
        for (slot, future) in done.iter_mut().zip(futures.iter_mut()) {
            if slot.is_none() {
                match future.as_mut().poll(cx) {
                    std::task::Poll::Ready(report) => *slot = Some(report),
                    std::task::Poll::Pending => pending = true,
                }
            }
        }
        if pending {
            std::task::Poll::Pending
        } else {
            std::task::Poll::Ready(())
        }
    })
    .await;
    done.into_iter().flatten().collect()
}

/// Run one child agent to completion in its own worker process. Boxed so the
/// recursion Broker::handle -> child supervise -> Broker::handle has a finite type.
fn run_child(
    mut broker: Broker,
    start: StartTask,
    python: PathBuf,
    slots: Arc<Semaphore>,
    cancel: watch::Receiver<bool>,
    description: String,
    agent_type: String,
) -> ChildFuture {
    Box::pin(async move {
        let agent_id = broker
            .live
            .as_ref()
            .map(|l| l.agent_id())
            .unwrap_or_default();
        let _slot = slots.acquire_owned().await;
        let outcome: Result<String, String> = async {
            let mut spec = WorkerSpec::python_worker(python);
            spec.cwd = Some(broker.worktree.clone());
            let mut worker = Worker::spawn(&spec).map_err(|e| e.to_string())?;
            let result = async {
                worker
                    .handshake(Duration::from_secs(10))
                    .await
                    .map_err(|e| e.to_string())?;
                let mut session = AssignmentSession::new(
                    broker.task.run_id.as_str(),
                    broker.task.id().as_str(),
                    broker.task.attempt,
                    start.max_tool_calls,
                );
                let limits = supervisor::Limits {
                    idle_timeout: Duration::from_secs(10),
                    deadline: Duration::from_secs(u64::from(start.timeout_seconds)),
                    max_messages: start.max_tool_calls.saturating_mul(4).saturating_add(20),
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
            broker.inner.shutdown_background().await;
            result?;
            Ok(broker
                .live
                .as_ref()
                .map(|l| crate::subagents::final_text(l.transcript()))
                .unwrap_or_default())
        }
        .await;
        let used = broker.live.as_ref().map_or((0.0, 0), |l| l.spent());
        ChildReport {
            description,
            agent_type,
            agent_id,
            outcome,
            used,
        }
    })
}

/// Times a Stop hook may send a finished agent back to work in one attempt.
const MAX_STOP_HOOK_BLOCKS: u32 = 3;

/// Model-facing tool name of a brokered repo/command request.
fn model_tool_name(request: &ToolRequest) -> Option<&'static str> {
    Some(match request.tool.as_str() {
        "repo.read" => "Read",
        "repo.glob" => "Glob",
        "repo.search" => "Grep",
        "repo.patch" if request.arguments.contains_key("content") => "Write",
        "repo.patch" if request.arguments.contains_key("edits") => "MultiEdit",
        "repo.patch" => "Edit",
        "cmd.run" => "Bash",
        "cmd.output" => "BashOutput",
        "cmd.kill" => "KillShell",
        _ => return None,
    })
}

impl Broker {
    /// Run hooks for `event` and record every invocation as evidence.
    async fn hook(
        &self,
        event: harness_core::hooks::HookEvent,
        tool: Option<&str>,
        payload: serde_json::Value,
    ) -> Result<crate::hooks::HookOutcome, String> {
        let outcome = crate::hooks::run(
            &self.hooks,
            self.hooks_trusted,
            event,
            tool,
            payload,
            &self.worktree,
        )
        .await;
        for record in &outcome.records {
            self.store
                .record_task_event(
                    &self.task.run_id,
                    self.task.id(),
                    self.task.attempt,
                    "hook.run",
                    record,
                )
                .await
                .map_err(|_| "hook audit failed".to_owned())?;
        }
        Ok(outcome)
    }

    /// Reviewer stage (CC-18), after acceptance passes. `None` lets the task finish;
    /// `Some` is the `task.verify` result to return instead.
    async fn review_gate(&mut self) -> Option<ToolResponse> {
        use crate::review::{self, Verdict};
        if self.depth > 0 || !self.review.applies(self.task.spec.risk) {
            return None;
        }
        let ctx = self.spawn.clone()?;
        let high = self.task.spec.risk == harness_core::domain::Risk::High;
        let status = git(
            &self.worktree,
            &["status", "--porcelain", "--untracked-files=all"],
        )
        .await
        .unwrap_or_default();
        if status.trim().is_empty() {
            return None;
        }
        let diff = git(&self.worktree, &["diff", "HEAD"])
            .await
            .unwrap_or_default();
        let prompt = review::prompt(&self.task, &status, &diff);
        let def = crate::subagents::builtin("reviewer").expect("built-in reviewer");
        // Rust picks the reviewer's tier, never the coder.
        let tier = review::reviewer_tier(self.task.spec.risk);
        let live = self.live.as_mut()?;
        let (remaining_usd, remaining_out) = live.remaining();
        let cap = crate::subagents::carve_budget(remaining_usd, 1);
        let output = ((remaining_out as f64 * crate::subagents::BUDGET_FRACTION) as u64)
            .min(u64::from(u32::MAX)) as u32;
        let reserved = (cap, u64::from(output));
        let outcome = if cap <= 0.0 || output < 512 {
            Err("not enough budget left for review".to_owned())
        } else if let Err(reason) = live.reserve_for_children(reserved.0, reserved.1) {
            Err(reason)
        } else {
            match self.prepare_child(
                &ctx,
                &def,
                tier,
                false,
                cap,
                output,
                "review the change".into(),
                prompt,
            ) {
                Ok(child) => {
                    let report = join_all(vec![child]).await.pop();
                    let used = report.as_ref().map_or((0.0, 0), |r| r.used);
                    if let Some(live) = self.live.as_mut() {
                        live.settle_children(reserved, used);
                    }
                    report
                        .map(|r| (r.outcome, r.agent_id, used.0))
                        .ok_or_else(|| "reviewer did not run".to_owned())
                        .and_then(|(outcome, id, cost)| outcome.map(|text| (text, id, cost)))
                }
                Err(reason) => {
                    live_release(&mut self.live, reserved);
                    Err(reason)
                }
            }
        };
        let (verdict, report, agent_id, cost) = match outcome {
            Ok((text, id, cost)) => (review::parse_verdict(&text), text, id, cost),
            Err(reason) => (
                Verdict::Inconclusive,
                format!("review failed: {reason}"),
                String::new(),
                0.0,
            ),
        };
        let label = match &verdict {
            Verdict::Approve => "approve",
            Verdict::RequestChanges(_) => "request_changes",
            Verdict::Inconclusive => "inconclusive",
        };
        let _ = self
            .store
            .record_task_event(
                &self.task.run_id,
                self.task.id(),
                self.task.attempt,
                "review.verdict",
                &serde_json::json!({
                    "verdict": label,
                    "round": self.review_rounds + 1,
                    "tier": tier.as_str(),
                    "agent_id": agent_id,
                    "cost_usd": cost,
                    "report_tail": crate::feedback::tail(&report, 4096),
                }),
            )
            .await;
        let respond = |result: serde_json::Value| {
            Some(ToolResponse {
                ok: true,
                result: Some(result),
                error: None,
            })
        };
        match verdict {
            Verdict::Approve => None,
            Verdict::RequestChanges(items) if self.review_rounds < review::MAX_CHANGE_ROUNDS => {
                self.review_rounds += 1;
                respond(serde_json::json!({
                    "passed": false,
                    "exhausted": false,
                    "round": self.failed_rounds,
                    "checks": [],
                    "feedback": format!(
                        "The checks pass, but a reviewer requested changes (review round {} \
                         of {}):\n\n{items}\n\nAddress each item, re-run the acceptance \
                         checks, then finish again.",
                        self.review_rounds,
                        review::MAX_CHANGE_ROUNDS
                    ),
                }))
            }
            // Unresolved or undecided review: risky diffs go to a human.
            _ if high => respond(serde_json::json!({
                "passed": false,
                "exhausted": true,
                "review_required": true,
                "round": self.failed_rounds,
                "checks": [],
                "feedback": format!(
                    "review_required: the reviewer did not approve this high-risk change \
                     ({label}). {}",
                    crate::feedback::tail(&report, 2000)
                ),
            })),
            _ => None,
        }
    }

    /// Build one child agent (CC-13/CC-18): model for `tier`, budgeted Task copy, tool
    /// grants, brokers and the boxed run future. The caller reserved the budget.
    #[allow(clippy::too_many_arguments)]
    fn prepare_child(
        &mut self,
        ctx: &SpawnContext,
        def: &crate::subagents::AgentDefinition,
        tier: harness_core::routing_tiers::ModelTier,
        writes: bool,
        cap: f64,
        output: u32,
        description: String,
        prompt: String,
    ) -> Result<ChildFuture, String> {
        use crate::subagents;
        self.children += 1;
        let live = self
            .live
            .as_ref()
            .ok_or("unavailable: subagents need a live model")?;
        let parent_tier = live.tier();
        let parent_id = live.agent_id();
        let parent_model = live.model.clone();
        let routing = live
            .routing_policy()
            .map(|(policy, registry)| (policy.clone(), registry.clone()));
        let model = routing
            .as_ref()
            .and_then(|(policy, registry)| {
                registry
                    .require(policy.model_for_tier(tier), None, true)
                    .ok()
                    .filter(|m| ctx.connections.get(&m.provider).is_some())
                    .cloned()
            })
            .unwrap_or_else(|| parent_model.clone());
        let Some(connection) = ctx.connections.get(&model.provider) else {
            return Err("unavailable: no provider connection for the subagent model".into());
        };
        let mut child_task = self.task.clone();
        child_task.spec.limits.cost_cap_usd = cap;
        child_task.spec.limits.max_output_tokens = output;
        child_task.spec.limits.max_tool_calls = child_task.spec.limits.max_tool_calls.min(200);
        child_task.spec.limits.timeout_seconds = child_task.spec.limits.timeout_seconds.min(1800);
        let suffix = format!("d{}-{}-{}", self.depth + 1, def.name, self.children);
        let decision = harness_core::routing_tiers::RoutingDecision {
            role: def.name.clone(),
            tier,
            model: model.id.clone(),
            reason: format!(
                "subagent {} at the {} tier (parent {})",
                def.name,
                tier.as_str(),
                parent_tier.as_str()
            ),
            score: 0,
        };
        let mut child_live = crate::live::LiveBroker::new(
            model.clone(),
            &child_task,
            ctx.python.clone(),
            connection.key.clone(),
        )
        .with_profile(connection.profile.clone());
        if let Some((policy, registry)) = &routing {
            child_live = child_live.with_routing(policy.clone(), registry.clone(), &decision);
        }
        let child_live = child_live
            .with_identity(suffix, def.name.clone(), parent_id.clone())
            .with_transcript_store(self.store.clone());
        let tools = subagents::broker_grants(
            &def.tools,
            writes,
            self.depth + 1 < subagents::MAX_DEPTH && writes,
        );
        let inner =
            match RepoWriteBroker::new(&self.worktree, &tools, &child_task.spec.candidate_paths)
                .map_err(|e| e.to_string())
                .and_then(|inner| {
                    RepoCommandBroker::new(
                        inner,
                        &self.worktree,
                        &tools,
                        CommandPolicy::from_approved_acceptance(&child_task.spec.acceptance),
                    )
                    .map_err(|e| e.to_string())
                }) {
                Ok(inner) => inner
                    .with_task_timeout(Duration::from_secs(u64::from(
                        child_task.spec.limits.timeout_seconds,
                    )))
                    .with_approval_store(
                        self.store.clone(),
                        child_task.run_id.clone(),
                        child_task.id().clone(),
                        child_task.attempt,
                    ),
                Err(e) => return Err(format!("unavailable: {e}")),
            };
        let start = StartTask {
            role: "agent".into(),
            worktree_id: self.worktree_id.clone(),
            model: ModelRef {
                provider: model.provider.clone(),
                model_id: model.model_id.clone(),
            },
            context_manifest_hash: "subagent".into(),
            allowed_tools: tools,
            max_tool_calls: child_task.spec.limits.max_tool_calls,
            max_model_turns: Some(child_task.spec.limits.max_tool_calls),
            max_output_tokens: output,
            timeout_seconds: child_task.spec.limits.timeout_seconds,
            cost_cap_usd: cap,
        };
        let child = Broker {
            inner,
            task: child_task,
            store: self.store.clone(),
            lease: self.lease.clone(),
            live: Some(child_live),
            permissions: self.permissions.clone(),
            project: self.project.clone(),
            worktree: self.worktree.clone(),
            project_memory: self.project_memory.clone(),
            verify_commands: Vec::new(),
            failed_rounds: 0,
            hooks: self.hooks.clone(),
            hooks_trusted: self.hooks_trusted,
            stop_blocks: 0,
            spawn: Some(ctx.clone()),
            depth: self.depth + 1,
            subagent: Some(serde_json::json!({
                "type": def.name,
                "description": description.chars().take(200).collect::<String>(),
                "prompt": prompt,
                "system": def.system,
                "writes": writes,
            })),
            read_only: !writes,
            worktree_id: self.worktree_id.clone(),
            children: 0,
            review: crate::review::ReviewMode::Off,
            review_rounds: 0,
        };
        Ok(run_child(
            child,
            start,
            ctx.python.clone(),
            ctx.slots.clone(),
            ctx.cancel.clone(),
            description,
            def.name.clone(),
        ))
    }

    /// Task tool (CC-13): run a batch of subagents concurrently, each with a fresh
    /// transcript, its type's tools and tier, and a budget carved from this agent.
    /// Only each child's final message (≤16 KB) returns.
    async fn spawn_batch(&mut self, request: &ToolRequest) -> ToolResponse {
        use crate::subagents;
        let fail = |message: String| ToolResponse {
            ok: false,
            result: None,
            error: Some(message),
        };
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Spec {
            description: String,
            prompt: String,
            subagent_type: String,
        }
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            tasks: Vec<Spec>,
        }
        let Some(ctx) = self.spawn.clone() else {
            return fail("unavailable: subagents need a live model".into());
        };
        if self.depth >= subagents::MAX_DEPTH {
            return fail("denied: subagent depth limit reached".into());
        }
        let Ok(args) =
            serde_json::from_value::<Args>(serde_json::Value::Object(request.arguments.clone()))
        else {
            return fail(
                "invalid_arguments: expected tasks[{description, prompt, subagent_type}]".into(),
            );
        };
        let count = args.tasks.len();
        if count == 0 || count > subagents::MAX_BATCH {
            return fail(format!(
                "invalid_arguments: 1..={} tasks per call",
                subagents::MAX_BATCH
            ));
        }
        let mut defs = Vec::with_capacity(count);
        for spec in &args.tasks {
            if spec.prompt.trim().is_empty() || spec.prompt.len() > 32 * 1024 {
                return fail("invalid_arguments: prompt must be 1..=32 KiB".into());
            }
            match subagents::resolve(&spec.subagent_type, &ctx.custom) {
                Some(def) => defs.push(def),
                None => {
                    let mut names: Vec<String> = ["general", "explore", "reviewer", "debugger"]
                        .iter()
                        .map(|n| (*n).to_owned())
                        .collect();
                    names.extend(ctx.custom.iter().map(|d| d.name.clone()));
                    return fail(format!(
                        "invalid_arguments: unknown subagent_type {:?}; available: {}",
                        spec.subagent_type,
                        names.join(", ")
                    ));
                }
            }
        }
        let Some(live) = self.live.as_mut() else {
            return fail("unavailable: subagents need a live model".into());
        };
        let (remaining_usd, remaining_out) = live.remaining();
        let cap = subagents::carve_budget(remaining_usd, count);
        let output = ((remaining_out as f64 * subagents::BUDGET_FRACTION) / count as f64) as u64;
        let output = output.min(u64::from(u32::MAX)) as u32;
        if cap <= 0.0 || output < 512 {
            return fail("budget_exhausted: not enough budget left to run subagents".into());
        }
        let reserved = (cap * count as f64, u64::from(output) * count as u64);
        if let Err(reason) = live.reserve_for_children(reserved.0, reserved.1) {
            return fail(format!("budget_exhausted: {reason}"));
        }
        let parent_tier = live.tier();
        // Several children in one batch would share the worktree: none may write.
        let concurrent = count > 1;
        let mut children: Vec<ChildFuture> = Vec::with_capacity(count);
        for (spec, def) in args.tasks.into_iter().zip(defs) {
            let writes = !def.read_only && !concurrent && !self.read_only;
            let tier = subagents::child_tier(&def, parent_tier);
            match self.prepare_child(
                &ctx,
                &def,
                tier,
                writes,
                cap,
                output,
                spec.description,
                spec.prompt,
            ) {
                Ok(child) => children.push(child),
                Err(reason) => {
                    live_release(&mut self.live, reserved);
                    return fail(reason);
                }
            }
        }
        let reports = join_all(children).await;
        let used = reports
            .iter()
            .fold((0.0, 0u64), |acc, r| (acc.0 + r.used.0, acc.1 + r.used.1));
        if let Some(live) = self.live.as_mut() {
            live.settle_children(reserved, used);
        }
        let mut results = Vec::with_capacity(reports.len());
        for report in reports {
            let (ok, mut text) = match &report.outcome {
                Ok(text) => (true, text.clone()),
                Err(reason) => (
                    false,
                    format!(
                        "subagent failed: {}",
                        harness_core::redaction::redact(reason)
                    ),
                ),
            };
            if let Ok(hook) = self
                .hook(
                    harness_core::hooks::HookEvent::SubagentStop,
                    Some(&report.agent_type),
                    serde_json::json!({"agent_id": report.agent_id, "ok": ok}),
                )
                .await
            {
                for note in hook.context.iter().chain(hook.blocked.iter()) {
                    text.push_str(&format!("\n[SubagentStop hook] {note}"));
                }
            }
            let summary = serde_json::json!({
                "description": report.description,
                "subagent_type": report.agent_type,
                "agent_id": report.agent_id,
                "ok": ok,
                "cost_usd": report.used.0,
                "output_tokens": report.used.1,
            });
            let _ = self
                .store
                .record_task_event(
                    &self.task.run_id,
                    self.task.id(),
                    self.task.attempt,
                    "agent.spawned",
                    &summary,
                )
                .await;
            let mut item = summary;
            item["result"] = text.into();
            results.push(item);
        }
        ToolResponse {
            ok: true,
            result: Some(serde_json::json!({ "results": results })),
            error: None,
        }
    }

    async fn permission(&self, request: &ToolRequest) -> Result<(), String> {
        use harness_core::permissions::{PermissionDecision, PermissionEngine};
        let tool = match model_tool_name(request) {
            Some(tool @ ("Read" | "Glob" | "Grep" | "Write" | "MultiEdit" | "Edit" | "Bash")) => {
                tool
            }
            _ => return Ok(()),
        };
        let mut settings = self.permissions.clone();
        if let Some(mode) = self
            .store
            .project_permissions(&self.project)
            .await
            .map_err(|e| e.to_string())?
            .mode
        {
            settings.mode = Some(mode);
        }
        if self.read_only {
            settings.mode = Some(harness_core::permissions::PermissionMode::Plan);
        }
        let trusted = self
            .store
            .project_is_trusted(&self.project)
            .await
            .map_err(|e| e.to_string())?;
        let engine = PermissionEngine::new(settings.clone(), trusted)?;
        let input = serde_json::Value::Object(request.arguments.clone());
        // The approved plan is an existing explicit grant for scoped edits and exact
        // acceptance argv at the root. Inner brokers still enforce every path/scope.
        let granted = matches!(tool, "Edit" | "Write" | "MultiEdit")
            || (tool == "Bash"
                && input
                    .get("cwd")
                    .and_then(|v| v.as_str())
                    .is_none_or(|v| v == ".")
                && self.task.spec.acceptance.iter().any(|a| match a {
                    harness_core::domain::Acceptance::Test { command } => {
                        serde_json::to_value(command).ok().as_ref() == input.get("argv")
                    }
                    _ => false,
                }));
        if self.read_only && tool == "Bash" {
            // Read-only subagents: inspection commands and exact acceptance argv only,
            // and deny rules still apply.
            let argv: Vec<String> =
                serde_json::from_value(input.get("argv").cloned().unwrap_or_default())
                    .unwrap_or_default();
            if !granted && !crate::subagents::is_read_only_command(&argv) {
                return Err(
                    "permission_denied: this subagent is read-only; only read-only commands \
                     (ls, cat, grep, find, git status/log/diff/show, ...) may run"
                        .into(),
                );
            }
            settings.mode = Some(harness_core::permissions::PermissionMode::Default);
            let engine = PermissionEngine::new(settings, trusted)?;
            return match engine.decide_with_grant(tool, &input, true) {
                PermissionDecision::Deny { reason } => Err(format!("permission_denied: {reason}")),
                _ => Ok(()),
            };
        }
        match engine.decide_with_grant(tool, &input, granted) {
            PermissionDecision::Allow => Ok(()),
            PermissionDecision::Deny { reason } => Err(format!("permission_denied: {reason}")),
            PermissionDecision::Ask => {
                let (argv, operation, cwd) = if tool == "Bash" {
                    let argv: Vec<String> =
                        serde_json::from_value(input.get("argv").cloned().unwrap_or_default())
                            .map_err(|_| "invalid command arguments")?;
                    let operation = harness_core::approval::classify(&argv)
                        .unwrap_or(harness_core::approval::Operation::Command);
                    let policy = crate::broker::paths::PathPolicy::new(&self.worktree)
                        .map_err(|e| e.to_string())?;
                    let cwd = policy
                        .resolve_existing(input.get("cwd").and_then(|v| v.as_str()).unwrap_or("."))
                        .map_err(|e| e.to_string())?;
                    (argv, operation, cwd)
                } else {
                    // Bind approvals to the entire operation including replacement text.
                    (
                        {
                            use sha2::{Digest, Sha256};
                            let bytes = serde_json::to_vec(&input).map_err(|e| e.to_string())?;
                            let digest = format!("{:x}", Sha256::digest(bytes));
                            vec![
                                tool.into(),
                                input
                                    .get("path")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .into(),
                                digest,
                            ]
                        },
                        harness_core::approval::Operation::Command,
                        self.worktree.clone(),
                    )
                };
                let action = harness_core::approval::Action {
                    operation,
                    argv,
                    cwd: cwd.to_string_lossy().into_owned(),
                };
                let approval = self
                    .store
                    .request_approval(
                        &uuid::Uuid::new_v4().to_string(),
                        &self.task.run_id,
                        self.task.id(),
                        self.task.attempt,
                        &action,
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                if self
                    .store
                    .consume_approval(&approval.id, &action)
                    .await
                    .map_err(|e| e.to_string())?
                {
                    Ok(())
                } else {
                    Err(format!("approval_required: {}", approval.id))
                }
            }
        }
    }
}
impl ToolBroker for Broker {
    async fn handle(&mut self, request: &ToolRequest) -> ToolResponse {
        if request.tool == "model.authorize" {
            return self.live.as_mut().map_or(
                ToolResponse {
                    ok: false,
                    result: None,
                    error: Some("live calls disabled".into()),
                },
                |live| live.authorize(request),
            );
        }
        if request.tool == "model.compact" {
            // PreCompact hooks run first and may veto the compaction.
            match self
                .hook(
                    harness_core::hooks::HookEvent::PreCompact,
                    None,
                    serde_json::json!({"trigger": "auto"}),
                )
                .await
            {
                Err(reason) => {
                    return ToolResponse {
                        ok: false,
                        result: None,
                        error: Some(reason),
                    };
                }
                Ok(outcome) => {
                    if let Some(reason) = outcome.blocked {
                        return ToolResponse {
                            ok: false,
                            result: None,
                            error: Some(format!("hook_blocked: {reason}")),
                        };
                    }
                }
            }
        }
        if matches!(
            request.tool.as_str(),
            "model.complete" | "model.turn" | "model.compact"
        ) {
            let Some(live) = self.live.as_mut() else {
                return ToolResponse {
                    ok: false,
                    result: None,
                    error: Some("live calls disabled".into()),
                };
            };
            let call_id = uuid::Uuid::new_v4().to_string();
            if self
                .store
                .begin_provider_call(&call_id, &self.lease)
                .await
                .is_err()
            {
                return ToolResponse {
                    ok: false,
                    result: None,
                    error: Some("provider call audit failed".into()),
                };
            }
            let (response, usage) = match request.tool.as_str() {
                "model.turn" => live.turn(request).await,
                "model.compact" => live.compact(request).await,
                _ => live.complete(request).await,
            };
            if let Some(usage) = usage
                && self
                    .store
                    .record_usage(&self.lease, &call_id, &usage)
                    .await
                    .is_err()
            {
                return ToolResponse {
                    ok: false,
                    result: None,
                    error: Some("could not persist observed provider usage".into()),
                };
            }
            for decision in live.take_route_events() {
                let payload = serde_json::to_value(&decision).unwrap_or_default();
                if self
                    .store
                    .record_task_event(
                        &self.task.run_id,
                        self.task.id(),
                        self.task.attempt,
                        "model.routed",
                        &payload,
                    )
                    .await
                    .is_err()
                {
                    return ToolResponse {
                        ok: false,
                        result: None,
                        error: Some("routing audit failed".into()),
                    };
                }
            }
            if self.store.finish_provider_call(&call_id).await.is_err() {
                return ToolResponse {
                    ok: false,
                    result: None,
                    error: Some("provider call settlement audit failed".into()),
                };
            }
            return response;
        }
        if request.tool == "task.verify" {
            // Stop hooks run before acceptance and may send the agent back to work.
            match self
                .hook(
                    harness_core::hooks::HookEvent::Stop,
                    None,
                    serde_json::json!({"failed_rounds": self.failed_rounds}),
                )
                .await
            {
                Err(reason) => {
                    return ToolResponse {
                        ok: false,
                        result: None,
                        error: Some(reason),
                    };
                }
                Ok(outcome) => {
                    if let Some(reason) = outcome.blocked
                        && self.stop_blocks < MAX_STOP_HOOK_BLOCKS
                    {
                        self.stop_blocks += 1;
                        return ToolResponse {
                            ok: true,
                            result: Some(serde_json::json!({
                                "passed": false,
                                "exhausted": false,
                                "round": self.failed_rounds,
                                "checks": [],
                                "feedback": format!(
                                    "<system-reminder>A Stop hook asked you to keep working \
                                     before finishing: {reason}</system-reminder>"
                                ),
                            })),
                            error: None,
                        };
                    }
                }
            }
            let round = crate::feedback::verify_round(
                &self.store,
                &self.task,
                &self.worktree,
                self.verify_commands.clone(),
                self.failed_rounds,
            )
            .await;
            return match round {
                Ok(round) => {
                    if round.failed_rounds > self.failed_rounds
                        && let Some(live) = &mut self.live
                    {
                        // Only Rust-run rounds count as failed fix rounds (CC-12 ladder).
                        live.observe_tool(true, true);
                    }
                    self.failed_rounds = round.failed_rounds;
                    if round.passed
                        && let Some(review) = self.review_gate().await
                    {
                        return review;
                    }
                    ToolResponse {
                        ok: true,
                        result: Some(round.result),
                        error: None,
                    }
                }
                Err(reason) => ToolResponse {
                    ok: false,
                    result: None,
                    error: Some(format!(
                        "verification_error: {}",
                        harness_core::redaction::redact(&reason)
                    )),
                },
            };
        }
        if request.tool == "todo.write" {
            let todos = match crate::todos::validate(&request.arguments) {
                Ok(todos) => todos,
                Err(reason) => {
                    return ToolResponse {
                        ok: false,
                        result: None,
                        error: Some(format!("invalid_todos: {reason}")),
                    };
                }
            };
            if self
                .store
                .record_task_event(
                    &self.task.run_id,
                    self.task.id(),
                    self.task.attempt,
                    "todo.updated",
                    &todos,
                )
                .await
                .is_err()
            {
                return ToolResponse {
                    ok: false,
                    result: None,
                    error: Some("todo audit failed".into()),
                };
            }
            return ToolResponse {
                ok: true,
                result: Some(todos),
                error: None,
            };
        }
        if request.tool == "agent.spawn" {
            return self.spawn_batch(request).await;
        }
        if request.tool == "task.describe"
            && let Some(subagent) = &self.subagent
        {
            let mut description = serde_json::json!({ "subagent": subagent });
            if let Some(live) = &self.live {
                description["runtime"] = live.runtime_context();
            }
            if !self.project_memory.is_empty() {
                description["project_memory"] = self.project_memory.clone().into();
            }
            return ToolResponse {
                ok: true,
                result: Some(description),
                error: None,
            };
        }
        if request.tool == "task.describe" {
            let mut description = serde_json::to_value(&self.task.spec).expect("task serializes");
            if !self.project_memory.is_empty() {
                description["project_memory"] = self.project_memory.clone().into();
            }
            if let Some(live) = &self.live {
                description["runtime"] = live.runtime_context();
            }
            return ToolResponse {
                ok: true,
                result: Some(description),
                error: None,
            };
        }
        let normalized = match self.inner.normalize_request(request) {
            Ok(request) => request,
            Err(response) => return response,
        };
        let request = &normalized;
        let hook_tool = model_tool_name(request);
        let tool_input = serde_json::Value::Object(request.arguments.clone());
        let argv = (request.tool == "cmd.run")
            .then(|| {
                request
                    .arguments
                    .get("argv")
                    .and_then(|v| serde_json::from_value::<Vec<String>>(v.clone()).ok())
            })
            .flatten();
        if let Err(reason) = self.permission(request).await {
            if let Some(live) = &mut self.live {
                live.observe_tool(true, false);
            }
            return ToolResponse {
                ok: false,
                result: None,
                error: Some(reason),
            };
        }
        if let Some(argv) = argv {
            self.inner.approve(argv);
        }
        if hook_tool.is_some() {
            match self
                .hook(
                    harness_core::hooks::HookEvent::PreToolUse,
                    hook_tool,
                    serde_json::json!({"tool_input": tool_input}),
                )
                .await
            {
                Err(reason) => {
                    return ToolResponse {
                        ok: false,
                        result: None,
                        error: Some(reason),
                    };
                }
                Ok(outcome) => {
                    if let Some(reason) = outcome.blocked {
                        return ToolResponse {
                            ok: false,
                            result: None,
                            error: Some(format!("hook_blocked: {reason}")),
                        };
                    }
                }
            }
        }
        let mut response = self.inner.handle(request).await;
        if hook_tool.is_some() {
            let payload = serde_json::json!({
                "tool_input": tool_input,
                "tool_response": {"ok": response.ok, "error": response.error},
            });
            match self
                .hook(
                    harness_core::hooks::HookEvent::PostToolUse,
                    hook_tool,
                    payload,
                )
                .await
            {
                Err(reason) => {
                    return ToolResponse {
                        ok: false,
                        result: None,
                        error: Some(reason),
                    };
                }
                Ok(outcome) => {
                    // The tool already ran; a block or context reaches the model as a note.
                    let mut notes = outcome.context;
                    notes.extend(outcome.blocked.map(|r| format!("PostToolUse hook: {r}")));
                    if !notes.is_empty() {
                        match (&mut response.result, &mut response.error) {
                            (Some(serde_json::Value::Object(result)), _) => {
                                result.insert("hook_context".into(), notes.into());
                            }
                            (_, Some(error)) => {
                                error.push_str(&format!("\n{}", notes.join("\n")));
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        if let Some(live) = &mut self.live {
            // Rust observes outcomes itself; worker claims never drive escalation. A
            // failing test run while iterating is normal work, not a tool error; failed
            // fix rounds come only from `task.verify`.
            live.observe_tool(!response.ok, false);
        }
        response
    }
    async fn record_usage(&mut self, id: uuid::Uuid, usage: &Usage) -> Result<(), String> {
        if self.live.is_some() {
            return Ok(());
        }
        self.store
            .record_usage(&self.lease, &id.to_string(), usage)
            .await
            .map_err(|e| e.to_string())
    }
}
impl Execution {
    async fn execute(
        self,
        mut task: Task,
        lease: String,
        cancel: watch::Receiver<bool>,
    ) -> Result<(), String> {
        let _permit = self.capacity.acquire().await.map_err(|e| e.to_string())?;
        if *cancel.borrow() {
            return Err("cancelled before spawn".into());
        }
        let base = git(
            &self.repo.root,
            &["rev-parse", "--verify", self.integrator.branch()],
        )
        .await
        .unwrap_or_else(|_| self.repo.head_sha.clone());
        let worktree = self
            .manager
            .create(
                task.run_id.as_str(),
                task.id().as_str(),
                task.attempt,
                base.trim(),
            )
            .await
            .map_err(|e| e.to_string())?;
        let tools = vec![
            "task.describe".into(),
            "repo.read".into(),
            "repo.patch".into(),
            "cmd.run".into(),
            "cmd.output".into(),
            "cmd.kill".into(),
            "repo.glob".into(),
            "repo.search".into(),
            "model.authorize".into(),
            "model.complete".into(),
            "model.turn".into(),
            "model.compact".into(),
            "todo.write".into(),
            "task.verify".into(),
            "agent.spawn".into(),
        ];
        let inner = RepoWriteBroker::new(&worktree.path, &tools, &task.spec.candidate_paths)
            .map_err(|e| e.to_string())?;
        let inner = RepoCommandBroker::new(
            inner,
            &worktree.path,
            &tools,
            CommandPolicy::from_approved_acceptance(&task.spec.acceptance),
        )
        .map_err(|e| e.to_string())?
        .with_task_timeout(Duration::from_secs(u64::from(
            task.spec.limits.timeout_seconds,
        )))
        .with_approval_store(
            self.store.clone(),
            task.run_id.clone(),
            task.id().clone(),
            task.attempt,
        );
        // CC-15b: a single-stream plan continues the approved planning conversation.
        let seed = if self.live.is_some() && task.attempt == 1 {
            let single = self
                .store
                .list_tasks(&task.run_id)
                .await
                .map_err(|e| e.to_string())?
                .len()
                == 1;
            if single {
                crate::planner::load_planning(&self.store, &task.run_id)
                    .await
                    .and_then(|(_, _, messages, _)| crate::planner::continuation_seed(&messages))
            } else {
                None
            }
        } else {
            None
        };
        let live = self
            .live
            .as_ref()
            .map(|(config, connections)| {
                let measured = crate::routing::measure(&task, &worktree.path);
                let seed = seed.clone();
                config
                    .route_task(&task, Some(&measured))
                    .and_then(|(model, decision)| {
                        let connection = connections
                            .get(&model.provider)
                            .ok_or("selected provider is not configured")?;
                        Ok(crate::live::LiveBroker::new(
                            model,
                            &task,
                            self.python.clone(),
                            connection.key.clone(),
                        )
                        .with_profile(connection.profile.clone())
                        .with_routing(
                            config.policy(&task).clone(),
                            config.registry.clone(),
                            &decision,
                        )
                        .with_seed(seed.unwrap_or_default())
                        .with_transcript_store(self.store.clone()))
                    })
            })
            .transpose()?;
        let model = live.as_ref().map_or(
            ModelRef {
                provider: "mock".into(),
                model_id: "mock-coder".into(),
            },
            |l| ModelRef {
                provider: l.model.provider.clone(),
                model_id: l.model.model_id.clone(),
            },
        );
        let crate::permissions::LoadedSettings {
            permissions,
            hooks,
            review,
            ..
        } = crate::permissions::load_all_settings(
            std::env::var_os("HOME").map(PathBuf::from).as_deref(),
            &self.repo.root,
        )?;
        let project_id = self
            .store
            .get_run(&task.run_id)
            .await
            .map_err(|e| e.to_string())?
            .project_id;
        // Hooks execute code, so they run only for projects registered as trusted.
        let hooks_trusted = self
            .store
            .project_is_trusted(&project_id)
            .await
            .map_err(|e| e.to_string())?;
        let mut broker = Broker {
            inner,
            task: task.clone(),
            store: self.store.clone(),
            lease,
            live,
            permissions,
            project: project_id,
            worktree: worktree.path.clone(),
            project_memory: crate::project_memory::render(&crate::project_memory::load(
                &worktree.path,
                &worktree.path,
                std::env::var_os("HOME").map(PathBuf::from).as_deref(),
            )),
            verify_commands: self.commands.clone(),
            failed_rounds: 0,
            hooks,
            hooks_trusted,
            stop_blocks: 0,
            spawn: self.live.as_ref().map(|(_, connections)| SpawnContext {
                connections: connections.clone(),
                python: self.python.clone(),
                slots: self.subagent_slots.clone(),
                custom: Arc::new(crate::subagents::load_custom(&worktree.path).0),
                cancel: cancel.clone(),
            }),
            depth: 0,
            subagent: None,
            read_only: false,
            worktree_id: worktree.branch.clone(),
            children: 0,
            review,
            review_rounds: 0,
        };
        let session = broker
            .hook(
                harness_core::hooks::HookEvent::SessionStart,
                None,
                serde_json::json!({"source": "task"}),
            )
            .await?;
        if !session.context.is_empty() {
            // SessionStart context belongs to the pinned prefix, next to project memory.
            if !broker.project_memory.is_empty() {
                broker.project_memory.push_str("\n\n");
            }
            broker.project_memory.push_str(&format!(
                "## SessionStart hooks\n{}",
                harness_core::redaction::redact_sensitive(&session.context.join("\n"))
            ));
        }
        let mut spec = WorkerSpec::python_worker(self.python);
        spec.cwd = Some(worktree.path.clone());
        let mut worker = Worker::spawn(&spec).map_err(|e| e.to_string())?;
        let result: Result<(), String> = async {
            worker
                .handshake(Duration::from_secs(10))
                .await
                .map_err(|e| e.to_string())?;
            task = transition(&self.store, &task, TaskState::Running).await?;
            let start = StartTask {
                // Live work uses the tool-use agent loop (CC-04); `coder` remains for
                // workers pinned to the older structured-action protocol.
                role: if self.live.is_some() {
                    "agent"
                } else {
                    "mock_coder"
                }
                .into(),
                worktree_id: worktree.branch,
                model,
                context_manifest_hash: "offline-task-description".into(),
                allowed_tools: tools,
                max_tool_calls: task.spec.limits.max_tool_calls,
                max_model_turns: Some(task.spec.limits.max_tool_calls),
                max_output_tokens: task.spec.limits.max_output_tokens,
                timeout_seconds: task.spec.limits.timeout_seconds,
                cost_cap_usd: task.spec.limits.cost_cap_usd,
            };
            let mut session = AssignmentSession::new(
                task.run_id.as_str(),
                task.id().as_str(),
                task.attempt,
                start.max_tool_calls,
            );
            let limits = supervisor::Limits {
                idle_timeout: Duration::from_secs(10),
                deadline: Duration::from_secs(u64::from(start.timeout_seconds)),
                max_messages: start
                    .max_tool_calls
                    .saturating_add(
                        start
                            .max_model_turns
                            .unwrap_or(start.max_tool_calls)
                            .saturating_mul(3),
                    )
                    .saturating_add(20),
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
                Outcome::Failed(failure) => Err(format!("worker failed: {}", failure.reason)),
            }
        }
        .await;
        worker.shutdown(Duration::from_millis(500)).await;
        // Background shells must not outlive the agent or touch the tree being verified.
        broker.inner.shutdown_background().await;
        result?;
        task = transition(&self.store, &task, TaskState::Verifying).await?;
        let checks: Vec<Vec<String>> = task
            .spec
            .acceptance
            .iter()
            .filter_map(|a| match a {
                harness_core::domain::Acceptance::Test { command } => Some(command.clone()),
                _ => None,
            })
            .collect();
        let verifier = Verifier::new(self.commands);
        let gate = DiffGate::new(&task.spec.candidate_paths).map_err(|e| e.to_string())?;
        TaskCommitter::new(&verifier, &gate)
            .commit(&self.store, &task, &worktree.path)
            .await
            .map_err(|e| e.to_string())?;
        task = transition(&self.store, &task, TaskState::Reviewing).await?;
        self.integrator
            .with_checks(checks)
            .integrate(&self.store, &task)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }
}
async fn transition(store: &Store, task: &Task, state: TaskState) -> Result<Task, String> {
    store
        .transition_task(&task.run_id, task.id(), task.revision, state, None)
        .await
        .map(|r| r.task)
        .map_err(|e| e.to_string())
}
pub fn unix_seconds() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

pub fn default_python(root: &Path) -> PathBuf {
    if cfg!(windows) {
        root.join("Scripts/python.exe")
    } else {
        root.join("bin/python")
    }
}

// Called only after the pool has drained: runnable work has had a dispatch attempt.
async fn explain_idle_run(
    store: &Store,
    run: &RunId,
    denial: Option<&str>,
) -> Result<(), harness_store::StoreError> {
    let record = store.get_run(run).await?;
    if record.state != RunState::Running {
        return Ok(());
    }
    let tasks = store.list_tasks(run).await?;
    if !tasks.is_empty() && tasks.iter().all(|t| t.state == TaskState::Completed) {
        store
            .transition_run(run, record.revision, RunState::Completed, None)
            .await?;
        return Ok(());
    }
    let blocked: Vec<_> = tasks
        .iter()
        .filter(|t| matches!(t.state, TaskState::Blocked | TaskState::Failed))
        .map(|t| t.id().to_string())
        .collect();
    let (kind, reason) = if !blocked.is_empty() {
        ("run.failed", format!("blocked tasks: {blocked:?}"))
    } else {
        (
            "run.stalled",
            denial
                .unwrap_or("no dispatchable tasks; inspect dependencies and task state")
                .to_owned(),
        )
    };
    let payload = serde_json::json!({"reason": reason});
    if store
        .latest_run_event(run, kind)
        .await?
        .is_none_or(|(_, old)| old != payload)
    {
        store.record_run_event(run, kind, &payload).await?;
    }
    if kind == "run.failed" {
        store
            .transition_run(run, record.revision, RunState::Failed, None)
            .await?;
    }
    Ok(())
}

#[cfg(test)]
mod idle_tests {
    use super::*;
    use harness_core::domain::{Project, ProjectId, Run};
    use harness_store::plans::PlanRepository;

    async fn fixture() -> (tempfile::TempDir, Store, RunId) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("db")).await.unwrap();
        let project =
            Project::new(ProjectId::new("proj-demo").unwrap(), "test", "/fixture").unwrap();
        store.create_project(&project).await.unwrap();
        let run = Run::new(RunId::new("r").unwrap(), project.id);
        store.create_run(&run).await.unwrap();
        let plan = serde_json::from_str(include_str!(
            "../../../tests/fixtures/plans/valid_plan.json"
        ))
        .unwrap();
        store.propose_plan(&run.id, &plan).await.unwrap();
        store.approve_plan(&run.id, 1).await.unwrap();
        (dir, store, run.id)
    }

    #[tokio::test]
    async fn all_blocked_run_fails_with_reason() {
        let (_dir, store, run) = fixture().await;
        let mut pool = WorkerPool::new(2, 2, 2, ResourceLocks::default()).unwrap();
        pool.dispatch(
            &store,
            &run,
            1,
            |_| BudgetRequest {
                estimated_microdollars: 0,
                run_cap_microdollars: 0,
                daily_cap_microdollars: 0,
            },
            |_, _, _| async { Err("injected failure".into()) },
        )
        .await
        .unwrap();
        while pool.join_next().await.is_some() {}
        explain_idle_run(&store, &run, None).await.unwrap();
        assert_eq!(store.get_run(&run).await.unwrap().state, RunState::Failed);
        let (_, payload) = store
            .latest_run_event(&run, "run.failed")
            .await
            .unwrap()
            .unwrap();
        assert!(payload["reason"].as_str().unwrap().contains("task-model"));
    }

    #[tokio::test]
    async fn budget_denied_run_emits_stalled_once() {
        let (_dir, store, run) = fixture().await;
        let mut pool = WorkerPool::new(2, 2, 2, ResourceLocks::default()).unwrap();
        for _ in 0..2 {
            assert_eq!(
                pool.dispatch(
                    &store,
                    &run,
                    1,
                    |_| BudgetRequest {
                        estimated_microdollars: 1,
                        run_cap_microdollars: 0,
                        daily_cap_microdollars: 0
                    },
                    |_, _, _| async { panic!("budget denied task dispatched") }
                )
                .await
                .unwrap(),
                0
            );
            explain_idle_run(&store, &run, pool.dispatch_denial)
                .await
                .unwrap();
        }
        assert_eq!(store.get_run(&run).await.unwrap().state, RunState::Running);
        let events = store.list_events(&run, 0, 1000).await.unwrap();
        let stalled: Vec<_> = events.iter().filter(|e| e.kind == "run.stalled").collect();
        assert_eq!(stalled.len(), 1);
        let (_, payload) = store
            .latest_run_event(&run, "run.stalled")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(payload["reason"], "budget denied");
    }
}
