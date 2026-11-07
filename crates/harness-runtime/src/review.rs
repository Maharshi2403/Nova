//! Reviewer stage (HANDOVER_V3 CC-18). After acceptance checks pass, Rust starts a
//! read-only reviewer subagent on the diff. Requested changes go back into the
//! coder's transcript for at most [`MAX_CHANGE_ROUNDS`] rounds; risky diffs that stay
//! unresolved need a human (`review_required`).

use harness_core::domain::{Acceptance, Risk, Task};

/// Change-request rounds returned to the coder before the review is final.
pub const MAX_CHANGE_ROUNDS: u32 = 2;
/// Diff bytes included in the reviewer's prompt; it can Read files for more.
pub const MAX_DIFF_BYTES: usize = 48 * 1024;

/// `review` in settings.json: when the reviewer stage runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewMode {
    Always,
    /// Medium- and high-risk tasks (default).
    #[default]
    Risky,
    Off,
}

impl ReviewMode {
    pub fn applies(self, risk: Risk) -> bool {
        match self {
            Self::Always => true,
            Self::Risky => matches!(risk, Risk::Medium | Risk::High),
            Self::Off => false,
        }
    }
}

/// The reviewer's tier: strong for high-risk diffs (HANDOVER_V3 §4 role table).
pub fn reviewer_tier(risk: Risk) -> harness_core::routing_tiers::ModelTier {
    use harness_core::routing_tiers::ModelTier;
    if risk == Risk::High {
        ModelTier::Strong
    } else {
        ModelTier::Main
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Approve,
    RequestChanges(String),
    /// No verdict line: the reviewer did not decide.
    Inconclusive,
}

/// Parse the last `VERDICT:` line of a reviewer report. Items are the report text after
/// that line, or the whole report when nothing follows it.
pub fn parse_verdict(report: &str) -> Verdict {
    let lines: Vec<&str> = report.lines().collect();
    let Some(index) = lines
        .iter()
        .rposition(|l| l.trim_start().to_ascii_lowercase().starts_with("verdict:"))
    else {
        return Verdict::Inconclusive;
    };
    let value = lines[index].trim_start()[8..].trim().to_ascii_lowercase();
    if value.starts_with("request_changes") || value.starts_with("request changes") {
        let after = lines[index + 1..].join("\n");
        let items = if after.trim().is_empty() {
            report.trim()
        } else {
            after.trim()
        };
        Verdict::RequestChanges(items.chars().take(8000).collect())
    } else if value.starts_with("approve") {
        Verdict::Approve
    } else {
        Verdict::Inconclusive
    }
}

/// The reviewer's request: the task, its checks, the changed paths and the diff.
pub fn prompt(task: &Task, status: &str, diff: &str) -> String {
    let checks: Vec<String> = task
        .spec
        .acceptance
        .iter()
        .filter_map(|a| match a {
            Acceptance::Test { command } => Some(format!("- {}", command.join(" "))),
            _ => None,
        })
        .collect();
    let mut end = diff.len().min(MAX_DIFF_BYTES);
    while !diff.is_char_boundary(end) {
        end -= 1;
    }
    let clipped = if end < diff.len() {
        format!(
            "{}\n[diff truncated; Read the files for the rest]",
            &diff[..end]
        )
    } else {
        diff.to_owned()
    };
    format!(
        "Review the uncommitted change in this worktree for the task below. The \
         acceptance checks already pass. Look for bugs, missed requirements, unsafe or \
         insecure code, broken conventions and missing tests. Read files as needed; do \
         not edit anything.\n\n# Task: {}\n{}\n\nAcceptance checks:\n{}\n\nChanged \
         paths (git status):\n{}\n\nDiff against HEAD (new files appear only in the \
         status; Read them):\n```diff\n{}\n```\n\nEnd your reply with exactly one line \
         `VERDICT: approve` or `VERDICT: request_changes`, followed (for changes) by \
         numbered, specific items with file:line references.",
        task.spec.title,
        task.spec.description,
        if checks.is_empty() {
            "- (none)".into()
        } else {
            checks.join("\n")
        },
        status.trim(),
        clipped
    )
}
