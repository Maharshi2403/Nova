use clap::Subcommand;
use harness_runtime::{
    provider_config::*,
    vault::{CredentialVault, NativeVault},
};
use std::path::{Path, PathBuf};
#[derive(Debug, Subcommand)]
pub enum ProviderCommand {
    /// Connect a provider; prompts for a hidden API key and discovers account models.
    Add {
        name: String,
        #[arg(long)]
        kind: Option<String>,
        #[arg(long)]
        base_url: Option<String>,
        #[arg(long)]
        key_env: Option<String>,
        #[arg(long)]
        python: Option<PathBuf>,
        #[arg(long)]
        skip_discovery: bool,
    },
    List,
    Remove {
        name: String,
    },
}
/// Web search setup for chat's WebSearch tool.
#[derive(Debug, Subcommand)]
pub enum SearchCommand {
    /// Save a search API key (prompted, hidden) in the OS credential vault.
    Set {
        /// `brave` (Brave Search API key), `browser` (Ego Lite reads a search engine's
        /// results page; no key) or `native` (the model provider's own search; Anthropic
        /// models, teams without profile access).
        backend: String,
        /// Results page for `browser`: duckduckgo (default), brave or google.
        #[arg(long)]
        engine: Option<String>,
    },
    /// Show whether web search is set up.
    Status,
    /// Forget the search setup and its saved key.
    Remove,
}

pub fn search(root: &Path, command: SearchCommand) -> Result<String, String> {
    use harness_runtime::search;
    match command {
        SearchCommand::Set { backend, .. } if backend == "native" => {
            search::save(
                root,
                &search::SearchConfig {
                    backend,
                    endpoint: None,
                    key_env: None,
                    engine: None,
                },
            )?;
            Ok(
                "Native web search is on for Anthropic models in teams that do not read your \
                profile. The provider runs those searches, so Nova cannot screen their \
                queries; each search costs about $0.01."
                    .into(),
            )
        }
        SearchCommand::Set { backend, engine } if backend == "browser" => {
            let engine = engine.unwrap_or_else(|| "duckduckgo".into());
            if !search::ENGINES.contains(&engine.as_str()) {
                return Err(format!(
                    "--engine must be one of {}",
                    search::ENGINES.join(", ")
                ));
            }
            search::save(
                root,
                &search::SearchConfig {
                    backend,
                    endpoint: None,
                    key_env: None,
                    engine: Some(engine.clone()),
                },
            )?;
            let installed = harness_runtime::browser::find().is_some();
            Ok(format!(
                "Web search now reads {engine} results pages in Ego Lite (no API key).{}",
                if installed {
                    ""
                } else {
                    " Ego Lite is not installed yet: install it so `ego-browser` is on PATH, or set \
                     NOVA_EGO_BROWSER; until then WebSearch stays off."
                }
            ))
        }
        SearchCommand::Set { backend, .. } => {
            if backend != "brave" {
                return Err("use `brave`, `browser` or `native`".into());
            }
            let key = rpassword::prompt_password(
                "Brave Search API key (hidden, saved in your OS credential vault): ",
            )
            .map_err(|_| "cannot read hidden API key from terminal")?;
            validate_key(&key)?;
            NativeVault.put(search::BRAVE_ACCOUNT, key.trim())?;
            search::save(
                root,
                &search::SearchConfig {
                    backend,
                    endpoint: None,
                    key_env: None,
                    engine: None,
                },
            )?;
            Ok("Web search is set up. Chat now offers the WebSearch tool.".into())
        }
        SearchCommand::Status => Ok(match search::load(root) {
            Some(config) if config.backend == "browser" => format!(
                "Web search: {} results pages read in Ego Lite{}",
                config.engine.as_deref().unwrap_or("duckduckgo"),
                if harness_runtime::browser::find().is_some() {
                    ""
                } else {
                    " (Ego Lite is not installed, so WebSearch is off)"
                }
            ),
            Some(config) => format!(
                "Web search: {}{}",
                config.backend,
                if std::env::var(search::BRAVE_KEY_ENV).is_ok() {
                    format!(" (key from {})", search::BRAVE_KEY_ENV)
                } else {
                    String::new()
                }
            ),
            None => "Web search is not set up; run `nova search set brave`.".into(),
        }),
        SearchCommand::Remove => {
            let _ = NativeVault.delete(search::BRAVE_ACCOUNT);
            search::remove(root)?;
            Ok("Web search setup removed.".into())
        }
    }
}

/// The local profile that career and explain teams use.
#[derive(Debug, Subcommand)]
pub enum ProfileCommand {
    /// Print one section (about, learning, resume) or all of them.
    Show { section: Option<String> },
    /// Copy a resume (PDF, DOCX, Markdown or text) into the profile.
    AddResume { file: PathBuf },
    /// Delete one section, or the whole profile.
    Forget { section: Option<String> },
    /// Print the profile directory (edit about.md and learning.md there).
    Path,
}

pub fn profile(root: &Path, command: ProfileCommand) -> Result<String, String> {
    use harness_runtime::profile::{self, Section};
    let sections = |name: Option<String>| -> Result<Vec<Section>, String> {
        match name {
            Some(name) => Ok(vec![Section::parse(&name)?]),
            None => Ok(vec![Section::About, Section::Learning, Section::Resume]),
        }
    };
    match command {
        ProfileCommand::Show { section } => {
            let mut out = Vec::new();
            for s in sections(section)? {
                let text = profile::read(root, s);
                out.push(format!(
                    "## {}\n{}",
                    s.as_str(),
                    if text.is_empty() { "(empty)" } else { &text }
                ));
            }
            Ok(out.join("\n\n"))
        }
        ProfileCommand::AddResume { file } => {
            let target = profile::add_resume(root, &file)?;
            Ok(format!("Saved {}.", target.display()))
        }
        ProfileCommand::Forget { section } => {
            let section = section.map(|s| Section::parse(&s)).transpose()?;
            profile::forget(root, section)?;
            Ok(match section {
                Some(s) => format!("Deleted the {} profile section.", s.as_str()),
                None => "Deleted the profile.".into(),
            })
        }
        ProfileCommand::Path => Ok(profile::dir(root).display().to_string()),
    }
}

#[derive(Debug, Subcommand)]
pub enum ModelCommand {
    List,
    /// Pick a model from every connected provider and make it a default.
    Pick,
    Sync {
        provider: String,
    },
    /// Supply verified metadata for a model absent from the bundled catalog.
    Configure {
        provider: String,
        model: String,
        #[arg(long)]
        context: u32,
        #[arg(long)]
        max_output: u32,
        #[arg(long)]
        input_price: f64,
        #[arg(long)]
        output_price: f64,
        #[arg(long)]
        cached_input_price: Option<f64>,
        #[arg(long)]
        cache_write_price: Option<f64>,
        #[arg(long)]
        structured_output: bool,
        #[arg(long, default_value = "medium")]
        tier: String,
    },
}
fn discover(
    profile: &ProviderProfile,
    key: &str,
    python: &Path,
) -> Result<Vec<SavedModel>, String> {
    tokio::runtime::Runtime::new()
        .map_err(|_| "cannot start discovery runtime")?
        .block_on(harness_runtime::catalog::discover(profile, key, python))
}
pub fn providers(root: &Path, command: ProviderCommand) -> Result<String, String> {
    let store = ProviderStore::new(root);
    match command {
        ProviderCommand::List => serde_json::to_string_pretty(&store.load()?.providers)
            .map_err(|_| "cannot format providers".into()),
        ProviderCommand::Add {
            name,
            kind,
            base_url,
            key_env,
            python,
            skip_discovery,
        } => {
            if store.load()?.providers.iter().any(|p| p.id == name) {
                return Err("provider already exists; remove it before reconnecting".into());
            }
            let preset = provider_preset(&name);
            let kind = match kind.as_deref().unwrap_or(&name) {
                "openai" => ProviderKind::Openai,
                "anthropic" | "claude" => ProviderKind::Anthropic,
                "compatible" => ProviderKind::Compatible,
                _ if preset.is_some() => ProviderKind::Compatible,
                _ => {
                    let names: Vec<&str> = PROVIDER_PRESETS.iter().map(|p| p.0).collect();
                    return Err(format!(
                        "unknown provider {name:?}; use openai, anthropic, {}, or \
                         --kind compatible --base-url URL",
                        names.join(", ")
                    ));
                }
            };
            let base_url = base_url.unwrap_or_else(|| {
                match kind {
                    ProviderKind::Openai => "https://api.openai.com/v1",
                    ProviderKind::Anthropic => "https://api.anthropic.com/v1",
                    ProviderKind::Compatible => preset.map_or("", |(base, _)| base),
                }
                .into()
            });
            let credential = key_env
                .map(|variable| CredentialRef::Environment { variable })
                .unwrap_or_else(|| CredentialRef::Keychain {
                    account: uuid::Uuid::new_v4().to_string(),
                });
            let profile = ProviderProfile {
                id: name.clone(),
                kind,
                base_url,
                credential,
            };
            profile.validate()?;
            let key = match &profile.credential {
                CredentialRef::Environment { variable } => std::env::var(variable)
                    .map_err(|_| "credential environment variable is not set")?,
                // Local servers ignore the key, but the adapter requires one.
                _ if preset.is_some_and(|(_, local)| local) => "local".to_owned(),
                _ => rpassword::prompt_password(
                    "API key (hidden, saved in your OS credential vault): ",
                )
                .map_err(|_| "cannot read hidden API key from terminal")?,
            };
            validate_key(&key)?;
            harness_core::redaction::register_secret(&key);
            let python = if skip_discovery {
                python
            } else {
                Some(store.python(python)?)
            };
            let models = if skip_discovery {
                vec![]
            } else {
                discover(&profile, &key, python.as_deref().unwrap())?
            };
            if let CredentialRef::Keychain { account } = &profile.credential {
                NativeVault.put(account, &key)?;
            }
            let result = store.update(|s| {
                if s.providers.iter().any(|p| p.id == name) {
                    return Err("provider already exists".into());
                }
                s.providers.push(profile.clone());
                s.models.extend(models);
                if python.is_some() {
                    s.python = python.clone();
                    s.record_audit("python.set", serde_json::json!({"path":python}));
                }
                Ok(())
            });
            if result.is_err()
                && let CredentialRef::Keychain { account } = &profile.credential
            {
                let _ = NativeVault.delete(account);
            }
            let settings = result?;
            Ok(format!(
                "Connected {name}. {} models discovered, {} ready. Use `nova models list`.",
                settings
                    .models
                    .iter()
                    .filter(|m| m.provider == name)
                    .count(),
                settings
                    .models
                    .iter()
                    .filter(|m| m.provider == name && m.ready())
                    .count()
            ))
        }
        ProviderCommand::Remove { name } => {
            // Commit removal first so a vault failure cannot leave an active broken profile.
            let mut removed = None;
            store.update(|s| {
                removed = s.providers.iter().find(|p| p.id == name).cloned();
                if removed.is_none() {
                    return Err("unknown provider".into());
                }
                s.providers.retain(|p| p.id != name);
                s.models.retain(|m| m.provider != name);
                s.routes
                    .retain(|_, id| !id.starts_with(&format!("{name}/")));
                Ok(())
            })?;
            if let Some(ProviderProfile {
                credential: CredentialRef::Keychain { account },
                ..
            }) = removed
            {
                NativeVault.delete(&account)?;
            }
            Ok(format!("Removed {name}."))
        }
    }
}
pub fn models(root: &Path, command: ModelCommand) -> Result<String, String> {
    let store = ProviderStore::new(root);
    match command {
        ModelCommand::Pick => Err("`nova models pick` needs an interactive terminal".into()),
        ModelCommand::List => {
            let models = store.load()?.models;
            Ok(models
                .iter()
                .map(|m| {
                    format!(
                        "{}  {}  [{}]",
                        m.id,
                        if m.ready() { "ready" } else { "needs metadata" },
                        m.metadata_source
                    )
                })
                .collect::<Vec<_>>()
                .join("\n"))
        }
        ModelCommand::Sync { provider } => {
            let profile = store
                .load()?
                .providers
                .into_iter()
                .find(|p| p.id == provider)
                .ok_or("unknown provider")?;
            let key = profile.resolve(&NativeVault)?;
            let rows = discover(&profile, &key, &store.python(None)?)?;
            store.update(|s| {
                s.models.retain(|m| m.provider != provider);
                s.models.extend(rows);
                s.routes
                    .retain(|_, id| s.models.iter().any(|m| &m.id == id));
                Ok(())
            })?;
            Ok("Model catalog refreshed.".into())
        }
        ModelCommand::Configure {
            provider,
            model,
            context,
            max_output,
            input_price,
            output_price,
            cached_input_price,
            cache_write_price,
            structured_output,
            tier,
        } => {
            if !["low", "medium", "high"].contains(&tier.as_str()) {
                return Err("tier must be low, medium or high".into());
            }
            let row = SavedModel {
                id: format!("{provider}/{model}"),
                provider,
                model_id: model.clone(),
                display_name: model,
                context_window: Some(context),
                max_output_tokens: Some(max_output),
                input_usd_per_million_tokens: Some(input_price),
                output_usd_per_million_tokens: Some(output_price),
                cached_input_usd_per_million_tokens: cached_input_price,
                cache_write_usd_per_million_tokens: cache_write_price,
                structured_output,
                tier,
                metadata_source: "operator configured".into(),
            };
            save_model(&store, row)?;
            Ok("Model configured.".into())
        }
    }
}

/// Make `model` the default for `use_case` (`coding`, `research`, ...).
pub fn set_route(store: &ProviderStore, use_case: &str, model: &str) -> Result<(), String> {
    let _: harness_core::domain::UseCase =
        serde_json::from_value(serde_json::Value::String(use_case.to_owned())).map_err(|_| {
            "use case must be coding, planning, review, debugging, architecture, fast, research, \
             explain or career"
        })?;
    store.update(|s| {
        if !s.models.iter().any(|m| m.id == model && m.ready()) {
            return Err("route requires a ready model".into());
        }
        s.routes.insert(use_case.to_owned(), model.to_owned());
        Ok(())
    })?;
    Ok(())
}

/// Save operator-supplied model metadata, replacing any earlier row for the model.
pub fn save_model(store: &ProviderStore, row: SavedModel) -> Result<(), String> {
    if !["low", "medium", "high"].contains(&row.tier.as_str()) {
        return Err("tier must be low, medium or high".into());
    }
    if !row.ready() {
        return Err("model requires structured output (tool calling), context >=8192, positive output cap and valid prices".into());
    }
    store.update(|s| {
        if !s.providers.iter().any(|p| p.id == row.provider) {
            return Err(format!("provider {} is not connected", row.provider));
        }
        s.models.retain(|m| m.id != row.id);
        s.models.push(row);
        Ok(())
    })?;
    Ok(())
}

#[derive(Debug, Subcommand)]
pub enum RouteCommand {
    List,
    Set { use_case: String, model: String },
    Reset,
}
pub fn routes(root: &Path, command: RouteCommand) -> Result<String, String> {
    let store = ProviderStore::new(root);
    match command {
        RouteCommand::List => {
            let config = store.load()?.live_config()?;
            serde_json::to_string_pretty(&config).map_err(|_| "cannot format routing".into())
        }
        RouteCommand::Set { use_case, model } => {
            set_route(&store, &use_case, &model)?;
            Ok("Route saved.".into())
        }
        RouteCommand::Reset => {
            store.update(|s| {
                s.routes.clear();
                Ok(())
            })?;
            Ok("Routes reset to complexity/risk defaults.".into())
        }
    }
}
