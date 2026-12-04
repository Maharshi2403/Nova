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
    /// A web search or page fetch.
    Web { url: String },
    /// A subagent the lead started.
    Spawn { agent_type: String },
}

/// Whether a user message asks for several agents or parallel work.
pub fn wants_parallel(message: &str) -> bool {
    let lower = message.to_lowercase();
    let words: Vec<&str> = lower
        .split(|c: char| !c.is_alphanumeric() && c != '-')
        .filter(|w| !w.is_empty())
        .collect();
    let agents = words.iter().any(|w| {
        ["agent", "subagent", "sub-agent"]
            .iter()
            .any(|a| w.starts_with(a))
            || *w == "agend"
    });
    // "parallel", and misspellings such as "paralles" or "parallely".
    let parallel = words
        .iter()
        .any(|w| w.starts_with("parall") || w.starts_with("concurren"));
    agents
        && (parallel
            || words
                .iter()
                .any(|w| ["multiple", "several", "many", "team"].contains(w)))
}

/// What Nova tells the lead when the user asked for parallel agents.
pub const PARALLEL_REMINDER: &str = "The user asked for several agents or parallel work. \
    Split the work into independent parts and start them as subagents with Task, one call \
    each in a single response, so they run at the same time. Do only the coordination, \
    merging and final checks yourself.";

/// Files a coordinating lead may read itself before it has started a subagent.
pub const COORDINATOR_READS: usize = 5;

/// What Nova tells a lead in coordinator mode.
pub const COORDINATOR_REMINDER: &str = "Coordinator mode: the user asked for parallel \
    agents, so in this session you coordinate and do not edit files yourself (Edit and \
    Write are not available to you). Map the code with explore subagents, have an \
    architect plan the work, and give every change to implementer, test-writer, debugger \
    or general subagents, several at once in one response. You can still read a few \
    files, run tests and git commands, and check the merged result.";

/// Git repositories directly inside `root` whose folder name the message mentions
/// (`limit-order-book` matches "limit order book"). Empty when `root` is one itself.
pub fn mentioned_repositories(root: &std::path::Path, message: &str) -> Vec<std::path::PathBuf> {
    if root.join(".git").exists() {
        return Vec::new();
    }
    let words = |text: &str| {
        let words: Vec<String> = text
            .to_lowercase()
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(str::to_owned)
            .collect();
        format!(" {} ", words.join(" "))
    };
    let message = words(message);
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut found: Vec<std::path::PathBuf> = entries
        .flatten()
        .take(500)
        .map(|e| e.path())
        .filter(|p| p.join(".git").exists())
        .filter(|p| {
            let name = p.file_name().map(|n| n.to_string_lossy().into_owned());
            name.is_some_and(|n| {
                let n = words(&n);
                n.trim().len() >= 3 && message.contains(&n)
            })
        })
        .collect();
    found.sort();
    found
}

/// Edited non-prose files from which a review is expected.
pub const REVIEW_AFTER_FILES: usize = 3;

/// `review` (teams that check tests): a change to [`REVIEW_AFTER_FILES`] or more files
/// needs a reviewer or security-reviewer started after its last edit, unless the
/// answer says plainly that it was not reviewed.
pub fn review(activity: &[Activity], answer: &str) -> Verdict {
    let Some(last_edit) = activity
        .iter()
        .rposition(|a| matches!(a, Activity::Edit { path } if !is_prose(path)))
    else {
        return Verdict::Pass;
    };
    let mut edited: Vec<&str> = activity
        .iter()
        .filter_map(|a| match a {
            Activity::Edit { path } if !is_prose(path) => Some(path.as_str()),
            _ => None,
        })
        .collect();
    edited.sort_unstable();
    edited.dedup();
    if edited.len() < REVIEW_AFTER_FILES || answer.to_lowercase().contains("not reviewed") {
        return Verdict::Pass;
    }
    let reviewed = activity[last_edit..].iter().any(|a| {
        matches!(a, Activity::Spawn { agent_type }
            if agent_type == "reviewer" || agent_type == "security-reviewer")
    });
    if reviewed {
        return Verdict::Pass;
    }
    Verdict::Fail(format!(
        "you changed {} files ({}) and no reviewer checked the change after the last edit. \
         Start a reviewer subagent with the diff (and a security-reviewer if the change is \
         security-sensitive), fix what it finds, and run the tests again. If a review is \
         not possible here, say plainly that the change was not reviewed.",
        edited.len(),
        edited.join(", ")
    ))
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

/// Prose files that need no test run.
fn is_prose(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    [".md", ".txt", ".rst", ".adoc"]
        .iter()
        .any(|e| lower.ends_with(e))
}

/// Phrases that tell the user plainly that the change was not verified.
const HONEST: [&str; 6] = [
    "not verified",
    "unverified",
    "no tests",
    "could not run",
    "couldn't run",
    "did not run",
];

/// `tests`: after the last edit of a non-prose file, some test, build or check command
/// must have succeeded, unless the answer says plainly that it was not verified.
pub fn tests(activity: &[Activity], answer: &str) -> Verdict {
    let Some(last_edit) = activity
        .iter()
        .rposition(|a| matches!(a, Activity::Edit { path } if !is_prose(path)))
    else {
        return Verdict::Pass;
    };
    let lower = answer.to_lowercase();
    if HONEST.iter().any(|p| lower.contains(p)) {
        return Verdict::Pass;
    }
    let verified = activity[last_edit..].iter().any(
        |a| matches!(a, Activity::Command { argv, exit_code: Some(0) } if is_check_command(argv)),
    );
    if verified {
        return Verdict::Pass;
    }
    let mut edited: Vec<&str> = activity
        .iter()
        .filter_map(|a| match a {
            Activity::Edit { path } if !is_prose(path) => Some(path.as_str()),
            _ => None,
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

/// One line of an answer's `## Sources` section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    pub id: u32,
    pub url: String,
    pub quote: String,
    pub date: Option<String>,
}

/// Lowercase words for quote matching (quotes, dashes and punctuation ignored).
fn words(text: &str) -> Vec<String> {
    text.to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}

/// Whether `quote` appears in `page`: exactly after normalising, or with at least 90%
/// of its words in order-free overlap inside one window of the same length.
pub fn quote_found(quote: &str, page: &str) -> bool {
    let quote = words(quote);
    let page = words(page);
    if quote.is_empty() || page.len() < quote.len() {
        return false;
    }
    if page.windows(quote.len()).any(|w| w == quote.as_slice()) {
        return true;
    }
    let need = (quote.len() as f64 * 0.9).ceil() as usize;
    page.windows(quote.len()).any(|window| {
        let mut pool: Vec<&String> = window.iter().collect();
        let mut hits = 0;
        for word in &quote {
            if let Some(i) = pool.iter().position(|w| *w == word) {
                pool.swap_remove(i);
                hits += 1;
            }
        }
        hits >= need
    })
}

/// Split an answer into its body and the parsed `## Sources` lines. Lines that look like
/// sources but do not parse are returned as errors.
pub fn parse_sources(answer: &str) -> (String, Vec<Source>, Vec<String>) {
    let line_re = regex::Regex::new(
        r#"^\s*\[(\d+)\]\s+(https?://\S+)\s+(?:—|–|-)+\s+["“](.+?)["”](?:\s+\(([^)]*)\))?\s*$"#,
    )
    .expect("regex");
    let mut lines = answer.lines();
    let mut body = Vec::new();
    for line in lines.by_ref() {
        let trimmed = line
            .trim()
            .trim_start_matches('#')
            .trim()
            .trim_end_matches(':');
        if trimmed.eq_ignore_ascii_case("sources") {
            break;
        }
        body.push(line);
    }
    let mut sources = Vec::new();
    let mut errors = Vec::new();
    for line in lines {
        if line.trim().is_empty() {
            continue;
        }
        match line_re.captures(line) {
            Some(c) => sources.push(Source {
                id: c[1].parse().unwrap_or(0),
                url: c[2].trim_end_matches(['.', ',', ')']).to_owned(),
                quote: c[3].to_owned(),
                date: c
                    .get(4)
                    .map(|d| d.as_str().trim().to_owned())
                    .filter(|d| !d.is_empty()),
            }),
            None if line.trim_start().starts_with('[') => {
                errors.push(format!("cannot read the source line `{}`", line.trim()))
            }
            None => {}
        }
    }
    (body.join("\n"), sources, errors)
}

/// Citation markers like `[1]` or `[2][3]` in the body (not links like `[text](url)`).
fn markers(body: &str) -> Vec<u32> {
    let re = regex::Regex::new(r"\[(\d{1,3})\](?:[^(]|$)").expect("regex");
    let mut found: Vec<u32> = Vec::new();
    for line in body.lines() {
        let line = format!("{line} ");
        let mut at = 0;
        while let Some(c) = re.captures_at(&line, at) {
            let m = c.get(1).expect("group");
            found.push(m.as_str().parse().unwrap_or(0));
            at = m.end();
        }
    }
    found.sort_unstable();
    found.dedup();
    found
}

fn future_date(date: &str, today: (i32, u32, u32)) -> bool {
    let parts: Vec<&str> = date.split('-').collect();
    let num = |i: usize| parts.get(i).and_then(|p| p.trim().parse::<u32>().ok());
    let Some(year) = parts.first().and_then(|y| y.trim().parse::<i32>().ok()) else {
        return false;
    };
    let given = (year, num(1).unwrap_or(1), num(2).unwrap_or(1));
    given > today
}

/// `citations`: every marker listed, every source cited, each source a page fetched in
/// this session whose text contains its quote, and no future dates. `pages` maps fetched
/// URLs (requested and final) to their text. An answer with no citations passes unless
/// the web was used during the message.
pub fn citations(
    answer: &str,
    pages: &std::collections::BTreeMap<String, String>,
    used_web: bool,
    today: (i32, u32, u32),
) -> Verdict {
    let (body, sources, mut problems) = parse_sources(answer);
    let cited = markers(&body);
    if sources.is_empty() && problems.is_empty() {
        if cited.is_empty() && !used_web {
            return Verdict::Pass;
        }
        return Verdict::Fail(
            "Your answer uses web material but has no `## Sources` section. End it with one \
             line per cited source: [n] URL — \"exact quote from the fetched page\" (date)."
                .into(),
        );
    }
    for id in &cited {
        if !sources.iter().any(|s| s.id == *id) {
            problems.push(format!("[{id}] is cited but not listed under Sources"));
        }
    }
    for source in &sources {
        let n = source.id;
        if !cited.contains(&n) {
            problems.push(format!(
                "source [{n}] is listed but never cited in the text"
            ));
        }
        let page = pages
            .get(&source.url)
            .or_else(|| pages.get(source.url.trim_end_matches('/')))
            .or_else(|| pages.get(&format!("{}/", source.url)));
        match page {
            None => problems.push(format!(
                "source [{n}] {} was not fetched in this conversation; WebFetch it and quote it, \
                 or remove the claim",
                source.url
            )),
            Some(_) if words(&source.quote).len() < 4 => problems.push(format!(
                "source [{n}]'s quote is shorter than four words; copy a full supporting sentence"
            )),
            Some(text) if !quote_found(&source.quote, text) => problems.push(format!(
                "source [{n}]'s quote \"{}\" does not appear on {}; copy the supporting text \
                 exactly from the fetched page",
                source.quote.chars().take(200).collect::<String>(),
                source.url
            )),
            Some(_) => {}
        }
        if let Some(date) = &source.date
            && future_date(date, today)
        {
            problems.push(format!("source [{n}] has a date in the future ({date})"));
        }
    }
    if problems.is_empty() {
        Verdict::Pass
    } else {
        Verdict::Fail(format!(
            "Citation check failed:\n- {}\nFix each item: keep only claims you can support \
             with an exact quote from a fetched page.",
            problems.join("\n- ")
        ))
    }
}
