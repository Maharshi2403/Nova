//! Pure permission decisions. Scope, path checks, approvals and execution stay in Rust
//! brokers; an Allow here never widens a worker's assigned scope or budget.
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
    #[serde(rename = "trusted")]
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
    Command { argv: Vec<String>, prefix: bool },
    Exact(String),
    Domain(String),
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
                    GlobBuilder::new(spec)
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
                let prefix = spec.ends_with(":*");
                let words = shlex::split(spec.strip_suffix(":*").unwrap_or(spec))
                    .ok_or("invalid Bash rule quoting")?;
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
            Matcher::Command { argv, prefix } => {
                let Some(words) = input.get("argv").and_then(Value::as_array) else {
                    return false;
                };
                let Some(words) = words.iter().map(Value::as_str).collect::<Option<Vec<_>>>()
                else {
                    return false;
                };
                if *prefix {
                    words.starts_with(&argv.iter().map(String::as_str).collect::<Vec<_>>())
                } else {
                    words == argv.iter().map(String::as_str).collect::<Vec<_>>()
                }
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
        if self.deny.iter().any(|r| r.matches(tool, input)) {
            return Deny {
                reason: "explicit deny rule",
            };
        }
        let readonly = matches!(tool, "Read" | "Glob" | "Grep");
        if self.mode == PermissionMode::Plan
            && !readonly
            && !matches!(tool, "TodoWrite" | "ExitPlanMode" | "Task")
        {
            return Deny {
                reason: "plan mode forbids mutations",
            };
        }
        if self.ask.iter().any(|r| r.matches(tool, input)) {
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
            let argv = input.get("argv").and_then(Value::as_array).and_then(|v| {
                v.iter()
                    .map(|s| s.as_str().map(String::from))
                    .collect::<Option<Vec<_>>>()
            });
            if argv
                .as_ref()
                .is_none_or(|a| crate::approval::classify(a).is_some())
            {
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
