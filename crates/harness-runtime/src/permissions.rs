//! Bounded permission settings loaded by the authority, never from a worker request.
use harness_core::permissions::{PermissionEngine, PermissionSettings};
use serde::Deserialize;
use std::{io::Read, path::Path};

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct SettingsFile {
    #[serde(default)]
    permissions: PermissionSettings,
    /// Lifecycle hooks (CC-11); executed only for trusted projects.
    #[serde(default)]
    hooks: harness_core::hooks::HooksConfig,
    /// When the reviewer stage runs (CC-18); the highest-precedence file wins.
    #[serde(default)]
    review: Option<crate::review::ReviewMode>,
    /// How many chat subagents may run at once (1..=32); the highest-precedence file
    /// wins. Lower it when a provider rate-limits parallel requests.
    #[serde(default)]
    max_parallel_agents: Option<usize>,
}

/// Everything the authority reads from the settings layers.
#[derive(Debug, Clone, Default)]
pub struct LoadedSettings {
    pub permissions: PermissionSettings,
    pub hooks: harness_core::hooks::HooksConfig,
    pub review: crate::review::ReviewMode,
    /// Chat subagents that may run at once.
    pub max_parallel_agents: usize,
    /// Parts of `.claude` files Nova could not use.
    pub warnings: Vec<String>,
}

pub fn load_settings(user: Option<&Path>, repo: &Path) -> Result<PermissionSettings, String> {
    load_settings_with_hooks(user, repo).map(|(settings, _)| settings)
}

/// Permission settings plus merged hooks (user, then project, then local).
pub fn load_settings_with_hooks(
    user: Option<&Path>,
    repo: &Path,
) -> Result<(PermissionSettings, harness_core::hooks::HooksConfig), String> {
    load_all_settings(user, repo).map(|s| (s.permissions, s.hooks))
}

/// All settings layers: permissions and hooks accumulate; `review` is overridden.
///
/// Used by daemon task runs, which read only Nova's own files: Claude Code hooks written
/// for a person's terminal should not fire inside isolated background worktrees.
pub fn load_all_settings(user: Option<&Path>, repo: &Path) -> Result<LoadedSettings, String> {
    load_layers(user, repo, true, false)
}

fn read_bounded(path: &Path) -> Result<Option<Vec<u8>>, String> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("cannot read permission settings".into()),
    };
    let mut bytes = Vec::new();
    file.take(128 * 1024 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "cannot read permission settings")?;
    if bytes.len() > 128 * 1024 {
        return Err("permission settings exceed 128 KiB".into());
    }
    Ok(Some(bytes))
}

/// Like [`load_all_settings`], but when `project_trusted` is false the project's files
/// only restrict: their deny and ask rules apply, while hooks, allow rules and mode do not.
pub fn load_gated(
    user: Option<&Path>,
    repo: &Path,
    project_trusted: bool,
) -> Result<LoadedSettings, String> {
    load_layers(user, repo, project_trusted, crate::claude_compat::enabled())
}

fn load_layers(
    user: Option<&Path>,
    repo: &Path,
    project_trusted: bool,
    claude: bool,
) -> Result<LoadedSettings, String> {
    use crate::claude_compat::{self, PROJECT_FILES};
    let mut settings = PermissionSettings::default();
    let mut hooks = harness_core::hooks::HooksConfig::new();
    let mut review = None;
    let mut max_parallel = None;
    let mut warnings = Vec::new();
    let mut layers: Vec<(std::path::PathBuf, bool, bool)> = Vec::new();
    if let Some(user) = user {
        if claude {
            layers.push((user.join(".claude/settings.json"), true, false));
        }
        layers.push((user.join(".nova/settings.json"), false, false));
    }
    for (path, is_claude) in PROJECT_FILES {
        if claude || !is_claude {
            layers.push((repo.join(path), is_claude, true));
        }
    }
    for (path, is_claude, project) in layers {
        let Some(bytes) = read_bounded(&path)? else {
            continue;
        };
        let (mut permissions, mut layer_hooks) = if is_claude {
            let label = path.to_string_lossy();
            match claude_compat::convert(&bytes, &label, repo, &mut warnings) {
                Some(converted) => converted,
                None => continue,
            }
        } else {
            let parsed: SettingsFile =
                serde_json::from_slice(&bytes).map_err(|_| "invalid permission settings")?;
            review = parsed.review.or(review);
            if let Some(n) = parsed.max_parallel_agents {
                if !(1..=crate::subagents::MAX_CONCURRENT).contains(&n) {
                    return Err(format!(
                        "max_parallel_agents must be 1..={}",
                        crate::subagents::MAX_CONCURRENT
                    ));
                }
                max_parallel = Some(n);
            }
            (parsed.permissions, parsed.hooks)
        };
        if project && !project_trusted {
            permissions.mode = None;
            permissions.allow.clear();
            layer_hooks.clear();
        }
        harness_core::hooks::overlay(&mut hooks, layer_hooks);
        settings.overlay(permissions);
    }
    // Validate every rule before starting a worker, including rules in unused modes.
    PermissionEngine::new(settings.clone(), true)?;
    harness_core::hooks::validate(&hooks)?;
    // A worker may not raise its privileges by editing the files the authority loads.
    for tool in ["Edit", "Write"] {
        for path in [
            ".nova/settings.json",
            ".nova/settings.local.json",
            ".claude/settings.json",
            ".claude/settings.local.json",
        ] {
            settings.deny.push(format!("{tool}({path})"));
        }
    }
    Ok(LoadedSettings {
        permissions: settings,
        hooks,
        review: review.unwrap_or_default(),
        max_parallel_agents: max_parallel.unwrap_or(crate::subagents::MAX_CONCURRENT),
        warnings,
    })
}
