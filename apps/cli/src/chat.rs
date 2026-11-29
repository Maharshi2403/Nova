//! `nova chat` (interactive) and `nova -p` (headless) on top of
//! `harness_runtime::chat` (CC-16).

use crate::{
    editor::{Editor, Input},
    term::{Keys, RawMode, SharedKeys},
};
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
    pub allowed_tools: Vec<String>,
    pub disallowed_tools: Vec<String>,
    pub append_system: Option<String>,
    /// `--team`; interactive sessions without it route the first message.
    pub team: Option<String>,
    /// No full-screen dashboard while agents work.
    pub plain: bool,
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
pub(crate) fn project_root() -> Result<PathBuf, String> {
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

fn options(
    data_dir: &Path,
    args: &SessionArgs,
    interactive: bool,
    project_trusted: bool,
) -> Result<ChatOptions, String> {
    Ok(ChatOptions {
        data_dir: data_dir.to_path_buf(),
        root: project_root()?,
        mode: parse_mode(args.permission_mode.as_deref())?,
        model: args.model.clone(),
        interactive,
        max_turns: args.max_turns.unwrap_or(DEFAULT_MAX_TURNS),
        // The Browser tool appears only when Ego Lite's `ego-browser` is installed.
        browser: harness_runtime::browser::find(),
        home: std::env::var_os("HOME").map(PathBuf::from),
        project_trusted,
        allowed_tools: args.allowed_tools.clone(),
        disallowed_tools: args.disallowed_tools.clone(),
        append_system: args.append_system.clone(),
        team: args.team.clone(),
        // Test-only: lets answer evals fetch pages from a loopback fixture server.
        allow_private_network: std::env::var_os("NOVA_ALLOW_PRIVATE_NETWORK_FOR_TESTS")
            .is_some_and(|v| v == "1"),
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
    /// Streamed text waiting for the end of its line, to render it as markdown.
    pending: String,
    in_code: bool,
}

/// Terminal styling for one line of markdown.
fn render_markdown_line(style: &Style, line: &str, in_code: &mut bool) -> String {
    if !style.color {
        return line.to_owned();
    }
    if line.trim_start().starts_with("```") {
        *in_code = !*in_code;
        return style.paint("2", line);
    }
    if *in_code {
        return style.paint("36", line);
    }
    let trimmed = line.trim_start();
    if trimmed.starts_with('#') && trimmed.trim_start_matches('#').starts_with(' ') {
        return style.paint("1;4", trimmed.trim_start_matches('#').trim_start());
    }
    let indent = &line[..line.len() - trimmed.len()];
    let (bullet, rest) = match trimmed.strip_prefix("- ").or(trimmed.strip_prefix("* ")) {
        Some(rest) => ("• ", rest),
        None => ("", trimmed),
    };
    format!("{indent}{bullet}{}", render_inline(style, rest))
}

/// `**bold**` and `` `code` `` spans; unbalanced markers are left as written.
fn render_inline(style: &Style, text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    loop {
        let bold = rest.find("**");
        let code = rest.find('`');
        let (at, marker, ansi) = match (bold, code) {
            (Some(b), Some(c)) if b < c => (b, "**", "1"),
            (_, Some(c)) => (c, "`", "36"),
            (Some(b), None) => (b, "**", "1"),
            (None, None) => break,
        };
        let after = &rest[at + marker.len()..];
        let Some(end) = after.find(marker).filter(|e| *e > 0) else {
            break;
        };
        out.push_str(&rest[..at]);
        out.push_str(&style.paint(ansi, &after[..end]));
        rest = &after[end + marker.len()..];
    }
    out.push_str(rest);
    out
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
            let rest = std::mem::take(&mut self.pending);
            if !rest.is_empty() {
                print!(
                    "{}",
                    render_markdown_line(&self.style, &rest, &mut self.in_code)
                );
            }
            println!();
            self.streaming = false;
            self.in_code = false;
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
        if !self.style.color {
            print!("{text}");
        } else {
            self.pending.push_str(text);
            while let Some(end) = self.pending.find('\n') {
                let line: String = self.pending.drain(..=end).collect();
                let rendered = render_markdown_line(
                    &self.style,
                    line.trim_end_matches('\n'),
                    &mut self.in_code,
                );
                println!("{rendered}");
            }
        }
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
    /// Keyboard reader when on a terminal; approvals then use a menu.
    keys: Option<SharedKeys>,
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
            pending: String::new(),
            in_code: false,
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
        Self {
            screen,
            style,
            keys: None,
        }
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
            let mut in_code = false;
            let body: Vec<String> = text
                .trim_end()
                .lines()
                .map(|l| render_markdown_line(&self.style, l, &mut in_code))
                .collect();
            screen.line(&format!("\n{}", body.join("\n")));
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
    fn subagent(&mut self, agent: &str, event: &str) {
        let short: String = event.chars().take(100).collect();
        let line = self.style.paint("2", &format!("    ↳ {agent} · {short}"));
        let mut screen = self.screen();
        screen.line(&line);
        screen.label = screen.task_label(&format!("{agent}: {short}"));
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
        // A multi-line question is a diff followed by the question itself.
        let (preview, question) = question.rsplit_once('\n').unwrap_or(("", question));
        for line in preview.lines() {
            let code = match line.as_bytes().first() {
                Some(b'-') => "31",
                Some(b'+') => "32",
                _ => "2",
            };
            println!("{}", self.style.paint(code, line));
        }
        if let Some(keys) = self.keys.clone() {
            let raw = crate::term::RawMode::enable();
            // Keys typed while the agent worked must not answer this.
            while keys
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .next(std::time::Duration::ZERO)
                .is_some()
            {}
            let choice = crate::editor::choose(
                &keys,
                &[question.to_owned()],
                &[
                    "Yes".to_owned(),
                    "Yes, and don't ask again this session".to_owned(),
                    "No".to_owned(),
                ],
            );
            drop(raw);
            self.screen().busy = true;
            return match choice {
                Some(0) => Approval::Yes,
                Some(1) => Approval::Always,
                _ => Approval::No,
            };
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

/// What the lead did in this message, printed to scrollback once the dashboard closes.
fn print_recap(style: &Style, state: &crate::dashboard::State) {
    use crate::dashboard::Kind;
    let mut in_code = false;
    for entry in &state.transcript {
        match entry.kind {
            Kind::Tool => println!(
                "{} {}",
                style.paint("32", "●"),
                style.paint("1", &entry.text)
            ),
            Kind::Ok => println!("{}", style.paint("2", &format!("  ⎿  {}", entry.text))),
            Kind::Err => println!("{}", style.paint("31", &format!("  ⎿  {}", entry.text))),
            Kind::Info => println!("{}", style.paint("2", &entry.text)),
            Kind::Said => {
                println!();
                for line in entry.text.trim_end().lines() {
                    println!("{}", render_markdown_line(style, line, &mut in_code));
                }
            }
        }
    }
    if !state.children().is_empty() {
        println!("\n{}", agents_table(style, state.children()));
    }
}

/// One line per subagent: outcome, identity, effort and what it ended with.
fn agents_table(style: &Style, agents: &[crate::dashboard::AgentView]) -> String {
    use crate::dashboard::{Phase, clock, tokens};
    let done = agents.iter().filter(|a| a.phase == Phase::Done).count();
    let failed = agents.iter().filter(|a| a.phase == Phase::Failed).count();
    let usd: f64 = agents.iter().map(|a| a.est_usd).sum();
    let mut lines = vec![style.paint(
        "1",
        &format!(
            "Agents: {} · {done} done · {failed} failed · ~${usd:.3} est.",
            agents.len()
        ),
    )];
    for agent in agents {
        let (mark, code) = match agent.phase {
            Phase::Done if agent.merge.as_ref().is_some_and(|m| !m.0) => ("⚠", "33"),
            Phase::Done => ("✓", "32"),
            Phase::Failed => ("✗", "31"),
            _ => ("◌", "2"),
        };
        let summary: String = agent.activity.chars().take(70).collect();
        lines.push(format!(
            "  {} {:<16} {}  {}",
            style.paint(code, mark),
            agent.id,
            style.paint(
                "2",
                &format!(
                    "{:<6} {:>3} turns {:>3} tools {:>7} {:>6}",
                    agent.tier,
                    agent.turns,
                    agent.tools,
                    tokens(agent.output_tokens),
                    clock(agent.elapsed())
                )
            ),
            summary
        ));
        if let Some((ok, note)) = &agent.merge {
            lines.push(style.paint(if *ok { "2" } else { "33" }, &format!("      ⎇ {note}")));
        }
    }
    lines.join("\n")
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
    /// Interrupt the running turn from another thread (the dashboard's Ctrl-C).
    fn trigger(&self) -> Arc<dyn Fn() + Send + Sync> {
        let running = self.running.clone();
        Arc::new(move || {
            if let Some(tx) = running.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                let _ = tx.send(true);
            }
        })
    }
}

const HELP: &str = "Commands:
  /help              show this help
  /exit, /quit       leave (Ctrl-D also works)
  /clear             start a new conversation
  /compact           summarise older history to free context
  /cost              spend so far in this session
  /model [ID]        pick a model from every provider, or switch to ID
  /team [NAME]       list teams or switch the team
  /export [FILE]     save the last answer as Markdown
  /resume            pick a saved session of this repository
  /init              write a NOVA.md describing this repository
  /settings          change permissions, rules, review, model, search and more
  /permissions       show and edit the permission mode and rules
  /mode [MODE]       show or set permissions: default, acceptEdits, plan, trusted
  /todos             show the current todo list
  /agents            show the subagents of the last message and their outcome
Custom commands load from .nova/commands, .claude/commands and .claude/skills.
!command runs a shell command; \"# note\" saves a note to project memory.
While agents work, a dashboard shows every agent (--plain or NOVA_PLAIN=1 turns it
off): arrows select, Enter zooms, t hides what agents said, f shows failures only.
Ctrl-C interrupts a running turn. Resume later with `nova chat --continue` or
`nova chat --resume <session-id>`.";

const INIT_PROMPT: &str = "Study this repository and write a concise NOVA.md at its root for \
future agents: how to build, test and lint it, its architecture, and conventions that are not \
obvious from the code. If NOVA.md or CLAUDE.md already exists, improve it instead.";

fn next_mode(mode: PermissionMode) -> PermissionMode {
    match mode {
        PermissionMode::Default => PermissionMode::AcceptEdits,
        PermissionMode::AcceptEdits => PermissionMode::Plan,
        _ => PermissionMode::Default,
    }
}

/// Ask whether this project's hooks and allow rules may apply; remembers a yes.
fn resolve_trust(data_dir: &Path, root: &Path, keys: Option<&SharedKeys>) -> Result<bool, String> {
    use harness_runtime::claude_compat as compat;
    if compat::is_trusted(data_dir, root) {
        return Ok(true);
    }
    let Some(keys) = keys else {
        eprintln!(
            "Note: ignoring this project's hooks, allow rules and permission mode because \
             the folder is not trusted. Run `nova` here interactively to trust it."
        );
        return Ok(false);
    };
    println!("This project's configuration can run commands or widen permissions:");
    for line in compat::trust_request(root).iter().take(30) {
        let line: String = line.chars().take(160).collect();
        println!("  {line}");
    }
    let raw = RawMode::enable();
    let choice = crate::editor::choose(
        keys,
        &[format!("Trust {}?", root.display())],
        &[
            "Yes, apply this configuration".to_owned(),
            "No, keep only its restrictions".to_owned(),
        ],
    );
    drop(raw);
    let trusted = choice == Some(0);
    if trusted {
        compat::remember_trust(data_dir, root)?;
    }
    Ok(trusted)
}

fn pick_session(data_dir: &Path, root: &Path, keys: Option<&SharedKeys>) -> Option<String> {
    let sessions = harness_runtime::chat::list_sessions(data_dir, root);
    let keys = keys?;
    let shown: Vec<_> = sessions.iter().take(9).collect();
    if shown.is_empty() {
        println!("No saved sessions for this repository.");
        return None;
    }
    let labels: Vec<String> = shown
        .iter()
        .map(|(id, _, first)| format!("{}  {first}", &id[..8.min(id.len())]))
        .collect();
    let raw = RawMode::enable();
    let choice = crate::editor::choose(keys, &["Resume which session?".to_owned()], &labels);
    drop(raw);
    choice.map(|i| shown[i].0.clone())
}

/// `nova chat`: an interactive session in the current repository.
pub fn chat(
    data_dir: &Path,
    mut args: SessionArgs,
    resume: Option<String>,
    continue_last: bool,
    initial: Option<String>,
) -> Result<String, String> {
    let runtime = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    let tty = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let keys = tty.then(Keys::start);
    let root = project_root()?;
    let mut trusted = resolve_trust(data_dir, &root, keys.as_ref())?;
    let options = options(data_dir, &args, true, trusted)?;
    let resume = match (resume, continue_last) {
        (Some(id), _) if id.is_empty() => pick_session(data_dir, &root, keys.as_ref()),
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
                "· {} · team {} · model {} · permissions {}",
                session.root.display(),
                session.team.name,
                session.model_name(),
                mode_name(session.mode)
            )
        ),
        style.paint("2", "Type a message, /help for commands, Ctrl-D to exit."),
    );
    for warning in &session.warnings {
        println!("{}", style.paint("33", &format!("warning: {warning}")));
    }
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
    ui.keys = keys.clone();
    let mut editor = keys
        .clone()
        .map(|keys| Editor::new(keys, data_dir.join("chat_history.jsonl"), root.clone()));
    let refresh_commands = |editor: &mut Option<Editor>, session: &ChatSession| {
        if let Some(editor) = editor {
            let mut list: Vec<(String, String)> = [
                ("help", "show help"),
                ("clear", "start a new conversation"),
                ("compact", "summarise older history"),
                ("cost", "spend so far"),
                ("model", "pick or switch the model (all providers)"),
                ("team", "list teams or switch the team"),
                ("export", "save the last answer as Markdown"),
                ("mode", "show or set the permission mode"),
                ("resume", "pick a saved session"),
                ("init", "write a NOVA.md for this repository"),
                ("permissions", "show and edit the permission rules"),
                ("settings", "change permissions, rules, model, search…"),
                ("todos", "show the todo list"),
                ("agents", "show the last subagent batch"),
                ("exit", "leave"),
            ]
            .iter()
            .map(|(n, d)| ((*n).to_owned(), (*d).to_owned()))
            .collect();
            list.extend(
                session
                    .commands
                    .iter()
                    .map(|c| (c.name.clone(), c.description.clone())),
            );
            editor.commands = list;
        }
    };
    refresh_commands(&mut editor, &session);
    let stdin = std::io::stdin();
    let mut first = initial;
    let mut last_answer = String::new();
    let mut last_agents: Vec<crate::dashboard::AgentView> = Vec::new();
    loop {
        let line = if let Some(text) = first.take() {
            text
        } else if let Some(editor) = &mut editor {
            let raw = RawMode::enable();
            let mode = std::cell::Cell::new(session.mode);
            let input = editor.read(
                "",
                &mut || {
                    format!(
                        "permissions: {} (shift+tab to cycle)",
                        mode_name(mode.get())
                    )
                },
                &mut || mode.set(next_mode(mode.get())),
            );
            drop(raw);
            session.mode = mode.get();
            match input {
                Input::Submit(text) => text,
                Input::Exit => {
                    println!();
                    break;
                }
            }
        } else {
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
            line
        };
        let mut message = line.trim().to_owned();
        if message.is_empty() {
            continue;
        }
        if let Some(command) = message.strip_prefix('!') {
            let status = std::process::Command::new("sh")
                .args(["-c", command])
                .current_dir(&session.root)
                .status();
            if let Err(e) = status {
                println!("{e}");
            }
            continue;
        }
        if let Some(note) = message.strip_prefix("# ") {
            let file = ["CLAUDE.md", "NOVA.md"]
                .iter()
                .map(|n| session.root.join(n))
                .find(|p| p.exists())
                .unwrap_or_else(|| session.root.join("NOVA.md"));
            let saved = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&file)
                .and_then(|mut f| writeln!(f, "- {note}"));
            match saved {
                Ok(()) => println!(
                    "Saved to {} (applies from the next session).",
                    file.display()
                ),
                Err(e) => println!("{e}"),
            }
            continue;
        }
        if let Some(command) = message.clone().strip_prefix('/') {
            let (name, rest) = command.split_once(' ').unwrap_or((command, ""));
            // `/model` or `/models` with no id opens the picker on a terminal.
            let picked = match (name, rest.trim(), &keys) {
                ("model" | "models", "", Some(keys)) => {
                    match crate::model_picker::pick(keys, data_dir, session.model_name()) {
                        Ok(Some(id)) => {
                            let team = session.team.name.clone();
                            let use_case = serde_json::to_value(session.team.use_case)
                                .ok()
                                .and_then(|v| v.as_str().map(str::to_owned))
                                .unwrap_or_else(|| "coding".into());
                            let raw = RawMode::enable();
                            let scope = crate::editor::choose(
                                keys,
                                &[format!("Use {id} for")],
                                &[
                                    "This session".to_owned(),
                                    format!(
                                        "This session and new {team} sessions (route {use_case})"
                                    ),
                                ],
                            );
                            drop(raw);
                            if scope == Some(1) {
                                match crate::providers::set_route(
                                    &harness_runtime::provider_config::ProviderStore::new(data_dir),
                                    &use_case,
                                    &id,
                                ) {
                                    Ok(()) => println!("Default for the {team} team: {id}"),
                                    Err(e) => println!("{e}"),
                                }
                            }
                            scope.map(|_| id)
                        }
                        Ok(None) => {
                            println!("model: {} (unchanged)", session.model_name());
                            refresh_commands(&mut editor, &session);
                            continue;
                        }
                        Err(e) => {
                            println!("{e}");
                            continue;
                        }
                    }
                }
                _ => None,
            };
            let (name, rest) = match &picked {
                Some(id) => ("model", id.as_str()),
                None if name == "models" && rest.trim().is_empty() => ("model", ""),
                None => (if name == "models" { "model" } else { name }, rest),
            };
            let mut send = None;
            match name {
                "exit" | "quit" => break,
                "help" => println!("{HELP}"),
                "clear" => {
                    let options = self::options(data_dir, &args, true, trusted)?;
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
                "export" => match export_answer(data_dir, &last_answer, rest.trim()) {
                    Ok(path) => println!("Saved the last answer to {}.", path.display()),
                    Err(e) => println!("{e}"),
                },
                "team" if rest.trim().is_empty() => {
                    let home = std::env::var_os("HOME").map(PathBuf::from);
                    let (teams, _) = harness_runtime::teams::load(&root, home.as_deref());
                    for team in teams {
                        let mark = if team.name == session.team.name {
                            "*"
                        } else {
                            " "
                        };
                        println!(
                            "{mark} {:<10} {} ({})",
                            team.name, team.description, team.source
                        );
                    }
                }
                "team" => {
                    let previous = args.team.replace(rest.trim().to_owned());
                    let keep = (session.transcript_len() > 0).then(|| session.id.clone());
                    let reopened = self::options(data_dir, &args, true, trusted)
                        .and_then(|o| ChatSession::open(o, keep.as_deref()));
                    match reopened {
                        Ok(next) => {
                            let mode = session.mode;
                            session = next;
                            session.mode = mode;
                            println!("team: {}", session.team.name);
                        }
                        Err(e) => {
                            args.team = previous;
                            println!("{e}");
                        }
                    }
                }
                "model" if rest.trim().is_empty() => println!("{}", session.model_name()),
                "model" => {
                    let previous = args.model.replace(rest.trim().to_owned());
                    let keep = (session.transcript_len() > 0).then(|| session.id.clone());
                    let reopened = self::options(data_dir, &args, true, trusted)
                        .and_then(|o| ChatSession::open(o, keep.as_deref()));
                    match reopened {
                        Ok(next) => {
                            let mode = session.mode;
                            session = next;
                            session.mode = mode;
                            println!("model: {}", session.model_name());
                        }
                        Err(e) => {
                            args.model = previous;
                            println!("{e}");
                        }
                    }
                }
                "resume" => {
                    if let Some(id) = pick_session(data_dir, &root, keys.as_ref()) {
                        let options = self::options(data_dir, &args, true, trusted)?;
                        match ChatSession::open(options, Some(&id)) {
                            Ok(next) => {
                                session = next;
                                ui.screen().todos = Value::Null;
                                println!("Resumed ({} messages).", session.transcript_len());
                            }
                            Err(e) => println!("{e}"),
                        }
                    }
                }
                "init" => send = Some(INIT_PROMPT.to_owned()),
                "settings" | "permissions" if keys.is_some() => {
                    let keys = keys.as_ref().expect("checked");
                    let home = std::env::var_os("HOME").map(PathBuf::from);
                    let home = home.as_deref().unwrap_or(&root);
                    match crate::settings_menu::run(keys, data_dir, &root, home, Some(session.mode))
                    {
                        Ok(changes) => {
                            let mode = changes.mode.unwrap_or(session.mode);
                            if changes.reload {
                                trusted =
                                    harness_runtime::claude_compat::is_trusted(data_dir, &root);
                                let keep =
                                    (session.transcript_len() > 0).then(|| session.id.clone());
                                match self::options(data_dir, &args, true, trusted)
                                    .and_then(|o| ChatSession::open(o, keep.as_deref()))
                                {
                                    Ok(next) => session = next,
                                    Err(e) => println!("settings saved, but reloading failed: {e}"),
                                }
                            }
                            session.mode = mode;
                            println!("permissions: {}", mode_name(session.mode));
                        }
                        Err(e) => println!("{e}"),
                    }
                }
                "permissions" | "settings" => {
                    let (allow, ask, deny) = session.rules();
                    println!(
                        "mode: {}\nallow: {allow:?}\nask: {ask:?}\ndeny: {deny:?}",
                        mode_name(session.mode)
                    );
                }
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
                "agents" if last_agents.is_empty() => {
                    println!("No subagents have run in this session yet.")
                }
                "agents" => println!("{}", agents_table(&ui.style, &last_agents)),
                other => match session.commands.iter().find(|c| c.name == other) {
                    Some(custom) => send = Some(custom.prompt(rest)),
                    None => println!("Unknown command /{other}. Try /help."),
                },
            }
            refresh_commands(&mut editor, &session);
            match send {
                Some(text) => message = text,
                None => continue,
            }
        }
        // The first message of a new session without --team picks the team.
        if args.team.is_none() && session.transcript_len() == 0 {
            let home = std::env::var_os("HOME").map(PathBuf::from);
            let (teams, _) = harness_runtime::teams::load(&root, home.as_deref());
            let choice =
                harness_runtime::teams::route(&message, &teams, root.join(".git").exists());
            args.team = Some(choice.team.clone());
            if choice.team != session.team.name {
                match self::options(data_dir, &args, true, trusted)
                    .and_then(|o| ChatSession::open(o, None))
                {
                    Ok(next) => {
                        let mode = session.mode;
                        session = next;
                        session.mode = mode;
                    }
                    Err(e) => {
                        println!("{e}");
                        args.team = Some(session.team.name.clone());
                    }
                }
            }
            println!(
                "{}",
                ui.style.paint(
                    "2",
                    &format!(
                        "Using the {} team ({}; change with /team).",
                        session.team.name, choice.reason
                    )
                )
            );
            refresh_commands(&mut editor, &session);
        }
        let cancel = interrupts.begin();
        let result = match keys.clone().filter(|_| !args.plain && ui.style.color) {
            Some(keys) => {
                let state = crate::dashboard::State::new(
                    &session.team.name,
                    session.model_name(),
                    &mode_name(session.mode),
                    &message,
                );
                let (dashboard, mut dash_ui) =
                    crate::dashboard::Dashboard::start(state, keys, interrupts.trigger());
                let result = runtime.block_on(session.send(&message, &mut dash_ui, cancel));
                let state = dashboard.stop();
                ui.screen().todos = state.todos.clone();
                print_recap(&ui.style, &state);
                if !state.children().is_empty() {
                    last_agents = state.children().to_vec();
                }
                result
            }
            None => {
                ui.begin();
                let result = runtime.block_on(session.send(&message, &mut ui, cancel));
                ui.end();
                result
            }
        };
        interrupts.end();
        match result {
            Ok(summary) if summary.interrupted => {
                println!(
                    "{}",
                    ui.style
                        .paint("33", "Interrupted. What should I do instead?")
                );
            }
            Ok(summary) => last_answer = summary.text,
            Err(e) => println!("{}", ui.style.paint("31", &format!("Error: {e}"))),
        }
    }
    crate::term::restore();
    if session.transcript_len() == 0 {
        return Ok(String::new());
    }
    Ok(format!(
        "Session {} saved. Resume with `nova chat --resume {}` or `nova chat -c`.",
        session.id, session.id
    ))
}

/// `/export`: write the last answer to `file`, or to `exports/<date>-<slug>.md` in the
/// data directory.
fn export_answer(data_dir: &Path, answer: &str, file: &str) -> Result<PathBuf, String> {
    if answer.trim().is_empty() {
        return Err("There is no answer to export yet.".into());
    }
    let path = if file.is_empty() {
        let date = time::OffsetDateTime::now_utc().date();
        let slug: String = answer
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("answer")
            .to_lowercase()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect::<String>()
            .split('-')
            .filter(|w| !w.is_empty())
            .take(8)
            .collect::<Vec<_>>()
            .join("-");
        data_dir.join("exports").join(format!(
            "{}-{:02}-{:02}-{}.md",
            date.year(),
            u8::from(date.month()),
            date.day(),
            if slug.is_empty() {
                "answer".to_owned()
            } else {
                slug
            }
        ))
    } else {
        PathBuf::from(file)
    };
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }
    std::fs::write(&path, format!("{}\n", answer.trim_end()))
        .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    Ok(path)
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

pub(crate) fn mode_name(mode: PermissionMode) -> String {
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
        self.emit(json!({
            "type":"assistant",
            "message":{"role":"assistant","content":[{"type":"text","text":text}]},
            "text":text,
        }));
    }
    fn tool_call(&mut self, name: &str, summary: &str) {
        self.emit(json!({
            "type":"assistant",
            "message":{"role":"assistant","content":[
                {"type":"tool_use","name":name,"input":{"summary":summary}}]},
            "name":name,
            "summary":summary,
        }));
    }
    fn tool_result(&mut self, ok: bool, summary: &str) {
        self.emit(json!({
            "type":"user",
            "message":{"role":"user","content":[
                {"type":"tool_result","content":summary,"is_error":!ok}]},
            "ok":ok,
            "summary":summary,
        }));
    }
    fn todos(&mut self, todos: &Value) {
        self.emit(json!({"type":"todos","todos":todos["todos"]}));
    }
    fn subagent(&mut self, agent: &str, event: &str) {
        self.emit(json!({"type":"system","subtype":"subagent","agent":agent,"event":event}));
    }
    fn agent_event(&mut self, event: &harness_runtime::observe::AgentEvent) {
        let mut value = json!({"type":"system","subtype":"agent"});
        if let (Some(out), Ok(Value::Object(fields))) =
            (value.as_object_mut(), serde_json::to_value(event))
        {
            out.extend(fields);
        }
        self.emit(value);
    }
    fn ask(&mut self, _question: &str) -> Approval {
        Approval::No
    }
}

/// Latest session of the repository containing the working directory.
pub fn latest_for_cwd(data_dir: &Path) -> Option<String> {
    harness_runtime::chat::latest_session(data_dir, &project_root().ok()?)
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
    let root = project_root()?;
    let trusted = resolve_trust(data_dir, &root, None)?;
    let mut session =
        ChatSession::open(options(data_dir, &args, false, trusted)?, resume.as_deref())?;
    for warning in &session.warnings {
        eprintln!("warning: {warning}");
    }
    let started = std::time::Instant::now();
    let interrupts = Interrupts::install(&runtime);
    let mut ui = HeadlessUi {
        stream: format == OutputFormat::StreamJson,
        events: Vec::new(),
    };
    ui.emit(json!({
        "type":"system",
        "subtype":"init",
        "session_id":session.id,
        "model":session.model_name(),
        "cwd":session.root,
        "permissionMode":mode_name(session.mode),
    }));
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
        "subtype": if error.is_some() { "error_during_execution" } else { "success" },
        "duration_ms": u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        "total_cost_usd": usd,
        "usage": {"output_tokens": output},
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

    #[test]
    fn export_writes_the_last_answer() {
        let dir = tempfile::tempdir().unwrap();
        assert!(export_answer(dir.path(), "  ", "").is_err());
        let path = export_answer(dir.path(), "Tokio 2.0: what changed?\nBody", "").unwrap();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.ends_with("-tokio-2-0-what-changed.md"), "{name}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "Tokio 2.0: what changed?\nBody\n"
        );
        let chosen = dir.path().join("out/notes.md");
        export_answer(dir.path(), "x", chosen.to_str().unwrap()).unwrap();
        assert_eq!(std::fs::read_to_string(chosen).unwrap(), "x\n");
    }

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
