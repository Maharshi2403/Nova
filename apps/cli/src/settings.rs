//! Operator-owned worker interpreter setting.
use clap::Subcommand;
use harness_runtime::provider_config::ProviderStore;
use serde_json::json;
use std::path::{Path, PathBuf};

#[derive(Debug, Subcommand)]
pub enum ConfigCommand {
    Set {
        #[command(subcommand)]
        setting: ConfigSetting,
    },
}

#[derive(Debug, Subcommand)]
pub enum ConfigSetting {
    Python { path: PathBuf },
}

pub fn config(root: &Path, command: ConfigCommand, json_output: bool) -> Result<String, String> {
    let store = ProviderStore::new(root);
    match command {
        ConfigCommand::Set {
            setting: ConfigSetting::Python { path },
        } => {
            let python = store.python(Some(path))?;
            store.update(|settings| {
                settings.python = Some(python.clone());
                settings.record_audit("python.set", json!({"path": python}));
                Ok(())
            })?;
            if json_output {
                Ok(json!({"python": python}).to_string())
            } else {
                Ok(format!("Saved worker Python: {}", python.display()))
            }
        }
    }
}
