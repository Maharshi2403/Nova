use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
use std::path::PathBuf;

use clap::{Parser, Subcommand};
mod chat;
mod desktop;
mod editor;
mod providers;
mod settings;
mod startup;
mod term;
mod ui;

/// Nova — your local coding agent. Run `nova` in a repository to start chatting.
#[derive(Parser, Debug)]
#[command(name = "nova", version, about, subcommand_precedence_over_arg = true)]
struct Cli {
    /// Start chat with this message (with `-p`, the headless prompt).
    #[arg(value_name = "PROMPT")]
    prompt: Option<String>,
    /// Print the API response as stable JSON.
    #[arg(long)]
    json: bool,
    /// Nova's state directory (defaults to the per-user Nova directory).
    #[arg(long, global = true)]
    daemon_dir: Option<PathBuf>,
    /// Run one prompt headlessly in the current repository and print the result
    /// (`-` reads the prompt from stdin).
    #[arg(short = 'p', long = "print", value_name = "PROMPT", num_args = 0..=1, default_missing_value = "-")]
    print: Option<String>,
    /// Output of `-p`: text, json, or stream-json (one JSON event per line).
    #[arg(long, value_enum, default_value = "text")]
    output_format: chat::OutputFormat,
    /// Model turns allowed for this message (`-p` and `chat`).
    #[arg(long, global = true)]
    max_turns: Option<u32>,
    /// Permission mode: default, acceptEdits, plan or trusted (`-p` and `chat`).
    #[arg(long, global = true)]
    permission_mode: Option<String>,
    /// Registry model id, e.g. anthropic/claude-sonnet-5-5 (`-p` and `chat`).
    #[arg(long, global = true)]
    model: Option<String>,
    /// Resume a saved session; with no id, pick one.
    #[arg(short = 'r', long, num_args = 0..=1, default_missing_value = "")]
    resume: Option<String>,
    /// Continue the most recent session in this repository.
    #[arg(short = 'c', long = "continue")]
    continue_last: bool,
    /// Tool rules to allow without asking, e.g. "Bash(git *),Edit".
    #[arg(
        long = "allowedTools",
        alias = "allowed-tools",
        global = true,
        value_delimiter = ','
    )]
    allowed_tools: Vec<String>,
    /// Tool rules to deny, e.g. "Bash(rm *)".
    #[arg(
        long = "disallowedTools",
        alias = "disallowed-tools",
        global = true,
        value_delimiter = ','
    )]
    disallowed_tools: Vec<String>,
    /// Extra instructions added to the system prompt.
    #[arg(long, global = true)]
    append_system_prompt: Option<String>,
    /// Team for the session: dev, research, explain, career or a custom team.
    #[arg(long, global = true)]
    team: Option<String>,
    /// Same as `--permission-mode trusted`; risky commands still need approval.
    #[arg(long, global = true)]
    dangerously_skip_permissions: bool,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand, Debug)]
enum AgentsCommand {
    /// List a run's agents with type, tier, model and spend.
    List { run_id: String },
    /// Show one agent's transcript (as stored, after compaction).
    Show { run_id: String, agent_id: String },
}

/// Percent-encode a query value (agent ids contain `:` and `/`).
fn percent_encode(value: &str) -> String {
    value
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Chat with the coding agent in the current repository.
    Chat {
        /// Resume a saved session by id.
        #[arg(long)]
        resume: Option<String>,
        /// Resume the most recent session for this repository.
        #[arg(short = 'c', long = "continue")]
        continue_last: bool,
    },
    /// Open the native macOS management dashboard.
    Ui {
        #[arg(long)]
        print_path: bool,
    },
    #[command(name = "__desktop-request", hide = true)]
    DesktopRequest,
    Providers {
        #[command(subcommand)]
        command: providers::ProviderCommand,
    },
    Routes {
        #[command(subcommand)]
        command: providers::RouteCommand,
    },
    Models {
        #[command(subcommand)]
        command: providers::ModelCommand,
    },
    /// Set up web search for chat (WebSearch tool).
    Search {
        #[command(subcommand)]
        command: providers::SearchCommand,
    },
    /// Your local profile (about, learning, resume) for career and explain teams.
    Profile {
        #[command(subcommand)]
        command: providers::ProfileCommand,
    },
    /// Save daemon-owned execution settings.
    Config {
        #[command(subcommand)]
        command: settings::ConfigCommand,
    },
    /// Set saved live spend ceilings in USD.
    Budget {
        #[command(subcommand)]
        command: settings::BudgetCommand,
    },
    /// Start Nova in the background, or connect to the running service.
    Start,
    /// Stop Nova safely when no runs are active.
    Stop,
    #[command(name = "__serve", hide = true)]
    Serve,
    Approvals {
        run_id: String,
    },
    /// Inspect task agents and subagents of a run.
    Agents {
        #[command(subcommand)]
        command: AgentsCommand,
    },
    Decision {
        approval_id: String,
        revision: i64,
        #[arg(long)]
        approve: bool,
    },
    /// Execute an approved run (offline mock by default; explicit live opt-in).
    Execute {
        run_id: String,
        /// Exact argv arrays approved for verifier execution: inline JSON such as
        /// '[["python3","-m","pytest"]]', or a path to a file containing that JSON.
        #[arg(long, value_name = "JSON|FILE")]
        test_commands: String,
        #[arg(long, default_value_t = 2)]
        concurrency: usize,
        #[arg(long)]
        live: bool,
        /// Use the pinned last commit in isolated worktrees; leave unfinished files untouched.
        #[arg(long)]
        committed_snapshot: bool,
        /// Optional per-execution USD ceiling, no greater than the saved run ceiling.
        #[arg(long)]
        run_cap: Option<f64>,
        /// Optional per-execution USD ceiling, no greater than the saved daily ceiling.
        #[arg(long)]
        daily_cap: Option<f64>,
    },
    Init {
        repo: PathBuf,
        #[arg(long)]
        name: String,
        /// Authorize unsandboxed execution of this trusted local repository.
        #[arg(long)]
        trust_local: bool,
    },
    /// Hand a goal to the main agent, which proposes subtasks for your approval.
    /// Check progress with `nova goal-status RUN_ID`.
    Goal {
        project_id: String,
        goal: String,
    },
    /// Main-agent planning status: planning, proposed (with model/cost) or failed.
    GoalStatus {
        run_id: String,
    },
    Plan {
        run_id: String,
        file: PathBuf,
    },
    Approve {
        run_id: String,
        version: u32,
    },
    Run {
        project_id: String,
    },
    Status {
        run_id: String,
    },
    Task {
        run_id: String,
    },
    Priority {
        run_id: String,
        task_id: String,
        revision: u64,
        #[arg(long)]
        manual_priority: Option<i64>,
    },
    Pause {
        run_id: String,
    },
    Cancel {
        run_id: String,
    },
    Resume {
        run_id: String,
    },
    Logs {
        run_id: String,
        #[arg(long, default_value_t = 0)]
        after: i64,
        #[arg(long, default_value_t = 100)]
        limit: u32,
    },
}

#[derive(Debug, thiserror::Error)]
enum CliError {
    #[error("could not start Nova: {0}")]
    Startup(String),
    #[error("could not read daemon discovery: {0}")]
    Discovery(#[source] std::io::Error),
    #[error("daemon discovery metadata is invalid: {0}")]
    DiscoveryJson(#[source] serde_json::Error),
    #[error("daemon token is unavailable: {0}")]
    Token(#[source] std::io::Error),
    #[error("daemon token is invalid")]
    InvalidToken,
    #[error("could not contact loopback daemon: {0}")]
    Connect(#[source] std::io::Error),
    #[error("request rejected: {0}")]
    Rejected(String),
    #[error("desktop request failed: {0}")]
    Desktop(String),
    #[error("daemon returned malformed HTTP: {0}")]
    Protocol(String),
    #[error("request input is invalid: {0}")]
    Input(#[source] std::io::Error),
    #[error("--test-commands must be a JSON array of argv arrays: {0}")]
    TestCommands(#[source] serde_json::Error),
}

/// `--test-commands` accepts inline JSON (starting with `[`) or a path to a JSON file.
fn parse_test_commands(value: &str) -> Result<Vec<Vec<String>>, CliError> {
    let json = if value.trim_start().starts_with('[') {
        value.to_owned()
    } else {
        std::fs::read_to_string(value).map_err(CliError::Input)?
    };
    serde_json::from_str(&json).map_err(CliError::TestCommands)
}

struct Client {
    address: SocketAddr,
    token: String,
}

fn main() {
    let mut cli = Cli::parse();
    // Bare `nova` in a terminal opens chat, as other coding CLIs do. Scripts and pipes
    // keep the previous behaviour (start the background service).
    let wants_chat = cli.prompt.is_some() || cli.resume.is_some() || cli.continue_last;
    if cli.command.is_none() && cli.print.is_none() && (wants_chat || interactive_terminal()) {
        cli.command = Some(Command::Chat {
            resume: cli.resume.clone(),
            continue_last: cli.continue_last,
        });
    }
    if cli.dangerously_skip_permissions && cli.permission_mode.is_none() {
        cli.permission_mode = Some("trusted".into());
    }
    if cli.print.is_some() || matches!(cli.command, Some(Command::Chat { .. })) {
        let result = cli
            .daemon_dir
            .clone()
            .map(Ok)
            .unwrap_or_else(default_data_dir)
            .map_err(|e| e.to_string())
            .and_then(|data_dir| {
                let args = chat::SessionArgs {
                    permission_mode: cli.permission_mode.clone(),
                    model: cli.model.clone(),
                    max_turns: cli.max_turns,
                    allowed_tools: cli.allowed_tools.clone(),
                    disallowed_tools: cli.disallowed_tools.clone(),
                    append_system: cli.append_system_prompt.clone(),
                    team: cli.team.clone(),
                };
                match (&cli.print, cli.command) {
                    (Some(flag_prompt), _) => {
                        let prompt = match (flag_prompt.as_str(), &cli.prompt) {
                            ("-", Some(positional)) => positional.as_str(),
                            _ => flag_prompt.as_str(),
                        };
                        let resume = match (cli.resume.clone(), cli.continue_last) {
                            (Some(id), _) if !id.is_empty() => Some(id),
                            (Some(_), _) => {
                                return Err("-p needs an explicit session id for --resume".into());
                            }
                            (None, true) => chat::latest_for_cwd(&data_dir),
                            (None, false) => None,
                        };
                        chat::print(&data_dir, prompt, args, cli.output_format, resume)
                    }
                    (
                        None,
                        Some(Command::Chat {
                            resume,
                            continue_last,
                        }),
                    ) => chat::chat(&data_dir, args, resume, continue_last, cli.prompt.clone())
                        .map(|m| (m, false)),
                    _ => unreachable!("guarded above"),
                }
            });
        match result {
            Ok((body, failed)) => {
                if !body.is_empty() {
                    println!("{body}");
                }
                if failed {
                    std::process::exit(1);
                }
            }
            Err(error) => {
                eprintln!("nova: {error}");
                std::process::exit(1);
            }
        }
        return;
    }
    if matches!(cli.command, Some(Command::Serve)) {
        let result = cli
            .daemon_dir
            .map(Ok)
            .unwrap_or_else(default_data_dir)
            .and_then(|directory| {
                let runtime =
                    tokio::runtime::Runtime::new().map_err(|e| CliError::Startup(e.to_string()))?;
                runtime.block_on(async {
                    let daemon =
                        harness_daemon::start(directory, harness_daemon::loopback_ephemeral())
                            .await
                            .map_err(|e| CliError::Startup(e.to_string()))?;
                    daemon.run_until_shutdown().await;
                    Ok(())
                })
            });
        if let Err(error) = result {
            eprintln!("nova: {error}");
            std::process::exit(1);
        }
        return;
    }
    match execute(cli) {
        Ok(body) => println!("{body}"),
        Err(error) => {
            eprintln!("nova: {error}");
            std::process::exit(1);
        }
    }
}

fn execute(cli: Cli) -> Result<String, CliError> {
    let data_dir = cli.daemon_dir.map(Ok).unwrap_or_else(default_data_dir)?;
    let command = cli.command.unwrap_or(Command::Start);
    if let Command::Ui { print_path } = command {
        return ui::launch(&data_dir, print_path);
    }
    if matches!(command, Command::DesktopRequest) {
        return desktop::request(&data_dir);
    }
    if matches!(command, Command::Start) {
        return startup::start(&data_dir, cli.json);
    }
    if matches!(command, Command::Stop) {
        return startup::stop(&data_dir, cli.json);
    }
    let command = match command {
        Command::Providers { command } => {
            return providers::providers(&data_dir, command).map_err(CliError::Startup);
        }
        Command::Routes { command } => {
            return providers::routes(&data_dir, command).map_err(CliError::Startup);
        }
        Command::Models { command } => {
            return providers::models(&data_dir, command).map_err(CliError::Startup);
        }
        Command::Search { command } => {
            return providers::search(&data_dir, command).map_err(CliError::Startup);
        }
        Command::Profile { command } => {
            return providers::profile(&data_dir, command).map_err(CliError::Startup);
        }
        Command::Config { command } => {
            return settings::config(&data_dir, command, cli.json).map_err(CliError::Startup);
        }
        Command::Budget { command } => {
            return settings::budget(&data_dir, command, cli.json).map_err(CliError::Startup);
        }
        other => other,
    };
    let client = Client::from_data_dir(&data_dir)?;
    let response = match command {
        Command::Ui { .. }
        | Command::DesktopRequest
        | Command::Routes { .. }
        | Command::Providers { .. }
        | Command::Models { .. }
        | Command::Search { .. }
        | Command::Profile { .. }
        | Command::Config { .. }
        | Command::Budget { .. }
        | Command::Start
        | Command::Stop
        | Command::Chat { .. }
        | Command::Serve => {
            unreachable!("lifecycle handled before API commands")
        }
        Command::Approvals { run_id } => {
            client.request("GET", &format!("/v1/approvals?run_id={run_id}"), None)?
        }
        Command::Agents { command } => match command {
            AgentsCommand::List { run_id } => {
                client.request("GET", &format!("/v1/runs/{run_id}/agents"), None)?
            }
            AgentsCommand::Show { run_id, agent_id } => client.request(
                "GET",
                &format!(
                    "/v1/runs/{run_id}/agents?agent_id={}",
                    percent_encode(&agent_id)
                ),
                None,
            )?,
        },
        Command::Decision {
            approval_id,
            revision,
            approve,
        } => client.request(
            "POST",
            &format!("/v1/approvals/{approval_id}/decision"),
            Some(serde_json::json!({"revision":revision,"approved":approve})),
        )?,
        Command::Execute {
            run_id,
            test_commands,
            concurrency,
            live,
            committed_snapshot,
            run_cap,
            daily_cap,
        } => {
            let commands = parse_test_commands(&test_commands)?;
            let run_cap = run_cap
                .map(settings::microdollars)
                .transpose()
                .map_err(CliError::Startup)?;
            let daily_cap = daily_cap
                .map(settings::microdollars)
                .transpose()
                .map_err(CliError::Startup)?;
            client.request("POST", &format!("/v1/runs/{run_id}/execute"), Some(serde_json::json!({"allowed_test_commands":commands, "concurrency":concurrency,"live":live,"run_cap_microdollars":run_cap,"daily_cap_microdollars":daily_cap,"committed_snapshot":committed_snapshot})))?
        }
        Command::Init {
            repo,
            name,
            trust_local,
        } => client.request(
            "POST",
            "/v1/projects",
            Some(serde_json::json!({"name": name, "repo_path": repo, "trusted_local":trust_local})),
        )?,
        Command::Goal { project_id, goal } => client.request(
            "POST",
            "/v1/goals",
            Some(serde_json::json!({"project_id": project_id, "goal": goal})),
        )?,
        Command::GoalStatus { run_id } => {
            client.request("GET", &format!("/v1/goals/{run_id}"), None)?
        }
        Command::Plan { run_id, file } => {
            let plan = std::fs::read_to_string(file).map_err(CliError::Input)?;
            let plan: serde_json::Value =
                serde_json::from_str(&plan).map_err(CliError::DiscoveryJson)?;
            client.request(
                "POST",
                "/v1/plans",
                Some(serde_json::json!({"run_id": run_id, "plan": plan})),
            )?
        }
        Command::Approve { run_id, version } => client.request(
            "POST",
            &format!("/v1/plans/{run_id}/{version}/approve"),
            None,
        )?,
        Command::Run { project_id } => client.request(
            "POST",
            "/v1/runs",
            Some(serde_json::json!({"project_id": project_id})),
        )?,
        Command::Status { run_id } => client.request("GET", &format!("/v1/runs/{run_id}"), None)?,
        Command::Task { run_id } => {
            client.request("GET", &format!("/v1/runs/{run_id}/tasks"), None)?
        }
        Command::Priority {
            run_id,
            task_id,
            revision,
            manual_priority,
        } => client.request(
            "PATCH",
            &format!("/v1/tasks/{run_id}/{task_id}/priority"),
            Some(serde_json::json!({
                "revision": revision,
                "manual_priority": manual_priority,
            })),
        )?,
        Command::Pause { run_id } => {
            client.request("POST", &format!("/v1/runs/{run_id}/pause"), None)?
        }
        Command::Cancel { run_id } => {
            client.request("POST", &format!("/v1/runs/{run_id}/cancel"), None)?
        }
        Command::Resume { run_id } => {
            client.request("POST", &format!("/v1/runs/{run_id}/resume"), None)?
        }
        Command::Logs {
            run_id,
            after,
            limit,
        } => client.request(
            "GET",
            &format!("/v1/events?run_id={run_id}&after={after}&limit={limit}"),
            None,
        )?,
    };
    if cli.json {
        return Ok(response);
    }
    let value: serde_json::Value =
        serde_json::from_str(&response).map_err(CliError::DiscoveryJson)?;
    serde_json::to_string_pretty(&value).map_err(CliError::DiscoveryJson)
}

impl Client {
    fn from_data_dir(data_dir: &std::path::Path) -> Result<Self, CliError> {
        let metadata =
            std::fs::read_to_string(data_dir.join("daemon.json")).map_err(CliError::Discovery)?;
        let metadata: serde_json::Value =
            serde_json::from_str(&metadata).map_err(CliError::DiscoveryJson)?;
        let port = metadata
            .get("port")
            .and_then(serde_json::Value::as_u64)
            .and_then(|port| u16::try_from(port).ok())
            .ok_or_else(|| CliError::Protocol("missing daemon port".into()))?;
        let token =
            std::fs::read_to_string(data_dir.join("daemon.token")).map_err(CliError::Token)?;
        let token = token.trim().to_owned();
        if token.len() != 64 || !token.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(CliError::InvalidToken);
        }
        Ok(Self {
            address: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
            token,
        })
    }

    fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<serde_json::Value>,
    ) -> Result<String, CliError> {
        self.request_with_timeout(method, path, body, std::time::Duration::from_secs(30))
    }
    fn request_with_timeout(
        &self,
        method: &str,
        path: &str,
        body: Option<serde_json::Value>,
        timeout: std::time::Duration,
    ) -> Result<String, CliError> {
        let body = body.map(|body| body.to_string()).unwrap_or_default();
        let mut stream =
            TcpStream::connect_timeout(&self.address, std::time::Duration::from_secs(1))
                .map_err(CliError::Connect)?;
        stream
            .set_read_timeout(Some(timeout))
            .map_err(CliError::Connect)?;
        stream
            .set_write_timeout(Some(timeout))
            .map_err(CliError::Connect)?;
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: localhost:{}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            self.address.port(),
            self.token,
            body.len()
        );
        stream
            .write_all(request.as_bytes())
            .map_err(CliError::Connect)?;
        let mut response = String::new();
        stream
            .read_to_string(&mut response)
            .map_err(CliError::Connect)?;
        let (head, body) = response
            .split_once("\r\n\r\n")
            .ok_or_else(|| CliError::Protocol("response lacks headers".into()))?;
        let status = head
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .ok_or_else(|| CliError::Protocol("response lacks status".into()))?;
        if !status.starts_with('2') {
            let message = serde_json::from_str::<serde_json::Value>(body)
                .ok()
                .and_then(|value| value["message"].as_str().map(str::to_owned))
                .unwrap_or_else(|| format!("HTTP {status}"));
            return Err(CliError::Rejected(message));
        }
        Ok(body.to_owned())
    }
}

fn interactive_terminal() -> bool {
    use std::io::IsTerminal;
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

fn default_data_dir() -> Result<PathBuf, CliError> {
    harness_daemon::default_data_dir().map_err(|e| CliError::Startup(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn test_commands_accept_inline_json_or_a_file() {
        let expected = vec![vec!["python3".to_string(), "-c".into(), "print(1)".into()]];
        assert_eq!(
            parse_test_commands(r#" [["python3","-c","print(1)"]]"#).unwrap(),
            expected
        );
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("tests.json");
        std::fs::write(&file, r#"[["python3","-c","print(1)"]]"#).unwrap();
        assert_eq!(
            parse_test_commands(file.to_str().unwrap()).unwrap(),
            expected
        );
        assert!(matches!(
            parse_test_commands("[not json"),
            Err(CliError::TestCommands(_))
        ));
        assert!(matches!(
            parse_test_commands("/no/such/tests.json"),
            Err(CliError::Input(_))
        ));
    }

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn help_mentions_workflows() {
        let help = Cli::command().render_help().to_string();
        assert!(help.contains("init"));
        assert!(help.contains("priority"));
        assert!(help.contains("logs"));
    }
}
