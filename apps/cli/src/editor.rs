//! Interactive input for `nova chat`: a bordered input box with history, cursor
//! movement, multi-line input, paste, live `/command` and `@file` suggestions, and a
//! footer showing the permission mode. Also the numbered choice menu used for approvals.

use crate::term::{Key, SharedKeys};
use std::{
    io::Write,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const MAX_HISTORY: usize = 500;

pub enum Input {
    Submit(String),
    Exit,
}

pub struct Editor {
    keys: SharedKeys,
    history: Vec<String>,
    history_path: PathBuf,
    root: PathBuf,
    /// (name, description) of every slash command, built-in and custom.
    pub commands: Vec<(String, String)>,
    /// Rows from the top of the drawn block to the cursor row.
    cursor_row: usize,
    drawn: bool,
}

fn dim(text: &str) -> String {
    format!("\x1b[2m{text}\x1b[0m")
}

impl Editor {
    pub fn new(keys: SharedKeys, history_path: PathBuf, root: PathBuf) -> Self {
        let history = std::fs::read_to_string(&history_path)
            .map(|t| {
                t.lines()
                    .filter_map(|l| serde_json::from_str::<String>(l).ok())
                    .collect()
            })
            .unwrap_or_default();
        Self {
            keys,
            history,
            history_path,
            root,
            commands: Vec::new(),
            cursor_row: 0,
            drawn: false,
        }
    }

    fn remember(&mut self, entry: &str) {
        if entry.trim().is_empty() || self.history.last().is_some_and(|l| l == entry) {
            return;
        }
        self.history.push(entry.to_owned());
        if self.history.len() > MAX_HISTORY {
            self.history.remove(0);
        }
        if let Some(parent) = self.history_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let body: String = self
            .history
            .iter()
            .map(|h| serde_json::to_string(h).unwrap_or_default() + "\n")
            .collect();
        let _ = std::fs::write(&self.history_path, body);
    }

    fn suggestions(&self, buffer: &[char], cursor: usize) -> Vec<(String, String)> {
        let text: String = buffer.iter().collect();
        if text.starts_with('/') && !text.contains(char::is_whitespace) {
            let prefix = &text[1..];
            return self
                .commands
                .iter()
                .filter(|(name, _)| name.starts_with(prefix))
                .take(8)
                .map(|(n, d)| (format!("/{n}"), d.clone()))
                .collect();
        }
        let before: String = buffer[..cursor].iter().collect();
        let word = before.rsplit(char::is_whitespace).next().unwrap_or("");
        if let Some(partial) = word.strip_prefix('@') {
            return complete_path(&self.root, partial)
                .into_iter()
                .take(8)
                .map(|p| (format!("@{p}"), String::new()))
                .collect();
        }
        Vec::new()
    }

    fn render(&mut self, buffer: &[char], cursor: usize, footer: &str, extra: &[String]) {
        let width = crate::term::width().max(20);
        let inner = width - 6;
        let mut out = String::new();
        if self.drawn {
            out.push('\r');
            if self.cursor_row > 0 {
                out.push_str(&format!("\x1b[{}A", self.cursor_row));
            }
        }
        out.push_str("\x1b[J");
        out.push_str(&dim(&format!("╭{}╮", "─".repeat(width - 2))));
        out.push_str("\r\n");
        // Wrap logical lines; remember where the cursor lands.
        let mut rows: Vec<String> = Vec::new();
        let (mut cursor_pos, mut row, mut col) = (None, 0usize, 0usize);
        let mut current = String::new();
        for (index, ch) in buffer.iter().enumerate() {
            if index == cursor {
                cursor_pos = Some((row, col));
            }
            if *ch == '\n' {
                rows.push(std::mem::take(&mut current));
                row += 1;
                col = 0;
                continue;
            }
            if col == inner {
                rows.push(std::mem::take(&mut current));
                row += 1;
                col = 0;
            }
            current.push(*ch);
            col += 1;
        }
        if col == inner && cursor == buffer.len() {
            rows.push(std::mem::take(&mut current));
            row += 1;
            col = 0;
        }
        rows.push(current);
        let (cursor_line, cursor_col) = cursor_pos.unwrap_or((row, col));
        for (index, text) in rows.iter().enumerate() {
            let prefix = if index == 0 { "> " } else { "  " };
            let pad = inner.saturating_sub(text.chars().count());
            out.push_str(&format!(
                "{} {prefix}{text}{} {}\r\n",
                dim("│"),
                " ".repeat(pad),
                dim("│")
            ));
        }
        out.push_str(&dim(&format!("╰{}╯", "─".repeat(width - 2))));
        let mut below = vec![footer.to_owned()];
        below.extend(extra.iter().cloned());
        for line in &below {
            out.push_str("\r\n");
            out.push_str(
                &line
                    .chars()
                    .take(width.saturating_sub(1))
                    .collect::<String>(),
            );
        }
        let total = 1 + rows.len() + 1 + below.len();
        let target = 1 + cursor_line;
        out.push_str(&format!("\x1b[{}A\r", total - 1 - target));
        out.push_str(&format!("\x1b[{}C", 4 + cursor_col));
        self.cursor_row = target;
        self.drawn = true;
        print!("{out}");
        let _ = std::io::stdout().flush();
    }

    /// Replace the box with the submitted text, as it should stay in the transcript.
    fn settle(&mut self, text: &str) {
        let mut out = String::from("\r");
        if self.cursor_row > 0 {
            out.push_str(&format!("\x1b[{}A", self.cursor_row));
        }
        out.push_str("\x1b[J");
        for (index, line) in text.split('\n').enumerate() {
            let prefix = if index == 0 { "> " } else { "  " };
            out.push_str(&dim(&format!("{prefix}{line}")));
            out.push_str("\r\n");
        }
        print!("{out}");
        let _ = std::io::stdout().flush();
        self.drawn = false;
        self.cursor_row = 0;
    }

    /// Read one message. `footer` renders the status line under the box; `cycle` is
    /// called on Shift+Tab (it switches the permission mode).
    pub fn read(
        &mut self,
        initial: &str,
        footer: &mut dyn FnMut() -> String,
        cycle: &mut dyn FnMut(),
    ) -> Input {
        let mut buffer: Vec<char> = initial.chars().collect();
        let mut cursor = buffer.len();
        let mut history_index = self.history.len();
        let mut draft: Vec<char> = Vec::new();
        let mut hint: Option<(String, Instant)> = None;
        let mut last_ctrl_c: Option<Instant> = None;
        let mut last_esc: Option<Instant> = None;
        let mut show_help = false;
        let mut selected = 0usize;
        loop {
            let suggestions = self.suggestions(&buffer, cursor);
            selected = selected.min(suggestions.len().saturating_sub(1));
            let mut extra: Vec<String> = suggestions
                .iter()
                .enumerate()
                .map(|(i, (name, desc))| {
                    let line = format!("  {name:<24} {desc}");
                    if i == selected {
                        format!("\x1b[36m{line}\x1b[0m")
                    } else {
                        dim(&line)
                    }
                })
                .collect();
            if show_help {
                extra.extend(SHORTCUTS.iter().map(|l| dim(&format!("  {l}"))));
            }
            let mut foot = footer();
            if let Some((text, at)) = &hint {
                if at.elapsed() < Duration::from_secs(2) {
                    foot = format!("\x1b[33m  {text}\x1b[0m");
                } else {
                    hint = None;
                }
            }
            self.render(&buffer, cursor, &foot, &extra);
            let (key, closed) = {
                let keys = self.keys.clone();
                let mut keys = keys.lock().unwrap_or_else(|e| e.into_inner());
                let key = keys.next(Duration::from_millis(500));
                let closed = key.is_none() && keys.closed();
                (key, closed)
            };
            if closed {
                self.settle("");
                return Input::Exit;
            }
            let Some(key) = key else { continue };
            if key != Key::Esc {
                last_esc = None;
            }
            if key != Key::Ctrl('c') {
                last_ctrl_c = None;
            }
            let line_start =
                |b: &[char], c: usize| b[..c].iter().rposition(|x| *x == '\n').map_or(0, |i| i + 1);
            let line_end = |b: &[char], c: usize| {
                b[c..]
                    .iter()
                    .position(|x| *x == '\n')
                    .map_or(b.len(), |i| c + i)
            };
            match key {
                Key::Char('?') if buffer.is_empty() => show_help = !show_help,
                Key::Char(c) => {
                    show_help = false;
                    buffer.insert(cursor, c);
                    cursor += 1;
                }
                Key::Paste(text) => {
                    for c in text.chars() {
                        buffer.insert(cursor, c);
                        cursor += 1;
                    }
                }
                Key::Newline => {
                    buffer.insert(cursor, '\n');
                    cursor += 1;
                }
                Key::Enter => {
                    if cursor > 0 && buffer[cursor - 1] == '\\' {
                        buffer[cursor - 1] = '\n';
                        continue;
                    }
                    let text: String = buffer.iter().collect();
                    // Enter on the slash menu runs the highlighted command.
                    let text = match suggestions.get(selected) {
                        Some((name, _))
                            if text.starts_with('/')
                                && !self.commands.iter().any(|(n, _)| format!("/{n}") == text) =>
                        {
                            name.clone()
                        }
                        _ => text,
                    };
                    if text.trim().is_empty() {
                        continue;
                    }
                    self.settle(&text);
                    self.remember(&text);
                    return Input::Submit(text);
                }
                Key::Tab => {
                    if let Some((name, _)) = suggestions.get(selected) {
                        let before: String = buffer[..cursor].iter().collect();
                        let start = if name.starts_with('/') {
                            0
                        } else {
                            before
                                .rfind(char::is_whitespace)
                                .map_or(0, |i| before[..=i].chars().count())
                        };
                        let mut replacement: Vec<char> = name.chars().collect();
                        if !name.ends_with('/') {
                            replacement.push(' ');
                        }
                        buffer.splice(start..cursor, replacement.iter().copied());
                        cursor = start + replacement.len();
                    }
                }
                Key::ShiftTab => cycle(),
                Key::Backspace if cursor > 0 => {
                    cursor -= 1;
                    buffer.remove(cursor);
                }
                Key::Delete if cursor < buffer.len() => {
                    buffer.remove(cursor);
                }
                Key::Left => cursor = cursor.saturating_sub(1),
                Key::Right => cursor = (cursor + 1).min(buffer.len()),
                Key::Home | Key::Ctrl('a') => cursor = line_start(&buffer, cursor),
                Key::End | Key::Ctrl('e') => cursor = line_end(&buffer, cursor),
                Key::Up | Key::Down if !suggestions.is_empty() => {
                    selected = if key == Key::Up {
                        selected.checked_sub(1).unwrap_or(suggestions.len() - 1)
                    } else {
                        (selected + 1) % suggestions.len()
                    };
                }
                Key::Up if line_start(&buffer, cursor) > 0 => {
                    let start = line_start(&buffer, cursor);
                    let column = cursor - start;
                    let previous = line_start(&buffer, start - 1);
                    cursor = (previous + column).min(start - 1);
                }
                Key::Down if line_end(&buffer, cursor) < buffer.len() => {
                    let start = line_start(&buffer, cursor);
                    let column = cursor - start;
                    let next = line_end(&buffer, cursor) + 1;
                    cursor = (next + column).min(line_end(&buffer, next));
                }
                Key::Up if history_index > 0 => {
                    if history_index == self.history.len() {
                        draft = buffer.clone();
                    }
                    history_index -= 1;
                    buffer = self.history[history_index].chars().collect();
                    cursor = buffer.len();
                }
                Key::Down if history_index < self.history.len() => {
                    history_index += 1;
                    buffer = if history_index == self.history.len() {
                        draft.clone()
                    } else {
                        self.history[history_index].chars().collect()
                    };
                    cursor = buffer.len();
                }
                Key::Ctrl('u') => {
                    let start = line_start(&buffer, cursor);
                    buffer.drain(start..cursor);
                    cursor = start;
                }
                Key::Ctrl('k') => {
                    let end = line_end(&buffer, cursor);
                    buffer.drain(cursor..end);
                }
                Key::Ctrl('w') => {
                    let mut start = cursor;
                    while start > 0 && buffer[start - 1].is_whitespace() {
                        start -= 1;
                    }
                    while start > 0 && !buffer[start - 1].is_whitespace() {
                        start -= 1;
                    }
                    buffer.drain(start..cursor);
                    cursor = start;
                }
                Key::Ctrl('l') => {
                    print!("\x1b[2J\x1b[H");
                    self.drawn = false;
                    self.cursor_row = 0;
                }
                Key::Ctrl('d') if buffer.is_empty() => {
                    self.settle("");
                    return Input::Exit;
                }
                Key::Ctrl('d') if cursor < buffer.len() => {
                    buffer.remove(cursor);
                }
                Key::Ctrl('c') => {
                    if !buffer.is_empty() {
                        buffer.clear();
                        cursor = 0;
                    } else if last_ctrl_c.is_some_and(|t| t.elapsed() < Duration::from_secs(2)) {
                        self.settle("");
                        return Input::Exit;
                    } else {
                        last_ctrl_c = Some(Instant::now());
                        hint = Some(("Press Ctrl-C again to exit".into(), Instant::now()));
                    }
                }
                Key::Esc => {
                    if show_help {
                        show_help = false;
                    } else if !buffer.is_empty() {
                        if last_esc.is_some_and(|t| t.elapsed() < Duration::from_secs(1)) {
                            buffer.clear();
                            cursor = 0;
                            last_esc = None;
                        } else {
                            last_esc = Some(Instant::now());
                            hint = Some(("Esc again to clear".into(), Instant::now()));
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

const SHORTCUTS: &[&str] = &[
    "! for shell mode         / for commands          @ for file paths",
    "# to save a memory       \\ + Enter for newline   Option+Enter newline",
    "Shift+Tab: cycle modes   Esc: interrupt / clear  Ctrl-C twice: exit",
    "↑/↓: history             Ctrl-L: clear screen    Ctrl-D: exit",
];

/// Paths under `root` matching `partial` (relative), directories with a trailing `/`.
pub fn complete_path(root: &Path, partial: &str) -> Vec<String> {
    if partial.contains("..") {
        return Vec::new();
    }
    let (dir, prefix) = match partial.rfind('/') {
        Some(i) => (&partial[..=i], &partial[i + 1..]),
        None => ("", partial),
    };
    let Ok(entries) = std::fs::read_dir(root.join(dir)) else {
        return Vec::new();
    };
    let mut found: Vec<String> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            if !name.starts_with(prefix)
                || name == ".git"
                || (name.starts_with('.') && !prefix.starts_with('.'))
            {
                return None;
            }
            let is_dir = e.file_type().is_ok_and(|t| t.is_dir());
            Some(format!("{dir}{name}{}", if is_dir { "/" } else { "" }))
        })
        .collect();
    found.sort();
    found
}

/// A numbered choice in a box: digits pick directly, ↑/↓ + Enter select, Esc cancels.
/// One line of text in raw mode: `hint` above, `label` before the cursor. Enter returns
/// the trimmed text; Esc or Ctrl-C returns `None`; Ctrl-U clears the line.
pub fn prompt_line(keys: &SharedKeys, hint: &str, label: &str, initial: &str) -> Option<String> {
    let mut text = initial.to_owned();
    if !hint.is_empty() {
        print!("\r\x1b[2m{hint}\x1b[0m\r\n");
    }
    let result = loop {
        print!("\r\x1b[K\x1b[36m{label}\x1b[0m {text}");
        let _ = std::io::stdout().flush();
        let key = keys
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .next(Duration::from_millis(500));
        match key {
            Some(Key::Char(c)) if !c.is_control() => text.push(c),
            Some(Key::Paste(pasted)) => {
                text.extend(pasted.chars().filter(|c| !c.is_control()));
            }
            Some(Key::Backspace) => {
                text.pop();
            }
            Some(Key::Ctrl('u')) => text.clear(),
            Some(Key::Enter) => break Some(text.trim().to_owned()),
            Some(Key::Esc | Key::Ctrl('c')) => break None,
            None if keys.lock().unwrap_or_else(|e| e.into_inner()).closed() => break None,
            _ => {}
        }
    };
    print!("\r\n");
    let _ = std::io::stdout().flush();
    result
}

pub fn choose(keys: &SharedKeys, title: &[String], options: &[String]) -> Option<usize> {
    let width = crate::term::width().clamp(30, 100);
    let mut selected = 0usize;
    let mut drawn_rows = 0usize;
    loop {
        let mut out = String::new();
        if drawn_rows > 0 {
            out.push_str(&format!("\r\x1b[{}A\x1b[J", drawn_rows - 1));
        }
        let mut lines: Vec<String> = vec![format!("\x1b[33m╭{}╮\x1b[0m", "─".repeat(width - 2))];
        let pad = |text: &str, visible: usize| {
            format!(
                "\x1b[33m│\x1b[0m {text}{} \x1b[33m│\x1b[0m",
                " ".repeat((width - 4).saturating_sub(visible))
            )
        };
        for line in title {
            let line: String = line.chars().take(width - 4).collect();
            lines.push(pad(&line, line.chars().count()));
        }
        for (index, option) in options.iter().enumerate() {
            let text: String = format!("{}. {option}", index + 1)
                .chars()
                .take(width - 6)
                .collect();
            let visible = text.chars().count() + 2;
            let shown = if index == selected {
                format!("\x1b[36m❯ {text}\x1b[0m")
            } else {
                format!("  {text}")
            };
            lines.push(pad(&shown, visible));
        }
        lines.push(format!("\x1b[33m╰{}╯\x1b[0m", "─".repeat(width - 2)));
        out.push_str(&lines.join("\r\n"));
        drawn_rows = lines.len();
        print!("{out}");
        let _ = std::io::stdout().flush();
        let key = keys
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .next(Duration::from_millis(500));
        let finish = |choice: Option<usize>| {
            print!("\r\x1b[{}A\x1b[J", drawn_rows - 1);
            let _ = std::io::stdout().flush();
            choice
        };
        match key {
            Some(Key::Char(c)) if c.is_ascii_digit() => {
                let index = (c as usize).wrapping_sub('1' as usize);
                if index < options.len() {
                    return finish(Some(index));
                }
            }
            Some(Key::Up) => selected = selected.checked_sub(1).unwrap_or(options.len() - 1),
            Some(Key::Down | Key::Tab) => selected = (selected + 1) % options.len(),
            Some(Key::Enter) => return finish(Some(selected)),
            Some(Key::Esc | Key::Ctrl('c')) => return finish(None),
            None if keys.lock().unwrap_or_else(|e| e.into_inner()).closed() => return finish(None),
            _ => {}
        }
    }
}
