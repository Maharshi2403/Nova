//! Checkers at Stop (F-08, HANDOVER_V5_TEAMS.md). When a team's lead ends its turn,
//! Rust checks the answer and what happened during the message. A failure goes back to
//! the model as feedback (at most [`MAX_CHECK_ROUNDS`] times). What still fails is shown
//! to the user as an "Unverified" section, never hidden. Checkers are deterministic;
//! the model cannot override them.

/// Times a checker may send the lead back to fix its answer for one user message.
pub const MAX_CHECK_ROUNDS: u32 = 2;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Pass,
    /// What failed, phrased for the model.
    Fail(String),
}

/// What Rust observed during one user message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Activity {
    /// A successful edit or write.
    Edit { path: String },
    /// A finished command and its exit code (`None` when it did not finish).
    Command {
        argv: Vec<String>,
        exit_code: Option<i64>,
    },
}

/// Words that mark a command as a test, build or check run.
const CHECK_WORDS: [&str; 16] = [
    "test", "tests", "pytest", "jest", "vitest", "mocha", "rspec", "check", "lint", "clippy",
    "build", "make", "tox", "nox", "ctest", "verify",
];

fn is_check_command(argv: &[String]) -> bool {
    argv.iter()
        .flat_map(|a| a.split(|c: char| !c.is_ascii_alphanumeric()))
        .any(|word| CHECK_WORDS.contains(&word.to_ascii_lowercase().as_str()))
}

/// `tests`: after the last edit of the message, some test, build or check command must
/// have succeeded.
pub fn tests(activity: &[Activity]) -> Verdict {
    let Some(last_edit) = activity
        .iter()
        .rposition(|a| matches!(a, Activity::Edit { .. }))
    else {
        return Verdict::Pass;
    };
    let verified = activity[last_edit..].iter().any(
        |a| matches!(a, Activity::Command { argv, exit_code: Some(0) } if is_check_command(argv)),
    );
    if verified {
        return Verdict::Pass;
    }
    let mut edited: Vec<&str> = activity
        .iter()
        .filter_map(|a| match a {
            Activity::Edit { path } => Some(path.as_str()),
            Activity::Command { .. } => None,
        })
        .collect();
    edited.sort_unstable();
    edited.dedup();
    let failed = activity[last_edit..].iter().rev().find_map(|a| match a {
        Activity::Command { argv, exit_code }
            if is_check_command(argv) && *exit_code != Some(0) =>
        {
            Some(format!(
                " The last check, `{}`, exited with {}.",
                argv.join(" "),
                exit_code.map_or("no exit code".to_owned(), |c| c.to_string())
            ))
        }
        _ => None,
    });
    Verdict::Fail(format!(
        "You changed {} but no test, build or check command succeeded after the last \
         change.{} Run the project's tests or checks with Bash and fix any failure. If the \
         project has none, say so plainly in your answer instead of implying it was verified.",
        edited.join(", "),
        failed.unwrap_or_default()
    ))
}

/// The section appended to an answer whose checks still fail.
pub fn unverified_section(feedback: &str) -> String {
    format!("\n\n⚠ Unverified: Nova's checks still fail for this answer.\n{feedback}")
}
