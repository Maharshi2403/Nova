//! Pure permission decisions. Scope, path checks, approvals and execution stay in Rust
//! brokers; an Allow here never widens a worker's assigned scope or limits.
use globset::{GlobBuilder, GlobMatcher};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum PermissionMode {
    #[default]
    #[serde(rename = "default")]
    Default,
    #[serde(rename = "acceptEdits")]
    AcceptEdits,
    #[serde(rename = "plan")]
    Plan,
    #[serde(rename = "trusted", alias = "bypassPermissions")]
    Trusted,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PermissionSettings {
    pub mode: Option<PermissionMode>,
    #[serde(default)]
    pub allow: Vec<String>,
    #[serde(default)]
    pub ask: Vec<String>,
    #[serde(default)]
    pub deny: Vec<String>,
}

impl PermissionSettings {
    /// Scalar settings use local > project > user precedence. Rules accumulate so a
    /// narrower settings file can never erase a deny from another source.
    pub fn overlay(&mut self, higher: Self) {
        self.mode = higher.mode.or(self.mode);
        self.allow.extend(higher.allow);
        self.ask.extend(higher.ask);
        self.deny.extend(higher.deny);
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum PermissionDecision {
    Allow,
    Ask,
    Deny { reason: &'static str },
}

struct Rule {
    tool: String,
    matcher: Matcher,
}
enum Matcher {
    Any,
    Path(GlobMatcher),
    Command {
        argv: Vec<String>,
        prefix: bool,
    },
    Exact(String),
    Domain(String),
    /// `Bash(git * main)`: `*` spans any text of the space-joined command.
    Wildcard(regex::Regex),
}

/// How deep `sh -c '...'` inside a shell script is unpacked.
const MAX_SHELL_NESTING: u8 = 4;

/// The script of an explicit shell argv (`sh -c <script>`).
pub fn shell_script(argv: &[String]) -> Option<&str> {
    match argv {
        [sh, flag, script] if sh == "sh" && flag == "-c" => Some(script),
        _ => None,
    }
}

/// Split a script at unquoted separators, adding `$(...)` and backtick bodies as
/// scripts of their own. `None` means the quoting could not be understood.
fn split_script(script: &str, depth: u8, out: &mut Vec<Vec<String>>) -> Option<()> {
    if depth > MAX_SHELL_NESTING {
        return None;
    }
    let chars: Vec<char> = script.chars().collect();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\\' && quote != Some('\'') {
            current.push(c);
            if let Some(next) = chars.get(i + 1) {
                current.push(*next);
            }
            i += 2;
            continue;
        }
        if quote == Some('\'') {
            quote = (c != '\'').then_some('\'');
            current.push(c);
            i += 1;
            continue;
        }
        if c == '`' {
            let len = chars[i + 1..].iter().position(|x| *x == '`')?;
            let inner: String = chars[i + 1..i + 1 + len].iter().collect();
            split_script(&inner, depth + 1, out)?;
            i += len + 2;
            continue;
        }
        if c == '$' && chars.get(i + 1) == Some(&'(') {
            let mut level = 0usize;
            let mut end = None;
            for (offset, x) in chars[i + 1..].iter().enumerate() {
                match x {
                    '(' => level += 1,
                    ')' => {
                        level -= 1;
                        if level == 0 {
                            end = Some(i + 1 + offset);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            let end = end?;
            let inner: String = chars[i + 2..end].iter().collect();
            split_script(&inner, depth + 1, out)?;
            i = end + 1;
            continue;
        }
        match (quote, c) {
            (Some('"'), '"') => quote = None,
            (None, '\'' | '"') => quote = Some(c),
            (None, ';' | '|' | '&' | '\n' | '(' | ')') => {
                push_segment(&current, depth, out)?;
                current.clear();
                i += 1;
                continue;
            }
            _ => {}
        }
        current.push(c);
        i += 1;
    }
    if quote.is_some() {
        return None;
    }
    push_segment(&current, depth, out)
}

/// One simple command: drop `VAR=x` and wrapper words, reduce the program to its base
/// name, and unpack a nested `sh -c`.
fn push_segment(text: &str, depth: u8, out: &mut Vec<Vec<String>>) -> Option<()> {
    if text.trim().is_empty() {
        return Some(());
    }
    let words = normalize_words(shlex::split(text)?);
    if let [program, flag, script, ..] = words.as_slice()
        && matches!(program.as_str(), "sh" | "bash" | "zsh" | "dash")
        && flag == "-c"
    {
        return split_script(script, depth + 1, out);
    }
    if !words.is_empty() {
        out.push(words);
    }
    Some(())
}

fn normalize_words(mut words: Vec<String>) -> Vec<String> {
    loop {
        let Some(first) = words.first() else {
            return words;
        };
        let assignment = first.split_once('=').is_some_and(|(name, _)| {
            !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        });
        let wrapper = matches!(
            first.rsplit('/').next().unwrap_or(""),
            "command" | "exec" | "env" | "sudo" | "nohup" | "time" | "nice"
        );
        if !(assignment || wrapper) {
            break;
        }
        words.remove(0);
    }
    if let Some(base) = words[0].rsplit('/').next().map(str::to_owned) {
        words[0] = base;
    }
    words
}

/// The simple commands a Bash argv would run, for rules that restrict. `None` means
/// they could not be determined, which callers must treat as needing approval.
pub fn command_parts(argv: &[String]) -> Option<Vec<Vec<String>>> {
    let mut out = Vec::new();
    match shell_script(argv) {
        Some(script) => split_script(script, 0, &mut out)?,
        None => {
            let words = normalize_words(argv.to_vec());
            if let [program, flag, script, ..] = words.as_slice()
                && matches!(program.as_str(), "sh" | "bash" | "zsh" | "dash")
                && flag == "-c"
            {
                split_script(script, 1, &mut out)?;
            } else {
                out.push(words);
            }
        }
    }
    Some(out)
}

fn bash_argv(input: &Value) -> Option<Vec<String>> {
    input.get("argv").and_then(Value::as_array).and_then(|v| {
        v.iter()
            .map(|s| s.as_str().map(String::from))
            .collect::<Option<Vec<_>>>()
    })
}

/// `./x` and `/x` are relative to the project root, as tool paths are.
fn normalize_path_rule(spec: &str) -> &str {
    if let Some(rest) = spec.strip_prefix("./") {
        rest
    } else if spec.starts_with("//") {
        &spec[1..]
    } else {
        spec.strip_prefix('/').unwrap_or(spec)
    }
}

fn wildcard_regex(pattern: &str) -> Result<regex::Regex, String> {
    let body = pattern
        .split('*')
        .map(regex::escape)
        .collect::<Vec<_>>()
        .join(".*");
    regex::RegexBuilder::new(&format!("^{body}$"))
        .dot_matches_new_line(true)
        .build()
        .map_err(|_| "invalid Bash wildcard rule".to_owned())
}

impl Rule {
    fn parse(text: &str) -> Result<Self, String> {
        if text.len() > 4096 {
            return Err("permission rule too long".into());
        }
        let (tool, spec) = if let Some((tool, rest)) = text.split_once('(') {
            (
                tool,
                Some(
                    rest.strip_suffix(')')
                        .ok_or("permission rule missing closing parenthesis")?,
                ),
            )
        } else {
            (text, None)
        };
        if !matches!(
            tool,
            "Read"
                | "Write"
                | "Edit"
                | "MultiEdit"
                | "Glob"
                | "Grep"
                | "Bash"
                | "Task"
                | "TodoWrite"
                | "ExitPlanMode"
                | "WebFetch"
                | "WebSearch"
                | "Browser"
        ) {
            return Err("unknown permission tool".into());
        }
        let matcher = match spec {
            None => Matcher::Any,
            Some("") => return Err("empty permission specifier".into()),
            Some(spec)
                if matches!(
                    tool,
                    "Read" | "Write" | "Edit" | "MultiEdit" | "Glob" | "Grep"
                ) =>
            {
                Matcher::Path(
                    GlobBuilder::new(normalize_path_rule(spec))
                        .literal_separator(true)
                        .build()
                        .map_err(|_| "invalid permission glob")?
                        .compile_matcher(),
                )
            }
            Some(spec) if matches!(tool, "Browser" | "WebFetch") && spec.starts_with("domain:") => {
                let host = spec["domain:".len()..].trim().to_ascii_lowercase();
                if host.is_empty()
                    || !host
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
                {
                    return Err("invalid domain rule".into());
                }
                Matcher::Domain(host)
            }
            Some(spec) if tool == "Bash" => {
                // `git:*` and `git *` are the same prefix rule.
                let stem = spec.strip_suffix(":*").or_else(|| spec.strip_suffix(" *"));
                let prefix = stem.is_some();
                let body = stem.unwrap_or(spec);
                if body.contains('*') {
                    let pattern = if prefix {
                        format!("{body}*")
                    } else {
                        body.to_owned()
                    };
                    return Ok(Self {
                        tool: tool.into(),
                        matcher: Matcher::Wildcard(wildcard_regex(&pattern)?),
                    });
                }
                let words = shlex::split(body).ok_or("invalid Bash rule quoting")?;
                if words.is_empty() || words.iter().any(|s| s.contains(['\0', '\n', '\r'])) {
                    return Err("empty or invalid Bash rule".into());
                }
                Matcher::Command {
                    argv: words,
                    prefix,
                }
            }
            Some(spec) => Matcher::Exact(spec.into()),
        };
        Ok(Self {
            tool: tool.into(),
            matcher,
        })
    }

    fn matches(&self, tool: &str, input: &Value) -> bool {
        // Edit rules govern both exact-edit tools; Write remains distinct.
        if self.tool != tool && !(self.tool == "Edit" && tool == "MultiEdit") {
            return false;
        }
        match &self.matcher {
            Matcher::Any => true,
            Matcher::Path(glob) => input
                .get("path")
                .or_else(|| input.get("file_path"))
                .and_then(Value::as_str)
                .is_some_and(|p| glob.is_match(p.trim_start_matches("./"))),
            Matcher::Command { .. } | Matcher::Wildcard(_) => {
                bash_argv(input).is_some_and(|words| self.matches_words(&words))
            }
            Matcher::Exact(spec) => input.get("specifier").and_then(Value::as_str) == Some(spec),
            // `domain:example.com` covers the host and its subdomains.
            Matcher::Domain(host) => input
                .get("domain")
                .and_then(Value::as_str)
                .map(str::to_ascii_lowercase)
                .is_some_and(|d| d == *host || d.ends_with(&format!(".{host}"))),
        }
    }
}

impl Rule {
    fn matches_words(&self, words: &[String]) -> bool {
        match &self.matcher {
            Matcher::Command { argv, prefix } if *prefix => words.starts_with(argv),
            Matcher::Command { argv, .. } => words == argv.as_slice(),
            Matcher::Wildcard(pattern) => pattern.is_match(&words.join(" ")),
            _ => false,
        }
    }

    /// Restricting rules also apply to each simple command inside a shell script, so
    /// `ls; rm -rf x` cannot slip past `Bash(rm:*)`. Allow rules never use this: shell
    /// syntax stays outside ordinary command grants.
    fn restricts(&self, tool: &str, input: &Value, parts: Option<&[Vec<String>]>) -> bool {
        self.matches(tool, input)
            || (self.tool == "Bash"
                && tool == "Bash"
                && match (&self.matcher, parts) {
                    (Matcher::Any, _) => false,
                    (_, Some(parts)) => parts.iter().any(|p| self.matches_words(p)),
                    _ => false,
                })
    }
}

pub struct PermissionEngine {
    mode: PermissionMode,
    trusted: bool,
    allow: Vec<Rule>,
    ask: Vec<Rule>,
    deny: Vec<Rule>,
}

impl PermissionEngine {
    pub fn new(settings: PermissionSettings, trusted: bool) -> Result<Self, String> {
        fn parse(rules: Vec<String>) -> Result<Vec<Rule>, String> {
            if rules.len() > 500 {
                return Err("too many permission rules".into());
            }
            rules.iter().map(|s| Rule::parse(s)).collect()
        }
        Ok(Self {
            mode: settings.mode.unwrap_or_default(),
            trusted,
            allow: parse(settings.allow)?,
            ask: parse(settings.ask)?,
            deny: parse(settings.deny)?,
        })
    }

    pub fn decide(&self, tool: &str, input: &Value) -> PermissionDecision {
        self.decide_with_grant(tool, input, false)
    }

    /// Existing human-approved task scopes/checks are grants, subordinate to deny,
    /// plan mode and explicit ask rules. Workers cannot supply this flag.
    pub fn decide_with_grant(
        &self,
        tool: &str,
        input: &Value,
        granted: bool,
    ) -> PermissionDecision {
        use PermissionDecision::*;
        if !self.trusted {
            return Deny {
                reason: "project is not trusted for execution",
            };
        }
        // These only read or stop a shell this agent already started, and starting it
        // was the decision that needed permission.
        if matches!(tool, "BashOutput" | "KillShell") {
            return Allow;
        }
        if !matches!(
            tool,
            "Read"
                | "Write"
                | "Edit"
                | "MultiEdit"
                | "Glob"
                | "Grep"
                | "Bash"
                | "Task"
                | "TodoWrite"
                | "ExitPlanMode"
                | "WebFetch"
                | "WebSearch"
                | "Browser"
        ) {
            return Deny {
                reason: "unknown permission tool",
            };
        }
        let parts = if tool == "Bash" {
            bash_argv(input).and_then(|argv| command_parts(&argv))
        } else {
            None
        };
        if self
            .deny
            .iter()
            .any(|r| r.restricts(tool, input, parts.as_deref()))
        {
            return Deny {
                reason: "explicit deny rule",
            };
        }
        let readonly = matches!(tool, "Read" | "Glob" | "Grep");
        // Reading the web changes nothing locally, so plan mode permits it; it still
        // needs an allow rule or the user's approval below.
        if self.mode == PermissionMode::Plan
            && !readonly
            && !matches!(
                tool,
                "TodoWrite" | "ExitPlanMode" | "Task" | "WebFetch" | "WebSearch"
            )
        {
            return Deny {
                reason: "plan mode forbids mutations",
            };
        }
        if self
            .ask
            .iter()
            .any(|r| r.restricts(tool, input, parts.as_deref()))
        {
            return Ask;
        }
        if self.allow.iter().any(|r| r.matches(tool, input)) {
            return Allow;
        }
        if granted {
            return Allow;
        }
        if readonly || matches!(tool, "TodoWrite" | "ExitPlanMode") {
            return Allow;
        }
        // Even trusted mode requires a rule or exact approval for risky commands.
        if tool == "Bash" {
            // Unreadable scripts need approval; so does any risky command inside one.
            let safe = parts
                .as_ref()
                .is_some_and(|p| p.iter().all(|c| crate::approval::classify(c).is_none()));
            if !safe {
                return Ask;
            }
        }
        // Network tools reach the outside world (the browser also carries the user's
        // logins): no mode auto-allows them; an allow rule or the user must.
        if matches!(tool, "Browser" | "WebFetch" | "WebSearch") {
            return Ask;
        }
        if self.mode == PermissionMode::Trusted
            || (self.mode == PermissionMode::AcceptEdits
                && matches!(tool, "Edit" | "Write" | "MultiEdit"))
        {
            Allow
        } else {
            Ask
        }
    }
}
