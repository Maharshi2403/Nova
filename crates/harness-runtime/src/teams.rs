//! Agent teams (F-07, HANDOVER_V5_TEAMS.md §3). A team is a folder:
//!
//! ```text
//! <name>/team.md      frontmatter + the lead's prompt overlay
//! <name>/agents/*.md  role definitions (subagent format), spawnable only in this team
//! ```
//!
//! Every team can also start the shared built-in roles (`teams/agents/*.md`).
//!
//! Lookup order: `<root>/.nova/teams`, then `~/.nova/teams`, then the built-in teams
//! embedded in the binary. Frontmatter is strict so typos are reported.

use crate::{
    profile::Section,
    subagents::{self, AgentDefinition},
};
use harness_core::{domain::UseCase, routing_tiers::ModelTier};
use std::path::Path;

/// Team used when none is chosen and the router is unsure inside a repository.
pub const DEFAULT_TEAM: &str = "dev";
const MAX_TEAMS: usize = 32;
const MAX_ROLES: usize = 16;
const MAX_FILE_BYTES: u64 = 32 * 1024;

/// Rust-run check on the lead's final answer (F-08).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Checker {
    None,
    Tests,
    Citations,
    Grounding,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Team {
    pub name: String,
    pub description: String,
    pub use_case: UseCase,
    /// Instructions appended to the shared chat prompt.
    pub prompt: String,
    /// Model-facing tools the lead may use; `None` allows every chat tool.
    pub tools: Option<Vec<String>>,
    /// Profile sections this team may read (and update, except the resume).
    pub profile: Vec<Section>,
    /// Subagent types only this team can spawn.
    pub roles: Vec<AgentDefinition>,
    pub checker: Checker,
    pub tier: ModelTier,
    /// Words and phrases the router matches against a first message.
    pub keywords: Vec<String>,
    /// Where it came from: `built-in`, or the folder.
    pub source: String,
}

/// Built-in teams: (name, team.md, roles as (file name, text)).
type Builtin = (
    &'static str,
    &'static str,
    &'static [(&'static str, &'static str)],
);
const BUILTIN: &[Builtin] = &[
    ("dev", include_str!("../teams/dev/team.md"), &[]),
    ("research", include_str!("../teams/research/team.md"), &[]),
    ("career", include_str!("../teams/career/team.md"), &[]),
    ("explain", include_str!("../teams/explain/team.md"), &[]),
];

/// Built-in roles every team can start, whichever team leads (dev can start a
/// searcher, research an implementer). A team's own role of the same name wins.
const SHARED_ROLES: &[(&str, &str)] = &[
    ("architect.md", include_str!("../teams/agents/architect.md")),
    (
        "implementer.md",
        include_str!("../teams/agents/implementer.md"),
    ),
    (
        "test-writer.md",
        include_str!("../teams/agents/test-writer.md"),
    ),
    (
        "security-reviewer.md",
        include_str!("../teams/agents/security-reviewer.md"),
    ),
    ("searcher.md", include_str!("../teams/agents/searcher.md")),
    ("critic.md", include_str!("../teams/agents/critic.md")),
    (
        "experimenter.md",
        include_str!("../teams/agents/experimenter.md"),
    ),
];

/// The shared built-in roles.
pub fn shared_roles() -> Vec<AgentDefinition> {
    SHARED_ROLES
        .iter()
        .map(|(file, text)| {
            subagents::parse_role(text).unwrap_or_else(|e| panic!("built-in role {file}: {e}"))
        })
        .collect()
}

/// What a team can start: its own roles first, then the shared ones it does not
/// replace.
pub fn spawnable_roles(team: &Team) -> Vec<AgentDefinition> {
    let mut roles = team.roles.clone();
    roles.extend(
        shared_roles()
            .into_iter()
            .filter(|s| !team.roles.iter().any(|r| r.name == s.name)),
    );
    roles
}

/// Model-facing tools a team may grant its lead.
const TEAM_TOOLS: [&str; 18] = [
    "Read",
    "Glob",
    "Grep",
    "Bash",
    "Edit",
    "MultiEdit",
    "Write",
    "TodoWrite",
    "Task",
    "WebFetch",
    "WebSearch",
    "Browser",
    "BashOutput",
    "KillShell",
    "ResumeSave",
    "JobSave",
    "MatchScore",
    "AtsCheck",
];

/// Broker grants for a lead's model-facing tools.
pub fn broker_names(tool: &str) -> &'static [&'static str] {
    match tool {
        "Read" => &["repo.read"],
        "Glob" => &["repo.glob"],
        "Grep" => &["repo.search"],
        "Bash" => &["cmd.run", "cmd.output", "cmd.kill"],
        "BashOutput" => &["cmd.output"],
        "KillShell" => &["cmd.kill"],
        "Edit" | "MultiEdit" | "Write" => &["repo.patch"],
        "TodoWrite" => &["todo.write"],
        "Task" => &["agent.spawn"],
        "WebFetch" => &["web.fetch"],
        "WebSearch" => &["web.search"],
        "Browser" => &["browser.run"],
        "ResumeSave" => &["career.resume_save"],
        "JobSave" => &["career.job_save"],
        "MatchScore" => &["career.match"],
        "AtsCheck" => &["career.ats"],
        _ => &[],
    }
}

/// Parse a team from its `team.md` and role files.
pub fn parse(team_md: &str, roles: &[(String, String)], source: &str) -> Result<Team, String> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Front {
        name: String,
        description: String,
        #[serde(default)]
        use_case: Option<UseCase>,
        #[serde(default)]
        tools: Option<Vec<String>>,
        #[serde(default)]
        profile: Vec<String>,
        #[serde(default)]
        checker: Option<String>,
        #[serde(default)]
        tier: Option<String>,
        /// Spend caps were removed; older team files may still name one. Ignored.
        #[serde(default, rename = "budget_usd")]
        _budget_usd: serde::de::IgnoredAny,
        #[serde(default)]
        keywords: Vec<String>,
    }
    let rest = team_md
        .strip_prefix("---")
        .ok_or("team.md must start with --- frontmatter")?;
    let (front, body) = rest
        .split_once("\n---")
        .ok_or("team.md frontmatter is not closed")?;
    let front: Front =
        serde_yaml_ng::from_str(front).map_err(|e| format!("invalid team frontmatter: {e}"))?;
    if front.name.is_empty()
        || front.name.len() > 32
        || !front
            .name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        return Err("team name must be 1-32 lowercase letters, digits or -".into());
    }
    let prompt = body.trim_start_matches(['-', '\r', '\n']).trim().to_owned();
    if prompt.is_empty() || prompt.len() > 16 * 1024 {
        return Err("team prompt must be 1..=16 KiB".into());
    }
    if let Some(tools) = &front.tools
        && let Some(bad) = tools.iter().find(|t| !TEAM_TOOLS.contains(&t.as_str()))
    {
        return Err(format!("unknown team tool {bad:?}"));
    }
    let profile = front
        .profile
        .iter()
        .map(|s| Section::parse(s))
        .collect::<Result<Vec<_>, _>>()?;
    let checker = match front.checker.as_deref() {
        None | Some("none") => Checker::None,
        Some("tests") => Checker::Tests,
        Some("citations") => Checker::Citations,
        Some("grounding") => Checker::Grounding,
        Some(other) => return Err(format!("unknown checker {other:?}")),
    };
    let tier = match front.tier.as_deref() {
        None | Some("main") => ModelTier::Main,
        Some("fast") => ModelTier::Fast,
        Some("strong") => ModelTier::Strong,
        Some(other) => return Err(format!("unknown tier {other:?}")),
    };
    if roles.len() > MAX_ROLES {
        return Err(format!("a team has at most {MAX_ROLES} roles"));
    }
    let mut parsed = Vec::new();
    for (file, text) in roles {
        let role = subagents::parse_role(text).map_err(|e| format!("role {file}: {e}"))?;
        if parsed.iter().any(|r: &AgentDefinition| r.name == role.name) {
            return Err(format!("role {} is defined twice", role.name));
        }
        parsed.push(role);
    }
    Ok(Team {
        name: front.name,
        description: front.description.chars().take(300).collect(),
        use_case: front.use_case.unwrap_or_default(),
        prompt,
        tools: front.tools,
        profile,
        roles: parsed,
        checker,
        tier,
        keywords: front
            .keywords
            .into_iter()
            .map(|k| k.trim().to_lowercase())
            .filter(|k| !k.is_empty())
            .collect(),
        source: source.to_owned(),
    })
}

fn read_small(path: &Path) -> Result<String, String> {
    let meta = std::fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err("not a regular file".into());
    }
    if meta.len() > MAX_FILE_BYTES {
        return Err("larger than 32 KiB".into());
    }
    std::fs::read_to_string(path).map_err(|e| e.to_string())
}

/// Teams in one folder (each subfolder with a `team.md`).
fn load_dir(dir: &Path, teams: &mut Vec<Team>, warnings: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut folders: Vec<_> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir()))
        .collect();
    folders.sort();
    for folder in folders.into_iter().take(MAX_TEAMS) {
        let shown = folder.display().to_string();
        let team_md = match read_small(&folder.join("team.md")) {
            Ok(text) => text,
            Err(e) => {
                warnings.push(format!("team {shown}: team.md {e}"));
                continue;
            }
        };
        let mut roles = Vec::new();
        if let Ok(entries) = std::fs::read_dir(folder.join("agents")) {
            let mut files: Vec<_> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|e| e == "md"))
                .collect();
            files.sort();
            for file in files {
                let name = file
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned();
                match read_small(&file) {
                    Ok(text) => roles.push((name, text)),
                    Err(e) => warnings.push(format!("team {shown}: role {name} {e}")),
                }
            }
        }
        match parse(&team_md, &roles, &shown) {
            Ok(team) => {
                if teams.iter().any(|t| t.name == team.name) {
                    continue; // an earlier (more specific) folder already defines it
                }
                teams.push(team);
            }
            Err(e) => warnings.push(format!("team {shown}: {e}")),
        }
    }
}

/// Every team available in `root`, most specific first, and what could not be loaded.
pub fn load(root: &Path, home: Option<&Path>) -> (Vec<Team>, Vec<String>) {
    let mut teams = Vec::new();
    let mut warnings = Vec::new();
    load_dir(&root.join(".nova").join("teams"), &mut teams, &mut warnings);
    if let Some(home) = home {
        load_dir(&home.join(".nova").join("teams"), &mut teams, &mut warnings);
    }
    for (name, team_md, roles) in BUILTIN {
        if teams.iter().any(|t| t.name == *name) {
            continue;
        }
        let roles: Vec<(String, String)> = roles
            .iter()
            .map(|(f, t)| ((*f).to_owned(), (*t).to_owned()))
            .collect();
        match parse(team_md, &roles, "built-in") {
            Ok(team) => teams.push(team),
            Err(e) => warnings.push(format!("built-in team {name}: {e}")),
        }
    }
    (teams, warnings)
}

/// Look up a team by name.
pub fn find(name: &str, root: &Path, home: Option<&Path>) -> Result<Team, String> {
    let (teams, _) = load(root, home);
    let names: Vec<String> = teams.iter().map(|t| t.name.clone()).collect();
    teams
        .into_iter()
        .find(|t| t.name == name)
        .ok_or_else(|| format!("unknown team {name}; available: {}", names.join(", ")))
}

/// The router's choice for a first message, with the reason shown to the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteChoice {
    pub team: String,
    /// True when keywords decided; false for the fallback.
    pub matched: bool,
    pub reason: String,
}

/// Choose a team for `message` by keyword: each matching keyword scores 1 (2 for a
/// phrase). The best team wins when it scores at least 1 and beats the runner-up.
/// Otherwise: `dev` in a git repository, `explain` elsewhere (when it exists).
pub fn route(message: &str, teams: &[Team], in_repository: bool) -> RouteChoice {
    let text = format!(
        " {} ",
        message
            .to_lowercase()
            .chars()
            .map(|c| if c.is_alphanumeric() || c == '+' || c == '#' {
                c
            } else {
                ' '
            })
            .collect::<String>()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    );
    let mut scores: Vec<(usize, &Team)> = teams
        .iter()
        .map(|team| {
            let score = team
                .keywords
                .iter()
                .filter(|k| text.contains(&format!(" {k} ")))
                .map(|k| if k.contains(' ') { 2 } else { 1 })
                .sum();
            (score, team)
        })
        .collect();
    scores.sort_by_key(|a| std::cmp::Reverse(a.0));
    if let Some((best, team)) = scores.first()
        && *best >= 1
        && scores.get(1).is_none_or(|(second, _)| second < best)
    {
        return RouteChoice {
            team: team.name.clone(),
            matched: true,
            reason: format!("matched {best} of its keywords"),
        };
    }
    let fallback = if !in_repository && teams.iter().any(|t| t.name == "explain") {
        "explain"
    } else {
        DEFAULT_TEAM
    };
    RouteChoice {
        team: fallback.to_owned(),
        matched: false,
        reason: if in_repository {
            "no clear match; default in a repository".into()
        } else {
            "no clear match; default outside a repository".into()
        },
    }
}
