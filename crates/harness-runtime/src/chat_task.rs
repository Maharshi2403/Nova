//! `Task` in chat (F-02, HANDOVER_V5_TEAMS.md). The chat agent starts subagents with
//! fresh contexts. Rust decides everything the daemon's Task tool decides: the type's
//! tools and tier, a share of the session's remaining output tokens, and no writes for
//! parallel children. Children cannot start their own subagents in chat.
//!
//! Children share the session's permission state and terminal: an approval a child
//! needs is asked in the same terminal, prefixed with the child's label, and "always"
//! answers apply to the whole session. Children run concurrently on the current task.
//! They borrow that shared state only for synchronous calls, never across an await.

use super::{
    ChatSession, ChatUi, attach_hook_notes, deny, first_line, hook_tool_input, page_response,
    permit_in, repo_tool_name, response_summary, search_response, session_task, shown_input,
};
use crate::{
    broker::{
        command::{CommandPolicy, RepoCommandBroker},
        write::RepoWriteBroker,
    },
    chat_worktrees::MergeOutcome,
    live::LiveBroker,
    observe::AgentEvent,
    subagents::{self, AgentDefinition},
    supervisor::{self, Outcome, ToolBroker},
    worker::{Worker, WorkerSpec},
};
use harness_core::{
    hooks::{HookEvent, HooksConfig},
    messages::{AssignmentSession, ModelRef, StartTask, ToolRequest, ToolResponse},
    permissions::PermissionMode,
    routing_tiers::RoutingDecision,
};
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    time::Duration,
};
use tokio::sync::{Semaphore, watch};

/// Tool calls, output tokens and wall time one chat subagent may use. Each child has its
/// own allowance, so a batch of 32 does not split the session's.
const CHILD_MAX_TOOL_CALLS: u32 = 200;
const CHILD_OUTPUT_TOKENS: u32 = 64_000;
const CHILD_TIMEOUT_SECONDS: u32 = 1800;

/// What children share with the session while they run.
struct Shared<'u> {
    session: &'u mut ChatSession,
    ui: &'u mut dyn ChatUi,
}

/// A child built before the batch starts.
struct Prepared {
    label: String,
    /// Where it works: the checkout, or its own worktree.
    root: PathBuf,
    agent_type: String,
    description: String,
    read_only: bool,
    live: LiveBroker,
    inner: RepoCommandBroker,
    start: StartTask,
    subagent: Value,
}

struct Report {
    label: String,
    description: String,
    agent_type: String,
    agent_id: String,
    outcome: Result<String, String>,
    used: (f64, u64),
}

struct Child<'s, 'u> {
    shared: &'s RefCell<Shared<'u>>,
    label: String,
    read_only: bool,
    live: LiveBroker,
    inner: RepoCommandBroker,
    subagent: Value,
    project_memory: String,
    hooks: HooksConfig,
    hook_base: Value,
    root: PathBuf,
}

/// Run one `agent.spawn` batch for the chat agent.
pub(super) async fn spawn(
    session: &mut ChatSession,
    ui: &mut dyn ChatUi,
    request: &ToolRequest,
    cancel: watch::Receiver<bool>,
) -> ToolResponse {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Spec {
        description: String,
        prompt: String,
        subagent_type: String,
        /// A folder inside the session root to work in, such as a repository the
        /// lead created there.
        #[serde(default)]
        directory: Option<String>,
    }
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Args {
        tasks: Vec<Spec>,
    }
    let Ok(args) = serde_json::from_value::<Args>(Value::Object(request.arguments.clone())) else {
        return deny("invalid_arguments: expected tasks[{description, prompt, subagent_type}]");
    };
    let count = args.tasks.len();
    if count == 0 || count > subagents::MAX_BATCH {
        return deny(format!(
            "invalid_arguments: 1..={} tasks per call",
            subagents::MAX_BATCH
        ));
    }
    let mut defs = Vec::with_capacity(count);
    for spec in &args.tasks {
        if spec.prompt.trim().is_empty() || spec.prompt.len() > 32 * 1024 {
            return deny("invalid_arguments: prompt must be 1..=32 KiB");
        }
        match subagents::resolve_for_chat(&spec.subagent_type, &session.agents) {
            Some(def) => defs.push(def),
            None => {
                let mut names: Vec<String> = subagents::BUILTIN_TYPES
                    .iter()
                    .map(|n| (*n).to_owned())
                    .collect();
                names.extend(session.agents.iter().map(|d| d.name.clone()));
                return deny(format!(
                    "invalid_arguments: unknown subagent_type {:?}; available: {}",
                    spec.subagent_type,
                    names.join(", ")
                ));
            }
        }
    }
    let mut bases = Vec::with_capacity(count);
    for spec in &args.tasks {
        match spec.directory.as_deref() {
            None => bases.push(session.root.clone()),
            Some(dir) => match work_directory(&session.root, dir) {
                Ok(path) => bases.push(path),
                Err(reason) => return deny(reason),
            },
        }
    }
    // Several children in one batch would edit the same checkout, so parallel writers
    // each get their own git worktree, merged back when the batch ends. Outside a git
    // repository top, parallel children stay read-only.
    let concurrent = count > 1;
    let planning = session.mode == PermissionMode::Plan;
    let wants_write = |def: &AgentDefinition| !def.read_only && !planning;
    let mut writer_bases = defs
        .iter()
        .zip(&bases)
        .filter(|(def, _)| wants_write(def))
        .map(|(_, base)| base);
    let writer_base = writer_bases.next().cloned();
    if concurrent && writer_bases.any(|b| Some(b) != writer_base.as_ref()) {
        return deny(
            "invalid_arguments: subagents that edit in one parallel batch must share one \
             directory",
        );
    }
    let writer_base = writer_base.unwrap_or_else(|| session.root.clone());
    let snapshot = if concurrent && defs.iter().any(&wants_write) {
        let dir = session.data_dir.join("worktrees").join(format!(
            "chat-{}-{}",
            session.id.chars().take(8).collect::<String>(),
            session.spawned
        ));
        match crate::chat_worktrees::Snapshot::take(&writer_base, &dir, &session.id).await {
            Ok(snapshot) => snapshot,
            Err(e) => {
                ui.subagent("Task", &format!("parallel edits unavailable: {e}"));
                None
            }
        }
    } else {
        None
    };
    // Tell the lead why its writers could not edit, so it can fix the call.
    let downgrade =
        (concurrent && snapshot.is_none() && defs.iter().any(&wants_write)).then(|| {
            format!(
                "[Nova: this subagent ran read-only and changed no files: parallel edits need \
             their directory to be the top of a git repository, and {} is not. Pass \
             directory (the repository folder inside {}), or start editing subagents one \
             at a time.]",
                writer_base.display(),
                session.root.display()
            )
        });
    let mut downgraded = Vec::with_capacity(count);
    let mut prepared = Vec::with_capacity(count);
    let mut lanes: Vec<Option<crate::chat_worktrees::Lane>> = Vec::with_capacity(count);
    for ((spec, def), base) in args.tasks.into_iter().zip(defs).zip(bases) {
        session.spawned += 1;
        let index = session.spawned;
        let label = format!("{}#{index}", def.name);
        let lane = match (&snapshot, wants_write(&def)) {
            (Some(snapshot), true) => match snapshot.lane(&label).await {
                Ok(lane) => Some(lane),
                Err(e) => {
                    ui.subagent(&label, &format!("no worktree ({e}); running read-only"));
                    None
                }
            },
            _ => None,
        };
        let writes = wants_write(&def) && (!concurrent || lane.is_some());
        downgraded.push(wants_write(&def) && !writes);
        let root = lane.as_ref().map_or(base, |l| l.path.clone());
        match prepare(
            session,
            &def,
            writes,
            &root,
            index,
            spec.description,
            spec.prompt,
        ) {
            Ok(mut child) => {
                session.activity.push(crate::checks::Activity::Spawn {
                    agent_type: child.agent_type.clone(),
                });
                child.live.set_delta_sink(ui.agent_delta_sink(&child.label));
                ui.agent_event(&AgentEvent::Spawned {
                    id: child.label.clone(),
                    parent: crate::observe::LEAD.into(),
                    agent_type: child.agent_type.clone(),
                    tier: child.live.tier().as_str().into(),
                    model: child.live.model.id.clone(),
                    description: child.description.chars().take(200).collect(),
                    writes,
                    worktree: lane.as_ref().map(|l| l.path.display().to_string()),
                });
                prepared.push(child);
                lanes.push(lane);
            }
            Err(reason) => {
                if let Some(snapshot) = &snapshot {
                    for lane in lanes.into_iter().flatten().chain(lane) {
                        snapshot.drop_lane(lane).await;
                    }
                    snapshot.finish().await;
                }
                return deny(reason);
            }
        }
    }
    let max_parallel = session.max_parallel.max(1);
    let python = session.python.clone();
    let project_memory = session.project_memory.clone();
    let hooks = session.hooks.clone();
    let hook_base = json!({
        "session_id": session.id,
        "transcript_path": super::sessions_dir(&session.data_dir).join(format!("{}.json", session.id)),
        "permission_mode": session.mode,
    });
    // One start for the batch; each child's result below pairs with one Task call.
    let labels: Vec<&str> = prepared.iter().map(|c| c.label.as_str()).collect();
    ui.tool_started("Task", &labels.join(", "));
    for child in &prepared {
        let shown: String = child.description.chars().take(120).collect();
        ui.subagent(&child.label, &format!("started: {shown}"));
    }
    let shared = RefCell::new(Shared {
        session: &mut *session,
        ui: &mut *ui,
    });
    let slots = Semaphore::new(max_parallel);
    let reports = {
        let futures: Vec<Pin<Box<dyn Future<Output = Report> + '_>>> = prepared
            .into_iter()
            .map(|p| {
                let child = Child {
                    shared: &shared,
                    label: p.label,
                    read_only: p.read_only,
                    live: p.live,
                    inner: p.inner,
                    subagent: p.subagent,
                    project_memory: project_memory.clone(),
                    hooks: hooks.clone(),
                    hook_base: hook_base.clone(),
                    root: p.root,
                };
                Box::pin(run(
                    child,
                    p.start,
                    &python,
                    &slots,
                    cancel.clone(),
                    p.description,
                    p.agent_type,
                )) as Pin<Box<dyn Future<Output = Report> + '_>>
            })
            .collect();
        subagents::join_all(futures).await
    };
    let used = reports
        .iter()
        .fold((0.0, 0u64), |acc, r| (acc.0 + r.used.0, acc.1 + r.used.1));
    // Children have their own output allowance; only their spend adds to the session's.
    session.live.settle_children(0, used);
    // Merge each writer's worktree back in batch order.
    let mut merges: Vec<Option<String>> = Vec::with_capacity(reports.len());
    for (report, lane) in reports.iter().zip(lanes) {
        let (Some(snapshot), Some(lane)) = (&snapshot, lane) else {
            merges.push(None);
            continue;
        };
        let (ok, note) = match snapshot.merge(lane).await {
            Ok(MergeOutcome::Unchanged) => (true, "it changed no files".to_owned()),
            Ok(MergeOutcome::Applied(paths)) => (
                true,
                format!(
                    "its changes were applied to the checkout: {}",
                    paths.join(", ")
                ),
            ),
            Ok(MergeOutcome::Kept { branch, reason }) => (
                false,
                format!(
                    "its changes conflict with another subagent's and were NOT applied; they \
                     are on branch {branch} ({reason})"
                ),
            ),
            Err(e) => (false, format!("its changes could not be merged: {e}")),
        };
        ui.agent_event(&AgentEvent::Merged {
            id: report.label.clone(),
            ok,
            summary: note.clone(),
        });
        merges.push(Some(note));
    }
    if let Some(snapshot) = &snapshot {
        snapshot.finish().await;
    }
    let mut results = Vec::with_capacity(reports.len());
    for ((report, merge), downgraded) in reports.into_iter().zip(merges).zip(downgraded) {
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
        ui.agent_event(&AgentEvent::Finished {
            id: report.label.clone(),
            ok,
            summary: text
                .lines()
                .next()
                .unwrap_or("")
                .chars()
                .take(200)
                .collect(),
        });
        if let Some(merge) = merge {
            text.push_str(&format!(
                "\n[Nova: this subagent worked in its own worktree; {merge}]"
            ));
        }
        if let (true, Some(note)) = (downgraded, &downgrade) {
            text.push('\n');
            text.push_str(note);
        }
        let hook = session
            .run_hook(
                HookEvent::SubagentStop,
                Some(&report.agent_type),
                json!({"agent_id": report.agent_id, "ok": ok}),
            )
            .await;
        for note in hook.context.iter().chain(hook.blocked.iter()) {
            text.push_str(&format!("\n[SubagentStop hook] {note}"));
        }
        ui.tool_result(
            ok,
            &format!(
                "{} {} (${:.4})",
                report.agent_type,
                if ok { "finished" } else { "failed" },
                report.used.0
            ),
        );
        results.push(json!({
            "description": report.description,
            "subagent_type": report.agent_type,
            "agent_id": report.agent_id,
            "ok": ok,
            "cost_usd": report.used.0,
            "output_tokens": report.used.1,
            "result": text,
        }));
    }
    ToolResponse {
        ok: true,
        result: Some(json!({ "results": results })),
        error: None,
    }
}

/// The folder a subagent works in: `dir` (relative to the session root, or absolute)
/// must be an existing directory inside it.
fn work_directory(root: &Path, dir: &str) -> Result<PathBuf, String> {
    let bad = |why: &str| format!("invalid_arguments: directory {dir:?} {why}");
    let real_root = std::fs::canonicalize(root).map_err(|e| bad(&e.to_string()))?;
    let path = std::fs::canonicalize(root.join(dir)).map_err(|_| bad("does not exist"))?;
    if !path.is_dir() {
        return Err(bad("is not a folder"));
    }
    if !path.starts_with(&real_root) {
        return Err(bad(&format!("is outside {}", root.display())));
    }
    Ok(path)
}

/// Build one child: model for its tier, its task limits, tool grants and brokers.
#[allow(clippy::too_many_arguments)]
fn prepare(
    session: &mut ChatSession,
    def: &AgentDefinition,
    writes: bool,
    root: &Path,
    index: usize,
    description: String,
    prompt: String,
) -> Result<Prepared, String> {
    let parent_tier = session.live.tier();
    let tier = subagents::child_tier(def, parent_tier);
    let parent_model = session.live.model.clone();
    let model = session
        .live
        .routing_policy()
        .and_then(|(policy, registry)| {
            registry
                .require(policy.model_for_tier(tier), None, true)
                .ok()
                .cloned()
        })
        .filter(|m| session.connection_for(&m.provider).is_ok())
        .unwrap_or(parent_model);
    // Reviewers run on another provider's model when one is connected, so a change is
    // not judged by the model family that wrote it.
    let cross = if matches!(def.name.as_str(), "reviewer" | "security-reviewer") {
        cross_provider(session, &model)
    } else {
        None
    };
    let reviewed_elsewhere = cross.is_some();
    let model = cross.unwrap_or(model);
    let connection = session.connection_for(&model.provider)?;
    let (key, profile) = (connection.key.clone(), connection.profile.clone());
    let mut task = session_task(session.team.use_case)?;
    task.spec.limits.max_output_tokens = CHILD_OUTPUT_TOKENS;
    task.spec.limits.max_tool_calls = CHILD_MAX_TOOL_CALLS;
    task.spec.limits.timeout_seconds = CHILD_TIMEOUT_SECONDS;
    let decision = RoutingDecision {
        role: def.name.clone(),
        tier,
        model: model.id.clone(),
        reason: format!(
            "subagent {} at the {} tier (parent {}){}",
            def.name,
            tier.as_str(),
            parent_tier.as_str(),
            if reviewed_elsewhere {
                ", on another provider for an independent review"
            } else {
                ""
            }
        ),
        score: 0,
    };
    let mut live =
        LiveBroker::new(model.clone(), &task, session.python.clone(), key).with_profile(profile);
    if let Some((policy, registry)) = session.live.routing_policy() {
        live = live.with_routing(policy.clone(), registry.clone(), &decision);
    }
    let live = live.with_identity(
        format!("d1-{}-{index}", def.name),
        def.name.clone(),
        session.live.agent_id(),
    );
    let tools = subagents::broker_grants(&def.tools, writes, false);
    let inner = RepoWriteBroker::new(root, &tools, &task.spec.candidate_paths)
        .map_err(|e| e.to_string())
        .and_then(|w| {
            RepoCommandBroker::new(w, root, &tools, CommandPolicy::default())
                .map_err(|e| e.to_string())
        })
        .map_err(|e| format!("unavailable: {e}"))?
        .with_task_timeout(Duration::from_secs(600))
        .without_artifact_cleanup();
    let start = StartTask {
        role: "agent".into(),
        worktree_id: "chat".into(),
        model: ModelRef {
            provider: model.provider.clone(),
            model_id: model.model_id.clone(),
        },
        context_manifest_hash: "subagent".into(),
        allowed_tools: tools,
        max_tool_calls: CHILD_MAX_TOOL_CALLS,
        max_model_turns: Some(CHILD_MAX_TOOL_CALLS),
        max_output_tokens: CHILD_OUTPUT_TOKENS,
        timeout_seconds: CHILD_TIMEOUT_SECONDS,
    };
    Ok(Prepared {
        label: format!("{}#{index}", def.name),
        root: root.to_path_buf(),
        agent_type: def.name.clone(),
        subagent: json!({
            "type": def.name,
            "description": description.chars().take(200).collect::<String>(),
            "prompt": prompt,
            "system": def.system,
            "writes": writes,
        }),
        description,
        read_only: !writes,
        live,
        inner,
        start,
    })
}

/// A connected model from a different provider whose output price is closest to
/// `model`'s (a proxy for its capability class).
fn cross_provider(
    session: &mut ChatSession,
    model: &harness_core::registry::ModelDefinition,
) -> Option<harness_core::registry::ModelDefinition> {
    let candidates: Vec<harness_core::registry::ModelDefinition> = session
        .live
        .routing_policy()?
        .1
        .models
        .iter()
        .filter(|m| m.provider != model.provider && m.available && m.structured_output)
        .cloned()
        .collect();
    let mut best: Option<harness_core::registry::ModelDefinition> = None;
    for candidate in candidates {
        if session.connection_for(&candidate.provider).is_err() {
            continue;
        }
        let gap = |m: &harness_core::registry::ModelDefinition| {
            (m.output_usd_per_million_tokens - model.output_usd_per_million_tokens).abs()
        };
        if best.as_ref().is_none_or(|b| gap(&candidate) < gap(b)) {
            best = Some(candidate);
        }
    }
    best
}

/// Run one child agent to completion in its own worker process.
async fn run(
    mut child: Child<'_, '_>,
    start: StartTask,
    python: &Path,
    slots: &Semaphore,
    cancel: watch::Receiver<bool>,
    description: String,
    agent_type: String,
) -> Report {
    let agent_id = child.live.agent_id();
    let label = child.label.clone();
    let _slot = slots.acquire().await;
    child.ui(|ui| ui.agent_event(&AgentEvent::Running { id: label.clone() }));
    let outcome: Result<String, String> = async {
        let mut spec = WorkerSpec::python_worker(python);
        spec.cwd = Some(child.root.clone());
        let mut worker = Worker::spawn(&spec).map_err(|e| e.to_string())?;
        let result = async {
            worker
                .handshake(Duration::from_secs(10))
                .await
                .map_err(|e| e.to_string())?;
            let mut assignment = AssignmentSession::new("chat", "chat", 1, start.max_tool_calls);
            let limits = supervisor::Limits {
                idle_timeout: Duration::from_secs(10),
                deadline: Duration::from_secs(u64::from(start.timeout_seconds)),
                max_messages: start.max_tool_calls.saturating_mul(4).saturating_add(20),
            };
            match supervisor::supervise(
                &mut worker,
                &mut assignment,
                &start,
                limits,
                &mut child,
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
        child.inner.shutdown_background().await;
        result?;
        Ok(subagents::final_text(child.live.transcript()))
    }
    .await;
    Report {
        label,
        description,
        agent_type,
        agent_id,
        outcome,
        used: child.live.spent(),
    }
}

impl Child<'_, '_> {
    fn ui(&self, f: impl FnOnce(&mut dyn ChatUi)) {
        let mut shared = self.shared.borrow_mut();
        f(&mut *shared.ui);
    }

    async fn hook(
        &self,
        event: HookEvent,
        tool: &str,
        payload: Value,
    ) -> crate::hooks::HookOutcome {
        let mut input = self.hook_base.clone();
        if let (Some(input), Value::Object(extra)) = (input.as_object_mut(), payload) {
            input.extend(extra);
        }
        crate::hooks::run(&self.hooks, true, event, Some(tool), input, &self.root).await
    }

    async fn repo_tool(&mut self, request: &ToolRequest) -> ToolResponse {
        let normalized = match self.inner.normalize_request(request) {
            Ok(r) => r,
            Err(response) => return response,
        };
        let tool = repo_tool_name(&normalized);
        let input = Value::Object(normalized.arguments.clone());
        let argv: Vec<String> = input
            .get("argv")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        let permitted = if self.read_only
            && tool == "Bash"
            && !subagents::is_read_only_command(&argv)
        {
            Err("permission_denied: a read-only subagent may run only read-only commands".into())
        } else {
            let mut shared = self.shared.borrow_mut();
            let Shared { session, ui } = &mut *shared;
            permit_in(session, &mut **ui, tool, &input, Some(&self.label))
        };
        if let Err(reason) = permitted {
            let label = self.label.clone();
            self.ui(|ui| {
                ui.subagent(
                    &label,
                    &format!("{tool} refused: {}", first_line(Some(&reason))),
                )
            });
            return deny(reason);
        }
        let shown = shown_input(tool, &input);
        let hook_input = hook_tool_input(&self.root, tool, &input, &shown);
        let pre = self
            .hook(
                HookEvent::PreToolUse,
                tool,
                json!({"tool_input": hook_input}),
            )
            .await;
        if let Some(reason) = pre.blocked {
            return deny(format!("hook_blocked: {reason}"));
        }
        let label = self.label.clone();
        let short: String = shown.chars().take(80).collect();
        self.ui(|ui| {
            ui.subagent(&label, &format!("{tool} {short}"));
            ui.agent_event(&AgentEvent::Tool {
                id: label.clone(),
                tool: tool.to_owned(),
                summary: short.clone(),
            });
        });
        if tool == "Bash" && !argv.is_empty() {
            self.inner.approve(argv);
        }
        let mut response = self.inner.handle(&normalized).await;
        self.shared
            .borrow_mut()
            .session
            .record(tool, &input, &response);
        let post = self
            .hook(
                HookEvent::PostToolUse,
                tool,
                json!({
                    "tool_input": hook_input,
                    "tool_response": {"ok": response.ok, "error": response.error},
                }),
            )
            .await;
        let mut notes = pre.context;
        notes.extend(post.context);
        notes.extend(post.blocked.map(|r| format!("PostToolUse hook: {r}")));
        attach_hook_notes(&mut response, notes);
        let (ok, summary) = response_summary(&response);
        if !ok {
            self.ui(|ui| ui.subagent(&label, &format!("{tool} failed: {summary}")));
        }
        self.ui(|ui| {
            ui.agent_event(&AgentEvent::ToolDone {
                id: label.clone(),
                ok,
                summary: summary.chars().take(200).collect(),
            })
        });
        response
    }
}

impl Child<'_, '_> {
    async fn web_fetch(&mut self, request: &ToolRequest) -> ToolResponse {
        let Some(raw) = request.arguments.get("url").and_then(Value::as_str) else {
            return deny("invalid_arguments: url is required");
        };
        let raw = raw.to_owned();
        let allow_private = self.shared.borrow().session.allow_private_network;
        let shared = self.shared;
        let label = self.label.clone();
        let mut permit = |url: &url::Url| {
            let input = json!({"url": url.as_str(), "domain": crate::web::domain(url)});
            let mut guard = shared.borrow_mut();
            let Shared { session, ui } = &mut *guard;
            permit_in(session, &mut **ui, "WebFetch", &input, Some(&label))
        };
        let result = crate::web::fetch(&raw, allow_private, &mut permit).await;
        self.shared
            .borrow_mut()
            .session
            .activity
            .push(crate::checks::Activity::Web { url: raw.clone() });
        let label = self.label.clone();
        match result {
            Ok(page) => {
                let cached = self.shared.borrow().session.cache_page(&page);
                let url = page.final_url.clone();
                self.ui(|ui| ui.subagent(&label, &format!("WebFetch {url}")));
                if let Err(e) = cached {
                    self.ui(|ui| ui.subagent(&label, &e));
                }
                page_response(&page)
            }
            Err(e) => {
                let shown = first_line(Some(&e));
                self.ui(|ui| ui.subagent(&label, &format!("WebFetch failed: {shown}")));
                deny(if e.starts_with("permission_denied") {
                    e
                } else {
                    format!("fetch_failed: {e}")
                })
            }
        }
    }

    async fn web_search(&mut self, request: &ToolRequest) -> ToolResponse {
        let query = request
            .arguments
            .get("query")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        let count = request
            .arguments
            .get("count")
            .and_then(Value::as_u64)
            .map_or(crate::search::DEFAULT_RESULTS, |c| c.min(20) as u32);
        let label = self.label.clone();
        let prepared = {
            let mut guard = self.shared.borrow_mut();
            let Shared { session, ui } = &mut *guard;
            let private = crate::profile::private_terms(&session.data_dir);
            crate::search::check_query(&query, &private)
                .and_then(|()| {
                    let input = json!({"query": query});
                    permit_in(session, &mut **ui, "WebSearch", &input, Some(&label))
                })
                .and_then(|()| {
                    let config = session
                        .search
                        .clone()
                        .ok_or_else(|| "unavailable: web search is not set up".to_owned())?;
                    if config.backend == "browser" {
                        // Each child searches in its own Ego Lite task space.
                        let program = session.ego_program.clone().ok_or_else(|| {
                            "unavailable: Ego Lite (ego-browser) is not installed".to_owned()
                        })?;
                        let id: String = session.id.chars().take(8).collect();
                        let browser = crate::browser::EgoBrowser::new(
                            program,
                            format!("nova search {id} {label}"),
                            session.data_dir.join("screenshots").join(&session.id),
                        );
                        return Ok((config, String::new(), Some(browser)));
                    }
                    let key = session
                        .search_key(&config)
                        .map_err(|e| format!("unavailable: {e}"))?;
                    Ok((config, key, None))
                })
        };
        let (config, key, browser) = match prepared {
            Ok(v) => v,
            Err(e) => {
                let shown = first_line(Some(&e));
                self.ui(|ui| ui.subagent(&label, &format!("WebSearch refused: {shown}")));
                return deny(e);
            }
        };
        self.ui(|ui| ui.subagent(&label, &format!("WebSearch {query}")));
        self.shared
            .borrow_mut()
            .session
            .activity
            .push(crate::checks::Activity::Web {
                url: format!("search:{query}"),
            });
        if let Some(mut browser) = browser {
            let url = match crate::search::results_url(config.engine.as_deref(), &query) {
                Ok(url) => url,
                Err(e) => return deny(format!("unavailable: {e}")),
            };
            return match browser.run(&crate::browser::Action::Open { url }).await {
                Ok(page) => ToolResponse {
                    ok: true,
                    result: Some(json!({
                        "output": crate::search::render_browser(
                            &query,
                            config.engine.as_deref(),
                            &page
                        ),
                    })),
                    error: None,
                },
                Err(e) => deny(format!("search_failed: {e}")),
            };
        }
        match crate::search::brave(&key, config.endpoint.as_deref(), &query, count).await {
            Ok(hits) => {
                let _ = self.shared.borrow().session.cache_search(&query, &hits);
                search_response(&query, &hits)
            }
            Err(e) => deny(format!("search_failed: {e}")),
        }
    }
}

impl ToolBroker for Child<'_, '_> {
    async fn handle(&mut self, request: &ToolRequest) -> ToolResponse {
        match request.tool.as_str() {
            "task.describe" => {
                let mut description = json!({
                    "subagent": self.subagent,
                    "runtime": self.live.runtime_context(),
                });
                if !self.project_memory.is_empty() {
                    description["project_memory"] = self.project_memory.clone().into();
                }
                ToolResponse {
                    ok: true,
                    result: Some(description),
                    error: None,
                }
            }
            "model.turn" | "model.compact" => {
                let id = self.label.clone();
                self.ui(|ui| ui.agent_event(&AgentEvent::Turn { id: id.clone() }));
                let response = if request.tool == "model.turn" {
                    self.live.turn(request).await.0
                } else {
                    self.live.compact(request).await.0
                };
                let said = crate::observe::last_said(&self.live);
                let usage = crate::observe::usage(&id, &self.live);
                self.ui(|ui| {
                    if let Some(text) = said {
                        ui.agent_event(&AgentEvent::Said {
                            id: id.clone(),
                            text,
                        });
                    }
                    ui.agent_event(&usage);
                });
                response
            }
            "repo.read" | "repo.glob" | "repo.search" | "repo.patch" | "cmd.run" | "cmd.output"
            | "cmd.kill" => self.repo_tool(request).await,
            "web.fetch" => self.web_fetch(request).await,
            "web.search" => self.web_search(request).await,
            other => deny(format!("tool_not_allowed: {other}")),
        }
    }
}
