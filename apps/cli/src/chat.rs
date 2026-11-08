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
        // The Browser tool appears only when Ego Lite's `ego-browser` is installed.
        browser: harness_runtime::browser::find(),
    })
}

#[derive(Clone, Copy)]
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

const SPINNER: [&str; 6] = ["✻", "✶", "✷", "✸", "✹", "✺"];

/// Terminal state shared by the UI callbacks, the streaming sink and the status line.
struct Screen {
    style: Style,
    /// Animate a status line (only on a terminal).
    live: bool,
    busy: bool,
    label: String,
    started: std::time::Instant,
    status_drawn: bool,
    /// Reply text is being written as it streams.
    streaming: bool,
    /// This model turn's text already streamed (do not print it again).
    streamed_turn: bool,
    frame: usize,
    todos: Value,
    /// Tool calls of the current model turn not yet started: (header line, short label).
    queued: std::collections::VecDeque<(String, String)>,
    /// Header of the running call, printed but not yet followed by its result.
    running: bool,
}

impl Screen {
    fn clear_status(&mut self) {
        if self.status_drawn {
            print!("\r\x1b[2K");
            self.status_drawn = false;
        }
    }
    fn end_stream(&mut self) {
        self.clear_status();
        if self.streaming {
            println!();
            self.streaming = false;
        }
    }
    /// Print whole lines, ending any streamed text first.
    fn line(&mut self, text: &str) {
        self.end_stream();
        println!("{text}");
        let _ = std::io::stdout().flush();
    }
    fn delta(&mut self, text: &str) {
        self.clear_status();
        if !self.streaming {
            println!();
            self.streaming = true;
            self.streamed_turn = true;
        }
        print!("{text}");
        let _ = std::io::stdout().flush();
    }
    /// What the agent is doing now: the in-progress todo when there is one.
    fn task_label(&self, fallback: &str) -> String {
        let items = self.todos["todos"].as_array();
        let current = items.and_then(|items| {
            items
                .iter()
                .find(|t| t["status"] == "in_progress")
                .and_then(|t| t["activeForm"].as_str().or(t["content"].as_str()))
        });
        let progress = items
            .filter(|items| items.len() > 1)
            .map(|items| {
                let done = items.iter().filter(|t| t["status"] == "completed").count();
                format!(" · {done}/{} tasks", items.len())
            })
            .unwrap_or_default();
        format!("{}{progress}", current.unwrap_or(fallback))
    }
    fn status_text(&mut self) -> String {
        self.frame = (self.frame + 1) % SPINNER.len();
        let secs = self.started.elapsed().as_secs();
        format!(
            "{} {}",
            self.style
                .paint("33", &format!("{} {}…", SPINNER[self.frame], self.label)),
            self.style
                .paint("2", &format!("({secs}s · ctrl-c to interrupt)"))
        )
    }
    fn draw_status(&mut self) {
        if !self.live || !self.busy || self.streaming {
            return;
        }
        let text = self.status_text();
        print!("\r\x1b[2K{text}");
        let _ = std::io::stdout().flush();
        self.status_drawn = true;
    }
}

struct TerminalUi {
    screen: Arc<Mutex<Screen>>,
    style: Style,
}

impl TerminalUi {
    fn new(style: Style, live: bool) -> Self {
        let screen = Arc::new(Mutex::new(Screen {
            style,
            live,
            busy: false,
            label: String::new(),
            started: std::time::Instant::now(),
            status_drawn: false,
            streaming: false,
            streamed_turn: false,
            frame: 0,
            todos: Value::Null,
            queued: Default::default(),
            running: false,
        }));
        if live {
            let weak = Arc::downgrade(&screen);
            std::thread::spawn(move || {
                while let Some(screen) = weak.upgrade() {
                    screen
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .draw_status();
                    drop(screen);
                    std::thread::sleep(std::time::Duration::from_millis(120));
                }
            });
        }
        Self { screen, style }
    }
    fn screen(&self) -> std::sync::MutexGuard<'_, Screen> {
        self.screen.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn begin(&self) {
        let mut screen = self.screen();
        screen.busy = true;
        screen.started = std::time::Instant::now();
        screen.label = screen.task_label("Thinking");
    }
    fn end(&self) {
        let mut screen = self.screen();
        screen.busy = false;
        screen.end_stream();
    }
    fn todos(&self) -> Value {
        self.screen().todos.clone()
    }
}

impl ChatUi for TerminalUi {
    fn delta_sink(&self) -> Option<harness_runtime::live::DeltaSink> {
        let screen = self.screen.clone();
        Some(Arc::new(move |text: &str| {
            screen.lock().unwrap_or_else(|e| e.into_inner()).delta(text);
        }))
    }
    fn model_turn(&mut self) {
        let mut screen = self.screen();
        screen.streamed_turn = false;
        screen.queued.clear();
        screen.running = false;
        screen.label = screen.task_label("Thinking");
    }
    fn assistant_text(&mut self, text: &str) {
        let mut screen = self.screen();
        if screen.streamed_turn {
            // Already on screen as it streamed; just finish the line.
            screen.end_stream();
        } else {
            screen.line(&format!("\n{}", text.trim_end()));
        }
    }
    fn tool_call(&mut self, name: &str, summary: &str) {
        if name == "TodoWrite" {
            return; // Shown as the "Update Todos" checklist instead.
        }
        let line = format!(
            "{} {}",
            self.style.paint("32", "●"),
            self.style.paint("1", &format!("{name}({summary})"))
        );
        let mut screen = self.screen();
        // Each call is printed when it runs, with its result right below it.
        screen.queued.push_back((line, format!("{name} {summary}")));
        let waiting = screen.queued.len();
        if waiting > 1 {
            let fallback = format!("Preparing {waiting} tool calls");
            screen.label = screen.task_label(&fallback);
        }
    }
    fn tool_started(&mut self, name: &str, summary: &str) {
        let mut screen = self.screen();
        let verb = match name {
            "Read" => "Reading",
            "Glob" | "Grep" => "Searching",
            "Edit" | "MultiEdit" | "Write" => "Editing",
            "Bash" => "Running",
            _ => "Working",
        };
        let short: String = summary.chars().take(60).collect();
        if let Some((line, _)) = screen.queued.pop_front() {
            screen.line(&line);
            screen.running = true;
        }
        let more = match screen.queued.len() {
            0 => String::new(),
            n => format!(" (+{n} more)"),
        };
        let fallback = format!("{verb} {short}").trim_end().to_owned() + &more;
        screen.label = screen.task_label(&fallback);
    }
    fn tool_result(&mut self, ok: bool, summary: &str) {
        let line = self
            .style
            .paint(if ok { "2" } else { "31" }, &format!("  ⎿  {summary}"));
        let mut screen = self.screen();
        if !screen.running
            && let Some((header, _)) = screen.queued.pop_front()
        {
            // Refused before it started (bad input or permission): still pair it up.
            screen.line(&header);
        }
        screen.running = false;
        screen.line(&line);
    }
    fn todos(&mut self, todos: &Value) {
        let mut screen = self.screen();
        screen.todos = todos.clone();
        screen.label = screen.task_label("Thinking");
        let text = render_todos(&self.style, todos);
        screen.line(&text);
    }
    fn ask(&mut self, question: &str) -> Approval {
        {
            let mut screen = self.screen();
            screen.busy = false;
            screen.end_stream();
        }
        let answer = loop {
            print!(
                "{} {question} [y]es / [n]o / [a]lways: ",
                self.style.paint("33", "?")
            );
            let _ = std::io::stdout().flush();
            let mut answer = String::new();
            if std::io::stdin().lock().read_line(&mut answer).unwrap_or(0) == 0 {
                break Approval::No;
            }
            match answer.trim().to_ascii_lowercase().as_str() {
                "y" | "yes" => break Approval::Yes,
                "a" | "always" => break Approval::Always,
                "n" | "no" | "" => break Approval::No,
                _ => continue,
            }
        };
        self.screen().busy = true;
        answer
    }
}

/// Claude-style task list: ☒ done, ◼ in progress (highlighted), ☐ pending.
fn render_todos(style: &Style, todos: &Value) -> String {
    let Some(items) = todos["todos"].as_array().filter(|i| !i.is_empty()) else {
        return "No todos.".into();
    };
    let mut lines = vec![format!(
        "{} {}",
        style.paint("32", "●"),
        style.paint("1", "Update Todos")
    )];
    for (index, item) in items.iter().enumerate() {
        let content = item["content"].as_str().unwrap_or("");
        let gutter = if index == 0 { "  ⎿  " } else { "     " };
        let line = match item["status"].as_str() {
            Some("completed") => style.paint("2;9", &format!("☒ {content}")),
            Some("in_progress") => style.paint("1;36", &format!("◼ {content}")),
            _ => format!("☐ {content}"),
        };
        lines.push(format!("{gutter}{line}"));
    }
    lines.join("\n")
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
    let mut session = ChatSession::open(options, resume.as_deref()).map_err(setup_hint)?;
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
    let mut ui = TerminalUi::new(style, std::io::stdout().is_terminal());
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
                    ui.screen().todos = Value::Null;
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
                "todos" => println!("{}", render_todos(&ui.style, &ui.todos())),
                _ => println!("Unknown command /{name}. Try /help."),
            }
            continue;
        }
        let cancel = interrupts.begin();
        ui.begin();
        let result = runtime.block_on(session.send(message, &mut ui, cancel));
        ui.end();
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
    if session.transcript_len() == 0 {
        return Ok(String::new());
    }
    Ok(format!(
        "Session {} saved. Resume with `nova chat --resume {}` or `nova chat -c`.",
        session.id, session.id
    ))
}

/// Turn first-run configuration errors into the command that fixes them.
fn setup_hint(error: String) -> String {
    let lower = error.to_ascii_lowercase();
    if lower.contains("not connected")
        || lower.contains("no model")
        || lower.contains("unknown model")
        || lower.contains("not found in registry")
        || lower.contains("credential")
    {
        format!(
            "{error}\n\nConnect a model provider first, for example:\n  nova providers add anthropic\n  \
             nova providers add openai\nthen run `nova` again."
        )
    } else {
        error
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn todos() -> Value {
        json!({"todos":[
            {"content":"Read the parser","activeForm":"Reading the parser","status":"completed"},
            {"content":"Fix the bug","activeForm":"Fixing the bug","status":"in_progress"},
            {"content":"Run the tests","activeForm":"Running the tests","status":"pending"}]})
    }

    #[test]
    fn todo_list_renders_like_a_checklist() {
        let text = render_todos(&Style { color: false }, &todos());
        assert_eq!(
            text,
            "● Update Todos\n  ⎿  ☒ Read the parser\n     ◼ Fix the bug\n     ☐ Run the tests"
        );
        assert_eq!(
            render_todos(&Style { color: false }, &Value::Null),
            "No todos."
        );
    }

    #[test]
    fn status_line_shows_the_current_task_and_progress() {
        let ui = TerminalUi::new(Style { color: false }, false);
        assert_eq!(ui.screen().task_label("Thinking"), "Thinking");
        ui.screen().todos = todos();
        assert_eq!(
            ui.screen().task_label("Thinking"),
            "Fixing the bug · 1/3 tasks"
        );
        let mut ui = ui;
        ui.tool_started("Bash", "cargo test");
        assert_eq!(ui.screen().label, "Fixing the bug · 1/3 tasks");
        ui.screen().todos = Value::Null;
        ui.tool_started("Bash", "cargo test");
        assert_eq!(ui.screen().label, "Running cargo test");
        let status = ui.screen().status_text();
        assert!(status.contains("Running cargo test…") && status.contains("ctrl-c to interrupt"));
    }

    #[test]
    fn parallel_calls_are_announced_when_they_run() {
        let mut ui = TerminalUi::new(Style { color: false }, false);
        ui.model_turn();
        ui.tool_call("Bash", "git status");
        ui.tool_call("Read", "README.md");
        ui.tool_call("TodoWrite", "2 items");
        assert_eq!(
            ui.screen().queued.len(),
            2,
            "TodoWrite renders as its checklist"
        );
        assert_eq!(ui.screen().label, "Preparing 2 tool calls");
        ui.tool_started("Bash", "git status");
        assert_eq!(ui.screen().label, "Running git status (+1 more)");
        ui.tool_result(true, "exit code 0");
        ui.tool_result(false, "permission_denied");
        assert!(
            ui.screen().queued.is_empty(),
            "a refused call is still paired with its result"
        );
    }

    #[test]
    fn streamed_text_is_not_printed_twice() {
        let mut ui = TerminalUi::new(Style { color: false }, false);
        ui.model_turn();
        let sink = ui.delta_sink().unwrap();
        sink("Hello ");
        sink("world");
        assert!(ui.screen().streamed_turn && ui.screen().streaming);
        ui.assistant_text("Hello world");
        assert!(
            !ui.screen().streaming,
            "the streamed line is closed, not repeated"
        );
        ui.model_turn();
        assert!(!ui.screen().streamed_turn, "the next turn starts fresh");
    }
}
