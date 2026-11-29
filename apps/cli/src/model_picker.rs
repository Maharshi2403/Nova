//! Interactive model picker (`/model` in chat, `nova models pick`): every model of every
//! connected provider, grouped by provider, ready ones first, filtered as you type.
//! Enter on a ready model selects it. Enter on one that still needs metadata opens a
//! short form (context window, output limit, prices, tool calling, tier) and saves it,
//! so a model from a provider Nova has no catalog for becomes usable without leaving.

use crate::term::{Key, RawMode, SharedKeys};
use harness_runtime::provider_config::{ProviderStore, SavedModel};
use ratatui::{
    Frame, Terminal,
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Clear, Paragraph},
};
use std::{io::Write, path::Path, time::Duration};

/// Names of models that are not chat/coding models (images, audio, embeddings, …).
fn is_chat_model(model_id: &str) -> bool {
    let id = model_id.to_ascii_lowercase();
    ![
        "image",
        "dall-e",
        "tts",
        "whisper",
        "audio",
        "transcribe",
        "embedding",
        "embed",
        "moderation",
        "realtime",
        "speech",
        "sora",
        "rerank",
    ]
    .iter()
    .any(|word| id.contains(word))
}

#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Selected(String),
    Cancelled,
}

#[derive(Debug, Clone)]
struct Form {
    model: SavedModel,
    fields: [String; 6],
    focus: usize,
    error: Option<String>,
}

const FIELDS: [&str; 6] = [
    "Context window (tokens)",
    "Max output tokens",
    "Input price (USD per 1M tokens)",
    "Output price (USD per 1M tokens)",
    "Supports tool calling (y/n)",
    "Tier (low, medium, high)",
];

impl Form {
    fn new(model: &SavedModel) -> Self {
        let num = |v: Option<u32>| v.map(|n| n.to_string()).unwrap_or_default();
        let price = |v: Option<f64>| v.map(|n| n.to_string()).unwrap_or_default();
        Self {
            model: model.clone(),
            fields: [
                num(model.context_window),
                num(model.max_output_tokens),
                price(model.input_usd_per_million_tokens),
                price(model.output_usd_per_million_tokens),
                if model.structured_output { "y" } else { "" }.into(),
                model.tier.clone(),
            ],
            focus: 0,
            error: None,
        }
    }

    /// The model with the form's values, or why they are not usable.
    fn build(&self) -> Result<SavedModel, String> {
        let int = |i: usize| -> Result<u32, String> {
            self.fields[i]
                .trim()
                .replace([',', '_'], "")
                .parse::<u32>()
                .map_err(|_| format!("{} must be a whole number", FIELDS[i]))
        };
        let price = |i: usize| -> Result<f64, String> {
            self.fields[i]
                .trim()
                .trim_start_matches('$')
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite() && *v >= 0.0)
                .ok_or_else(|| format!("{} must be a number of dollars, 0 or more", FIELDS[i]))
        };
        let mut model = self.model.clone();
        model.context_window = Some(int(0)?);
        model.max_output_tokens = Some(int(1)?);
        model.input_usd_per_million_tokens = Some(price(2)?);
        model.output_usd_per_million_tokens = Some(price(3)?);
        model.structured_output = match self.fields[4].trim().to_ascii_lowercase().as_str() {
            "y" | "yes" | "true" => true,
            "n" | "no" | "false" => false,
            _ => return Err("Supports tool calling: answer y or n".into()),
        };
        model.tier = self.fields[5].trim().to_ascii_lowercase();
        if !model.structured_output {
            return Err("Nova's agents need tool calling; this model cannot be used".into());
        }
        if model.context_window.is_some_and(|c| c < 8192) {
            return Err("the context window must be at least 8192 tokens".into());
        }
        if model.max_output_tokens == Some(0) {
            return Err("max output tokens must be more than 0".into());
        }
        if !["low", "medium", "high"].contains(&model.tier.as_str()) {
            return Err("tier must be low, medium or high".into());
        }
        model.metadata_source = "operator configured".into();
        Ok(model)
    }
}

pub struct Picker {
    models: Vec<SavedModel>,
    /// Provider order as connected.
    providers: Vec<String>,
    current: String,
    filter: String,
    show_all: bool,
    selected: usize,
    form: Option<Form>,
    notice: Option<String>,
}

impl Picker {
    pub fn new(models: Vec<SavedModel>, providers: Vec<String>, current: &str) -> Self {
        let mut picker = Self {
            models,
            providers,
            current: current.to_owned(),
            filter: String::new(),
            show_all: false,
            selected: 0,
            form: None,
            notice: None,
        };
        let visible = picker.visible();
        picker.selected = visible
            .iter()
            .position(|&i| picker.models[i].id == current)
            .unwrap_or(0);
        picker
    }

    /// Indexes of the listed models: grouped by provider, ready first, then by name.
    fn visible(&self) -> Vec<usize> {
        let words: Vec<String> = self
            .filter
            .to_ascii_lowercase()
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        let mut out: Vec<usize> = (0..self.models.len())
            .filter(|&i| {
                let m = &self.models[i];
                (self.show_all || is_chat_model(&m.model_id) || m.ready())
                    && words.iter().all(|w| m.id.to_ascii_lowercase().contains(w))
            })
            .collect();
        let rank = |p: &str| {
            self.providers
                .iter()
                .position(|x| x == p)
                .unwrap_or(usize::MAX)
        };
        out.sort_by(|&a, &b| {
            let (a, b) = (&self.models[a], &self.models[b]);
            rank(&a.provider)
                .cmp(&rank(&b.provider))
                .then(a.provider.cmp(&b.provider))
                .then(b.ready().cmp(&a.ready()))
                .then(a.model_id.cmp(&b.model_id))
        });
        out
    }

    fn hidden(&self) -> usize {
        self.models
            .iter()
            .filter(|m| !self.show_all && !is_chat_model(&m.model_id) && !m.ready())
            .count()
    }

    /// Handle one key. `save` stores a configured model.
    pub fn key(
        &mut self,
        key: Key,
        save: &mut dyn FnMut(SavedModel) -> Result<(), String>,
    ) -> Option<Outcome> {
        if let Some(form) = &mut self.form {
            match key {
                Key::Esc => self.form = None,
                Key::Up | Key::ShiftTab => {
                    form.focus = (form.focus + FIELDS.len() - 1) % FIELDS.len()
                }
                Key::Down | Key::Tab => form.focus = (form.focus + 1) % FIELDS.len(),
                Key::Backspace => {
                    form.fields[form.focus].pop();
                }
                Key::Char(c) => form.fields[form.focus].push(c),
                Key::Paste(text) => form.fields[form.focus].push_str(text.trim()),
                Key::Enter if form.focus + 1 < FIELDS.len() => form.focus += 1,
                Key::Enter => match form.build().and_then(|m| {
                    let id = m.id.clone();
                    save(m.clone()).map(|()| (id, m))
                }) {
                    Ok((id, model)) => {
                        if let Some(row) = self.models.iter_mut().find(|r| r.id == id) {
                            *row = model;
                        }
                        self.form = None;
                        return Some(Outcome::Selected(id));
                    }
                    Err(e) => form.error = Some(e),
                },
                Key::Ctrl('c') => return Some(Outcome::Cancelled),
                _ => {}
            }
            return None;
        }
        let visible = self.visible();
        match key {
            Key::Esc | Key::Ctrl('c') => return Some(Outcome::Cancelled),
            Key::Up => self.selected = self.selected.saturating_sub(1),
            Key::Down => self.selected = (self.selected + 1).min(visible.len().saturating_sub(1)),
            Key::Home => self.selected = 0,
            Key::End => self.selected = visible.len().saturating_sub(1),
            Key::Tab => {
                self.show_all = !self.show_all;
                self.selected = 0;
            }
            Key::Backspace => {
                self.filter.pop();
                self.selected = 0;
            }
            Key::Char(c) => {
                self.filter.push(c);
                self.selected = 0;
            }
            Key::Enter => {
                let &i = visible.get(self.selected)?;
                let model = &self.models[i];
                if model.ready() {
                    return Some(Outcome::Selected(model.id.clone()));
                }
                self.notice = None;
                self.form = Some(Form::new(model));
            }
            _ => {}
        }
        None
    }

    pub fn draw(&self, frame: &mut Frame) {
        let area = frame.area();
        let dim = Style::default().fg(Color::DarkGray);
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(3),
                Constraint::Min(3),
                Constraint::Length(1),
            ])
            .split(area);
        let ready = self.models.iter().filter(|m| m.ready()).count();
        let search = Paragraph::new(Line::from(vec![
            Span::styled("search ", dim),
            Span::styled(
                format!("{}▏", self.filter),
                Style::default().add_modifier(Modifier::BOLD),
            ),
        ]))
        .block(
            Block::bordered()
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(Color::Cyan))
                .title(Line::from(vec![
                    Span::styled(
                        " Select model ",
                        Style::default().add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!(
                            "· {} providers · {ready} ready of {} ",
                            self.providers.len(),
                            self.models.len()
                        ),
                        dim,
                    ),
                ])),
        );
        frame.render_widget(search, rows[0]);
        // The list, with a header row per provider; keep the selection in view.
        let visible = self.visible();
        let mut lines: Vec<Line> = Vec::new();
        let mut selected_line = 0;
        let mut last_provider: Option<&str> = None;
        for (pos, &i) in visible.iter().enumerate() {
            let m = &self.models[i];
            if last_provider != Some(m.provider.as_str()) {
                let count = visible
                    .iter()
                    .filter(|&&j| self.models[j].provider == m.provider)
                    .count();
                let ready = visible
                    .iter()
                    .filter(|&&j| self.models[j].provider == m.provider && self.models[j].ready())
                    .count();
                if last_provider.is_some() {
                    lines.push(Line::raw(""));
                }
                lines.push(Line::from(vec![
                    Span::styled(
                        format!(" {} ", m.provider),
                        Style::default()
                            .fg(Color::Black)
                            .bg(Color::Cyan)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(format!("  {ready} ready · {count} models"), dim),
                ]));
                last_provider = Some(m.provider.as_str());
            }
            let is_sel = pos == self.selected;
            if is_sel {
                selected_line = lines.len();
            }
            let pointer = if is_sel { "❯ " } else { "  " };
            let current = if m.id == self.current {
                " ● current"
            } else {
                ""
            };
            let mut spans = vec![
                Span::styled(pointer, Style::default().fg(Color::Cyan)),
                if m.ready() {
                    Span::styled("✓ ", Style::default().fg(Color::Green))
                } else {
                    Span::styled("○ ", Style::default().fg(Color::Yellow))
                },
                Span::styled(
                    format!("{:<34}", m.model_id),
                    if is_sel {
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default()
                    },
                ),
            ];
            if m.ready() {
                spans.push(Span::styled(
                    format!(
                        " {:<6} ctx {:>6}  out {:>6}  ${}/${} per 1M",
                        m.tier,
                        crate::dashboard::tokens(u64::from(m.context_window.unwrap_or(0))),
                        crate::dashboard::tokens(u64::from(m.max_output_tokens.unwrap_or(0))),
                        trim_price(m.input_usd_per_million_tokens.unwrap_or(0.0)),
                        trim_price(m.output_usd_per_million_tokens.unwrap_or(0.0)),
                    ),
                    dim,
                ));
            } else {
                spans.push(Span::styled(
                    " needs setup · Enter to add its limits and prices",
                    Style::default().fg(Color::Yellow),
                ));
            }
            spans.push(Span::styled(
                current,
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ));
            lines.push(Line::from(spans));
        }
        if visible.is_empty() {
            lines.push(Line::from(Span::styled(
                "  No model matches. Backspace to edit the search.",
                dim,
            )));
        }
        let height = usize::from(rows[1].height.saturating_sub(2));
        let skip = (selected_line + 2).saturating_sub(height);
        let shown: Vec<Line> = lines.into_iter().skip(skip).collect();
        frame.render_widget(
            Paragraph::new(shown).block(
                Block::bordered()
                    .border_type(BorderType::Rounded)
                    .border_style(dim),
            ),
            rows[1],
        );
        let hidden = self.hidden();
        let mut help = vec![
            Span::styled(" ↑↓", Style::default().fg(Color::Cyan)),
            Span::styled(" move  ", dim),
            Span::styled("type", Style::default().fg(Color::Cyan)),
            Span::styled(" filter  ", dim),
            Span::styled("enter", Style::default().fg(Color::Cyan)),
            Span::styled(" select / set up  ", dim),
            Span::styled("tab", Style::default().fg(Color::Cyan)),
            Span::styled(
                if self.show_all {
                    " hide non-chat models  ".to_owned()
                } else {
                    format!(" show {hidden} non-chat models  ")
                },
                dim,
            ),
            Span::styled("esc", Style::default().fg(Color::Cyan)),
            Span::styled(" cancel", dim),
        ];
        if let Some(note) = &self.notice {
            help.push(Span::styled(
                format!("   {note}"),
                Style::default().fg(Color::Yellow),
            ));
        }
        frame.render_widget(Paragraph::new(Line::from(help)), rows[2]);
        if let Some(form) = &self.form {
            draw_form(frame, area, form);
        }
    }
}

fn trim_price(v: f64) -> String {
    let s = format!("{v:.4}");
    s.trim_end_matches('0').trim_end_matches('.').to_owned()
}

fn draw_form(frame: &mut Frame, area: Rect, form: &Form) {
    let width = area.width.clamp(40, 76);
    let height = (FIELDS.len() as u16) * 2 + 7;
    let rect = Rect {
        x: area.x + area.width.saturating_sub(width) / 2,
        y: area.y + area.height.saturating_sub(height) / 2,
        width,
        height: height.min(area.height),
    };
    frame.render_widget(Clear, rect);
    let dim = Style::default().fg(Color::DarkGray);
    let mut lines = vec![
        Line::from(Span::styled(
            "Nova needs these to use the model. Take them from the provider's",
            dim,
        )),
        Line::from(Span::styled(
            "models/pricing page; prices only estimate spend.",
            dim,
        )),
        Line::raw(""),
    ];
    for (i, label) in FIELDS.iter().enumerate() {
        let focused = i == form.focus;
        lines.push(Line::from(vec![
            Span::styled(
                if focused { "❯ " } else { "  " },
                Style::default().fg(Color::Cyan),
            ),
            Span::styled(
                format!("{label:<34}"),
                if focused {
                    Style::default().add_modifier(Modifier::BOLD)
                } else {
                    dim
                },
            ),
            Span::styled(
                format!("{}{}", form.fields[i], if focused { "▏" } else { "" }),
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            ),
        ]));
        lines.push(Line::raw(""));
    }
    lines.push(match &form.error {
        Some(e) => Line::from(Span::styled(e.clone(), Style::default().fg(Color::Red))),
        None => Line::from(Span::styled(
            "Enter next field · Enter on the last saves and selects · Esc back",
            dim,
        )),
    });
    frame.render_widget(
        Paragraph::new(lines).block(
            Block::bordered()
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(Color::Yellow))
                .title(Span::styled(
                    format!(" Set up {} ", form.model.id),
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                )),
        ),
        rect,
    );
}

/// Run the picker on the terminal. `Ok(None)` when cancelled or nothing is connected.
pub fn pick(keys: &SharedKeys, data_dir: &Path, current: &str) -> Result<Option<String>, String> {
    let store = ProviderStore::new(data_dir);
    let settings = store.load()?;
    if settings.providers.is_empty() {
        return Err("no provider is connected; run `nova providers add <name>`".into());
    }
    let providers = settings.providers.iter().map(|p| p.id.clone()).collect();
    let mut picker = Picker::new(settings.models, providers, current);
    let raw = RawMode::enable();
    print!("\x1b[?1049h\x1b[?25l");
    let _ = std::io::stdout().flush();
    let result = (|| {
        let mut terminal =
            Terminal::new(CrosstermBackend::new(std::io::stdout())).map_err(|e| e.to_string())?;
        terminal.clear().map_err(|e| e.to_string())?;
        // Keys typed before the picker opened must not choose anything.
        while keys
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .next(Duration::ZERO)
            .is_some()
        {}
        loop {
            terminal
                .draw(|f| picker.draw(f))
                .map_err(|e| e.to_string())?;
            let key = keys
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .next(Duration::from_millis(250));
            let Some(key) = key else {
                if keys.lock().unwrap_or_else(|e| e.into_inner()).closed() {
                    return Ok(None);
                }
                continue;
            };
            let mut save = |row: SavedModel| crate::providers::save_model(&store, row);
            match picker.key(key, &mut save) {
                Some(Outcome::Selected(id)) => return Ok(Some(id)),
                Some(Outcome::Cancelled) => return Ok(None),
                None => {}
            }
        }
    })();
    print!("\x1b[?25h\x1b[?1049l");
    let _ = std::io::stdout().flush();
    drop(raw);
    result
}

/// `nova models pick`: choose a model, then the use cases it becomes the default for.
pub fn pick_default(data_dir: &Path) -> Result<String, String> {
    use std::io::IsTerminal;
    if !(std::io::stdin().is_terminal() && std::io::stdout().is_terminal()) {
        return Err(
            "`nova models pick` needs an interactive terminal; use `nova routes set`".into(),
        );
    }
    pick_default_with(&crate::term::Keys::start(), data_dir)
}

/// [`pick_default`] on an already running key reader (the settings menu, chat).
pub fn pick_default_with(keys: &SharedKeys, data_dir: &Path) -> Result<String, String> {
    let store = ProviderStore::new(data_dir);
    let current = store
        .load()?
        .routes
        .get("coding")
        .cloned()
        .unwrap_or_default();
    let Some(id) = pick(keys, data_dir, &current)? else {
        return Ok("No change.".into());
    };
    let scopes: [(&str, &[&str]); 6] = [
        (
            "Every team (dev, research, explain, career) and planning",
            &["coding", "research", "explain", "career", "planning"],
        ),
        ("dev team (coding)", &["coding"]),
        ("research team", &["research"]),
        ("explain team", &["explain"]),
        ("career team", &["career"]),
        ("planning (nova goal)", &["planning"]),
    ];
    let raw = RawMode::enable();
    let choice = crate::editor::choose(
        keys,
        &[format!("Make {id} the default for")],
        &scopes
            .iter()
            .map(|(label, _)| (*label).to_owned())
            .collect::<Vec<_>>(),
    );
    drop(raw);
    let Some(choice) = choice else {
        return Ok("No change.".into());
    };
    for use_case in scopes[choice].1 {
        crate::providers::set_route(&store, use_case, &id)?;
    }
    Ok(format!(
        "{id} is now the default for {}. Use `nova chat --model ID` or /model to override.",
        scopes[choice].1.join(", ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;

    fn model(provider: &str, id: &str, ready: bool) -> SavedModel {
        SavedModel {
            id: format!("{provider}/{id}"),
            provider: provider.into(),
            model_id: id.into(),
            display_name: id.into(),
            context_window: ready.then_some(200_000),
            max_output_tokens: ready.then_some(32_000),
            input_usd_per_million_tokens: ready.then_some(1.25),
            output_usd_per_million_tokens: ready.then_some(10.0),
            cached_input_usd_per_million_tokens: None,
            cache_write_usd_per_million_tokens: None,
            structured_output: ready,
            tier: "medium".into(),
            metadata_source: "test".into(),
        }
    }

    fn sample() -> Picker {
        Picker::new(
            vec![
                model("openai", "gpt-6-luna", true),
                model("openai", "gpt-4o-mini", false),
                model("openai", "gpt-image-2", false),
                model("DeepSeek", "deepseek-flash", false),
                model("DeepSeek", "deepseek-v4-pro", false),
                model("openai", "gpt-6.1-sol", true),
            ],
            vec!["openai".into(), "DeepSeek".into()],
            "openai/gpt-6.1-sol",
        )
    }

    fn screen(picker: &Picker) -> String {
        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        terminal.draw(|f| picker.draw(f)).unwrap();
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

    fn no_save(_: SavedModel) -> Result<(), String> {
        panic!("nothing should be saved")
    }

    #[test]
    fn every_provider_is_listed_with_ready_models_first() {
        let picker = sample();
        let ids: Vec<&str> = picker
            .visible()
            .iter()
            .map(|&i| picker.models[i].id.as_str())
            .collect();
        assert_eq!(
            ids,
            [
                "openai/gpt-6-luna",
                "openai/gpt-6.1-sol",
                "openai/gpt-4o-mini",
                "DeepSeek/deepseek-flash",
                "DeepSeek/deepseek-v4-pro",
            ],
            "image models are hidden until Tab"
        );
        assert_eq!(picker.selected, 1, "starts on the current model");
        let text = screen(&picker);
        assert!(text.contains(" openai "), "{text}");
        assert!(text.contains(" DeepSeek "), "{text}");
        assert!(text.contains("deepseek-v4-pro"), "{text}");
        assert!(text.contains("● current"), "{text}");
        assert!(text.contains("needs setup"), "{text}");
        assert!(text.contains("2 ready of 6"), "{text}");
    }

    #[test]
    fn typing_filters_and_enter_selects_a_ready_model() {
        let mut picker = sample();
        for c in "luna".chars() {
            assert_eq!(picker.key(Key::Char(c), &mut no_save), None);
        }
        assert_eq!(picker.visible().len(), 1);
        assert_eq!(
            picker.key(Key::Enter, &mut no_save),
            Some(Outcome::Selected("openai/gpt-6-luna".into()))
        );
        let mut picker = sample();
        picker.key(Key::Tab, &mut no_save);
        assert_eq!(picker.visible().len(), 6, "tab shows every model");
        assert_eq!(picker.key(Key::Esc, &mut no_save), Some(Outcome::Cancelled));
    }

    #[test]
    fn a_model_that_needs_setup_is_configured_in_a_form_then_selected() {
        let mut picker = sample();
        for c in "v4".chars() {
            picker.key(Key::Char(c), &mut no_save);
        }
        picker.key(Key::Enter, &mut no_save);
        assert!(picker.form.is_some());
        assert!(screen(&picker).contains("Set up DeepSeek/deepseek-v4-pro"));
        let mut saved = Vec::new();
        let mut save = |row: SavedModel| {
            saved.push(row);
            Ok(())
        };
        let typed = ["128000", "8000", "0.27", "1.10", "y"];
        for value in typed {
            for c in value.chars() {
                picker.key(Key::Char(c), &mut save);
            }
            picker.key(Key::Enter, &mut save);
        }
        // Tier keeps its prefilled value; Enter on the last field saves.
        let outcome = picker.key(Key::Enter, &mut save);
        assert_eq!(
            outcome,
            Some(Outcome::Selected("DeepSeek/deepseek-v4-pro".into()))
        );
        assert_eq!(saved.len(), 1);
        let row = &saved[0];
        assert!(row.ready());
        assert_eq!(row.context_window, Some(128_000));
        assert_eq!(row.output_usd_per_million_tokens, Some(1.10));
        assert!(picker.models.iter().any(|m| m.id == row.id && m.ready()));
    }

    #[test]
    fn invalid_setup_values_are_explained_and_nothing_is_saved() {
        let mut picker = sample();
        for c in "flash".chars() {
            picker.key(Key::Char(c), &mut no_save);
        }
        picker.key(Key::Enter, &mut no_save);
        for value in ["4000", "1000", "1", "2", "n"] {
            for c in value.chars() {
                picker.key(Key::Char(c), &mut no_save);
            }
            picker.key(Key::Enter, &mut no_save);
        }
        assert_eq!(picker.key(Key::Enter, &mut no_save), None);
        let error = picker.form.as_ref().unwrap().error.clone().unwrap();
        assert!(error.contains("tool calling"), "{error}");
    }
}
