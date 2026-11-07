//! `nova chat` (interactive) and `nova -p` (headless) on top of
//! `harness_runtime::chat` (HANDOVER_V3 CC-16).

use harness_core::permissions::PermissionMode;
use harness_runtime::chat::{Approval, ChatOptions, ChatSession, ChatUi, DEFAULT_MAX_TURNS};
use serde_json::{Value, json};
use std::{
    io::{BufRead, IsTerminal, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use tokio::sync::watch;

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum OutputFormat {
    Text,
    Json,
    StreamJson,
}

pub struct SessionArgs {
    pub permission_mode: Option<String>,
    pub model: Option<String>,
    pub max_turns: Option<u32>,
}

fn parse_mode(mode: Option<&str>) -> Result<Option<PermissionMode>, String> {
    mode.map(|m| {
        serde_json::from_value(Value::String(m.to_owned())).map_err(|_| {
            format!("unknown permission mode {m:?}; use default, acceptEdits, plan or trusted")
        })
    })
    .transpose()
}

/// The repository containing the current directory, or the directory itself.
fn project_root() -> Result<PathBuf, String> {
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    let top = std::process::Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(&cwd)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| PathBuf::from(String::from_utf8_lossy(&o.stdout).trim()));
    top.unwrap_or(cwd).canonicalize().map_err(|e| e.to_string())
}

fn options(data_dir: &Path, args: &SessionArgs, interactive: bool) -> Result<ChatOptions, String> {
    Ok(ChatOptions {
        data_dir: data_dir.to_path_buf(),
        root: project_root()?,
        mode: parse_mode(args.permission_mode.as_deref())?,
        model: args.model.clone(),
        interactive,
        max_turns: args.max_turns.unwrap_or(DEFAULT_MAX_TURNS),
    })
}

struct Style {
    color: bool,
}
impl Style {
    fn paint(&self, code: &str, text: &str) -> String {
        if self.color {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_owned()
        }
    }
}

struct TerminalUi {
    style: Style,
    todos: Value,
}

impl ChatUi for TerminalUi {
    fn assistant_text(&mut self, text: &str) {
        println!("\n{}", text.trim_end());
    }
    fn tool_call(&mut self, name: &str, summary: &str) {
        println!(
            "{} {}",
            self.style.paint("32", "●"),
            self.style.paint("1", &format!("{name}({summary})"))
        );
    }
    fn tool_result(&mut self, ok: bool, summary: &str) {
        let line = format!("  ⎿  {summary}");
        println!("{}", self.style.paint(if ok { "2" } else { "31" }, &line));
    }
    fn todos(&mut self, todos: &Value) {
        self.todos = todos.clone();
        print_todos(&self.style, todos);
    }
    fn ask(&mut self, question: &str) -> Approval {
        loop {
            print!(
                "{} {question} [y]es / [n]o / [a]lways: ",
                self.style.paint("33", "?")
            );
            let _ = std::io::stdout().flush();
            let mut answer = String::new();
            if std::io::stdin().lock().read_line(&mut answer).unwrap_or(0) == 0 {
                return Approval::No;
            }
            match answer.trim().to_ascii_lowercase().as_str() {
                "y" | "yes" => return Approval::Yes,
                "a" | "always" => return Approval::Always,
                "n" | "no" | "" => return Approval::No,
                _ => continue,
            }
        }
    }
}

fn print_todos(style: &Style, todos: &Value) {
    let Some(items) = todos["todos"].as_array() else {
        println!("No todos.");
        return;
    };
    for item in items {
        let (mark, code) = match item["status"].as_str() {
            Some("completed") => ("[x]", "2"),
            Some("in_progress") => ("[~]", "1"),
            _ => ("[ ]", "0"),
        };
        println!(
            "  {}",
            style.paint(
                code,
                &format!("{mark} {}", item["content"].as_str().unwrap_or(""))
            )
        );
    }
}

/// Ctrl-C cancels the running turn; with no turn running it exits.
struct Interrupts {
    running: Arc<Mutex<Option<watch::Sender<bool>>>>,
}
impl Interrupts {
    fn install(runtime: &tokio::runtime::Runtime) -> Self {
        let running: Arc<Mutex<Option<watch::Sender<bool>>>> = Arc::default();
        let shared = running.clone();
        runtime.spawn(async move {
            loop {
                if tokio::signal::ctrl_c().await.is_err() {
                    return;
                }
                let guard = shared.lock().unwrap_or_else(|e| e.into_inner());
                match guard.as_ref() {
                    Some(tx) => {
                        let _ = tx.send(true);
                        eprintln!("\n[interrupting…]");
                    }
                    None => {
                        println!();
                        std::process::exit(130);
                    }
                }
            }
        });
        Self { running }
    }
    fn begin(&self) -> watch::Receiver<bool> {
        let (tx, rx) = watch::channel(false);
        *self.running.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx);
        rx
    }
    fn end(&self) {
        *self.running.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

const HELP: &str = "Commands:
  /help              show this help
  /exit, /quit       leave (Ctrl-D also works)
  /clear             start a new conversation
  /compact           summarise older history to free context
  /cost              spend so far in this session
  /model             show the model
  /mode [MODE]       show or set permissions: default, acceptEdits, plan, trusted
  /todos             show the current todo list
Ctrl-C interrupts a running turn. Resume later with `nova chat --continue` or
`nova chat --resume <session-id>`.";

/// `nova chat`: an interactive session in the current repository.
pub fn chat(
    data_dir: &Path,
    args: SessionArgs,
    resume: Option<String>,
    continue_last: bool,
) -> Result<String, String> {
    let runtime = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    let options = options(data_dir, &args, true)?;
    let resume = match (resume, continue_last) {
        (Some(id), _) => Some(id),
        (None, true) => Some(
            harness_runtime::chat::latest_session(data_dir, &options.root)
                .ok_or("no saved session for this repository")?,
        ),
        (None, false) => None,
    };
    let mut session = ChatSession::open(options, resume.as_deref())?;
    let style = Style {
        color: std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none(),
    };
    let interrupts = Interrupts::install(&runtime);
    println!(
        "{} {}\n{}",
        style.paint("1", "Nova chat"),
        style.paint(
            "2",
            &format!(
                "· {} · model {} · permissions {}",
                session.root.display(),
                session.model_name(),
                mode_name(session.mode)
            )
        ),
        style.paint("2", "Type a message, /help for commands, Ctrl-D to exit."),
    );
    if resume.is_some() {
        println!(
            "{}",
            style.paint(
                "2",
                &format!(
                    "Resumed session {} ({} messages).",
                    session.id,
                    session.transcript_len()
                )
            )
        );
    }
    let mut ui = TerminalUi {
        style,
        todos: Value::Null,
    };
    let stdin = std::io::stdin();
    loop {
        print!("\n{} ", ui.style.paint("36", ">"));
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        if stdin
            .lock()
            .read_line(&mut line)
            .map_err(|e| e.to_string())?
            == 0
        {
            println!();
            break;
        }
        let message = line.trim();
        if message.is_empty() {
            continue;
        }
        if let Some(command) = message.strip_prefix('/') {
            let (name, rest) = command.split_once(' ').unwrap_or((command, ""));
            match name {
                "exit" | "quit" => break,
                "help" => println!("{HELP}"),
                "clear" => {
                    let options = self::options(data_dir, &args, true)?;
                    let mode = session.mode;
                    session = ChatSession::open(options, None)?;
                    session.mode = mode;
                    ui.todos = Value::Null;
                    println!("Started a new conversation.");
                }
                "compact" => match runtime.block_on(session.compact()) {
                    Ok(note) => println!("{note}"),
                    Err(e) => println!("compaction skipped: {e}"),
                },
                "cost" => {
                    let (usd, output) = session.cost();
                    println!("${usd:.4} · {output} output tokens");
                }
                "model" => println!("{}", session.model_name()),
                "mode" if rest.trim().is_empty() => println!("{}", mode_name(session.mode)),
                "mode" => match parse_mode(Some(rest.trim())) {
                    Ok(Some(mode)) => {
                        session.mode = mode;
                        println!("permissions: {}", mode_name(mode));
                    }
                    Ok(None) => {}
                    Err(e) => println!("{e}"),
                },
                "todos" => print_todos(&ui.style, &ui.todos),
                _ => println!("Unknown command /{name}. Try /help."),
            }
            continue;
        }
        let cancel = interrupts.begin();
        let result = runtime.block_on(session.send(message, &mut ui, cancel));
        interrupts.end();
        match result {
            Ok(summary) if summary.interrupted => {
                println!(
                    "{}",
                    ui.style
                        .paint("33", "Interrupted. What should I do instead?")
                );
            }
            Ok(_) => {}
            Err(e) => println!("{}", ui.style.paint("31", &format!("Error: {e}"))),
        }
    }
    Ok(format!(
        "Session {} saved. Resume with `nova chat --resume {}`.",
        session.id, session.id
    ))
}

fn mode_name(mode: PermissionMode) -> String {
    serde_json::to_value(mode)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| format!("{mode:?}"))
}

/// Records events for `--output-format json|stream-json`; never prompts.
struct HeadlessUi {
    stream: bool,
    events: Vec<Value>,
}
impl HeadlessUi {
    fn emit(&mut self, event: Value) {
        if self.stream {
            println!("{event}");
        }
        self.events.push(event);
    }
}
impl ChatUi for HeadlessUi {
    fn assistant_text(&mut self, text: &str) {
        self.emit(json!({"type":"assistant","text":text}));
    }
    fn tool_call(&mut self, name: &str, summary: &str) {
        self.emit(json!({"type":"tool_use","name":name,"summary":summary}));
    }
    fn tool_result(&mut self, ok: bool, summary: &str) {
        self.emit(json!({"type":"tool_result","ok":ok,"summary":summary}));
    }
    fn todos(&mut self, todos: &Value) {
        self.emit(json!({"type":"todos","todos":todos["todos"]}));
    }
    fn ask(&mut self, _question: &str) -> Approval {
        Approval::No
    }
}

/// `nova -p "<prompt>"`: one non-interactive turn; prints the result.
pub fn print(
    data_dir: &Path,
    prompt: &str,
    args: SessionArgs,
    format: OutputFormat,
    resume: Option<String>,
) -> Result<(String, bool), String> {
    let prompt = if prompt == "-" {
        let mut text = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut text)
            .map_err(|e| e.to_string())?;
        text
    } else {
        prompt.to_owned()
    };
    if prompt.trim().is_empty() {
        return Err("the prompt is empty".into());
    }
    let runtime = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    let mut session = ChatSession::open(options(data_dir, &args, false)?, resume.as_deref())?;
    let interrupts = Interrupts::install(&runtime);
    let mut ui = HeadlessUi {
        stream: format == OutputFormat::StreamJson,
        events: Vec::new(),
    };
    let cancel = interrupts.begin();
    let result = runtime.block_on(session.send(&prompt, &mut ui, cancel));
    interrupts.end();
    let (usd, output) = session.cost();
    let (text, error, turns) = match &result {
        Ok(summary) if summary.interrupted => {
            (String::new(), Some("interrupted".to_owned()), summary.turns)
        }
        Ok(summary) => (summary.text.clone(), None, summary.turns),
        Err(e) => (String::new(), Some(e.clone()), 0),
    };
    let report = json!({
        "type": "result",
        "session_id": session.id,
        "result": text,
        "is_error": error.is_some(),
        "error": error,
        "num_turns": turns,
        "cost_usd": usd,
        "output_tokens": output,
    });
    let body = match format {
        OutputFormat::Text => match &error {
            None => text,
            Some(e) => return Err(e.clone()),
        },
        OutputFormat::Json | OutputFormat::StreamJson => report.to_string(),
    };
    Ok((body, error.is_some()))
}
