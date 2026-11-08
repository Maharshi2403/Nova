//! Interactive and headless agent sessions (HANDOVER_V3 CC-16).
//!
//! A session is one Rust-owned conversation in the user's repository. Edits apply to the
//! checkout directly, as in other terminal coding agents (D5 `--in-place`; chosen as the
//! default for chat because the user is present and approves each mutation). Every user
//! message runs one native agent loop in a fresh Python worker that continues the same
//! transcript. Reads and read-only commands run freely. Edits and other commands follow
//! the permission settings: `ask` becomes a terminal prompt (yes / no / always for this
//! session), and headless runs deny anything that would need a prompt. Sessions are saved
//! after every turn so `--resume` can continue them.

use crate::{
    broker::{
        command::{CommandPolicy, RepoCommandBroker},
        write::RepoWriteBroker,
    },
    live::LiveBroker,
    supervisor::{self, Outcome, ToolBroker},
    worker::{Worker, WorkerSpec},
};
use harness_core::{
    agent::{AgentMessage, ContentBlock, TurnResult},
    domain::{
        Acceptance, Complexity, Priority, Risk, RunId, Task, TaskId, TaskLimits, TaskSpec, UseCase,
    },
    messages::{AssignmentSession, ModelRef, StartTask, ToolRequest, ToolResponse},
    permissions::{PermissionDecision, PermissionEngine, PermissionMode, PermissionSettings},
    routing_tiers::{ModelTier, RoutingDecision},
};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::sync::watch;

/// Model turns per user message unless `--max-turns` says otherwise.
pub const DEFAULT_MAX_TURNS: u32 = 200;
const SESSION_TIMEOUT_SECONDS: u32 = 6 * 3600;

/// A terminal prompt's answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Approval {
    Yes,
    No,
    /// Yes, and do not ask again this session for the same kind of action.
    Always,
}

/// What the session shows the user. Interactive and headless front ends implement it.
pub trait ChatUi {
    fn assistant_text(&mut self, text: &str);
    fn tool_call(&mut self, name: &str, summary: &str);
    fn tool_result(&mut self, ok: bool, summary: &str);
    fn todos(&mut self, _todos: &Value) {}
    /// Only called when the session is interactive.
    fn ask(&mut self, question: &str) -> Approval;
    /// Where reply text goes while it streams; `None` shows it per turn instead.
    fn delta_sink(&self) -> Option<crate::live::DeltaSink> {
        None
    }
    /// A model turn is starting (the agent is thinking).
    fn model_turn(&mut self) {}
    /// A tool call is about to run.
    fn tool_started(&mut self, _name: &str, _summary: &str) {}
}

pub struct ChatOptions {
    /// Nova's data directory (providers.json, sessions/).
    pub data_dir: PathBuf,
    /// Repository (or directory) the session works in.
    pub root: PathBuf,
    pub mode: Option<PermissionMode>,
    /// Registry model id; defaults to the routing policy's main tier.
    pub model: Option<String>,
    pub interactive: bool,
    pub max_turns: u32,
    /// `ego-browser` (Ego Lite) for the Browser tool; `None` leaves it out.
    pub browser: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TurnSummary {
    pub text: String,
    pub turns: u32,
    pub interrupted: bool,
}

pub struct ChatSession {
    pub id: String,
    pub root: PathBuf,
    data_dir: PathBuf,
    python: PathBuf,
    live: LiveBroker,
    inner: RepoCommandBroker,
    permissions: PermissionSettings,
    pub mode: PermissionMode,
    always: Vec<String>,
    interactive: bool,
    max_turns: u32,
    interrupted: bool,
    project_memory: String,
    tools: Vec<String>,
    browser: Option<crate::browser::EgoBrowser>,
    /// Domain the user approved once for the current page (cleared on navigation away).
    browser_page_ok: Option<String>,
}

fn chat_tools() -> Vec<String> {
    [
        "task.describe",
        "repo.read",
        "repo.patch",
        "repo.glob",
        "repo.search",
        "cmd.run",
        "cmd.output",
        "cmd.kill",
        "model.turn",
        "model.compact",
        "todo.write",
    ]
    .iter()
    .map(|t| (*t).to_owned())
    .collect()
}

fn session_task(cap: f64) -> Result<Task, String> {
    let spec = TaskSpec {
        use_case: UseCase::Coding,
        id: TaskId::new("chat").map_err(|e| e.to_string())?,
        title: "Interactive session".into(),
        description: "A conversation with the user in their repository.".into(),
        complexity: Complexity::Medium,
        risk: Risk::Medium,
        agent_priority: Priority::new(50).map_err(|e| e.to_string())?,
        manual_priority: None,
        dependencies: Vec::new(),
        candidate_paths: vec!["**".into()],
        acceptance: vec![Acceptance::Assertion {
            description: "the user reviews the session".into(),
        }],
        limits: TaskLimits {
            max_tool_calls: 1000,
            max_output_tokens: 1_000_000,
            timeout_seconds: SESSION_TIMEOUT_SECONDS,
            cost_cap_usd: cap,
        },
    };
    let mut task = Task::new(RunId::new("chat").map_err(|e| e.to_string())?, spec)
        .map_err(|e| e.to_string())?;
    task.attempt = 1;
    Ok(task)
}

/// Saved session: what `--resume` needs.
#[derive(serde::Serialize, serde::Deserialize)]
struct SavedSession {
    id: String,
    root: PathBuf,
    model: String,
    updated: u64,
    messages: Vec<AgentMessage>,
}

fn sessions_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("sessions")
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Most recent saved session for `root`, if any.
pub fn latest_session(data_dir: &Path, root: &Path) -> Option<String> {
    let entries = std::fs::read_dir(sessions_dir(data_dir)).ok()?;
    entries
        .flatten()
        .filter_map(|e| std::fs::read(e.path()).ok())
        .filter_map(|b| serde_json::from_slice::<SavedSession>(&b).ok())
        .filter(|s| s.root == root)
        .max_by_key(|s| s.updated)
        .map(|s| s.id)
}

impl ChatSession {
    /// Start a session, or continue `resume` (a saved session id).
    pub fn open(options: ChatOptions, resume: Option<&str>) -> Result<Self, String> {
        let store = crate::provider_config::ProviderStore::new(&options.data_dir);
        let live_config = store.load()?.live_config()?;
        let python = store.python(None)?;
        let connections = store.connections(&live_config)?;
        let saved = match resume {
            Some(id) => {
                if !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
                    return Err("invalid session id".into());
                }
                let path = sessions_dir(&options.data_dir).join(format!("{id}.json"));
                let bytes = std::fs::read(&path).map_err(|_| format!("no saved session {id}"))?;
                let saved: SavedSession =
                    serde_json::from_slice(&bytes).map_err(|_| "saved session is corrupt")?;
                if saved.root != options.root {
                    return Err(format!(
                        "session {id} belongs to {}; run it from there",
                        saved.root.display()
                    ));
                }
                Some(saved)
            }
            None => None,
        };
        let policy = live_config.routing.clone();
        let model_id = options
            .model
            .clone()
            .or_else(|| saved.as_ref().map(|s| s.model.clone()))
            .unwrap_or_else(|| policy.model_for_tier(ModelTier::Main).to_owned());
        let model = live_config
            .registry
            .require(&model_id, Some("repo.patch"), true)
            .map_err(|e| format!("model {model_id}: {e}"))?
            .clone();
        let connection = connections.get(&model.provider).ok_or_else(|| {
            format!(
                "provider {} is not connected; run `nova providers`",
                model.provider
            )
        })?;
        let cap = live_config.run_cap_microdollars as f64 / 1_000_000.0;
        let task = session_task(cap)?;
        let decision = RoutingDecision {
            role: "chat".into(),
            tier: ModelTier::Main,
            model: model.id.clone(),
            reason: if options.model.is_some() {
                "chosen by the user".into()
            } else {
                "chat uses the main tier".into()
            },
            score: 0,
        };
        let mut live = LiveBroker::new(model, &task, python.clone(), connection.key.clone())
            .with_profile(connection.profile.clone())
            .with_routing(policy, live_config.registry.clone(), &decision);
        if let Some(saved) = &saved {
            live = live.with_seed(saved.messages.clone());
        }
        let tools = chat_tools();
        let inner = RepoWriteBroker::new(&options.root, &tools, &task.spec.candidate_paths)
            .map_err(|e| e.to_string())
            .and_then(|w| {
                RepoCommandBroker::new(w, &options.root, &tools, CommandPolicy::default())
                    .map_err(|e| e.to_string())
            })?
            .with_task_timeout(Duration::from_secs(600))
            .without_artifact_cleanup();
        let crate::permissions::LoadedSettings { permissions, .. } =
            crate::permissions::load_all_settings(
                std::env::var_os("HOME").map(PathBuf::from).as_deref(),
                &options.root,
            )?;
        let mode = options.mode.or(permissions.mode).unwrap_or_default();
        let project_memory = crate::project_memory::render(&crate::project_memory::load(
            &options.root,
            &options.root,
            std::env::var_os("HOME").map(PathBuf::from).as_deref(),
        ));
        let id = saved
            .map(|s| s.id)
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let mut tools = tools;
        let browser = options.browser.map(|program| {
            tools.push("browser.run".into());
            crate::browser::EgoBrowser::new(
                program,
                format!("nova chat {}", &id[..8.min(id.len())]),
                options.data_dir.join("screenshots").join(&id),
            )
        });
        Ok(Self {
            id,
            root: options.root,
            data_dir: options.data_dir,
            python,
            live,
            inner,
            permissions,
            mode,
            always: Vec::new(),
            interactive: options.interactive,
            max_turns: options.max_turns.max(1),
            interrupted: false,
            project_memory,
            tools,
            browser,
            browser_page_ok: None,
        })
    }

    pub fn model_name(&self) -> &str {
        &self.live.model.id
    }

    /// Spend so far (USD, output tokens).
    pub fn cost(&self) -> (f64, u64) {
        self.live.spent()
    }

    pub fn transcript_len(&self) -> usize {
        self.live.transcript().len()
    }

    /// Run one user message to the end of the agent's turn (or until `cancel`).
    pub async fn send(
        &mut self,
        message: &str,
        ui: &mut dyn ChatUi,
        cancel: watch::Receiver<bool>,
    ) -> Result<TurnSummary, String> {
        let before = self.live.transcript().len();
        let start = StartTask {
            role: "agent".into(),
            worktree_id: "chat".into(),
            model: ModelRef {
                provider: self.live.model.provider.clone(),
                model_id: self.live.model.model_id.clone(),
            },
            context_manifest_hash: "chat".into(),
            allowed_tools: self.tools.clone(),
            max_tool_calls: 1000,
            max_model_turns: Some(self.max_turns),
            max_output_tokens: u32::try_from(self.live.remaining().1)
                .unwrap_or(u32::MAX)
                .max(1),
            timeout_seconds: SESSION_TIMEOUT_SECONDS,
            cost_cap_usd: self.live.remaining().0,
        };
        let mut spec = WorkerSpec::python_worker(&self.python);
        spec.cwd = Some(self.root.clone());
        let mut worker = Worker::spawn(&spec).map_err(|e| e.to_string())?;
        let interrupted = std::mem::take(&mut self.interrupted);
        self.live.set_delta_sink(ui.delta_sink());
        let mut broker = ChatBroker {
            session: self,
            ui,
            message: message.to_owned(),
            interrupted,
            turns: 0,
        };
        let result = async {
            worker
                .handshake(Duration::from_secs(10))
                .await
                .map_err(|e| e.to_string())?;
            let mut assignment = AssignmentSession::new("chat", "chat", 1, start.max_tool_calls);
            let limits = supervisor::Limits {
                idle_timeout: Duration::from_secs(10),
                deadline: Duration::from_secs(u64::from(SESSION_TIMEOUT_SECONDS)),
                max_messages: 1000u32.saturating_mul(4),
            };
            supervisor::supervise(
                &mut worker,
                &mut assignment,
                &start,
                limits,
                &mut broker,
                cancel.clone(),
            )
            .await
            .map_err(|e| e.to_string())
        }
        .await;
        let turns = broker.turns;
        worker.shutdown(Duration::from_millis(500)).await;
        self.live.set_delta_sink(None);
        let cancelled = *cancel.borrow();
        let outcome = match result {
            _ if cancelled => {
                self.inner.shutdown_background().await;
                self.live.repair_interrupted();
                self.interrupted = true;
                Ok(TurnSummary {
                    text: String::new(),
                    turns,
                    interrupted: true,
                })
            }
            Ok(Outcome::Completed(_)) => Ok(TurnSummary {
                text: last_text(&self.live.transcript()[before..]),
                turns,
                interrupted: false,
            }),
            Ok(Outcome::Failed(f)) => {
                self.live.repair_interrupted();
                Err(f.reason)
            }
            Err(e) => {
                self.live.repair_interrupted();
                Err(e)
            }
        };
        self.save()?;
        outcome
    }

    /// `/compact`: summarise older history now.
    pub async fn compact(&mut self) -> Result<String, String> {
        let (response, _) = self
            .live
            .compact(&ToolRequest {
                tool: "model.compact".into(),
                arguments: serde_json::Map::new(),
            })
            .await;
        if !response.ok {
            return Err(response.error.unwrap_or_default());
        }
        self.save()?;
        Ok(format!(
            "compacted {} messages",
            response
                .result
                .and_then(|r| r["compacted_messages"].as_u64())
                .unwrap_or(0)
        ))
    }

    fn save(&self) -> Result<(), String> {
        if self.live.transcript().is_empty() {
            return Ok(());
        }
        let dir = sessions_dir(&self.data_dir);
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let saved = SavedSession {
            id: self.id.clone(),
            root: self.root.clone(),
            model: self.live.model.id.clone(),
            updated: now(),
            messages: self.live.transcript().to_vec(),
        };
        let path = dir.join(format!("{}.json", self.id));
        let tmp = dir.join(format!("{}.json.tmp", self.id));
        std::fs::write(&tmp, serde_json::to_vec(&saved).map_err(|e| e.to_string())?)
            .and_then(|()| std::fs::rename(&tmp, &path))
            .map_err(|e| format!("could not save session: {e}"))
    }
}

fn last_text(messages: &[AgentMessage]) -> String {
    messages
        .iter()
        .rev()
        .filter(|m| m.role == harness_core::agent::Role::Assistant)
        .find_map(|m| {
            let text: Vec<&str> = m
                .content
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            (!text.is_empty()).then(|| text.join("\n"))
        })
        .unwrap_or_default()
}

/// One-line description of a tool call for the terminal.
pub fn summarize_call(name: &str, input: &serde_json::Map<String, Value>) -> String {
    let field = |k: &str| {
        input
            .get(k)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    };
    let text = match name {
        "Read" | "Write" | "Edit" | "MultiEdit" => field("file_path"),
        "Bash" => field("command"),
        "Grep" | "Glob" => field("pattern"),
        "TodoWrite" => format!(
            "{} items",
            input
                .get("todos")
                .and_then(Value::as_array)
                .map_or(0, Vec::len)
        ),
        "BashOutput" | "KillShell" => field("shell_id"),
        _ => String::new(),
    };
    let text = text.replace('\n', " ");
    if text.chars().count() > 100 {
        format!("{}…", text.chars().take(99).collect::<String>())
    } else {
        text
    }
}

struct ChatBroker<'a> {
    session: &'a mut ChatSession,
    ui: &'a mut dyn ChatUi,
    message: String,
    interrupted: bool,
    turns: u32,
}

fn deny(message: impl Into<String>) -> ToolResponse {
    ToolResponse {
        ok: false,
        result: None,
        error: Some(message.into()),
    }
}

impl ChatBroker<'_> {
    /// Allow, ask the user, or deny one mutation. Returns the error to give the model.
    fn permit(&mut self, tool: &str, input: &Value) -> Result<(), String> {
        let mut settings = self.session.permissions.clone();
        settings.mode = Some(self.session.mode);
        // The user is present and approving, so the project counts as trusted here;
        // deny rules and plan mode still apply.
        let engine = PermissionEngine::new(settings, true)?;
        let argv: Vec<String> = input
            .get("argv")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        let decision = engine.decide_with_grant(tool, input, false);
        let decision = match decision {
            PermissionDecision::Ask
                if tool == "Bash" && crate::subagents::is_read_only_command(&argv) =>
            {
                PermissionDecision::Allow
            }
            other => other,
        };
        match decision {
            PermissionDecision::Allow => Ok(()),
            PermissionDecision::Deny { reason } => Err(format!("permission_denied: {reason}")),
            PermissionDecision::Ask => {
                let domain = input
                    .get("domain")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                if tool == "Browser" && domain.is_some() && domain == self.session.browser_page_ok {
                    return Ok(());
                }
                let key = if tool == "Browser" {
                    format!("Browser({})", domain.clone().unwrap_or_default())
                } else if tool == "Bash" {
                    // "always" for a command covers the same program and subcommand.
                    let words: Vec<&str> = argv.iter().take(2).map(String::as_str).collect();
                    format!("Bash({})", words.join(" "))
                } else {
                    "edits".to_owned()
                };
                if self.session.always.contains(&key) {
                    return Ok(());
                }
                if !self.session.interactive {
                    return Err(format!(
                        "permission_denied: {tool} needs approval, which a headless run cannot \
                         ask for; rerun with --permission-mode acceptEdits or add an allow rule"
                    ));
                }
                let question = if tool == "Browser" {
                    match input.get("url").and_then(Value::as_str) {
                        Some(url) => format!("Let the browser (Ego Lite) open {url}?"),
                        None => format!(
                            "Let the browser {} on {}?",
                            input.get("action").and_then(Value::as_str).unwrap_or("act"),
                            domain.as_deref().unwrap_or("the current page")
                        ),
                    }
                } else if tool == "Bash" {
                    let shown = if argv.len() == 3 && argv[0] == "sh" && argv[1] == "-c" {
                        argv[2].clone()
                    } else {
                        shlex::try_join(argv.iter().map(String::as_str))
                            .unwrap_or_else(|_| argv.join(" "))
                    };
                    format!("Run `{shown}`?")
                } else {
                    format!(
                        "Allow {tool} to {}?",
                        input
                            .get("path")
                            .and_then(Value::as_str)
                            .unwrap_or("a file")
                    )
                };
                match self.ui.ask(&question) {
                    Approval::Yes => {
                        if tool == "Browser" {
                            self.session.browser_page_ok = domain;
                        }
                        Ok(())
                    }
                    Approval::Always => {
                        self.session.always.push(key);
                        Ok(())
                    }
                    Approval::No => Err(
                        "permission_denied: the user declined. Ask what they want instead of \
                         retrying the same action."
                            .into(),
                    ),
                }
            }
        }
    }
}

impl ChatBroker<'_> {
    /// Browser tool (Ego Lite): validate, check the domain permission, run.
    async fn browser(&mut self, request: &ToolRequest) -> ToolResponse {
        use crate::browser::Action;
        let action = match Action::parse(&request.arguments) {
            Ok(action) => action,
            Err(e) => {
                self.ui.tool_result(false, &e);
                return deny(format!("invalid_arguments: {e}"));
            }
        };
        let Some(browser) = self.session.browser.as_ref() else {
            return deny("unavailable: Ego Lite (ego-browser) is not installed");
        };
        let domain = browser.domain_for(&action);
        // Looking at tabs or closing the space reaches no site; everything else does.
        if !matches!(action, Action::Tabs | Action::Close) || domain.is_some() {
            let mut input = json!({"action": action.name(), "domain": domain});
            if let Action::Open { url } = &action {
                input["url"] = url.clone().into();
            }
            if domain.is_none() {
                let reason = "no page is open yet; use action open with a url first";
                self.ui.tool_result(false, reason);
                return deny(format!("invalid_arguments: {reason}"));
            }
            if let Err(reason) = self.permit("Browser", &input) {
                self.ui.tool_result(false, &first_line(Some(&reason)));
                return deny(reason);
            }
        }
        let shown = match &action {
            Action::Open { url } => url.clone(),
            other => other.name().to_owned(),
        };
        self.ui.tool_started("Browser", &shown);
        let browser = self.session.browser.as_mut().expect("checked above");
        let result = browser.run(&action).await;
        // A once-approval covers only the site it was given for.
        let now = browser
            .current_url
            .as_deref()
            .and_then(crate::browser::domain_of);
        if self.session.browser_page_ok.is_some() && now != self.session.browser_page_ok {
            self.session.browser_page_ok = None;
        }
        match result {
            Ok(text) => {
                let headline = text
                    .lines()
                    .find(|l| l.starts_with("URL: ") || l.starts_with("Screenshot saved"))
                    .unwrap_or("ok")
                    .to_owned();
                self.ui.tool_result(true, &headline);
                ToolResponse {
                    ok: true,
                    result: Some(json!({"output": text})),
                    error: None,
                }
            }
            Err(e) => {
                self.ui.tool_result(false, &first_line(Some(&e)));
                deny(format!("browser_failed: {e}"))
            }
        }
    }
}

impl ToolBroker for ChatBroker<'_> {
    async fn handle(&mut self, request: &ToolRequest) -> ToolResponse {
        match request.tool.as_str() {
            "task.describe" => {
                let mut description = json!({
                    "chat": {"message": self.message, "interrupted": self.interrupted},
                    "runtime": self.session.live.runtime_context(),
                });
                if !self.session.project_memory.is_empty() {
                    description["project_memory"] = self.session.project_memory.clone().into();
                }
                ToolResponse {
                    ok: true,
                    result: Some(description),
                    error: None,
                }
            }
            "model.turn" | "model.compact" => {
                let (response, _) = if request.tool == "model.turn" {
                    self.turns += 1;
                    self.ui.model_turn();
                    self.session.live.turn(request).await
                } else {
                    self.session.live.compact(request).await
                };
                if let Some(turn) = response
                    .result
                    .as_ref()
                    .filter(|_| request.tool == "model.turn")
                    .and_then(|r| serde_json::from_value::<TurnResult>(r.clone()).ok())
                {
                    for block in &turn.content {
                        match block {
                            ContentBlock::Text { text } if !text.trim().is_empty() => {
                                self.ui.assistant_text(text)
                            }
                            ContentBlock::ToolUse { name, input, .. } => {
                                self.ui.tool_call(name, &summarize_call(name, input))
                            }
                            _ => {}
                        }
                    }
                }
                response
            }
            "browser.run" => self.browser(request).await,
            "todo.write" => match crate::todos::validate(&request.arguments) {
                Ok(todos) => {
                    self.ui.todos(&todos);
                    ToolResponse {
                        ok: true,
                        result: Some(todos),
                        error: None,
                    }
                }
                Err(reason) => deny(format!("invalid_todos: {reason}")),
            },
            "repo.read" | "repo.glob" | "repo.search" | "repo.patch" | "cmd.run" | "cmd.output"
            | "cmd.kill" => {
                let normalized = match self.session.inner.normalize_request(request) {
                    Ok(r) => r,
                    Err(response) => {
                        self.ui
                            .tool_result(false, &first_line(response.error.as_deref()));
                        return response;
                    }
                };
                let tool = match normalized.tool.as_str() {
                    "repo.read" => "Read",
                    "repo.glob" => "Glob",
                    "repo.search" => "Grep",
                    "repo.patch" if normalized.arguments.contains_key("content") => "Write",
                    "repo.patch" if normalized.arguments.contains_key("edits") => "MultiEdit",
                    "repo.patch" => "Edit",
                    "cmd.run" => "Bash",
                    _ => "BashOutput",
                };
                let input = Value::Object(normalized.arguments.clone());
                if let Err(reason) = self.permit(tool, &input) {
                    self.ui.tool_result(false, &first_line(Some(&reason)));
                    return deny(reason);
                }
                let shown = match tool {
                    "Bash" => input
                        .get("argv")
                        .and_then(|v| serde_json::from_value::<Vec<String>>(v.clone()).ok())
                        .map(|argv| match argv.as_slice() {
                            [sh, c, script] if sh == "sh" && c == "-c" => script.clone(),
                            _ => argv.join(" "),
                        })
                        .unwrap_or_default(),
                    _ => input
                        .get("path")
                        .or_else(|| input.get("pattern"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                };
                self.ui.tool_started(tool, &shown);
                if tool == "Bash"
                    && let Some(argv) = input
                        .get("argv")
                        .and_then(|v| serde_json::from_value::<Vec<String>>(v.clone()).ok())
                {
                    self.session.inner.approve(argv);
                }
                let response = self.session.inner.handle(&normalized).await;
                let summary = if !response.ok {
                    first_line(response.error.as_deref())
                } else if let Some(code) = response
                    .result
                    .as_ref()
                    .and_then(|r| r.get("exit_code"))
                    .filter(|c| !c.is_null())
                {
                    format!("exit code {code}")
                } else {
                    "ok".to_owned()
                };
                let failed = !response.ok
                    || response
                        .result
                        .as_ref()
                        .and_then(|r| r.get("exit_code"))
                        .and_then(Value::as_i64)
                        .is_some_and(|c| c != 0);
                self.ui.tool_result(!failed, &summary);
                response
            }
            other => deny(format!("tool_not_allowed: {other}")),
        }
    }
}

fn first_line(text: Option<&str>) -> String {
    text.unwrap_or("failed")
        .lines()
        .next()
        .unwrap_or("failed")
        .chars()
        .take(160)
        .collect()
}
