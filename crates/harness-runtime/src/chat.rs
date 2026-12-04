//! Interactive and headless agent sessions (CC-16).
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

#[path = "chat_task.rs"]
mod task;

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
    /// Progress inside a running subagent (`agent` is its label, such as `explore#1`).
    fn subagent(&mut self, _agent: &str, _event: &str) {}
    /// A structured report about the lead or a subagent (dashboards, stream-json).
    fn agent_event(&mut self, _event: &crate::observe::AgentEvent) {}
    /// Where a subagent's reply text goes while it streams.
    fn agent_delta_sink(&self, _agent: &str) -> Option<crate::live::DeltaSink> {
        None
    }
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
    /// Home directory for user-level settings, memory and commands.
    pub home: Option<PathBuf>,
    /// Whether the project's own hooks, allow rules and mode may apply.
    pub project_trusted: bool,
    /// `--allowedTools` / `--disallowedTools` rules for this session.
    pub allowed_tools: Vec<String>,
    pub disallowed_tools: Vec<String>,
    /// `--append-system-prompt` text.
    pub append_system: Option<String>,
    /// Team name; defaults to the saved session's team, then [`crate::teams::DEFAULT_TEAM`].
    pub team: Option<String>,
    /// Tests only: let WebFetch reach loopback and private addresses.
    pub allow_private_network: bool,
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
    pub team: crate::teams::Team,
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
    hooks: harness_core::hooks::HooksConfig,
    /// Parts of the configuration Nova could not use.
    pub warnings: Vec<String>,
    /// Custom slash commands and skills.
    pub commands: Vec<crate::commands::CustomCommand>,
    resumed: bool,
    session_started: bool,
    stop_rounds: u32,
    /// Custom subagent types from `.nova/agents` and `.claude/agents`.
    agents: Vec<crate::subagents::AgentDefinition>,
    /// Provider settings, and connections read so far (each read can prompt the vault).
    live_config: crate::live::LiveConfig,
    connections: std::collections::BTreeMap<String, crate::provider_config::Connection>,
    allow_private_network: bool,
    /// WebSearch setup (`search.json` or the environment key) and its key once read.
    search: Option<crate::search::SearchConfig>,
    search_key: Option<String>,
    /// `ego-browser`, kept for browser-backed search even when the team has no Browser.
    ego_program: Option<PathBuf>,
    /// The lead's Ego Lite task space for search results pages.
    search_browser: Option<crate::browser::EgoBrowser>,
    /// Edits and commands during the current user message, for the team's checker.
    activity: Vec<crate::checks::Activity>,
    /// The user asked for parallel agents: the lead delegates every edit.
    pub coordinator: bool,
    /// Files the lead read itself during this message.
    lead_reads: std::collections::BTreeSet<String>,
    /// Subagents that may run at once (`max_parallel_agents`).
    pub(crate) max_parallel: usize,
    /// Subagents started this session, so each gets a unique label (`explore#7`).
    spawned: usize,
    check_rounds: u32,
    /// The profile as it was when the session opened. The system prompt is pinned for
    /// the whole conversation, so changes reach the model in the next session (and
    /// through ProfileRead at once).
    profile_block: String,
}

/// Times a Stop hook may send the agent back to work for one user message.
const MAX_STOP_CONTINUATIONS: u32 = 3;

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
        "agent.spawn",
        "web.fetch",
    ]
    .iter()
    .map(|t| (*t).to_owned())
    .collect()
}

fn session_task(use_case: UseCase) -> Result<Task, String> {
    let spec = TaskSpec {
        use_case,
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
    /// Absent in sessions saved before teams existed.
    #[serde(default)]
    team: Option<String>,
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

/// Saved sessions for `root`, newest first: (id, updated, first user message).
pub fn list_sessions(data_dir: &Path, root: &Path) -> Vec<(String, u64, String)> {
    let Ok(entries) = std::fs::read_dir(sessions_dir(data_dir)) else {
        return Vec::new();
    };
    let mut found: Vec<(String, u64, String)> = entries
        .flatten()
        .filter_map(|e| std::fs::read(e.path()).ok())
        .filter_map(|b| serde_json::from_slice::<SavedSession>(&b).ok())
        .filter(|s| s.root == root)
        .map(|s| {
            let first = s
                .messages
                .iter()
                .flat_map(|m| m.content.iter())
                .find_map(|b| match b {
                    ContentBlock::Text { text } if !text.starts_with("<system-reminder>") => {
                        Some(text.lines().next().unwrap_or("").to_owned())
                    }
                    _ => None,
                })
                .unwrap_or_default();
            (s.id, s.updated, first)
        })
        .collect();
    found.sort_by_key(|s| std::cmp::Reverse(s.1));
    found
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
        let team_name = options
            .team
            .as_deref()
            .or_else(|| saved.as_ref().and_then(|s| s.team.as_deref()))
            .unwrap_or(crate::teams::DEFAULT_TEAM);
        let (all_teams, team_warnings) = crate::teams::load(&options.root, options.home.as_deref());
        let team = all_teams
            .iter()
            .find(|t| t.name == team_name)
            .cloned()
            .ok_or_else(|| {
                let names: Vec<&str> = all_teams.iter().map(|t| t.name.as_str()).collect();
                format!("unknown team {team_name}; available: {}", names.join(", "))
            })?;
        // A route saved for the team's use case (`nova routes set research ...`) wins.
        let policy = live_config
            .roles
            .get(&team.use_case)
            .unwrap_or(&live_config.routing)
            .clone();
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
        let connection = store
            .connection(&live_config, &model.provider)?
            .ok_or_else(|| {
                format!(
                    "provider {} is not connected; run `nova providers`",
                    model.provider
                )
            })?;
        let task = session_task(team.use_case)?;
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
        let model_provider = model.provider.clone();
        let mut live = LiveBroker::new(model, &task, python.clone(), connection.key.clone())
            .with_profile(connection.profile.clone())
            .with_routing(policy, live_config.registry.clone(), &decision);
        if let Some(saved) = &saved {
            live = live.with_seed(saved.messages.clone());
        }
        // The team's tool list narrows what chat offers; the rest of the policy still applies.
        let mut tools = chat_tools();
        if let Some(allowed) = &team.tools {
            let grants: Vec<&str> = allowed
                .iter()
                .flat_map(|t| crate::teams::broker_names(t).iter().copied())
                .collect();
            tools.retain(|t| {
                matches!(t.as_str(), "task.describe" | "model.turn" | "model.compact")
                    || grants.contains(&t.as_str())
            });
        }
        let tools = tools;
        let inner = RepoWriteBroker::new(&options.root, &tools, &task.spec.candidate_paths)
            .map_err(|e| e.to_string())
            .and_then(|w| {
                RepoCommandBroker::new(w, &options.root, &tools, CommandPolicy::default())
                    .map_err(|e| e.to_string())
            })?
            .with_task_timeout(Duration::from_secs(600))
            .without_artifact_cleanup();
        let crate::permissions::LoadedSettings {
            mut permissions,
            hooks,
            mut warnings,
            max_parallel_agents,
            ..
        } = crate::permissions::load_gated(
            options.home.as_deref(),
            &options.root,
            options.project_trusted,
        )?;
        permissions.allow.extend(options.allowed_tools);
        permissions.deny.extend(options.disallowed_tools);
        PermissionEngine::new(permissions.clone(), true).map_err(|e| format!("tool rule: {e}"))?;
        let mode = options.mode.or(permissions.mode).unwrap_or_default();
        let cwd = std::env::current_dir()
            .and_then(|d| d.canonicalize())
            .unwrap_or_else(|_| options.root.clone());
        let commands = crate::commands::load(&options.root, options.home.as_deref());
        let mut sections = vec![crate::project_memory::render(&crate::project_memory::load(
            &options.root,
            &cwd,
            options.home.as_deref(),
        ))];
        sections.push(crate::commands::skills_prompt(&commands));
        sections.extend(options.append_system);
        sections.retain(|s| !s.trim().is_empty());
        let project_memory = sections.join("\n\n");
        let (custom, agent_errors) = crate::subagents::load_custom(&options.root);
        warnings.extend(agent_errors);
        warnings.extend(team_warnings);
        // The team's roles come first, then the shared roles, then the project's own.
        let mut agents = crate::teams::spawnable_roles(&team);
        let custom: Vec<_> = custom
            .into_iter()
            .filter(|c| !agents.iter().any(|r| r.name == c.name))
            .collect();
        agents.extend(custom);
        let mut team = team;
        if team
            .tools
            .as_ref()
            .is_none_or(|tools| tools.iter().any(|t| t == "Task"))
        {
            team.prompt = format!(
                "{}\n\n{}",
                team.prompt,
                crate::subagents::catalog(&agents, max_parallel_agents)
            );
        }
        let resumed = saved.is_some();
        let profile_block = crate::profile::prompt_block(&options.data_dir, &team.profile);
        let id = saved
            .map(|s| s.id)
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let mut tools = tools;
        let search = crate::search::load(&options.data_dir);
        let ego_program = options.browser.clone();
        let team_allows = |broker: &str| {
            team.tools.as_ref().is_none_or(|allowed| {
                allowed
                    .iter()
                    .any(|t| crate::teams::broker_names(t).contains(&broker))
            })
        };
        match &search {
            // Native search (F-04a): the provider runs the queries, so Rust cannot screen
            // them. Only for Anthropic models, and only for teams that read no profile.
            Some(config) if config.backend == "native" => {
                let anthropic = live_config.providers.get(&model_provider)
                    == Some(&crate::provider_config::ProviderKind::Anthropic);
                let denied =
                    matches!(
                        PermissionEngine::new(permissions.clone(), true)
                            .map(|e| e.decide_with_grant("WebSearch", &json!({}), false)),
                        Ok(PermissionDecision::Deny { .. })
                    );
                if !team_allows("web.search") || denied {
                } else if !anthropic {
                    warnings.push(
                        "native web search needs an Anthropic model; WebSearch is off".into(),
                    );
                } else if !team.profile.is_empty() {
                    warnings.push(format!(
                        "native web search is off for the {} team because it reads your \
                         profile; use `nova search set brave` for screened searches",
                        team.name
                    ));
                } else {
                    tools.push("web.search.native".into());
                }
            }
            // Browser search (`nova search set browser`): Ego Lite reads a results page.
            Some(config) if config.backend == "browser" && ego_program.is_none() => {
                warnings.push(
                    "web search uses Ego Lite, which is not installed (ego-browser on PATH or \
                     NOVA_EGO_BROWSER); WebSearch is off"
                        .into(),
                );
            }
            Some(_) if team_allows("web.search") => tools.push("web.search".into()),
            _ => {}
        }
        if !team.profile.is_empty() {
            tools.extend(["profile.read".to_owned(), "profile.update".to_owned()]);
        }
        // Career tools exist only for teams that list them.
        for tool in team.tools.iter().flatten() {
            for broker in crate::teams::broker_names(tool) {
                if broker.starts_with("career.") && !tools.iter().any(|t| t == broker) {
                    tools.push((*broker).to_owned());
                }
            }
        }
        let browser = options
            .browser
            .filter(|_| team_allows("browser.run"))
            .map(|program| {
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
            team,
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
            hooks,
            warnings,
            commands,
            resumed,
            session_started: false,
            stop_rounds: 0,
            agents,
            connections: [(model_provider, connection)].into_iter().collect(),
            live_config,
            allow_private_network: options.allow_private_network,
            search,
            search_key: None,
            ego_program,
            search_browser: None,
            activity: Vec::new(),
            spawned: 0,
            max_parallel: max_parallel_agents,
            coordinator: false,
            lead_reads: Default::default(),
            check_rounds: 0,
            profile_block,
        })
    }

    /// The connection for `provider`, read from the vault once per session.
    fn connection_for(
        &mut self,
        provider: &str,
    ) -> Result<&crate::provider_config::Connection, String> {
        if !self.connections.contains_key(provider) {
            let connection = crate::provider_config::ProviderStore::new(&self.data_dir)
                .connection(&self.live_config, provider)?
                .ok_or_else(|| format!("provider {provider} is not connected"))?;
            self.connections.insert(provider.to_owned(), connection);
        }
        Ok(&self.connections[provider])
    }

    /// Directory of pages fetched in this session (read by citation checks).
    pub fn web_cache_dir(&self) -> PathBuf {
        sessions_dir(&self.data_dir).join(&self.id).join("web")
    }

    fn cache_page(&self, page: &crate::web::Page) -> Result<(), String> {
        use sha2::Digest;
        let dir = self.web_cache_dir();
        std::fs::create_dir_all(&dir).map_err(|e| format!("web cache: {e}"))?;
        let name = format!("{:x}", sha2::Sha256::digest(page.url.as_bytes()));
        let bytes = serde_json::to_vec(page).map_err(|e| e.to_string())?;
        std::fs::write(dir.join(format!("{name}.json")), bytes)
            .map_err(|e| format!("web cache: {e}"))
    }

    /// The team's checker on the lead's final answer for this message.
    fn check(&self, answer: &str) -> crate::checks::Verdict {
        use crate::{checks, teams::Checker};
        match self.team.checker {
            Checker::None => checks::Verdict::Pass,
            Checker::Tests => match checks::tests(&self.activity, answer) {
                checks::Verdict::Pass if self.tools.iter().any(|t| t == "agent.spawn") => {
                    checks::review(&self.activity, answer)
                }
                verdict => verdict,
            },
            Checker::Citations => {
                let used_web = self
                    .activity
                    .iter()
                    .any(|a| matches!(a, checks::Activity::Web { .. }));
                let date = time::OffsetDateTime::now_utc().date();
                checks::citations(
                    answer,
                    &self.fetched_pages(),
                    used_web,
                    (
                        date.year(),
                        u32::from(u8::from(date.month())),
                        u32::from(date.day()),
                    ),
                )
            }
            Checker::Grounding => {
                crate::career::grounding(answer, self.saved_resume().ok().as_ref())
            }
        }
    }

    /// What the user typed in this conversation (pasted resumes and postings).
    fn user_text(&self) -> String {
        self.live
            .transcript()
            .iter()
            .filter(|m| m.role == harness_core::agent::Role::User)
            .flat_map(|m| m.content.iter())
            .filter_map(|b| match b {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn jobs_dir(&self) -> PathBuf {
        sessions_dir(&self.data_dir).join(&self.id).join("jobs")
    }

    fn load_job(&self, id: &str) -> Result<crate::career::Job, String> {
        if id.is_empty()
            || !id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err("invalid job id".into());
        }
        let bytes = std::fs::read(self.jobs_dir().join(format!("{id}.json")))
            .map_err(|_| format!("no saved job {id}; save it with JobSave first"))?;
        serde_json::from_slice(&bytes).map_err(|_| format!("saved job {id} is corrupt"))
    }

    fn saved_resume(&self) -> Result<crate::career::Resume, String> {
        let json = crate::profile::resume_json(&self.data_dir)
            .ok_or_else(|| "no parsed resume; save it with ResumeSave first".to_owned())?;
        serde_json::from_str(&json).map_err(|_| "the saved resume is corrupt; save it again".into())
    }

    /// The career team's Rust-checked tools (J-01..J-05).
    fn career(&mut self, request: &ToolRequest) -> ToolResponse {
        use crate::career;
        let args = &request.arguments;
        let done = |output: String| ToolResponse {
            ok: true,
            result: Some(json!({ "output": output })),
            error: None,
        };
        match request.tool.as_str() {
            "career.resume_save" => {
                let Some(resume) = args.get("resume") else {
                    return deny("invalid_arguments: resume is required");
                };
                let source = format!(
                    "{}\n{}",
                    crate::profile::resume_text(&self.data_dir),
                    self.user_text()
                );
                match career::validate_resume(&resume.to_string(), &source) {
                    Ok(resume) => {
                        let json = serde_json::to_string_pretty(&resume).unwrap_or_default();
                        if let Err(e) = crate::profile::write_resume_json(&self.data_dir, &json) {
                            return deny(e);
                        }
                        done(format!(
                            "Saved the parsed resume: {} roles, {} projects, {} bullets.",
                            resume.roles.len(),
                            resume.projects.len(),
                            resume.bullets().count()
                        ))
                    }
                    Err(e) => deny(format!("invalid_resume: {e}")),
                }
            }
            "career.job_save" => {
                let Some(job) = args.get("job") else {
                    return deny("invalid_arguments: job is required");
                };
                let posting = match args.get("source").and_then(Value::as_str) {
                    Some("url") => {
                        let Some(url) = args.get("url").and_then(Value::as_str) else {
                            return deny("invalid_arguments: url is required for source url");
                        };
                        match self.fetched_pages().get(url) {
                            Some(text) => text.clone(),
                            None => {
                                return deny(format!(
                                    "invalid_job: {url} was not fetched in this conversation; WebFetch it first"
                                ));
                            }
                        }
                    }
                    Some("message") => self.user_text(),
                    _ => return deny("invalid_arguments: source must be url or message"),
                };
                match career::validate_job(&job.to_string(), &posting) {
                    Ok(job) => {
                        let dir = self.jobs_dir();
                        let saved = std::fs::create_dir_all(&dir).and_then(|()| {
                            std::fs::write(
                                dir.join(format!("{}.json", job.id)),
                                serde_json::to_vec_pretty(&job).unwrap_or_default(),
                            )
                        });
                        if let Err(e) = saved {
                            return deny(format!("cannot save the job: {e}"));
                        }
                        let must = job
                            .requirements
                            .iter()
                            .filter(|r| r.kind == career::Kind::Must)
                            .count();
                        done(format!(
                            "Saved job {}: {} requirements ({must} must-have), {} keywords.",
                            job.id,
                            job.requirements.len(),
                            job.keywords.len()
                        ))
                    }
                    Err(e) => deny(format!("invalid_job: {e}")),
                }
            }
            "career.match" => {
                let resume = match self.saved_resume() {
                    Ok(r) => r,
                    Err(e) => return deny(format!("unavailable: {e}")),
                };
                let id = args
                    .get("job_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let job = match self.load_job(id) {
                    Ok(j) => j,
                    Err(e) => return deny(format!("unavailable: {e}")),
                };
                let evidence: std::collections::BTreeMap<String, career::Evidence> = match args
                    .get("evidence")
                    .map(|e| serde_json::from_value(e.clone()))
                {
                    Some(Ok(e)) => e,
                    _ => return deny("invalid_arguments: evidence must map requirement ids"),
                };
                match career::score(&resume, &job, &evidence) {
                    Ok(report) => done(format!(
                        "Match score computed by Nova: {}/100 for {}.\nMust-haves covered: {:.0}%. Nice-to-haves: {:.0}%. Keywords: {:.0}%{}.\nHard gaps: {}\n\n{}",
                        report.score,
                        job.title,
                        report.must_coverage * 100.0,
                        report.nice_coverage * 100.0,
                        report.keyword_coverage * 100.0,
                        if report.missing_keywords.is_empty() {
                            String::new()
                        } else {
                            format!(" (missing: {})", report.missing_keywords.join(", "))
                        },
                        if report.hard_gaps.is_empty() {
                            "none".to_owned()
                        } else {
                            report.hard_gaps.join("; ")
                        },
                        report.table
                    )),
                    Err(e) => deny(format!("invalid_match: {e}")),
                }
            }
            _ => {
                let job = match args.get("job_id").and_then(Value::as_str) {
                    Some(id) => match self.load_job(id) {
                        Ok(j) => Some(j),
                        Err(e) => return deny(format!("unavailable: {e}")),
                    },
                    None => None,
                };
                let sources = crate::profile::resume_sources(&self.data_dir);
                let Some(first) = sources.first() else {
                    return deny(
                        "unavailable: no resume file in the profile; run `nova profile add-resume`",
                    );
                };
                let name = first
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned();
                match crate::profile::source_text(first) {
                    Ok(text) => done(format!(
                        "ATS checks for {name} (computed by Nova):\n\n{}",
                        career::ats_table(&career::ats(&name, &text, job.as_ref()))
                    )),
                    Err(e) => deny(format!("unreadable_document: {e}")),
                }
            }
        }
    }

    /// Text of every page fetched in this session, by requested and final URL.
    pub fn fetched_pages(&self) -> std::collections::BTreeMap<String, String> {
        let mut pages = std::collections::BTreeMap::new();
        let Ok(entries) = std::fs::read_dir(self.web_cache_dir()) else {
            return pages;
        };
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy().starts_with("search-") {
                continue;
            }
            if let Some(page) = std::fs::read(entry.path())
                .ok()
                .and_then(|b| serde_json::from_slice::<crate::web::Page>(&b).ok())
            {
                pages.insert(page.final_url.clone(), page.text.clone());
                pages.insert(page.url, page.text);
            }
        }
        pages
    }

    /// Note an edit or command for the team's checker.
    fn record(&mut self, tool: &str, input: &Value, response: &ToolResponse) {
        if let Some(activity) = activity_of(tool, input, response) {
            self.activity.push(activity);
        }
    }

    /// The search key, read from the vault once per session.
    fn search_key(&mut self, config: &crate::search::SearchConfig) -> Result<String, String> {
        if self.search_key.is_none() {
            let key = crate::search::key(config, &crate::vault::NativeVault)?;
            harness_core::redaction::register_secret(&key);
            self.search_key = Some(key);
        }
        Ok(self.search_key.clone().unwrap_or_default())
    }

    fn cache_search(&self, query: &str, hits: &[crate::search::Hit]) -> Result<(), String> {
        use sha2::Digest;
        let dir = self.web_cache_dir();
        std::fs::create_dir_all(&dir).map_err(|e| format!("web cache: {e}"))?;
        let name = format!("search-{:x}", sha2::Sha256::digest(query.as_bytes()));
        let bytes = serde_json::to_vec(&json!({"query": query, "at": now(), "results": hits}))
            .map_err(|e| e.to_string())?;
        std::fs::write(dir.join(format!("{name}.json")), bytes)
            .map_err(|e| format!("web cache: {e}"))
    }

    /// Broker tools this session offers the agent.
    pub fn offered_tools(&self) -> &[String] {
        &self.tools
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

    /// Allow, ask and deny rules in force, for `/permissions`.
    pub fn rules(&self) -> (&[String], &[String], &[String]) {
        (
            &self.permissions.allow,
            &self.permissions.ask,
            &self.permissions.deny,
        )
    }

    async fn run_hook(
        &self,
        event: harness_core::hooks::HookEvent,
        tool: Option<&str>,
        payload: Value,
    ) -> crate::hooks::HookOutcome {
        let mut input = json!({
            "session_id": self.id,
            "transcript_path": sessions_dir(&self.data_dir).join(format!("{}.json", self.id)),
            "permission_mode": self.mode,
        });
        if let (Some(input), Value::Object(extra)) = (input.as_object_mut(), payload) {
            input.extend(extra);
        }
        // Project hooks were already removed at load unless the user trusted them.
        crate::hooks::run(&self.hooks, true, event, tool, input, &self.root).await
    }

    /// Run one user message to the end of the agent's turn (or until `cancel`).
    pub async fn send(
        &mut self,
        message: &str,
        ui: &mut dyn ChatUi,
        cancel: watch::Receiver<bool>,
    ) -> Result<TurnSummary, String> {
        use harness_core::hooks::HookEvent;
        let before = self.live.transcript().len();
        if self.stop_rounds == 0 && self.check_rounds == 0 {
            self.activity.clear();
        }
        let mut notes = Vec::new();
        if !self.session_started {
            self.session_started = true;
            let source = if self.resumed { "resume" } else { "startup" };
            let outcome = self
                .run_hook(HookEvent::SessionStart, None, json!({"source": source}))
                .await;
            notes.extend(outcome.context);
        }
        if self.stop_rounds == 0 {
            let outcome = self
                .run_hook(
                    HookEvent::UserPromptSubmit,
                    None,
                    json!({"prompt": message}),
                )
                .await;
            if let Some(reason) = outcome.blocked {
                return Err(format!("blocked by a UserPromptSubmit hook: {reason}"));
            }
            notes.extend(outcome.context);
        }
        let mut message = message.to_owned();
        let can_spawn = self.tools.iter().any(|t| t == "agent.spawn");
        let fresh = self.stop_rounds == 0 && self.check_rounds == 0;
        if fresh {
            self.lead_reads.clear();
        }
        if fresh && can_spawn && crate::checks::wants_parallel(&message) {
            // Stays on for the session, so "continue" keeps the team working.
            self.coordinator = true;
            notes.push(crate::checks::PARALLEL_REMINDER.to_owned());
        }
        if fresh {
            for repo in crate::checks::mentioned_repositories(&self.root, &message) {
                let relative = repo.strip_prefix(&self.root).unwrap_or(&repo);
                notes.push(format!(
                    "The project is the git repository {} inside the working directory. \
                     Use paths inside it (for example {}/README.md), run commands there \
                     (cd {} && ...), and pass directory: \"{}\" to every subagent so \
                     parallel editors get worktrees of it.",
                    repo.display(),
                    relative.display(),
                    shlex::try_quote(&repo.to_string_lossy())
                        .map(|q| q.into_owned())
                        .unwrap_or_default(),
                    relative.display()
                ));
            }
        }
        let coordinating = self.coordinator && can_spawn;
        if coordinating {
            notes.push(crate::checks::COORDINATOR_REMINDER.to_owned());
        }
        for note in notes.iter().rev() {
            message = format!("<system-reminder>{note}</system-reminder>\n{message}");
        }
        let mut allowed_tools = self.tools.clone();
        if coordinating {
            allowed_tools.retain(|t| t != "repo.patch");
        }
        if self.mode == PermissionMode::Plan {
            allowed_tools.push("plan.present".into());
            message = format!(
                "<system-reminder>Plan mode is on: you can only read and investigate. When \
                 you know what to change, call PresentPlan for the user's approval. Do not \
                 try to edit files or run commands until it is approved.</system-reminder>\n\
                 {message}"
            );
        }
        let start = StartTask {
            role: "agent".into(),
            worktree_id: "chat".into(),
            model: ModelRef {
                provider: self.live.model.provider.clone(),
                model_id: self.live.model.model_id.clone(),
            },
            context_manifest_hash: "chat".into(),
            allowed_tools,
            max_tool_calls: 1000,
            max_model_turns: Some(self.max_turns),
            max_output_tokens: u32::try_from(self.live.remaining_output())
                .unwrap_or(u32::MAX)
                .max(1),
            timeout_seconds: SESSION_TIMEOUT_SECONDS,
        };
        let mut spec = WorkerSpec::python_worker(&self.python);
        spec.cwd = Some(self.root.clone());
        let mut worker = Worker::spawn(&spec).map_err(|e| e.to_string())?;
        // This worker sends its own system prompt and tools for the current mode.
        self.live.release_prefix();
        let interrupted = std::mem::take(&mut self.interrupted);
        self.live.set_delta_sink(ui.delta_sink());
        let mut broker = ChatBroker {
            session: self,
            ui: &mut *ui,
            message,
            interrupted,
            turns: 0,
            cancel: cancel.clone(),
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
        let mut outcome = match result {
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
        if let Ok(summary) = &outcome
            && !summary.interrupted
        {
            use crate::checks::{MAX_CHECK_ROUNDS, Verdict};
            match self.check(&summary.text) {
                Verdict::Pass => {}
                Verdict::Fail(feedback) if self.check_rounds < MAX_CHECK_ROUNDS => {
                    self.check_rounds += 1;
                    let again = format!(
                        "<system-reminder>Nova checked your answer (round {} of {}) and it does \
                         not pass yet:\n{feedback}\nFix this, then give your final answer \
                         again.</system-reminder>",
                        self.check_rounds, MAX_CHECK_ROUNDS
                    );
                    let result = Box::pin(self.send(&again, ui, cancel)).await;
                    self.check_rounds = 0;
                    return result;
                }
                Verdict::Fail(feedback) => {
                    let warning = crate::checks::unverified_section(&feedback);
                    ui.assistant_text(warning.trim_start());
                    if let Ok(summary) = &mut outcome {
                        summary.text.push_str(&warning);
                    }
                }
            }
        }
        if outcome.as_ref().is_ok_and(|s| !s.interrupted) {
            let active = self.stop_rounds > 0;
            let stop = self
                .run_hook(HookEvent::Stop, None, json!({"stop_hook_active": active}))
                .await;
            if let Some(reason) = stop.blocked
                && self.stop_rounds < MAX_STOP_CONTINUATIONS
            {
                self.stop_rounds += 1;
                let again = format!(
                    "<system-reminder>A Stop hook asked you to keep working before \
                     finishing: {reason}</system-reminder>"
                );
                let result = Box::pin(self.send(&again, ui, cancel)).await;
                self.stop_rounds = 0;
                return result;
            }
        }
        self.stop_rounds = 0;
        outcome
    }

    /// `/compact`: summarise older history now.
    pub async fn compact(&mut self) -> Result<String, String> {
        let hook = self
            .run_hook(
                harness_core::hooks::HookEvent::PreCompact,
                None,
                json!({"trigger": "manual"}),
            )
            .await;
        if let Some(reason) = hook.blocked {
            return Err(reason);
        }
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
            team: Some(self.team.name.clone()),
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
        "Task" => format!("{}: {}", field("subagent_type"), field("description")),
        "WebFetch" => field("url"),
        "WebSearch" => field("query"),
        _ => String::new(),
    };
    let text = text.replace('\n', " ");
    if text.chars().count() > 100 {
        format!("{}…", text.chars().take(99).collect::<String>())
    } else {
        text
    }
}

/// Lines of an approval diff shown before asking.
const MAX_PREVIEW_LINES: usize = 60;

/// `-`/`+` lines describing an edit, or the content of a new file.
pub fn edit_preview(input: &Value) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut pair = |old: &str, new: &str| {
        lines.extend(old.lines().map(|l| format!("- {l}")));
        lines.extend(new.lines().map(|l| format!("+ {l}")));
    };
    if let (Some(old), Some(new)) = (
        input.get("old").and_then(Value::as_str),
        input.get("new").and_then(Value::as_str),
    ) {
        pair(old, new);
    } else if let Some(edits) = input.get("edits").and_then(Value::as_array) {
        for edit in edits {
            pair(
                edit["old"].as_str().unwrap_or(""),
                edit["new"].as_str().unwrap_or(""),
            );
        }
    } else if let Some(content) = input.get("content").and_then(Value::as_str) {
        pair("", content);
    }
    if lines.len() > MAX_PREVIEW_LINES {
        let hidden = lines.len() - MAX_PREVIEW_LINES;
        lines.truncate(MAX_PREVIEW_LINES);
        lines.push(format!("… {hidden} more lines"));
    }
    lines.join("\n")
}

/// The tool input as Claude Code hooks expect it, alongside Nova's own fields.
fn hook_tool_input(root: &Path, tool: &str, input: &Value, shown: &str) -> Value {
    let mut out = input.clone();
    let Some(map) = out.as_object_mut() else {
        return out;
    };
    if tool == "Bash" {
        map.insert("command".into(), shown.into());
    }
    if let Some(path) = input.get("path").and_then(Value::as_str) {
        map.insert("file_path".into(), root.join(path).to_string_lossy().into());
    }
    for (from, to) in [("old", "old_string"), ("new", "new_string")] {
        if let Some(value) = input.get(from) {
            map.insert(to.into(), value.clone());
        }
    }
    out
}

struct ChatBroker<'a> {
    session: &'a mut ChatSession,
    ui: &'a mut dyn ChatUi,
    message: String,
    interrupted: bool,
    turns: u32,
    cancel: watch::Receiver<bool>,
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
    /// In coordinator mode the lead edits nothing, and reads only a few files itself
    /// before it starts a subagent.
    fn coordinator_refusal(&mut self, tool: &str, input: &Value) -> Option<String> {
        if !self.session.coordinator {
            return None;
        }
        if matches!(tool, "Edit" | "Write" | "MultiEdit") {
            return Some(
                "coordinator_mode: give this change to an implementer or general subagent \
                 with Task"
                    .into(),
            );
        }
        if tool != "Read" {
            return None;
        }
        let delegated = self
            .session
            .activity
            .iter()
            .any(|a| matches!(a, crate::checks::Activity::Spawn { .. }));
        let path = input.get("path").and_then(Value::as_str).unwrap_or("");
        if delegated || self.session.lead_reads.contains(path) {
            return None;
        }
        if self.session.lead_reads.len() >= crate::checks::COORDINATOR_READS {
            return Some(format!(
                "coordinator_mode: you have read {} files yourself. Start explore \
                 subagents with Task (several in one response) to read and summarise the \
                 rest; you can read more files after that.",
                self.session.lead_reads.len()
            ));
        }
        self.session.lead_reads.insert(path.to_owned());
        None
    }

    fn permit(&mut self, tool: &str, input: &Value) -> Result<(), String> {
        permit_in(self.session, &mut *self.ui, tool, input, None)
    }
}

/// The permission decision for one tool call by the chat agent or, with `child` set to
/// its label, one of its subagents. Children share the session's "always" answers.
fn permit_in(
    session: &mut ChatSession,
    ui: &mut dyn ChatUi,
    tool: &str,
    input: &Value,
    child: Option<&str>,
) -> Result<(), String> {
    let mut settings = session.permissions.clone();
    settings.mode = Some(session.mode);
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
            if tool == "Browser" && domain.is_some() && domain == session.browser_page_ok {
                return Ok(());
            }
            let key = if tool == "WebSearch" {
                "WebSearch".to_owned()
            } else if tool == "Browser" || tool == "WebFetch" {
                format!("{tool}(domain:{})", domain.clone().unwrap_or_default())
            } else if tool == "Bash" {
                // "always" covers the same program and subcommand, except for shell
                // scripts and risky commands, where it covers only this exact command.
                let exact = harness_core::permissions::shell_script(&argv).is_some()
                    || harness_core::approval::classify(&argv).is_some();
                let count = if exact { argv.len() } else { 2 };
                let words: Vec<&str> = argv.iter().take(count).map(String::as_str).collect();
                format!("Bash({})", words.join(" "))
            } else {
                "edits".to_owned()
            };
            if session.always.contains(&key) {
                return Ok(());
            }
            if !session.interactive {
                return Err(format!(
                    "permission_denied: {tool} needs approval, which a headless run cannot \
                     ask for; rerun with --permission-mode acceptEdits or add an allow rule"
                ));
            }
            let question = if tool == "WebSearch" {
                format!(
                    "Search the web for \"{}\"?",
                    input.get("query").and_then(Value::as_str).unwrap_or("")
                )
            } else if tool == "WebFetch" {
                format!(
                    "Fetch {}?",
                    input
                        .get("url")
                        .and_then(Value::as_str)
                        .unwrap_or("a web page")
                )
            } else if tool == "Browser" {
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
                let path = input
                    .get("path")
                    .and_then(Value::as_str)
                    .unwrap_or("a file");
                match edit_preview(input) {
                    preview if preview.is_empty() => format!("Allow {tool} to {path}?"),
                    preview => format!("{preview}\nAllow {tool} to {path}?"),
                }
            };
            let question = match child {
                Some(label) => format!("[{label}] {question}"),
                None => question,
            };
            match ui.ask(&question) {
                Approval::Yes => {
                    if tool == "Browser" {
                        session.browser_page_ok = domain;
                    }
                    Ok(())
                }
                Approval::Always => {
                    session.always.push(key);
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

impl ChatBroker<'_> {
    /// WebFetch: every hop asks for its domain; the page is cached for the session.
    async fn web_fetch(&mut self, request: &ToolRequest) -> ToolResponse {
        let Some(raw) = request.arguments.get("url").and_then(Value::as_str) else {
            return deny("invalid_arguments: url is required");
        };
        let raw = raw.to_owned();
        let allow_private = self.session.allow_private_network;
        let session = &mut *self.session;
        let ui = &mut *self.ui;
        let mut permit = |url: &url::Url| {
            let input = json!({"url": url.as_str(), "domain": crate::web::domain(url)});
            permit_in(session, &mut *ui, "WebFetch", &input, None)
        };
        let result = crate::web::fetch(&raw, allow_private, &mut permit).await;
        self.session
            .activity
            .push(crate::checks::Activity::Web { url: raw.clone() });
        match result {
            Ok(page) => {
                self.ui.tool_started("WebFetch", &page.final_url);
                if let Err(e) = self.session.cache_page(&page) {
                    self.ui.tool_result(false, &e);
                }
                let mut summary = format!("{} characters", page.text.chars().count());
                if page.status >= 400 {
                    summary = format!("HTTP {}, {summary}", page.status);
                }
                self.ui.tool_result(page.status < 400, &summary);
                page_response(&page)
            }
            Err(e) => {
                self.ui.tool_result(false, &first_line(Some(&e)));
                deny(if e.starts_with("permission_denied") {
                    e
                } else {
                    format!("fetch_failed: {e}")
                })
            }
        }
    }

    /// ProfileRead / ProfileUpdate, limited to the team's sections. Every update asks.
    fn profile(&mut self, request: &ToolRequest) -> ToolResponse {
        use crate::profile::{self, Section};
        let section = match request
            .arguments
            .get("section")
            .and_then(Value::as_str)
            .ok_or_else(|| "section is required".to_owned())
            .and_then(Section::parse)
        {
            Ok(s) => s,
            Err(e) => return deny(format!("invalid_arguments: {e}")),
        };
        if !self.session.team.profile.contains(&section) {
            return deny(format!(
                "permission_denied: the {} team cannot use the {} profile section",
                self.session.team.name,
                section.as_str()
            ));
        }
        let data_dir = self.session.data_dir.clone();
        if request.tool == "profile.read" {
            self.ui.tool_started("ProfileRead", section.as_str());
            let text = profile::read(&data_dir, section);
            self.ui
                .tool_result(true, &format!("{} characters", text.chars().count()));
            return ToolResponse {
                ok: true,
                result: Some(
                    json!({"output": if text.is_empty() { "(empty)".to_owned() } else { text }}),
                ),
                error: None,
            };
        }
        let Some(content) = request.arguments.get("content").and_then(Value::as_str) else {
            return deny("invalid_arguments: content is required");
        };
        if !self.session.interactive {
            return deny("permission_denied: a headless run cannot change the user's profile");
        }
        let before = profile::read(&data_dir, section);
        let preview =
            edit_preview(&json!({"old": before, "new": content, "path": section.as_str()}));
        let question = format!(
            "{}\nSave this to your {} profile?",
            if preview.is_empty() {
                content.chars().take(2000).collect::<String>()
            } else {
                preview
            },
            section.as_str()
        );
        if self.ui.ask(&question) == Approval::No {
            return deny("permission_denied: the user declined the profile change");
        }
        match profile::write(&data_dir, section, content) {
            Ok(()) => {
                self.ui
                    .tool_result(true, &format!("saved {} profile", section.as_str()));
                ToolResponse {
                    ok: true,
                    result: Some(json!({"output": format!(
                        "Saved the {} profile. This conversation keeps the profile it \
                         started with; ProfileRead shows the new text.",
                        section.as_str()
                    )})),
                    error: None,
                }
            }
            Err(e) => deny(e),
        }
    }

    /// WebSearch through the configured backend; result URLs join the session's web index.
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
        let private = crate::profile::private_terms(&self.session.data_dir);
        if let Err(e) = crate::search::check_query(&query, &private) {
            self.ui.tool_result(false, &first_line(Some(&e)));
            return deny(e);
        }
        let input = json!({"query": query});
        if let Err(reason) = permit_in(self.session, &mut *self.ui, "WebSearch", &input, None) {
            self.ui.tool_result(false, &first_line(Some(&reason)));
            return deny(reason);
        }
        let Some(config) = self.session.search.clone() else {
            return deny("unavailable: web search is not set up; run `nova search set brave`");
        };
        if config.backend == "browser" {
            let Some(program) = self.session.ego_program.clone() else {
                return deny("unavailable: Ego Lite (ego-browser) is not installed");
            };
            let url = match crate::search::results_url(config.engine.as_deref(), &query) {
                Ok(url) => url,
                Err(e) => return deny(format!("unavailable: {e}")),
            };
            self.ui
                .tool_started("WebSearch", &format!("{query} (Ego Lite)"));
            self.session.activity.push(crate::checks::Activity::Web {
                url: format!("search:{query}"),
            });
            let id: String = self.session.id.chars().take(8).collect();
            let shots = self
                .session
                .data_dir
                .join("screenshots")
                .join(&self.session.id);
            let browser = self.session.search_browser.get_or_insert_with(|| {
                crate::browser::EgoBrowser::new(program, format!("nova search {id}"), shots)
            });
            return match browser.run(&crate::browser::Action::Open { url }).await {
                Ok(page) => {
                    self.ui.tool_result(true, "results page read");
                    ToolResponse {
                        ok: true,
                        result: Some(json!({
                            "output": crate::search::render_browser(
                                &query,
                                config.engine.as_deref(),
                                &page
                            ),
                        })),
                        error: None,
                    }
                }
                Err(e) => {
                    self.ui.tool_result(false, &first_line(Some(&e)));
                    deny(format!("search_failed: {e}"))
                }
            };
        }
        let key = match self.session.search_key(&config) {
            Ok(key) => key,
            Err(e) => {
                self.ui.tool_result(false, &e);
                return deny(format!("unavailable: {e}"));
            }
        };
        self.ui.tool_started("WebSearch", &query);
        self.session.activity.push(crate::checks::Activity::Web {
            url: format!("search:{query}"),
        });
        match crate::search::brave(&key, config.endpoint.as_deref(), &query, count).await {
            Ok(hits) => {
                if let Err(e) = self.session.cache_search(&query, &hits) {
                    self.ui.tool_result(false, &e);
                }
                self.ui
                    .tool_result(true, &format!("{} results", hits.len()));
                search_response(&query, &hits)
            }
            Err(e) => {
                self.ui.tool_result(false, &first_line(Some(&e)));
                deny(format!("search_failed: {e}"))
            }
        }
    }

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
                    "chat": {
                        "message": self.message,
                        "interrupted": self.interrupted,
                        "team": {
                            "name": self.session.team.name,
                            "prompt": self.session.team.prompt,
                        },
                        "profile": self.session.profile_block,
                        "coordinator": self.session.coordinator
                            && self.session.tools.iter().any(|t| t == "agent.spawn"),
                    },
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
                    if turn.content.iter().any(|b| {
                        matches!(b, ContentBlock::ServerTool { block }
                            if block.get("type").and_then(Value::as_str) == Some("server_tool_use"))
                    }) {
                        self.session.activity.push(crate::checks::Activity::Web {
                            url: "search:native".into(),
                        });
                    }
                    for block in &turn.content {
                        match block {
                            ContentBlock::Text { text } if !text.trim().is_empty() => {
                                self.ui.assistant_text(text)
                            }
                            ContentBlock::ToolUse { name, input, .. } => {
                                self.ui.tool_call(name, &summarize_call(name, input))
                            }
                            ContentBlock::ServerTool { block }
                                if block.get("type").and_then(Value::as_str)
                                    == Some("server_tool_use") =>
                            {
                                let query = block
                                    .get("input")
                                    .and_then(|i| i.get("query"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("");
                                self.ui
                                    .tool_call("WebSearch", &format!("{query} (provider)"));
                            }
                            _ => {}
                        }
                    }
                }
                let usage = crate::observe::usage(crate::observe::LEAD, &self.session.live);
                self.ui.agent_event(&usage);
                response
            }
            "browser.run" => self.browser(request).await,
            "web.fetch" => self.web_fetch(request).await,
            "web.search" => self.web_search(request).await,
            "profile.read" | "profile.update" => self.profile(request),
            "career.resume_save" | "career.job_save" | "career.match" | "career.ats" => {
                let name = match request.tool.as_str() {
                    "career.resume_save" => "ResumeSave",
                    "career.job_save" => "JobSave",
                    "career.match" => "MatchScore",
                    _ => "AtsCheck",
                };
                self.ui.tool_started(name, "");
                let response = self.session.career(request);
                let (ok, summary) = response_summary(&response);
                self.ui.tool_result(ok, &summary);
                response
            }
            "agent.spawn" => {
                task::spawn(
                    &mut *self.session,
                    &mut *self.ui,
                    request,
                    self.cancel.clone(),
                )
                .await
            }
            "plan.present" => {
                let plan = request
                    .arguments
                    .get("plan")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if !self.session.interactive {
                    return deny("permission_denied: a headless run cannot approve a plan");
                }
                self.ui.assistant_text(plan);
                let answer = self.ui.ask(
                    "Approve this plan? [yes: ask before each edit / always: accept edits / no: keep planning]",
                );
                let mode = match answer {
                    Approval::Yes => PermissionMode::Default,
                    Approval::Always => PermissionMode::AcceptEdits,
                    Approval::No => {
                        return deny(
                            "plan_rejected: the user wants changes to the plan. Ask what \
                             they would like changed.",
                        );
                    }
                };
                self.session.mode = mode;
                ToolResponse {
                    ok: true,
                    result: Some(json!({"approved": true})),
                    error: None,
                }
            }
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
                let tool = repo_tool_name(&normalized);
                let input = Value::Object(normalized.arguments.clone());
                if let Some(reason) = self.coordinator_refusal(tool, &input) {
                    self.ui.tool_result(false, &first_line(Some(&reason)));
                    return deny(reason);
                }
                if let Err(reason) = self.permit(tool, &input) {
                    self.ui.tool_result(false, &first_line(Some(&reason)));
                    return deny(reason);
                }
                let shown = shown_input(tool, &input);
                let root = self.session.root.clone();
                let hook_input = hook_tool_input(&root, tool, &input, &shown);
                let pre = self
                    .session
                    .run_hook(
                        harness_core::hooks::HookEvent::PreToolUse,
                        Some(tool),
                        json!({"tool_input": hook_input}),
                    )
                    .await;
                if let Some(reason) = pre.blocked {
                    self.ui.tool_result(false, &first_line(Some(&reason)));
                    return deny(format!("hook_blocked: {reason}"));
                }
                self.ui.tool_started(tool, &shown);
                if tool == "Bash"
                    && let Some(argv) = input
                        .get("argv")
                        .and_then(|v| serde_json::from_value::<Vec<String>>(v.clone()).ok())
                {
                    self.session.inner.approve(argv);
                }
                let mut response = self.session.inner.handle(&normalized).await;
                self.session.record(tool, &input, &response);
                let post = self
                    .session
                    .run_hook(
                        harness_core::hooks::HookEvent::PostToolUse,
                        Some(tool),
                        json!({
                            "tool_input": hook_input,
                            "tool_response": {"ok": response.ok, "error": response.error},
                        }),
                    )
                    .await;
                let mut hook_notes = pre.context;
                hook_notes.extend(post.context);
                hook_notes.extend(post.blocked.map(|r| format!("PostToolUse hook: {r}")));
                attach_hook_notes(&mut response, hook_notes);
                let (ok, summary) = response_summary(&response);
                self.ui.tool_result(ok, &summary);
                response
            }
            other => deny(format!("tool_not_allowed: {other}")),
        }
    }
}

/// What a finished tool call contributes to the checker's view of the message.
fn activity_of(
    tool: &str,
    input: &Value,
    response: &ToolResponse,
) -> Option<crate::checks::Activity> {
    use crate::checks::Activity;
    match tool {
        "Edit" | "Write" | "MultiEdit" if response.ok => Some(Activity::Edit {
            path: input
                .get("path")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
        }),
        "Bash" => Some(Activity::Command {
            argv: input
                .get("argv")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default(),
            exit_code: response
                .result
                .as_ref()
                .and_then(|r| r.get("exit_code"))
                .and_then(Value::as_i64),
        }),
        _ => None,
    }
}

/// The tool result for a fetched page.
fn page_response(page: &crate::web::Page) -> ToolResponse {
    ToolResponse {
        ok: true,
        result: Some(json!({
            "output": crate::web::render(page),
            "url": page.final_url,
            "status": page.status,
        })),
        error: None,
    }
}

/// The tool result for search hits.
fn search_response(query: &str, hits: &[crate::search::Hit]) -> ToolResponse {
    ToolResponse {
        ok: true,
        result: Some(json!({
            "output": crate::search::render(query, hits),
            "results": hits,
        })),
        error: None,
    }
}

/// Model-facing name of a normalized repo or command request.
fn repo_tool_name(request: &ToolRequest) -> &'static str {
    match request.tool.as_str() {
        "repo.read" => "Read",
        "repo.glob" => "Glob",
        "repo.search" => "Grep",
        "repo.patch" if request.arguments.contains_key("content") => "Write",
        "repo.patch" if request.arguments.contains_key("edits") => "MultiEdit",
        "repo.patch" => "Edit",
        "cmd.run" => "Bash",
        "cmd.kill" => "KillShell",
        _ => "BashOutput",
    }
}

/// What the terminal shows for a tool call: the command, path or pattern.
fn shown_input(tool: &str, input: &Value) -> String {
    match tool {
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
    }
}

/// Give the model what hooks added, on the result or the error.
fn attach_hook_notes(response: &mut ToolResponse, notes: Vec<String>) {
    if notes.is_empty() {
        return;
    }
    match (&mut response.result, &mut response.error) {
        (Some(Value::Object(result)), _) => {
            result.insert("hook_context".into(), notes.into());
        }
        (_, Some(error)) => error.push_str(&format!("\n{}", notes.join("\n"))),
        _ => {}
    }
}

/// Whether a tool call succeeded (a non-zero exit code counts as failure) and its
/// one-line summary.
fn response_summary(response: &ToolResponse) -> (bool, String) {
    let code = response.result.as_ref().and_then(|r| r.get("exit_code"));
    let summary = if !response.ok {
        first_line(response.error.as_deref())
    } else if let Some(code) = code.filter(|c| !c.is_null()) {
        format!("exit code {code}")
    } else {
        "ok".to_owned()
    };
    let failed = !response.ok || code.and_then(Value::as_i64).is_some_and(|c| c != 0);
    (!failed, summary)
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
