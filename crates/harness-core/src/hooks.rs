//! Lifecycle hook configuration (HANDOVER_V3 §3.6, CC-11). Pure data and matching;
//! the runtime executes hooks as argv, never through a shell.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Longest a hook may run; also the default.
pub const MAX_HOOK_TIMEOUT_SECONDS: u64 = 60;
/// Hooks configured per event.
pub const MAX_HOOKS_PER_EVENT: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum HookEvent {
    PreToolUse,
    PostToolUse,
    UserPromptSubmit,
    Stop,
    SubagentStop,
    SessionStart,
    PreCompact,
}

impl HookEvent {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PreToolUse => "PreToolUse",
            Self::PostToolUse => "PostToolUse",
            Self::UserPromptSubmit => "UserPromptSubmit",
            Self::Stop => "Stop",
            Self::SubagentStop => "SubagentStop",
            Self::SessionStart => "SessionStart",
            Self::PreCompact => "PreCompact",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HookSpec {
    /// Tool-name pattern for tool events: `Edit|Write`, a regex, or empty/`*` for all.
    #[serde(default)]
    pub matcher: Option<String>,
    /// Program and arguments, run without a shell.
    pub command: Vec<String>,
    #[serde(default)]
    pub timeout_seconds: Option<u64>,
}

/// `hooks` section of a settings file.
pub type HooksConfig = BTreeMap<HookEvent, Vec<HookSpec>>;

impl HookSpec {
    pub fn timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(
            self.timeout_seconds
                .unwrap_or(MAX_HOOK_TIMEOUT_SECONDS)
                .clamp(1, MAX_HOOK_TIMEOUT_SECONDS),
        )
    }

    /// Whether this hook applies to `tool` (always true for events without a tool).
    pub fn matches(&self, tool: Option<&str>) -> bool {
        let (Some(pattern), Some(tool)) = (self.matcher.as_deref(), tool) else {
            return true;
        };
        if pattern.is_empty() || pattern == "*" {
            return true;
        }
        regex::Regex::new(&format!("^(?:{pattern})$")).is_ok_and(|re| re.is_match(tool))
    }
}

/// Validate a merged hook configuration before any hook runs.
pub fn validate(config: &HooksConfig) -> Result<(), String> {
    for (event, specs) in config {
        let name = event.as_str();
        if specs.len() > MAX_HOOKS_PER_EVENT {
            return Err(format!("too many {name} hooks (max {MAX_HOOKS_PER_EVENT})"));
        }
        for spec in specs {
            if spec.command.first().is_none_or(|p| p.trim().is_empty()) {
                return Err(format!("{name} hook has an empty command"));
            }
            if spec
                .timeout_seconds
                .is_some_and(|t| t == 0 || t > MAX_HOOK_TIMEOUT_SECONDS)
            {
                return Err(format!(
                    "{name} hook timeout must be 1..={MAX_HOOK_TIMEOUT_SECONDS} seconds"
                ));
            }
            if let Some(pattern) = &spec.matcher
                && !pattern.is_empty()
                && pattern != "*"
                && regex::Regex::new(&format!("^(?:{pattern})$")).is_err()
            {
                return Err(format!("{name} hook matcher is not a valid pattern"));
            }
        }
    }
    Ok(())
}

/// Merge a higher-precedence layer: hooks accumulate (user, then project, then local).
pub fn overlay(base: &mut HooksConfig, higher: HooksConfig) {
    for (event, specs) in higher {
        base.entry(event).or_default().extend(specs);
    }
}
