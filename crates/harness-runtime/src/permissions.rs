//! Bounded permission settings loaded by the authority, never from a worker request.
use harness_core::permissions::{PermissionEngine, PermissionSettings};
use serde::Deserialize;
use std::{io::Read, path::Path};

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct SettingsFile {
    #[serde(default)]
    permissions: PermissionSettings,
    // Reserved for CC-11; kept as data until the trusted runtime hook loader consumes it.
    #[serde(default)]
    hooks: Option<serde_json::Value>,
}

pub fn load_settings(user: Option<&Path>, repo: &Path) -> Result<PermissionSettings, String> {
    let mut settings = PermissionSettings::default();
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
        let _ = parsed.hooks;
        settings.overlay(parsed.permissions);
    }
    // Validate every rule before starting a worker, including rules in unused modes.
    PermissionEngine::new(settings.clone(), true)?;
    // A worker may not raise its privileges by editing the files the authority loads.
    for tool in ["Edit", "Write"] {
        for path in [".nova/settings.json", ".nova/settings.local.json"] {
            settings.deny.push(format!("{tool}({path})"));
        }
    }
    Ok(settings)
}
