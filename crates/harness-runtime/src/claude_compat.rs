//! Reads Claude Code configuration (`.claude/settings*.json`) into Nova's settings, and
//! records which folders the user trusts. Unknown keys and rules for tools Nova lacks
//! are warnings, not errors, because these files are written for another program.
//!
//! Project files can run commands (hooks) and widen permissions (allow rules, mode), so
//! those parts apply only after the user trusts that exact configuration.

use harness_core::{
    hooks::{HookEvent, HookSpec, HooksConfig, MAX_HOOK_TIMEOUT_SECONDS},
    permissions::{PermissionEngine, PermissionMode, PermissionSettings},
};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::path::Path;

/// Project settings files, lowest precedence first: (path, Claude format).
pub const PROJECT_FILES: [(&str, bool); 4] = [
    (".claude/settings.json", true),
    (".claude/settings.local.json", true),
    (".nova/settings.json", false),
    (".nova/settings.local.json", false),
];

/// Set to skip every `.claude` file and `~/.claude` setting.
pub fn enabled() -> bool {
    std::env::var_os("NOVA_IGNORE_CLAUDE_CONFIG").is_none()
}

fn accepted(rule: &str) -> bool {
    PermissionEngine::new(
        PermissionSettings {
            allow: vec![rule.to_owned()],
            ..Default::default()
        },
        true,
    )
    .is_ok()
}

fn convert_rules(value: Option<&Value>, label: &str, warnings: &mut Vec<String>) -> Vec<String> {
    let mut rules = Vec::new();
    for rule in value.and_then(Value::as_array).into_iter().flatten() {
        let Some(rule) = rule.as_str() else { continue };
        let rule = match rule.strip_prefix("Agent") {
            Some(rest) if rest.is_empty() || rest.starts_with('(') => format!("Task{rest}"),
            _ => rule.to_owned(),
        };
        if !accepted(&rule) {
            warnings.push(format!(
                "{label}: skipped rule {rule} (not supported by Nova)"
            ));
            continue;
        }
        // In Claude Code an Edit rule also governs writes; in Nova they are separate.
        if let Some(rest) = rule.strip_prefix("Edit")
            && (rest.is_empty() || rest.starts_with('('))
        {
            rules.push(format!("Write{rest}"));
        }
        rules.push(rule);
    }
    rules
}

fn convert_mode(
    value: Option<&Value>,
    label: &str,
    warnings: &mut Vec<String>,
) -> Option<PermissionMode> {
    let value = value?;
    let mode = serde_json::from_value(value.clone()).ok();
    if mode.is_none() {
        warnings.push(format!("{label}: ignored defaultMode {value}"));
    }
    mode
}

/// Claude hook commands are shell strings. They run through `sh -c`, with the project
/// directory variable they commonly rely on.
fn hook_argv(command: &str, repo: &Path) -> Vec<String> {
    let root = shlex::try_quote(&repo.to_string_lossy())
        .map(|q| q.into_owned())
        .unwrap_or_default();
    vec![
        "sh".into(),
        "-c".into(),
        format!("CLAUDE_PROJECT_DIR={root}; export CLAUDE_PROJECT_DIR; {command}"),
    ]
}

fn convert_hooks(
    value: Option<&Value>,
    repo: &Path,
    label: &str,
    warnings: &mut Vec<String>,
) -> HooksConfig {
    let mut config = HooksConfig::new();
    let Some(events) = value.and_then(Value::as_object) else {
        return config;
    };
    for (name, groups) in events {
        let Ok(event) = serde_json::from_value::<HookEvent>(Value::String(name.clone())) else {
            warnings.push(format!("{label}: skipped unsupported hook event {name}"));
            continue;
        };
        for group in groups.as_array().into_iter().flatten() {
            let matcher = group["matcher"].as_str().map(str::to_owned);
            for hook in group["hooks"].as_array().into_iter().flatten() {
                let Some(command) = hook["command"]
                    .as_str()
                    .filter(|_| hook["type"] == "command")
                else {
                    warnings.push(format!("{label}: skipped a non-command {name} hook"));
                    continue;
                };
                config.entry(event).or_default().push(HookSpec {
                    matcher: matcher.clone(),
                    command: hook_argv(command, repo),
                    timeout_seconds: hook["timeout"]
                        .as_u64()
                        .map(|t| t.clamp(1, MAX_HOOK_TIMEOUT_SECONDS)),
                });
            }
        }
    }
    config
}

/// Convert one Claude settings file. Invalid JSON is a warning: `None` skips the file.
pub fn convert(
    bytes: &[u8],
    label: &str,
    repo: &Path,
    warnings: &mut Vec<String>,
) -> Option<(PermissionSettings, HooksConfig)> {
    let Ok(file) = serde_json::from_slice::<Value>(bytes) else {
        warnings.push(format!("{label}: not valid JSON; ignored"));
        return None;
    };
    let permissions = &file["permissions"];
    let settings = PermissionSettings {
        mode: convert_mode(permissions.get("defaultMode"), label, warnings),
        allow: convert_rules(permissions.get("allow"), label, warnings),
        ask: convert_rules(permissions.get("ask"), label, warnings),
        deny: convert_rules(permissions.get("deny"), label, warnings),
    };
    Some((
        settings,
        convert_hooks(file.get("hooks"), repo, label, warnings),
    ))
}

/// The parts of the project's settings that need trust, as readable lines.
fn privileged(repo: &Path) -> Vec<String> {
    let mut lines = Vec::new();
    for (path, claude) in PROJECT_FILES {
        if claude && !enabled() {
            continue;
        }
        let Ok(bytes) = std::fs::read(repo.join(path)) else {
            continue;
        };
        let Ok(file) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        let permissions = &file["permissions"];
        for mode in [&permissions["defaultMode"], &permissions["mode"]] {
            if let Some(mode) = mode.as_str() {
                lines.push(format!("{path}: permission mode {mode}"));
            }
        }
        for rule in permissions["allow"].as_array().into_iter().flatten() {
            lines.push(format!("{path}: allows {}", rule.as_str().unwrap_or("?")));
        }
        for (event, groups) in file["hooks"].as_object().unwrap_or(&Map::new()) {
            lines.push(format!("{path}: {event} hook {groups}"));
        }
    }
    lines
}

/// What trusting this project would permit; empty when nothing needs trust.
pub fn trust_request(repo: &Path) -> Vec<String> {
    privileged(repo)
}

fn fingerprint(lines: &[String]) -> String {
    format!("{:x}", Sha256::digest(lines.join("\n").as_bytes()))
}

fn trust_path(data_dir: &Path) -> std::path::PathBuf {
    data_dir.join("trusted_folders.json")
}

/// Whether the project's current privileged configuration was already trusted, or has
/// none. Any change to its hooks or allow rules asks again.
pub fn is_trusted(data_dir: &Path, repo: &Path) -> bool {
    let lines = privileged(repo);
    if lines.is_empty() {
        return true;
    }
    std::fs::read(trust_path(data_dir))
        .ok()
        .and_then(|b| serde_json::from_slice::<Map<String, Value>>(&b).ok())
        .and_then(|m| m.get(&*repo.to_string_lossy()).cloned())
        .is_some_and(|v| v == fingerprint(&lines).as_str())
}

pub fn remember_trust(data_dir: &Path, repo: &Path) -> Result<(), String> {
    update_trust(data_dir, |map| {
        map.insert(
            repo.to_string_lossy().into_owned(),
            fingerprint(&privileged(repo)).into(),
        );
    })
}

/// Stop trusting the folder: its hooks, allow rules and mode stop applying.
pub fn forget_trust(data_dir: &Path, repo: &Path) -> Result<(), String> {
    update_trust(data_dir, |map| {
        map.remove(&*repo.to_string_lossy());
    })
}

fn update_trust(
    data_dir: &Path,
    change: impl FnOnce(&mut Map<String, Value>),
) -> Result<(), String> {
    let path = trust_path(data_dir);
    let mut map: Map<String, Value> = std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    change(&mut map);
    std::fs::create_dir_all(data_dir).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, Value::Object(map).to_string())
        .and_then(|()| std::fs::rename(&tmp, &path))
        .map_err(|e| format!("could not save folder trust: {e}"))
}
