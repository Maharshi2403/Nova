//! Closed-loop verification (HANDOVER_V3 CC-14). When the agent ends its turn, Rust
//! runs the acceptance checks itself and, on failure, returns the failing argv, exit
//! code and output tail so the agent can fix them in the same transcript. Rounds are
//! bounded and every round is recorded as evidence. A model's claim never counts:
//! the committer re-runs every check before a commit.

use crate::{
    diff_gate::{remove_check_artifacts, untracked_paths},
    verifier::Verifier,
};
use harness_core::domain::{Acceptance, Task};
use harness_store::Store;
use serde_json::{Value, json};
use std::path::Path;

/// Failed verification rounds an agent may attempt to fix (handover default).
pub const MAX_FIX_ROUNDS: u32 = 3;
/// Output tail returned to the model per failing check.
pub const FEEDBACK_TAIL_BYTES: usize = 8 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub struct RoundOutcome {
    pub passed: bool,
    /// Failed rounds so far, including this one.
    pub failed_rounds: u32,
    pub exhausted: bool,
    /// Tool result for the agent: verdict plus actionable feedback.
    pub result: Value,
}

/// The last `max` bytes of `text`, on a character boundary.
pub fn tail(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut start = text.len() - max;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

/// Run one verification round. `failed_rounds` is the count before this round.
pub async fn verify_round(
    store: &Store,
    task: &Task,
    worktree: &Path,
    allowed: Vec<Vec<String>>,
    failed_rounds: u32,
) -> Result<RoundOutcome, String> {
    if failed_rounds >= MAX_FIX_ROUNDS {
        return Err(format!(
            "fix rounds exhausted: acceptance checks failed {MAX_FIX_ROUNDS} times"
        ));
    }
    let has_checks = task
        .spec
        .acceptance
        .iter()
        .any(|a| matches!(a, Acceptance::Test { .. }));
    if !has_checks {
        return Ok(RoundOutcome {
            passed: true,
            failed_rounds,
            exhausted: false,
            result: json!({"passed": true, "checks": []}),
        });
    }
    let before = untracked_paths(worktree).await.map_err(|e| e.to_string())?;
    let outcome = Verifier::new(allowed).verify(store, task, worktree).await;
    remove_check_artifacts(worktree, &before)
        .await
        .map_err(|e| e.to_string())?;
    let outcome = outcome.map_err(|e| e.to_string())?;
    let checks: Vec<Value> = outcome
        .results
        .iter()
        .map(|r| {
            let output = format!(
                "{}{}",
                r.artifact["stdout"].as_str().unwrap_or(""),
                r.artifact["stderr"].as_str().unwrap_or("")
            );
            let output = harness_core::redaction::redact_sensitive(&output);
            json!({
                "argv": r.command,
                "exit_code": r.exit_code,
                "timed_out": r.artifact["timed_out"],
                "output_tail": tail(&output, FEEDBACK_TAIL_BYTES),
            })
        })
        .collect();
    if outcome.passed {
        return Ok(RoundOutcome {
            passed: true,
            failed_rounds,
            exhausted: false,
            result: json!({"passed": true, "checks": checks}),
        });
    }
    let failed_rounds = failed_rounds + 1;
    let exhausted = failed_rounds >= MAX_FIX_ROUNDS;
    let failing = checks.last().cloned().unwrap_or(Value::Null);
    let argv = failing["argv"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default();
    let feedback = format!(
        "Rust ran the acceptance checks after you finished, and one failed \
         (round {failed_rounds} of {MAX_FIX_ROUNDS}).\n\nCommand: {argv}\nExit code: {}\n\
         Output (last {} KB):\n{}\n\n{}",
        failing["exit_code"]
            .as_i64()
            .map_or("none (timed out or killed)".into(), |c| c.to_string()),
        FEEDBACK_TAIL_BYTES / 1024,
        failing["output_tail"].as_str().unwrap_or(""),
        if exhausted {
            "No fix rounds remain."
        } else {
            "Find the cause, fix it, run the check yourself, and then finish again."
        }
    );
    let result = json!({
        "passed": false,
        "round": failed_rounds,
        "max_rounds": MAX_FIX_ROUNDS,
        "exhausted": exhausted,
        "checks": checks,
        "feedback": feedback,
    });
    store
        .record_task_event(
            &task.run_id,
            task.id(),
            task.attempt,
            "verify.round",
            &result,
        )
        .await
        .map_err(|e| e.to_string())?;
    Ok(RoundOutcome {
        passed: false,
        failed_rounds,
        exhausted,
        result,
    })
}
