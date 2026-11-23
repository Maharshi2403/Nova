//! Agent teams (HANDOVER_V5_TEAMS.md §3). A team adds a prompt overlay and a use
//! case to a chat session. Only built-in teams exist so far; loading user teams,
//! roles, tool grants and checkers come with F-07.

use harness_core::domain::UseCase;

/// Team used when none is chosen.
pub const DEFAULT_TEAM: &str = "dev";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Team {
    pub name: String,
    pub use_case: UseCase,
    /// Instructions appended to the shared chat prompt.
    pub prompt: String,
    /// Profile sections this team may read (and update, except the resume).
    pub profile: Vec<crate::profile::Section>,
}

const BUILTIN: [(&str, UseCase, &str); 1] =
    [("dev", UseCase::Coding, include_str!("../teams/dev.md"))];

/// Names of the teams a session can use.
pub fn names() -> Vec<&'static str> {
    BUILTIN.iter().map(|(name, _, _)| *name).collect()
}

/// Look up a team by name.
pub fn find(name: &str) -> Result<Team, String> {
    BUILTIN
        .iter()
        .find(|(n, _, _)| *n == name)
        .map(|(n, use_case, prompt)| Team {
            name: (*n).to_owned(),
            use_case: *use_case,
            prompt: prompt.trim().to_owned(),
            profile: Vec::new(),
        })
        .ok_or_else(|| format!("unknown team {name}; available: {}", names().join(", ")))
}
