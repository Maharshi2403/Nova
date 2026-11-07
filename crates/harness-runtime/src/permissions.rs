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
}

/// Everything the authority reads from the settings layers.
#[derive(Debug, Clone, Default)]
pub struct LoadedSettings {
    pub permissions: PermissionSettings,
    pub hooks: harness_core::hooks::HooksConfig,
    pub review: crate::review::ReviewMode,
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
pub fn load_all_settings(user: Option<&Path>, repo: &Path) -> Result<LoadedSettings, String> {
    let mut settings = PermissionSettings::default();
    let mut hooks = harness_core::hooks::HooksConfig::new();
    let mut review = None;
    let paths = user
        .into_iter()
        .map(|p| p.join(".nova/settings.json"))
        .chain([
            repo.join(".nova/settings.json"),
            repo.join(".nova/settings.local.json"),
        ]);
    for path in paths {
        let file = match std::fs::File::open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return Err("cannot read permission settings".into()),
        };
        let mut bytes = Vec::new();
        file.take(128 * 1024 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| "cannot read permission settings")?;
        if bytes.len() > 128 * 1024 {
            return Err("permission settings exceed 128 KiB".into());
        }
        let parsed: SettingsFile =
            serde_json::from_slice(&bytes).map_err(|_| "invalid permission settings")?;
        harness_core::hooks::overlay(&mut hooks, parsed.hooks);
        review = parsed.review.or(review);
        settings.overlay(parsed.permissions);
    }
    // Validate every rule before starting a worker, including rules in unused modes.
    PermissionEngine::new(settings.clone(), true)?;
    harness_core::hooks::validate(&hooks)?;
    // A worker may not raise its privileges by editing the files the authority loads.
    for tool in ["Edit", "Write"] {
        for path in [".nova/settings.json", ".nova/settings.local.json"] {
            settings.deny.push(format!("{tool}({path})"));
        }
    }
    Ok(LoadedSettings {
        permissions: settings,
        hooks,
        review: review.unwrap_or_default(),
    })
}
