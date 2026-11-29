//! Full-screen agent dashboard for `nova chat` while agents work.
//!
//! The session thread reports through [`DashboardUi`] (a [`ChatUi`]); a render thread
//! owns the terminal, draws about twelve frames a second and reads keys. Layout: a run
//! header (counts, progress, tokens, estimated spend), a live grid of every agent (lead
//! and subagents, up to 32 in parallel and more over a session), the selected agent's
//! detail (what it is doing, what it last said, context use, worktree/merge, log), and
//! a key bar. Approvals open as a modal naming the agent that asks.

use crate::term::{Key, RawMode, SharedKeys};
use harness_runtime::chat::{Approval, ChatUi};
use harness_runtime::live::DeltaSink;
use harness_runtime::observe::{AgentEvent, LEAD};
use ratatui::{
    Frame, Terminal,
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Cell, Clear, Gauge, Paragraph, Row, Table, TableState},
};
use serde_json::Value;
use std::{
    collections::{HashMap, VecDeque},
    io::Write,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const LOG_LIMIT: usize = 400;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Queued,
    Starting,
    Thinking,
    Tool,
    Waiting,
    Done,
    Failed,
}

impl Phase {
    fn active(self) -> bool {
        matches!(
            self,
            Self::Starting | Self::Thinking | Self::Tool | Self::Waiting
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Said,
    Tool,
    Ok,
    Err,
    Info,
}

#[derive(Debug, Clone)]
pub struct Entry {
    pub kind: Kind,
    pub text: String,
}

#[derive(Debug, Clone)]
pub struct AgentView {
    pub id: String,
    pub agent_type: String,
    pub tier: String,
    pub model: String,
    pub description: String,
    pub writes: bool,
    pub worktree: Option<String>,
    pub phase: Phase,
    pub activity: String,
    /// What it is saying in the current turn, as it streams.
    pub thought: String,
    pub log: VecDeque<Entry>,
    pub turns: u32,
    pub tools: u32,
    pub failures: u32,
    pub output_tokens: u64,
    pub est_usd: f64,
    pub context: (u64, u64),
    pub started: Instant,
    pub ended: Option<Instant>,
    pub merge: Option<(bool, String)>,
}

impl AgentView {
    fn new(id: &str, agent_type: &str) -> Self {
        Self {
            id: id.to_owned(),
            agent_type: agent_type.to_owned(),
            tier: String::new(),
            model: String::new(),
            description: String::new(),
            writes: false,
            worktree: None,
            phase: Phase::Queued,
            activity: "queued".into(),
            thought: String::new(),
            log: VecDeque::new(),
            turns: 0,
            tools: 0,
            failures: 0,
            output_tokens: 0,
            est_usd: 0.0,
            context: (0, 0),
            started: Instant::now(),
            ended: None,
            merge: None,
        }
    }
    fn push(&mut self, kind: Kind, text: impl Into<String>) {
        if self.log.len() >= LOG_LIMIT {
            self.log.pop_front();
        }
        self.log.push_back(Entry {
            kind,
            text: text.into(),
        });
    }
    pub fn elapsed(&self) -> Duration {
        self.ended.unwrap_or_else(Instant::now) - self.started
    }
}

struct Prompt {
    agent: String,
    preview: Vec<String>,
    question: String,
    choice: usize,
    reply: mpsc::Sender<Approval>,
}

pub struct State {
    pub agents: Vec<AgentView>,
    index: HashMap<String, usize>,
    selected: usize,
    zoom: bool,
    show_said: bool,
    failures_only: bool,
    team: String,
    model: String,
    mode: String,
    message: String,
    started: Instant,
    pub todos: Value,
    prompt: Option<Prompt>,
    frame: usize,
    interrupting: bool,
    /// The lead's tool calls and replies in this message, printed after the dashboard.
    pub transcript: Vec<Entry>,
    /// Tool calls announced in a model turn, waiting for `tool_started`.
    queued_tools: VecDeque<String>,
}

impl State {
    pub fn new(team: &str, model: &str, mode: &str, message: &str) -> Self {
        let mut lead = AgentView::new(LEAD, team);
        lead.tier = "main".into();
        lead.model = model.to_owned();
        lead.description = message.chars().take(300).collect();
        lead.phase = Phase::Thinking;
        lead.activity = "thinking".into();
        Self {
            agents: vec![lead],
            index: HashMap::from([(LEAD.to_owned(), 0)]),
            selected: 0,
            zoom: false,
            show_said: true,
            failures_only: false,
            team: team.to_owned(),
            model: model.to_owned(),
            mode: mode.to_owned(),
            message: message.to_owned(),
            started: Instant::now(),
            todos: Value::Null,
            prompt: None,
            frame: 0,
            interrupting: false,
            transcript: Vec::new(),
            queued_tools: VecDeque::new(),
        }
    }

    fn agent(&mut self, id: &str) -> Option<&mut AgentView> {
        let at = *self.index.get(id)?;
        self.agents.get_mut(at)
    }

    fn lead(&mut self) -> &mut AgentView {
        &mut self.agents[0]
    }

    /// Children only (the lead is row 0).
    pub fn children(&self) -> &[AgentView] {
        &self.agents[1..]
    }

    fn apply(&mut self, event: &AgentEvent) {
        if let AgentEvent::Spawned {
            id,
            agent_type,
            tier,
            model,
            description,
            writes,
            worktree,
            ..
        } = event
        {
            let mut view = AgentView::new(id, agent_type);
            view.tier = tier.clone();
            view.model = model.clone();
            view.description = description.clone();
            view.writes = *writes;
            view.worktree = worktree.clone();
            view.push(
                Kind::Info,
                format!(
                    "spawned{}: {description}",
                    if worktree.is_some() {
                        " in its own worktree"
                    } else if *writes {
                        " (may edit)"
                    } else {
                        " (read-only)"
                    }
                ),
            );
            self.index.insert(id.clone(), self.agents.len());
            self.agents.push(view);
            return;
        }
        let show_said = self.show_said;
        let Some(agent) = self.agent(event.id()) else {
            return;
        };
        match event {
            AgentEvent::Spawned { .. } => {}
            AgentEvent::Running { .. } => {
                agent.phase = Phase::Starting;
                agent.activity = "starting worker".into();
                agent.started = Instant::now();
            }
            AgentEvent::Turn { .. } => {
                agent.phase = Phase::Thinking;
                agent.activity = "thinking".into();
                agent.thought.clear();
            }
            AgentEvent::Said { text, .. } => {
                agent.thought.clear();
                if show_said || agent.id == LEAD {
                    agent.push(Kind::Said, text.clone());
                }
                if let Some(line) = text.lines().find(|l| !l.trim().is_empty()) {
                    agent.activity = format!("“{}”", line.trim());
                }
            }
            AgentEvent::Tool { tool, summary, .. } => {
                agent.phase = Phase::Tool;
                agent.tools += 1;
                agent.activity = format!("{tool} {summary}");
                agent.push(Kind::Tool, format!("{tool}({summary})"));
            }
            AgentEvent::ToolDone { ok, summary, .. } => {
                if !ok {
                    agent.failures += 1;
                }
                agent.phase = Phase::Thinking;
                agent.push(if *ok { Kind::Ok } else { Kind::Err }, summary.clone());
            }
            AgentEvent::Usage {
                turns,
                output_tokens,
                est_usd,
                context_tokens,
                context_window,
                ..
            } => {
                agent.turns = *turns;
                agent.output_tokens = *output_tokens;
                agent.est_usd = *est_usd;
                agent.context = (*context_tokens, *context_window);
            }
            AgentEvent::Finished { ok, summary, .. } => {
                agent.phase = if *ok { Phase::Done } else { Phase::Failed };
                agent.ended = Some(Instant::now());
                agent.thought.clear();
                agent.activity = if summary.is_empty() {
                    if *ok { "done" } else { "failed" }.into()
                } else {
                    summary.clone()
                };
                agent.push(
                    if *ok { Kind::Ok } else { Kind::Err },
                    format!("{} {summary}", if *ok { "finished:" } else { "failed:" }),
                );
            }
            AgentEvent::Merged { ok, summary, .. } => {
                agent.merge = Some((*ok, summary.clone()));
                agent.push(if *ok { Kind::Ok } else { Kind::Err }, summary.clone());
            }
        }
    }

    fn visible(&self) -> Vec<usize> {
        (0..self.agents.len())
            .filter(|&i| {
                i == 0
                    || !self.failures_only
                    || self.agents[i].phase == Phase::Failed
                    || self.agents[i].failures > 0
            })
            .collect()
    }

    fn counts(&self) -> (usize, usize, usize, usize) {
        let mut out = (0, 0, 0, 0); // running, done, failed, queued
        for agent in self.children() {
            match agent.phase {
                Phase::Done => out.1 += 1,
                Phase::Failed => out.2 += 1,
                Phase::Queued => out.3 += 1,
                _ => out.0 += 1,
            }
        }
        out
    }
}

type Shared = Arc<Mutex<State>>;

fn lock(state: &Shared) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

/// The session's view of the dashboard.
pub struct DashboardUi {
    state: Shared,
}

impl ChatUi for DashboardUi {
    fn delta_sink(&self) -> Option<DeltaSink> {
        self.agent_delta_sink(LEAD)
    }
    fn agent_delta_sink(&self, agent: &str) -> Option<DeltaSink> {
        let state = self.state.clone();
        let id = agent.to_owned();
        Some(Arc::new(move |text: &str| {
            let mut state = lock(&state);
            if let Some(agent) = state.agent(&id) {
                agent.thought.push_str(text);
                let len = agent.thought.chars().count();
                if len > 1200 {
                    agent.thought = agent.thought.chars().skip(len - 1000).collect();
                }
                agent.activity = "writing".into();
            }
        }))
    }
    fn model_turn(&mut self) {
        let mut state = lock(&self.state);
        state.queued_tools.clear();
        let lead = state.lead();
        lead.phase = Phase::Thinking;
        lead.activity = "thinking".into();
        lead.thought.clear();
    }
    fn assistant_text(&mut self, text: &str) {
        let mut state = lock(&self.state);
        state.transcript.push(Entry {
            kind: Kind::Said,
            text: text.to_owned(),
        });
        state.apply(&AgentEvent::Said {
            id: LEAD.into(),
            text: text.to_owned(),
        });
    }
    fn tool_call(&mut self, name: &str, summary: &str) {
        if name == "TodoWrite" {
            return;
        }
        let mut state = lock(&self.state);
        let line = format!("{name}({summary})");
        state.queued_tools.push_back(line.clone());
        state.transcript.push(Entry {
            kind: Kind::Tool,
            text: line,
        });
    }
    fn tool_started(&mut self, name: &str, summary: &str) {
        let mut state = lock(&self.state);
        let line = state
            .queued_tools
            .pop_front()
            .unwrap_or_else(|| format!("{name}({summary})"));
        let lead = state.lead();
        lead.phase = Phase::Tool;
        lead.tools += 1;
        lead.activity = format!("{name} {}", summary.chars().take(80).collect::<String>());
        lead.push(Kind::Tool, line);
    }
    fn tool_result(&mut self, ok: bool, summary: &str) {
        let mut state = lock(&self.state);
        state.transcript.push(Entry {
            kind: if ok { Kind::Ok } else { Kind::Err },
            text: summary.to_owned(),
        });
        let lead = state.lead();
        if !ok {
            lead.failures += 1;
        }
        lead.phase = Phase::Thinking;
        lead.activity = "thinking".into();
        lead.push(if ok { Kind::Ok } else { Kind::Err }, summary);
    }
    fn todos(&mut self, todos: &Value) {
        lock(&self.state).todos = todos.clone();
    }
    fn subagent(&mut self, agent: &str, event: &str) {
        let mut state = lock(&self.state);
        if event.starts_with("started:") {
            return;
        }
        let notable = event.contains("refused")
            || event.contains("failed")
            || event.starts_with("no worktree")
            || event.starts_with("parallel edits");
        match state.agent(agent) {
            Some(view) => {
                if !event.starts_with("Web") || notable {
                    if notable {
                        view.push(Kind::Err, event);
                    }
                } else {
                    view.tools += 1;
                    view.phase = Phase::Tool;
                    view.push(Kind::Tool, event);
                }
                view.activity = event.chars().take(120).collect();
            }
            None => state.lead().push(Kind::Info, format!("{agent}: {event}")),
        }
    }
    fn agent_event(&mut self, event: &AgentEvent) {
        lock(&self.state).apply(event);
    }
    fn ask(&mut self, question: &str) -> Approval {
        let (preview, question) = question.rsplit_once('\n').unwrap_or(("", question));
        let agent = question
            .strip_prefix('[')
            .and_then(|q| q.split_once(']'))
            .map_or(LEAD.to_owned(), |(a, _)| a.to_owned());
        let (tx, rx) = mpsc::channel();
        {
            let mut state = lock(&self.state);
            if let Some(view) = state.agent(&agent) {
                view.phase = Phase::Waiting;
                view.activity = "waiting for your approval".into();
            }
            if let Some(at) = state.index.get(&agent).copied() {
                state.selected = at;
            }
            state.prompt = Some(Prompt {
                agent: agent.clone(),
                preview: preview.lines().take(40).map(str::to_owned).collect(),
                question: question.to_owned(),
                choice: 0,
                reply: tx,
            });
        }
        let answer = rx.recv().unwrap_or(Approval::No);
        let mut state = lock(&self.state);
        state.prompt = None;
        if let Some(view) = state.agent(&agent) {
            view.phase = Phase::Thinking;
            view.activity = match answer {
                Approval::No => "approval denied".into(),
                _ => "approved".into(),
            };
        }
        answer
    }
}

/// A running dashboard; [`Dashboard::stop`] restores the terminal.
pub struct Dashboard {
    state: Shared,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    _raw: Option<RawMode>,
}

impl Dashboard {
    /// Take over the terminal. `interrupt` is called on Ctrl-C.
    pub fn start(
        state: State,
        keys: SharedKeys,
        interrupt: Arc<dyn Fn() + Send + Sync>,
    ) -> (Self, DashboardUi) {
        let raw = RawMode::enable();
        print!("\x1b[?1049h\x1b[?25l");
        let _ = std::io::stdout().flush();
        let state: Shared = Arc::new(Mutex::new(state));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let (state, stop) = (state.clone(), stop.clone());
            std::thread::spawn(move || render_loop(&state, &keys, &stop, &*interrupt))
        };
        (
            Self {
                state: state.clone(),
                stop,
                thread: Some(thread),
                _raw: raw,
            },
            DashboardUi { state },
        )
    }

    /// Restore the terminal and hand back the final state for the recap.
    pub fn stop(mut self) -> State {
        self.finish();
        std::mem::replace(&mut *lock(&self.state), State::new("", "", "", ""))
    }

    fn finish(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        print!("\x1b[?25h\x1b[?1049l");
        let _ = std::io::stdout().flush();
    }
}

impl Drop for Dashboard {
    fn drop(&mut self) {
        if self.thread.is_some() {
            self.finish();
        }
    }
}

fn render_loop(state: &Shared, keys: &SharedKeys, stop: &AtomicBool, interrupt: &dyn Fn()) {
    let Ok(mut terminal) = Terminal::new(CrosstermBackend::new(std::io::stdout())) else {
        return;
    };
    let _ = terminal.clear();
    let mut last = Instant::now() - Duration::from_secs(1);
    while !stop.load(Ordering::SeqCst) {
        let key = keys
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .next(Duration::from_millis(40));
        if let Some(key) = key {
            handle_key(&mut lock(state), key, interrupt);
            last = Instant::now() - Duration::from_secs(1);
        }
        if last.elapsed() >= Duration::from_millis(80) {
            let mut guard = lock(state);
            guard.frame = guard.frame.wrapping_add(1);
            let _ = terminal.draw(|frame| draw(frame, &mut guard));
            last = Instant::now();
        }
    }
}

fn handle_key(state: &mut State, key: Key, interrupt: &dyn Fn()) {
    if let Some(prompt) = &mut state.prompt {
        let answer = match key {
            Key::Left | Key::Up | Key::ShiftTab => {
                prompt.choice = (prompt.choice + 2) % 3;
                None
            }
            Key::Right | Key::Down | Key::Tab => {
                prompt.choice = (prompt.choice + 1) % 3;
                None
            }
            Key::Char('y' | 'Y') => Some(Approval::Yes),
            Key::Char('a' | 'A') => Some(Approval::Always),
            Key::Char('n' | 'N') | Key::Esc => Some(Approval::No),
            Key::Enter => Some(match prompt.choice {
                0 => Approval::Yes,
                1 => Approval::Always,
                _ => Approval::No,
            }),
            Key::Ctrl('c') => {
                state.interrupting = true;
                interrupt();
                Some(Approval::No)
            }
            _ => None,
        };
        if let Some(answer) = answer
            && let Some(prompt) = state.prompt.take()
        {
            let _ = prompt.reply.send(answer);
        }
        return;
    }
    let visible = state.visible();
    let at = visible
        .iter()
        .position(|&i| i == state.selected)
        .unwrap_or(0);
    match key {
        Key::Up | Key::Char('k') => state.selected = visible[at.saturating_sub(1)],
        Key::Down | Key::Char('j') => {
            state.selected = visible[(at + 1).min(visible.len() - 1)];
        }
        Key::Home | Key::Char('g') => state.selected = visible[0],
        Key::End | Key::Char('G') => state.selected = visible[visible.len() - 1],
        Key::Tab => state.selected = visible[(at + 1) % visible.len()],
        Key::Enter | Key::Char('z') => state.zoom = !state.zoom,
        Key::Esc => {
            if state.zoom {
                state.zoom = false;
            } else {
                state.selected = 0;
            }
        }
        Key::Char('t') => state.show_said = !state.show_said,
        Key::Char('f') => {
            state.failures_only = !state.failures_only;
            if !state.visible().contains(&state.selected) {
                state.selected = 0;
            }
        }
        Key::Ctrl('c') => {
            state.interrupting = true;
            interrupt();
        }
        _ => {}
    }
}

const PALETTE: [Color; 8] = [
    Color::Cyan,
    Color::Magenta,
    Color::Yellow,
    Color::Green,
    Color::Blue,
    Color::LightRed,
    Color::LightCyan,
    Color::LightMagenta,
];

fn type_color(agent_type: &str) -> Color {
    let hash = agent_type.bytes().fold(0usize, |h, b| {
        h.wrapping_mul(31).wrapping_add(usize::from(b))
    });
    PALETTE[hash % PALETTE.len()]
}

fn tier_color(tier: &str) -> Color {
    match tier {
        "fast" => Color::Green,
        "strong" => Color::Magenta,
        _ => Color::Blue,
    }
}

fn dim() -> Style {
    Style::default().fg(Color::DarkGray)
}

pub fn tokens(n: u64) -> String {
    match n {
        0..=999 => n.to_string(),
        1_000..=999_999 => format!("{:.1}k", n as f64 / 1000.0),
        _ => format!("{:.2}M", n as f64 / 1_000_000.0),
    }
}

pub fn clock(d: Duration) -> String {
    let s = d.as_secs();
    if s >= 3600 {
        format!("{}h{:02}m", s / 3600, s / 60 % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

fn icon(state: &State, agent: &AgentView) -> Span<'static> {
    let spin = SPINNER[state.frame % SPINNER.len()];
    match agent.phase {
        Phase::Queued => Span::styled("◌", dim()),
        Phase::Starting | Phase::Thinking => Span::styled(spin, Style::default().fg(Color::Yellow)),
        Phase::Tool => Span::styled(spin, Style::default().fg(Color::Cyan)),
        Phase::Waiting => Span::styled(
            "⏸",
            Style::default()
                .fg(Color::LightYellow)
                .add_modifier(Modifier::BOLD),
        ),
        Phase::Done if agent.merge.as_ref().is_some_and(|m| !m.0) => {
            Span::styled("⚠", Style::default().fg(Color::LightYellow))
        }
        Phase::Done => Span::styled("✓", Style::default().fg(Color::Green)),
        Phase::Failed => Span::styled("✗", Style::default().fg(Color::Red)),
    }
}

fn truncate(text: &str, width: usize) -> String {
    let flat: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if flat.chars().count() <= width {
        flat
    } else {
        let mut out: String = flat.chars().take(width.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

/// Hard-wrap `text` to `width` columns.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(8);
    let mut out = Vec::new();
    for raw in text.lines() {
        let chars: Vec<char> = raw
            .chars()
            .map(|c| if c == '\t' { ' ' } else { c })
            .collect();
        if chars.is_empty() {
            out.push(String::new());
            continue;
        }
        for chunk in chars.chunks(width) {
            out.push(chunk.iter().collect());
        }
    }
    out
}

fn draw(frame: &mut Frame, state: &mut State) {
    let area = frame.area();
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(4),
            Constraint::Min(6),
            Constraint::Length(1),
        ])
        .split(area);
    draw_header(frame, rows[0], state);
    if state.zoom {
        draw_detail(frame, rows[1], state);
    } else {
        let wide = rows[1].width >= 110;
        let body = Layout::default()
            .direction(if wide {
                Direction::Horizontal
            } else {
                Direction::Vertical
            })
            .constraints([Constraint::Percentage(55), Constraint::Percentage(45)])
            .split(rows[1]);
        draw_agents(frame, body[0], state);
        draw_detail(frame, body[1], state);
    }
    draw_keys(frame, rows[2], state);
    if state.prompt.is_some() {
        draw_prompt(frame, area, state);
    }
}

fn draw_header(frame: &mut Frame, area: Rect, state: &State) {
    let (running, done, failed, queued) = state.counts();
    let total = state.children().len();
    let lead = &state.agents[0];
    let out: u64 = state.agents.iter().map(|a| a.output_tokens).sum();
    let usd: f64 = state.agents.iter().map(|a| a.est_usd).sum();
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(dim())
        .title(Line::from(vec![
            Span::styled(" Nova ", Style::default().add_modifier(Modifier::BOLD)),
            Span::styled(
                format!("· {} team ", state.team),
                Style::default().fg(type_color(&state.team)),
            ),
            Span::styled(format!("· {} · {} ", state.model, state.mode), dim()),
        ]))
        .title_bottom(Line::from(Span::styled(
            format!(" ⏱ {} ", clock(state.started.elapsed())),
            dim(),
        )));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let parts = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Length(1)])
        .split(inner);
    let mut stats = vec![
        icon(state, lead),
        Span::raw(" lead "),
        Span::styled(truncate(&lead.activity, 40), dim()),
        Span::raw("   "),
        Span::styled(
            format!("▶ {running} running"),
            Style::default().fg(Color::Yellow),
        ),
        Span::raw("  "),
        Span::styled(format!("✓ {done} done"), Style::default().fg(Color::Green)),
        Span::raw("  "),
        Span::styled(
            format!("✗ {failed} failed"),
            Style::default().fg(if failed > 0 {
                Color::Red
            } else {
                Color::DarkGray
            }),
        ),
    ];
    if queued > 0 {
        stats.push(Span::styled(format!("  ◌ {queued} queued"), dim()));
    }
    stats.push(Span::styled(
        format!("   {} out tok · ~${usd:.3} est.", tokens(out)),
        dim(),
    ));
    if state.interrupting {
        stats.push(Span::styled(
            "   interrupting…",
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ));
    }
    frame.render_widget(Paragraph::new(Line::from(stats)), parts[0]);
    // Progress: finished subagents, or the lead's todo list when there are none.
    let todos = state.todos["todos"].as_array().filter(|t| !t.is_empty());
    let (ratio, label) = if total > 0 {
        (
            (done + failed) as f64 / total as f64,
            format!("agents {}/{}", done + failed, total),
        )
    } else if let Some(items) = todos {
        let finished = items.iter().filter(|t| t["status"] == "completed").count();
        let current = items
            .iter()
            .find(|t| t["status"] == "in_progress")
            .and_then(|t| t["activeForm"].as_str().or(t["content"].as_str()))
            .unwrap_or("");
        (
            finished as f64 / items.len() as f64,
            format!("tasks {finished}/{} {current}", items.len()),
        )
    } else {
        (0.0, truncate(&state.message, 80))
    };
    frame.render_widget(
        Gauge::default()
            .gauge_style(Style::default().fg(Color::Green).bg(Color::Black))
            .ratio(ratio.clamp(0.0, 1.0))
            .label(Span::styled(
                label,
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            )),
        parts[1],
    );
}

fn draw_agents(frame: &mut Frame, area: Rect, state: &State) {
    let visible = state.visible();
    let activity_width = usize::from(area.width).saturating_sub(52).max(10);
    let rows: Vec<Row> = visible
        .iter()
        .map(|&i| {
            let agent = &state.agents[i];
            let name = if i == 0 {
                format!("◆ {}", agent.agent_type)
            } else {
                format!(
                    "{} {}",
                    if agent.worktree.is_some() {
                        "⎇"
                    } else {
                        "├"
                    },
                    agent.id
                )
            };
            let activity = if agent.phase.active() && !agent.thought.trim().is_empty() {
                let last = agent.thought.lines().rev().find(|l| !l.trim().is_empty());
                format!("✎ {}", last.unwrap_or("").trim())
            } else {
                agent.activity.clone()
            };
            let activity_style = match agent.phase {
                Phase::Failed => Style::default().fg(Color::Red),
                Phase::Waiting => Style::default().fg(Color::LightYellow),
                Phase::Done | Phase::Queued => dim(),
                _ => Style::default(),
            };
            Row::new(vec![
                Cell::from(icon(state, agent)),
                Cell::from(Span::styled(
                    truncate(&name, 18),
                    Style::default()
                        .fg(type_color(&agent.agent_type))
                        .add_modifier(Modifier::BOLD),
                )),
                Cell::from(Span::styled(
                    agent.tier.clone(),
                    Style::default().fg(tier_color(&agent.tier)),
                )),
                Cell::from(Span::styled(
                    truncate(&activity, activity_width),
                    activity_style,
                )),
                Cell::from(Span::styled(agent.turns.to_string(), dim())),
                Cell::from(Span::styled(
                    if agent.failures > 0 {
                        format!("{}!{}", agent.tools, agent.failures)
                    } else {
                        agent.tools.to_string()
                    },
                    if agent.failures > 0 {
                        Style::default().fg(Color::Red)
                    } else {
                        dim()
                    },
                )),
                Cell::from(Span::styled(tokens(agent.output_tokens), dim())),
                Cell::from(Span::styled(clock(agent.elapsed()), dim())),
            ])
        })
        .collect();
    let header = Row::new(["", "agent", "tier", "doing", "turn", "tools", "out", "time"])
        .style(dim().add_modifier(Modifier::BOLD));
    let title = format!(
        " Agents · lead + {} {}",
        state.agents.len() - 1,
        if state.failures_only {
            "· failures only "
        } else {
            ""
        }
    );
    let table = Table::new(
        rows,
        [
            Constraint::Length(1),
            Constraint::Length(18),
            Constraint::Length(6),
            Constraint::Min(10),
            Constraint::Length(4),
            Constraint::Length(5),
            Constraint::Length(6),
            Constraint::Length(6),
        ],
    )
    .header(header)
    .column_spacing(1)
    .block(
        Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(dim())
            .title(Span::styled(
                title,
                Style::default().add_modifier(Modifier::BOLD),
            )),
    )
    .row_highlight_style(Style::default().bg(Color::Rgb(40, 44, 52)))
    .highlight_symbol("▌");
    let mut table_state =
        TableState::default().with_selected(visible.iter().position(|&i| i == state.selected));
    frame.render_stateful_widget(table, area, &mut table_state);
}

fn draw_detail(frame: &mut Frame, area: Rect, state: &State) {
    let agent = &state.agents[state.selected.min(state.agents.len() - 1)];
    let title = Line::from(vec![
        Span::raw(" "),
        icon(state, agent),
        Span::styled(
            format!(" {} ", if agent.id == LEAD { "lead" } else { &agent.id }),
            Style::default()
                .fg(type_color(&agent.agent_type))
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!("· {} · {} ", agent.model, agent.tier), dim()),
    ]);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(type_color(&agent.agent_type)))
        .title(title);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let width = usize::from(inner.width).max(10);
    let mut head: Vec<Line> = Vec::new();
    if !agent.description.is_empty() {
        head.push(Line::from(Span::styled(
            truncate(&agent.description, width),
            Style::default().add_modifier(Modifier::ITALIC),
        )));
    }
    head.push(Line::from(vec![
        Span::styled("doing ", dim()),
        Span::raw(truncate(&agent.activity, width.saturating_sub(6))),
    ]));
    head.push(Line::from(Span::styled(
        format!(
            "{} turns · {} tools{} · {} out · ~${:.4} · {}{}",
            agent.turns,
            agent.tools,
            if agent.failures > 0 {
                format!(" ({} failed)", agent.failures)
            } else {
                String::new()
            },
            tokens(agent.output_tokens),
            agent.est_usd,
            clock(agent.elapsed()),
            if agent.writes {
                " · may edit"
            } else {
                " · read-only"
            }
        ),
        dim(),
    )));
    if let Some(tree) = &agent.worktree {
        head.push(Line::from(Span::styled(
            truncate(&format!("⎇ worktree {tree}"), width),
            Style::default().fg(Color::Blue),
        )));
    }
    if let Some((ok, note)) = &agent.merge {
        head.push(Line::from(Span::styled(
            truncate(&format!("{} {note}", if *ok { "⇣" } else { "⚠" }), width),
            Style::default().fg(if *ok {
                Color::Green
            } else {
                Color::LightYellow
            }),
        )));
    }
    if agent.id == LEAD
        && let Some(items) = state.todos["todos"].as_array().filter(|t| !t.is_empty())
    {
        for item in items.iter().take(8) {
            let content = item["content"].as_str().unwrap_or("");
            let (mark, style) = match item["status"].as_str() {
                Some("completed") => ("☒", dim().add_modifier(Modifier::CROSSED_OUT)),
                Some("in_progress") => (
                    "◼",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ),
                _ => ("☐", Style::default()),
            };
            head.push(Line::from(Span::styled(
                truncate(&format!("{mark} {content}"), width),
                style,
            )));
        }
    }
    let parts = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(head.len() as u16),
            Constraint::Length(1),
            Constraint::Min(1),
        ])
        .split(inner);
    frame.render_widget(Paragraph::new(head), parts[0]);
    let (used, window) = agent.context;
    let ratio = if window > 0 {
        (used as f64 / window as f64).clamp(0.0, 1.0)
    } else {
        0.0
    };
    frame.render_widget(
        Gauge::default()
            .gauge_style(Style::default().fg(match ratio {
                r if r > 0.85 => Color::Red,
                r if r > 0.6 => Color::Yellow,
                _ => Color::Blue,
            }))
            .ratio(ratio)
            .label(format!(
                "context {} / {} ({:.0}%)",
                tokens(used),
                tokens(window),
                ratio * 100.0
            )),
        parts[1],
    );
    // Log, newest at the bottom, with the live streaming text last.
    let mut lines: Vec<Line> = Vec::new();
    for entry in &agent.log {
        let (prefix, style) = match entry.kind {
            Kind::Said if !state.show_said => continue,
            Kind::Said => ("", Style::default()),
            Kind::Tool => (
                "● ",
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ),
            Kind::Ok => ("  ⎿ ", dim()),
            Kind::Err => ("  ⎿ ", Style::default().fg(Color::Red)),
            Kind::Info => ("· ", Style::default().fg(Color::Blue)),
        };
        let text = if entry.kind == Kind::Said {
            entry.text.clone()
        } else {
            format!("{prefix}{}", entry.text.lines().next().unwrap_or(""))
        };
        let wrapped = if entry.kind == Kind::Said {
            wrap(&text, width)
        } else {
            vec![truncate(&text, width)]
        };
        lines.extend(
            wrapped
                .into_iter()
                .map(|l| Line::from(Span::styled(l, style))),
        );
        if entry.kind == Kind::Said {
            lines.push(Line::raw(""));
        }
    }
    if agent.phase.active() && !agent.thought.trim().is_empty() {
        for line in wrap(&format!("✎ {}", agent.thought.trim()), width) {
            lines.push(Line::from(Span::styled(
                line,
                Style::default()
                    .fg(Color::Gray)
                    .add_modifier(Modifier::ITALIC),
            )));
        }
    }
    let height = usize::from(parts[2].height);
    let skip = lines.len().saturating_sub(height);
    let shown: Vec<Line> = lines.into_iter().skip(skip).collect();
    frame.render_widget(Paragraph::new(shown), parts[2]);
}

fn draw_keys(frame: &mut Frame, area: Rect, state: &State) {
    let key = |k: &str| Span::styled(k.to_owned(), Style::default().fg(Color::Cyan));
    let text = |t: &str| Span::styled(t.to_owned(), dim());
    let line = if state.prompt.is_some() {
        Line::from(vec![
            key("y"),
            text(" yes  "),
            key("a"),
            text(" always  "),
            key("n"),
            text(" no  "),
            key("←→"),
            text(" choose  "),
            key("enter"),
            text(" confirm"),
        ])
    } else {
        Line::from(vec![
            key(" ↑↓/jk"),
            text(" select  "),
            key("enter"),
            text(if state.zoom { " unzoom  " } else { " zoom  " }),
            key("t"),
            text(if state.show_said {
                " hide said  "
            } else {
                " show said  "
            }),
            key("f"),
            text(" failures  "),
            key("esc"),
            text(" lead  "),
            key("ctrl-c"),
            text(" interrupt"),
        ])
    };
    frame.render_widget(Paragraph::new(line), area);
}

fn draw_prompt(frame: &mut Frame, area: Rect, state: &State) {
    let Some(prompt) = &state.prompt else {
        return;
    };
    let width = (area.width * 4 / 5).clamp(30, 120);
    let inner_width = usize::from(width.saturating_sub(4));
    let preview: Vec<String> = prompt
        .preview
        .iter()
        .take(usize::from(area.height.saturating_sub(10)))
        .cloned()
        .collect();
    let question = wrap(&prompt.question, inner_width);
    let height = (preview.len() + question.len() + 5) as u16;
    let rect = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height: height.min(area.height),
    };
    frame.render_widget(Clear, rect);
    let mut lines: Vec<Line> = preview
        .iter()
        .map(|l| {
            let style = match l.as_bytes().first() {
                Some(b'-') => Style::default().fg(Color::Red),
                Some(b'+') => Style::default().fg(Color::Green),
                _ => dim(),
            };
            Line::from(Span::styled(truncate(l, inner_width), style))
        })
        .collect();
    if !lines.is_empty() {
        lines.push(Line::raw(""));
    }
    lines.extend(question.into_iter().map(|q| {
        Line::from(Span::styled(
            q,
            Style::default().add_modifier(Modifier::BOLD),
        ))
    }));
    lines.push(Line::raw(""));
    let options = ["Yes", "Yes, don't ask again this session", "No"];
    let mut spans = Vec::new();
    for (i, option) in options.iter().enumerate() {
        let style = if i == prompt.choice {
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        spans.push(Span::styled(format!(" {option} "), style));
        spans.push(Span::raw("  "));
    }
    lines.push(Line::from(spans));
    frame.render_widget(
        Paragraph::new(lines).block(
            Block::bordered()
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(Color::LightYellow))
                .title(Span::styled(
                    format!(
                        " Approval needed · {} ",
                        if prompt.agent == LEAD {
                            "lead"
                        } else {
                            &prompt.agent
                        }
                    ),
                    Style::default()
                        .fg(Color::LightYellow)
                        .add_modifier(Modifier::BOLD),
                )),
        ),
        rect,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;

    fn spawned(id: &str, worktree: bool) -> AgentEvent {
        AgentEvent::Spawned {
            id: id.into(),
            parent: LEAD.into(),
            agent_type: id.split('#').next().unwrap().into(),
            tier: "fast".into(),
            model: "fake/m".into(),
            description: format!("work for {id}"),
            writes: worktree,
            worktree: worktree.then(|| format!("/tmp/lanes/{id}")),
        }
    }

    fn render(state: &mut State, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| draw(f, state)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        let mut out = String::new();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                out.push_str(buffer[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn thirty_two_parallel_agents_are_tracked_and_drawn() {
        let mut state = State::new("dev", "main/model", "default", "split the work");
        for n in 1..=32 {
            state.apply(&spawned(&format!("general#{n}"), true));
            state.apply(&AgentEvent::Running {
                id: format!("general#{n}"),
            });
        }
        state.apply(&AgentEvent::Tool {
            id: "general#7".into(),
            tool: "Edit".into(),
            summary: "src/seven.rs".into(),
        });
        state.apply(&AgentEvent::Usage {
            id: "general#7".into(),
            turns: 3,
            output_tokens: 4200,
            est_usd: 0.01,
            context_tokens: 9000,
            context_window: 200_000,
        });
        for n in 1..=5 {
            state.apply(&AgentEvent::Finished {
                id: format!("general#{n}"),
                ok: n != 5,
                summary: "done".into(),
            });
        }
        state.apply(&AgentEvent::Merged {
            id: "general#2".into(),
            ok: false,
            summary: "kept on branch nova/s/general-2".into(),
        });
        assert_eq!(state.children().len(), 32);
        assert_eq!(state.counts(), (27, 4, 1, 0));
        state.selected = state.index["general#7"];
        state.agents[0].activity = "Task general#1, general#2, … (32)".into();
        state.apply(&AgentEvent::Said {
            id: "general#7".into(),
            text: "The parser change belongs in src/seven.rs; editing it now.".into(),
        });
        state.agents[8].thought = "Checking which tests cover the tokenizer before".into();
        let screen = render(&mut state, 160, 48);
        if std::env::var_os("NOVA_SHOW_DASHBOARD").is_some() {
            println!("{screen}");
        }
        assert!(screen.contains("agents 5/32"), "{screen}");
        assert!(screen.contains("27 running"), "{screen}");
        assert!(screen.contains("● Edit(src/seven.rs)"), "{screen}");
        assert!(screen.contains("✎ Checking which tests"), "{screen}");
        assert!(screen.contains("context 9.0k / 200.0k"), "{screen}");
        assert!(screen.contains("worktree /tmp/lanes/general#7"), "{screen}");
        // Narrow terminals stack the panes instead of failing.
        render(&mut state, 60, 20);
        state.failures_only = true;
        assert_eq!(state.visible().len(), 2, "lead plus the failed agent");
    }

    #[test]
    fn approvals_name_the_asking_agent_and_answer_from_keys() {
        let state: Shared = Arc::new(Mutex::new(State::new("dev", "m", "default", "x")));
        lock(&state).apply(&spawned("general#1", true));
        let mut ui = DashboardUi {
            state: state.clone(),
        };
        let asker = std::thread::spawn(move || ui.ask("+ new line\n[general#1] Edit a.rs?"));
        while lock(&state).prompt.is_none() {
            std::thread::sleep(Duration::from_millis(5));
        }
        {
            let mut guard = lock(&state);
            assert_eq!(guard.prompt.as_ref().unwrap().agent, "general#1");
            assert_eq!(guard.agents[1].phase, Phase::Waiting);
            let screen = render(&mut guard, 120, 30);
            assert!(screen.contains("Approval needed · general#1"), "{screen}");
            handle_key(&mut guard, Key::Char('a'), &|| {});
        }
        assert_eq!(asker.join().unwrap(), Approval::Always);
    }

    #[test]
    fn streamed_text_shows_as_the_agents_current_activity() {
        let state: Shared = Arc::new(Mutex::new(State::new("research", "m", "plan", "q")));
        lock(&state).apply(&spawned("searcher#1", false));
        let ui = DashboardUi {
            state: state.clone(),
        };
        lock(&state).apply(&AgentEvent::Running {
            id: "searcher#1".into(),
        });
        lock(&state).apply(&AgentEvent::Turn {
            id: "searcher#1".into(),
        });
        let sink = ui.agent_delta_sink("searcher#1").unwrap();
        sink("Comparing the two ");
        sink("benchmarks first\n");
        let mut guard = lock(&state);
        guard.agents[1].phase = Phase::Thinking;
        assert_eq!(guard.agents[1].activity, "writing");
        guard.selected = 1;
        let screen = render(&mut guard, 140, 30);
        assert!(
            screen.contains("✎ Comparing the two b"),
            "grid row: {screen}"
        );
        assert!(
            screen.contains("✎ Comparing the two benchmarks first"),
            "{screen}"
        );
    }
}
