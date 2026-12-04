//! `nova settings` and `/settings` in chat: one interactive menu for every setting a
//! person changes by hand — permission mode, allow/ask/deny rules, code review, the
//! default model, web search, the worker Python and folder trust. It writes only Nova's
//! own settings files (`~/.nova/settings.json`, `.nova/settings.json`,
//! `.nova/settings.local.json`) and Nova's data directory; `.claude` files stay as they are.

use crate::term::{RawMode, SharedKeys};
use harness_core::permissions::{PermissionEngine, PermissionMode, PermissionSettings};
use harness_runtime::{claude_compat, provider_config::ProviderStore, review::ReviewMode};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

/// Which settings file a change goes to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    User,
    Project,
    Local,
}

impl Scope {
    pub const ALL: [Scope; 3] = [Scope::User, Scope::Project, Scope::Local];

    pub fn label(self) -> &'static str {
        match self {
            Scope::User => "user",
            Scope::Project => "project",
            Scope::Local => "local",
        }
    }

    fn describe(self) -> &'static str {
        match self {
            Scope::User => "Every project (~/.nova/settings.json)",
            Scope::Project => "This project, shared with the team (.nova/settings.json)",
            Scope::Local => "This project, only you (.nova/settings.local.json)",
        }
    }

    pub fn path(self, home: &Path, root: &Path) -> PathBuf {
        match self {
            Scope::User => home.join(".nova/settings.json"),
            Scope::Project => root.join(".nova/settings.json"),
            Scope::Local => root.join(".nova/settings.local.json"),
        }
    }
}

/// The three rule lists of `permissions`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum List {
    Allow,
    Ask,
    Deny,
}

impl List {
    pub fn key(self) -> &'static str {
        match self {
            List::Allow => "allow",
            List::Ask => "ask",
            List::Deny => "deny",
        }
    }

    fn describe(self) -> &'static str {
        match self {
            List::Allow => "Allow rules: run these without asking",
            List::Ask => "Ask rules: always ask first, even in acceptEdits or trusted mode",
            List::Deny => "Deny rules: never run these",
        }
    }
}

pub const MODES: [(PermissionMode, &str); 4] = [
    (
        PermissionMode::Default,
        "default      ask before edits and commands",
    ),
    (
        PermissionMode::AcceptEdits,
        "acceptEdits  edit files without asking; ask before commands",
    ),
    (
        PermissionMode::Plan,
        "plan         read and plan only; no edits or commands",
    ),
    (
        PermissionMode::Trusted,
        "trusted      run everything without asking (careful)",
    ),
];

const RULE_HINT: &str = "Examples: Bash(git status)  Bash(npm run test:*)  Edit(src/**)  \
                         Read  WebFetch(domain:docs.rs)  ·  Esc cancels";

/// Read a settings file as JSON; a missing file is empty.
pub fn read_file(path: &Path) -> Result<Map<String, Value>, String> {
    match std::fs::read(path) {
        Ok(bytes) if bytes.iter().all(u8::is_ascii_whitespace) => Ok(Map::new()),
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|e| format!("{} is not valid JSON: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    }
}

/// Write a settings file atomically, creating `.nova/` when needed.
pub fn write_file(path: &Path, map: &Map<String, Value>) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let mut body = serde_json::to_string_pretty(map).map_err(|e| e.to_string())?;
    body.push('\n');
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, body)
        .and_then(|()| std::fs::rename(&tmp, path))
        .map_err(|e| format!("cannot save {}: {e}", path.display()))
}

fn edit(path: &Path, change: impl FnOnce(&mut Map<String, Value>)) -> Result<(), String> {
    let mut map = read_file(path)?;
    change(&mut map);
    write_file(path, &map)
}

fn permissions(map: &mut Map<String, Value>) -> &mut Map<String, Value> {
    let entry = map
        .entry("permissions")
        .or_insert_with(|| Value::Object(Map::new()));
    if !entry.is_object() {
        *entry = Value::Object(Map::new());
    }
    entry.as_object_mut().expect("object")
}

pub fn rules(map: &Map<String, Value>, list: List) -> Vec<String> {
    map.get("permissions")
        .and_then(|p| p.get(list.key()))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|r| r.as_str().map(str::to_owned))
        .collect()
}

/// Check one rule with the same parser the permission engine uses.
pub fn validate_rule(rule: &str) -> Result<(), String> {
    if rule.is_empty() {
        return Err("the rule is empty".into());
    }
    PermissionEngine::new(
        PermissionSettings {
            allow: vec![rule.to_owned()],
            ..Default::default()
        },
        true,
    )
    .map(|_| ())
    .map_err(|e| format!("{rule}: {e}"))
}

/// Add a rule (once) to a list. `Ok(false)` when it was already there.
pub fn add_rule(path: &Path, list: List, rule: &str) -> Result<bool, String> {
    validate_rule(rule)?;
    let mut added = false;
    edit(path, |map| {
        let rules = permissions(map)
            .entry(list.key())
            .or_insert_with(|| Value::Array(vec![]));
        if !rules.is_array() {
            *rules = Value::Array(vec![]);
        }
        let rules = rules.as_array_mut().expect("array");
        if !rules.iter().any(|r| r.as_str() == Some(rule)) {
            rules.push(rule.into());
            added = true;
        }
    })?;
    Ok(added)
}

pub fn remove_rule(path: &Path, list: List, rule: &str) -> Result<(), String> {
    edit(path, |map| {
        if let Some(rules) = permissions(map)
            .get_mut(list.key())
            .and_then(Value::as_array_mut)
        {
            rules.retain(|r| r.as_str() != Some(rule));
        }
    })
}

/// Save (or with `None` clear) the permission mode of one settings file.
pub fn set_mode(path: &Path, mode: Option<PermissionMode>) -> Result<(), String> {
    edit(path, |map| {
        let permissions = permissions(map);
        match mode.and_then(|m| serde_json::to_value(m).ok()) {
            Some(value) => {
                permissions.insert("mode".into(), value);
            }
            None => {
                permissions.remove("mode");
            }
        }
    })
}

pub fn set_review(path: &Path, review: ReviewMode) -> Result<(), String> {
    let value = serde_json::to_value(review).map_err(|e| e.to_string())?;
    edit(path, |map| {
        map.insert("review".into(), value);
    })
}

/// Save how many subagents may run at once; `None` restores the default.
pub fn set_parallel(path: &Path, n: Option<usize>) -> Result<(), String> {
    edit(path, |map| match n {
        Some(n) => {
            map.insert("max_parallel_agents".into(), n.into());
        }
        None => {
            map.remove("max_parallel_agents");
        }
    })
}

fn parallel_of(map: &Map<String, Value>) -> Option<usize> {
    map.get("max_parallel_agents")
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
}

fn mode_of(map: &Map<String, Value>) -> Option<PermissionMode> {
    map.get("permissions")
        .and_then(|p| p.get("mode"))
        .and_then(|m| serde_json::from_value(m.clone()).ok())
}

fn review_of(map: &Map<String, Value>) -> Option<ReviewMode> {
    map.get("review")
        .and_then(|m| serde_json::from_value(m.clone()).ok())
}

/// What the person changed, so chat can apply it to the open session.
#[derive(Debug, Default)]
pub struct Changes {
    /// A permission mode chosen in the menu (for this session or saved).
    pub mode: Option<PermissionMode>,
    /// Settings files or folder trust changed: reopen the session to load them.
    pub reload: bool,
}

struct Menu<'a> {
    keys: &'a SharedKeys,
    data_dir: &'a Path,
    root: &'a Path,
    home: &'a Path,
    /// `Some` inside chat: the session's current mode, and "this session only" is offered.
    session_mode: Option<PermissionMode>,
    changes: Changes,
}

fn ask(keys: &SharedKeys, title: &[String], options: &[String]) -> Option<usize> {
    let raw = RawMode::enable();
    let choice = crate::editor::choose(keys, title, options);
    drop(raw);
    choice
}

fn line(keys: &SharedKeys, hint: &str, label: &str, initial: &str) -> Option<String> {
    let raw = RawMode::enable();
    let text = crate::editor::prompt_line(keys, hint, label, initial);
    drop(raw);
    text.filter(|t| !t.is_empty())
}

impl Menu<'_> {
    fn file(&self, scope: Scope) -> Result<Map<String, Value>, String> {
        read_file(&scope.path(self.home, self.root))
    }

    /// Write a project file without losing the folder's trust: a change made here by the
    /// person is theirs, so a folder trusted before stays trusted.
    fn save(
        &mut self,
        scope: Scope,
        change: impl FnOnce(&Path) -> Result<(), String>,
    ) -> Result<(), String> {
        let was_trusted = scope != Scope::User
            && !claude_compat::trust_request(self.root).is_empty()
            && claude_compat::is_trusted(self.data_dir, self.root);
        change(&scope.path(self.home, self.root))?;
        if was_trusted {
            claude_compat::remember_trust(self.data_dir, self.root)?;
        }
        self.changes.reload = true;
        Ok(())
    }

    fn pick_scope(&self, title: &str) -> Option<Scope> {
        let options: Vec<String> = Scope::ALL.iter().map(|s| s.describe().into()).collect();
        ask(self.keys, &[title.to_owned()], &options).map(|i| Scope::ALL[i])
    }

    fn trusted(&self) -> bool {
        claude_compat::is_trusted(self.data_dir, self.root)
    }

    /// Saved mode with the file it comes from (local > project > user).
    fn saved_mode(&self) -> Option<(PermissionMode, Scope)> {
        [Scope::Local, Scope::Project, Scope::User]
            .into_iter()
            .filter(|s| *s == Scope::User || self.trusted())
            .find_map(|s| Some((mode_of(&self.file(s).ok()?)?, s)))
    }

    fn saved_review(&self) -> (ReviewMode, Option<Scope>) {
        [Scope::Local, Scope::Project, Scope::User]
            .into_iter()
            .find_map(|s| Some((review_of(&self.file(s).ok()?)?, Some(s))))
            .unwrap_or((ReviewMode::default(), None))
    }

    fn saved_parallel(&self) -> (usize, Option<Scope>) {
        [Scope::Local, Scope::Project, Scope::User]
            .into_iter()
            .find_map(|s| Some((parallel_of(&self.file(s).ok()?)?, Some(s))))
            .unwrap_or((harness_runtime::subagents::MAX_CONCURRENT, None))
    }

    fn all_rules(&self, list: List) -> Vec<(String, Scope)> {
        Scope::ALL
            .into_iter()
            .flat_map(|s| {
                let map = self.file(s).unwrap_or_default();
                rules(&map, list).into_iter().map(move |r| (r, s))
            })
            .collect()
    }

    fn run(&mut self) -> Result<(), String> {
        loop {
            let mode = match (self.session_mode, self.saved_mode()) {
                (Some(m), _) => format!("{} (this session)", crate::chat::mode_name(m)),
                (None, Some((m, s))) => format!("{} ({})", crate::chat::mode_name(m), s.label()),
                (None, None) => "default".into(),
            };
            let count = |l| self.all_rules(l).len();
            let (review, review_scope) = self.saved_review();
            let review = format!(
                "{}{}",
                serde_json::to_value(review)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .unwrap_or_default(),
                review_scope.map_or(" (default)".into(), |s| format!(" ({})", s.label()))
            );
            let (parallel, parallel_scope) = self.saved_parallel();
            let parallel = format!(
                "{parallel} at once{}",
                parallel_scope.map_or(" (default)".into(), |s| format!(" ({})", s.label()))
            );
            let store = ProviderStore::new(self.data_dir);
            let settings = store.load().unwrap_or_default();
            let model = settings
                .routes
                .get("coding")
                .cloned()
                .unwrap_or_else(|| "not set".into());
            let search =
                crate::providers::search(self.data_dir, crate::providers::SearchCommand::Status)
                    .unwrap_or_default();
            let search = if search.starts_with("Web search is not set up") {
                "off".to_owned()
            } else {
                search.trim_start_matches("Web search: ").to_owned()
            };
            let python = settings
                .python
                .as_ref()
                .map_or("automatic".into(), |p| p.display().to_string());
            let trust = if claude_compat::trust_request(self.root).is_empty() {
                "nothing to trust".to_owned()
            } else if self.trusted() {
                "trusted".to_owned()
            } else {
                "not trusted (only its restrictions apply)".to_owned()
            };
            let options = vec![
                format!("Permission mode      {mode}"),
                format!("Allow rules          {}", count(List::Allow)),
                format!("Ask rules            {}", count(List::Ask)),
                format!("Deny rules           {}", count(List::Deny)),
                format!("Code review          {review}"),
                format!("Parallel agents      {parallel}"),
                format!("Default model        {model}"),
                format!("Web search           {search}"),
                format!("Worker Python        {python}"),
                format!("This folder          {trust}"),
                "Done".to_owned(),
            ];
            let title = [
                "Nova settings".to_owned(),
                format!("Project: {}", self.root.display()),
                "↑↓ choose · Enter change · Esc close".to_owned(),
            ];
            let Some(choice) = ask(self.keys, &title, &options) else {
                return Ok(());
            };
            let outcome = match choice {
                0 => self.mode(),
                1 => self.rules(List::Allow),
                2 => self.rules(List::Ask),
                3 => self.rules(List::Deny),
                4 => self.review(),
                5 => self.parallel(),
                6 => crate::model_picker::pick_default_with(self.keys, self.data_dir).map(|m| {
                    println!("{m}");
                    self.changes.reload = true;
                }),
                7 => self.search(),
                8 => self.python(),
                9 => self.trust(),
                _ => return Ok(()),
            };
            if let Err(e) = outcome {
                println!("\x1b[31m{e}\x1b[0m");
            }
        }
    }

    fn mode(&mut self) -> Result<(), String> {
        let current = self
            .session_mode
            .or(self.saved_mode().map(|(m, _)| m))
            .unwrap_or_default();
        let options: Vec<String> = MODES
            .iter()
            .map(|(m, label)| format!("{label}{}", if *m == current { "  ← current" } else { "" }))
            .collect();
        let Some(i) = ask(self.keys, &["Permission mode".to_owned()], &options) else {
            return Ok(());
        };
        let mode = MODES[i].0;
        let mut places: Vec<String> = Vec::new();
        if self.session_mode.is_some() {
            places.push("This session only".into());
        }
        places.extend(Scope::ALL.iter().map(|s| format!("Save: {}", s.describe())));
        let title = format!("Use {} where?", crate::chat::mode_name(mode));
        let Some(mut place) = ask(self.keys, &[title], &places) else {
            return Ok(());
        };
        if self.session_mode.is_some() {
            if place == 0 {
                self.changes.mode = Some(mode);
                self.session_mode = Some(mode);
                println!(
                    "permissions: {} (this session)",
                    crate::chat::mode_name(mode)
                );
                return Ok(());
            }
            place -= 1;
        }
        let scope = Scope::ALL[place];
        self.save(scope, |path| set_mode(path, Some(mode)))?;
        if self.session_mode.is_some() {
            self.session_mode = Some(mode);
        }
        self.changes.mode = Some(mode);
        println!(
            "Saved permission mode {} to {}.",
            crate::chat::mode_name(mode),
            scope.path(self.home, self.root).display()
        );
        if scope != Scope::User && !self.trusted() {
            println!(
                "This folder is not trusted, so a project mode does not apply until you trust it."
            );
        }
        Ok(())
    }

    fn rules(&mut self, list: List) -> Result<(), String> {
        loop {
            let rules = self.all_rules(list);
            let mut options: Vec<String> = rules
                .iter()
                .map(|(rule, scope)| format!("{rule}   [{}]", scope.label()))
                .collect();
            options.push("+ Add a rule".into());
            options.push("← Back".into());
            let mut title = vec![list.describe().to_owned()];
            if rules.is_empty() {
                title.push("No rules yet.".into());
            } else {
                title.push("Enter on a rule to remove it.".into());
            }
            let Some(choice) = ask(self.keys, &title, &options) else {
                return Ok(());
            };
            if choice == rules.len() + 1 {
                return Ok(());
            }
            if choice == rules.len() {
                let Some(rule) = line(
                    self.keys,
                    RULE_HINT,
                    &format!("New {} rule:", list.key()),
                    "",
                ) else {
                    continue;
                };
                if let Err(e) = validate_rule(&rule) {
                    println!("\x1b[31m{e}\x1b[0m");
                    continue;
                }
                let Some(scope) = self.pick_scope(&format!("Save {rule} where?")) else {
                    continue;
                };
                let mut added = false;
                self.save(scope, |path| {
                    added = add_rule(path, list, &rule)?;
                    Ok(())
                })?;
                if added {
                    println!("Added {} rule {rule} ({}).", list.key(), scope.label());
                } else {
                    println!("{rule} was already there.");
                }
                if list == List::Allow && scope != Scope::User && !self.trusted() {
                    println!(
                        "This folder is not trusted, so project allow rules do not apply until you trust it."
                    );
                }
                continue;
            }
            let (rule, scope) = &rules[choice];
            let confirm = ask(
                self.keys,
                &[format!(
                    "{rule}  ({})",
                    scope.path(self.home, self.root).display()
                )],
                &["Remove this rule".into(), "Keep it".into()],
            );
            if confirm == Some(0) {
                let (rule, scope) = (rule.clone(), *scope);
                self.save(scope, |path| remove_rule(path, list, &rule))?;
                println!("Removed {} rule {rule}.", list.key());
            }
        }
    }

    fn review(&mut self) -> Result<(), String> {
        let choices = [
            (ReviewMode::Always, "always   review every task's diff"),
            (
                ReviewMode::Risky,
                "risky    review medium- and high-risk tasks (default)",
            ),
            (ReviewMode::Off, "off      never run the reviewer"),
        ];
        let options: Vec<String> = choices.iter().map(|(_, l)| (*l).to_owned()).collect();
        let Some(i) = ask(
            self.keys,
            &["Code review: when a reviewer agent checks finished work".to_owned()],
            &options,
        ) else {
            return Ok(());
        };
        let Some(scope) = self.pick_scope("Save where?") else {
            return Ok(());
        };
        self.save(scope, |path| set_review(path, choices[i].0))?;
        println!(
            "Saved code review: {}",
            choices[i].1.split_whitespace().next().unwrap_or("")
        );
        Ok(())
    }

    fn parallel(&mut self) -> Result<(), String> {
        let max = harness_runtime::subagents::MAX_CONCURRENT;
        let choices: Vec<Option<usize>> = [None, Some(1), Some(2), Some(4), Some(8), Some(16)]
            .into_iter()
            .chain([Some(max)])
            .collect();
        let options: Vec<String> = choices
            .iter()
            .map(|c| match c {
                None => format!("default ({max})"),
                Some(1) => "1        one at a time".to_owned(),
                Some(n) => format!("{n}"),
            })
            .collect();
        let Some(i) = ask(
            self.keys,
            &[
                "Parallel agents: how many subagents may run at once".to_owned(),
                "Lower it if your provider rate-limits parallel requests.".to_owned(),
            ],
            &options,
        ) else {
            return Ok(());
        };
        let Some(scope) = self.pick_scope("Save where?") else {
            return Ok(());
        };
        self.save(scope, |path| set_parallel(path, choices[i]))?;
        println!(
            "Saved parallel agents: {}",
            choices[i].map_or(format!("default ({max})"), |n| n.to_string())
        );
        Ok(())
    }

    fn search(&mut self) -> Result<(), String> {
        use crate::providers::{SearchCommand, search};
        let options = [
            "Ego Lite browser, DuckDuckGo results (no key)",
            "Ego Lite browser, Brave results (no key)",
            "Ego Lite browser, Google results (no key)",
            "Native: the model provider's own search (Anthropic models, ~$0.01 a search)",
            "Brave Search API (needs a key)",
            "Turn web search off",
        ]
        .map(str::to_owned);
        let Some(i) = ask(self.keys, &["Web search".to_owned()], &options) else {
            return Ok(());
        };
        let browser = |engine: &str| SearchCommand::Set {
            backend: "browser".into(),
            engine: Some(engine.into()),
        };
        let command = match i {
            0 => browser("duckduckgo"),
            1 => browser("brave"),
            2 => browser("google"),
            3 => SearchCommand::Set {
                backend: "native".into(),
                engine: None,
            },
            4 => {
                println!(
                    "The key is read hidden, outside this menu: run `nova search set brave` in a shell."
                );
                return Ok(());
            }
            _ => SearchCommand::Remove,
        };
        println!("{}", search(self.data_dir, command)?);
        self.changes.reload = true;
        Ok(())
    }

    fn python(&mut self) -> Result<(), String> {
        let current = ProviderStore::new(self.data_dir)
            .load()?
            .python
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        let Some(path) = line(
            self.keys,
            "Python 3.12+ that runs Nova's workers (for example /opt/homebrew/bin/python3.14) · Esc cancels",
            "Worker Python:",
            &current,
        ) else {
            return Ok(());
        };
        let saved = crate::settings::config(
            self.data_dir,
            crate::settings::ConfigCommand::Set {
                setting: crate::settings::ConfigSetting::Python { path: path.into() },
            },
            false,
        )?;
        println!("{saved}");
        Ok(())
    }

    fn trust(&mut self) -> Result<(), String> {
        let request = claude_compat::trust_request(self.root);
        if request.is_empty() {
            println!(
                "This folder has no hooks, allow rules or permission mode of its own, so there is nothing to trust."
            );
            return Ok(());
        }
        let mut title = vec![format!("{} can:", self.root.display())];
        title.extend(request.iter().take(12).map(|l| format!("  {l}")));
        let trusted = self.trusted();
        let options = if trusted {
            [
                "Stop trusting it (keep only its restrictions)",
                "Keep trusting it",
            ]
        } else {
            ["Trust it (apply this configuration)", "Keep it untrusted"]
        };
        if ask(self.keys, &title, &options.map(str::to_owned)) != Some(0) {
            return Ok(());
        }
        if trusted {
            claude_compat::forget_trust(self.data_dir, self.root)?;
            println!("This folder is no longer trusted.");
        } else {
            claude_compat::remember_trust(self.data_dir, self.root)?;
            println!("This folder is trusted.");
        }
        self.changes.reload = true;
        Ok(())
    }
}

/// Run the menu. `session_mode` is the open chat session's mode, if any.
pub fn run(
    keys: &SharedKeys,
    data_dir: &Path,
    root: &Path,
    home: &Path,
    session_mode: Option<PermissionMode>,
) -> Result<Changes, String> {
    let mut menu = Menu {
        keys,
        data_dir,
        root,
        home,
        session_mode,
        changes: Changes::default(),
    };
    menu.run()?;
    Ok(menu.changes)
}

/// `nova settings`.
pub fn command(data_dir: &Path) -> Result<String, String> {
    use std::io::IsTerminal;
    if !(std::io::stdin().is_terminal() && std::io::stdout().is_terminal()) {
        return Err(
            "`nova settings` needs an interactive terminal; edit ~/.nova/settings.json \
             or use `nova config`, `nova search` and `nova routes`"
                .into(),
        );
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or("HOME is not set")?;
    let root = crate::chat::project_root()?;
    let keys = crate::term::Keys::start();
    run(&keys, data_dir, &root, &home, None)?;
    Ok("Settings saved. New chat sessions use them.".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp() -> PathBuf {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "nova-settings-menu-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn rules_are_added_once_removed_and_other_keys_kept() {
        let dir = temp();
        let path = dir.join(".nova/settings.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"hooks":{},"permissions":{"deny":["Bash(rm:*)"]}}"#,
        )
        .unwrap();
        assert!(add_rule(&path, List::Allow, "Bash(git status)").unwrap());
        assert!(!add_rule(&path, List::Allow, "Bash(git status)").unwrap());
        let map = read_file(&path).unwrap();
        assert_eq!(rules(&map, List::Allow), ["Bash(git status)"]);
        assert_eq!(rules(&map, List::Deny), ["Bash(rm:*)"]);
        assert!(map.contains_key("hooks"));
        remove_rule(&path, List::Deny, "Bash(rm:*)").unwrap();
        assert!(rules(&read_file(&path).unwrap(), List::Deny).is_empty());
        // The file still loads as Nova settings.
        harness_runtime::permissions::load_all_settings(None, &dir).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn invalid_rules_are_refused_before_saving() {
        let dir = temp();
        let path = dir.join("settings.json");
        assert!(add_rule(&path, List::Allow, "Bash()").is_err());
        assert!(add_rule(&path, List::Allow, "").is_err());
        assert!(!path.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn mode_and_review_round_trip_through_the_loader() {
        let dir = temp();
        let path = Scope::Local.path(&dir, &dir);
        set_mode(&path, Some(PermissionMode::AcceptEdits)).unwrap();
        set_review(&path, ReviewMode::Off).unwrap();
        let map = read_file(&path).unwrap();
        assert_eq!(mode_of(&map), Some(PermissionMode::AcceptEdits));
        assert_eq!(review_of(&map), Some(ReviewMode::Off));
        let loaded = harness_runtime::permissions::load_all_settings(None, &dir).unwrap();
        assert_eq!(loaded.permissions.mode, Some(PermissionMode::AcceptEdits));
        assert_eq!(loaded.review, ReviewMode::Off);
        set_mode(&path, None).unwrap();
        assert_eq!(mode_of(&read_file(&path).unwrap()), None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn parallel_agents_round_trip_and_are_bounded() {
        let dir = temp();
        let path = Scope::Local.path(&dir, &dir);
        let load = || harness_runtime::permissions::load_all_settings(None, &dir);
        assert_eq!(
            load().unwrap().max_parallel_agents,
            harness_runtime::subagents::MAX_CONCURRENT
        );
        set_parallel(&path, Some(4)).unwrap();
        assert_eq!(parallel_of(&read_file(&path).unwrap()), Some(4));
        assert_eq!(load().unwrap().max_parallel_agents, 4);
        set_parallel(&path, Some(0)).unwrap();
        assert!(load().unwrap_err().contains("max_parallel_agents"));
        set_parallel(&path, None).unwrap();
        assert_eq!(parallel_of(&read_file(&path).unwrap()), None);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
