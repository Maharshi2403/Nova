//! Measured complexity evidence for routing (HANDOVER_V3 §4.3a). No model calls.

use globset::{GlobBuilder, GlobSetBuilder};
use harness_core::{
    domain::Task,
    routing_tiers::{ComplexityAssessment, ComplexityEvidence, assess_complexity},
};
use std::{collections::BTreeSet, path::Path};

/// Files inspected per task; larger scopes already score at the top band.
const MAX_FILES: usize = 2000;
/// Bytes read per file for line counting.
const MAX_FILE_BYTES: u64 = 1024 * 1024;
/// Directory entries visited before measurement stops.
const MAX_ENTRIES: usize = 50_000;

/// Measure the task's candidate scope inside the worktree (gitignore respected).
pub fn measure(task: &Task, worktree: &Path) -> ComplexityAssessment {
    let goal = format!("{}\n{}", task.spec.title, task.spec.description);
    let mut builder = GlobSetBuilder::new();
    for path in &task.spec.candidate_paths {
        let path = path.trim_end_matches('/');
        for pattern in [path.to_owned(), format!("{path}/**")] {
            if let Ok(glob) = GlobBuilder::new(&pattern).literal_separator(true).build() {
                builder.add(glob);
            }
        }
    }
    let scope = builder.build().ok();
    let (mut files, mut lines, mut dirs) = (0usize, 0usize, BTreeSet::new());
    let mut tests = task
        .spec
        .acceptance
        .iter()
        .any(|a| matches!(a, harness_core::domain::Acceptance::Test { .. }));
    if let Some(scope) = scope.filter(|s| !s.is_empty()) {
        for entry in ignore::WalkBuilder::new(worktree)
            .hidden(false)
            .filter_entry(|e| e.file_name() != ".git")
            .build()
            .flatten()
            .take(MAX_ENTRIES)
        {
            if !entry.file_type().is_some_and(|t| t.is_file()) {
                continue;
            }
            let Ok(relative) = entry.path().strip_prefix(worktree) else {
                continue;
            };
            let name = relative.to_string_lossy().replace('\\', "/");
            let lower = name.to_ascii_lowercase();
            if lower.contains("test") || lower.contains("spec") {
                tests = true;
            }
            if !scope.is_match(&name) {
                continue;
            }
            files += 1;
            dirs.insert(
                relative
                    .parent()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            );
            if entry.metadata().is_ok_and(|m| m.len() <= MAX_FILE_BYTES)
                && let Ok(text) = std::fs::read(entry.path())
            {
                lines += text.iter().filter(|b| **b == b'\n').count();
            }
            if files >= MAX_FILES {
                break;
            }
        }
    }
    assess_complexity(ComplexityEvidence {
        goal: &goal,
        candidate_files: files,
        total_lines: lines,
        directory_spread: dirs.len(),
        tests_present: tests,
    })
}
