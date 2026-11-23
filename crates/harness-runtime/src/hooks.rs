//! Lifecycle hooks executed by the runtime (CC-11).
//!
//! Each hook runs as argv (no shell) in the worktree, with the command broker's env
//! allowlist, JSON on stdin and a timeout of at most 60 s. Exit 0 proceeds; its stdout
//! is added to the model's context unless it is JSON with `"decision": "block"`. Exit 2
//! blocks, and stderr becomes the reason given to the model. Other exits and timeouts
//! are non-blocking errors. Hooks run only for trusted projects, and every invocation
//! is returned as an evidence record.

use crate::broker::command::run_command_with_stdin;
use harness_core::hooks::{HookEvent, HooksConfig};
use serde_json::{Value, json};
use std::path::Path;

/// Output kept from each hook stream.
pub const MAX_HOOK_OUTPUT_BYTES: usize = 16 * 1024;
/// Context returned to the model per hook.
pub const MAX_HOOK_CONTEXT_CHARS: usize = 4000;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct HookOutcome {
    /// Set when a hook blocked: the reason shown to the model.
    pub blocked: Option<String>,
    /// Extra context for the model (delivered as system reminders).
    pub context: Vec<String>,
    /// One evidence record per hook invocation.
    pub records: Vec<Value>,
}

fn clip(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// Run every hook configured for `event` that matches `tool`, in order. The first
/// blocking hook stops the rest.
pub async fn run(
    hooks: &HooksConfig,
    trusted: bool,
    event: HookEvent,
    tool: Option<&str>,
    payload: Value,
    worktree: &Path,
) -> HookOutcome {
    let mut outcome = HookOutcome::default();
    let Some(specs) = hooks.get(&event) else {
        return outcome;
    };
    if !trusted || specs.is_empty() {
        return outcome;
    }
    let mut input = json!({ "hook_event_name": event.as_str(), "cwd": worktree });
    if let Some(tool) = tool {
        input["tool_name"] = tool.into();
    }
    if let (Some(input), Value::Object(extra)) = (input.as_object_mut(), payload) {
        input.extend(extra);
    }
    let stdin = serde_json::to_vec(&input).unwrap_or_default();
    for spec in specs.iter().filter(|s| s.matches(tool)) {
        let result = run_command_with_stdin(
            worktree,
            &spec.command,
            spec.timeout(),
            MAX_HOOK_OUTPUT_BYTES,
            Some(stdin.clone()),
        )
        .await;
        let (exit_code, timed_out, stdout, stderr, duration_ms) = match result {
            Ok(o) => (
                o.exit_code,
                o.timed_out,
                o.stdout,
                o.stderr,
                u64::try_from(o.duration.as_millis()).unwrap_or(u64::MAX),
            ),
            Err(e) => (
                None,
                false,
                String::new(),
                format!("hook could not start: {e}"),
                0,
            ),
        };
        let parsed: Option<Value> = serde_json::from_str(stdout.trim())
            .ok()
            .filter(Value::is_object);
        let specific = parsed.as_ref().and_then(|v| v.get("hookSpecificOutput"));
        let denied = specific
            .and_then(|v| v.get("permissionDecision"))
            .and_then(Value::as_str)
            == Some("deny");
        let stopped = parsed.as_ref().and_then(|v| v.get("continue")) == Some(&Value::Bool(false));
        let json_block = denied
            || stopped
            || parsed
                .as_ref()
                .and_then(|v| v.get("decision"))
                .and_then(Value::as_str)
                == Some("block");
        let blocked = !timed_out && (exit_code == Some(2) || (exit_code == Some(0) && json_block));
        let program = spec.command[0].clone();
        if blocked {
            let reason = if exit_code == Some(2) {
                stderr.trim().to_owned()
            } else {
                specific
                    .and_then(|v| v.get("permissionDecisionReason"))
                    .or_else(|| parsed.as_ref().and_then(|v| v.get("reason")))
                    .or_else(|| parsed.as_ref().and_then(|v| v.get("stopReason")))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned()
            };
            let reason = if reason.is_empty() {
                format!("{} hook {program} blocked this action", event.as_str())
            } else {
                clip(&reason, MAX_HOOK_CONTEXT_CHARS)
            };
            outcome.blocked = Some(reason);
        } else if exit_code == Some(0) {
            let context = match &parsed {
                Some(v) => specific
                    .and_then(|s| s.get("additionalContext"))
                    .or_else(|| v.get("additionalContext"))
                    .or_else(|| v.get("reason"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                None => stdout.trim().to_owned(),
            };
            if !context.is_empty() {
                outcome.context.push(format!(
                    "{} hook {program}: {}",
                    event.as_str(),
                    clip(&context, MAX_HOOK_CONTEXT_CHARS)
                ));
            }
        }
        outcome.records.push(json!({
            "event": event.as_str(),
            "tool": tool,
            "command": spec.command,
            "exit_code": exit_code,
            "timed_out": timed_out,
            "blocked": blocked,
            "duration_ms": duration_ms,
            "stdout_tail": crate::feedback::tail(&stdout, 2048),
            "stderr_tail": crate::feedback::tail(&stderr, 2048),
        }));
        if blocked {
            break;
        }
    }
    outcome
}
