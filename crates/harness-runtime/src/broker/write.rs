//! `repo.patch`: the only way a worker changes files. Writes are limited to the task's
//! assigned paths (glob patterns) inside its worktree; Git internals and secret-looking
//! files are never writable. Read tools are delegated to [`RepoReadBroker`].

use std::io::Write;
use std::path::Path;
use unicode_normalization::UnicodeNormalization;

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use harness_core::messages::{ToolRequest, ToolResponse};
use serde::Deserialize;
use serde_json::{Value, json};

use super::paths::{PathError, PathPolicy};
use super::read::{MAX_SCAN_BYTES, RepoReadBroker};
use crate::supervisor::ToolBroker;

pub const MAX_WRITE_BYTES: usize = 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PatchArgs {
    path: String,
    /// Whole-file contents (creates or overwrites).
    content: Option<String>,
    /// Exact-match replacement; `old` must occur exactly once.
    old: Option<String>,
    new: Option<String>,
    #[serde(default)]
    replace_all: bool,
    edits: Option<Vec<Replacement>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Replacement {
    old: String,
    new: String,
    #[serde(default)]
    replace_all: bool,
}

fn replace(current: &str, old: &str, new: &str, all: bool) -> Result<String, ToolResponse> {
    if old.is_empty() || old == new {
        return Err(fail(
            "bad_arguments",
            "old must be non-empty and different from new",
        ));
    }
    let count = current.matches(old).count();
    if count == 0 {
        return Err(fail("no_match", "old text not found; Read the file again"));
    }
    if count > 1 && !all {
        return Err(fail(
            "ambiguous_match",
            format!("old text occurs {count} times"),
        ));
    }
    // Bound expansion before allocating, including adversarial replace_all input.
    let length = current.len().checked_sub(count * old.len()).and_then(|n| {
        count
            .checked_mul(new.len())
            .and_then(|added| n.checked_add(added))
    });
    if length.is_none_or(|n| n > MAX_WRITE_BYTES) {
        return Err(fail("too_large", "replacement exceeds file byte limit"));
    }
    Ok(current.replace(old, new))
}

pub struct RepoWriteBroker {
    read: RepoReadBroker,
    policy: PathPolicy,
    allow_patch: bool,
    writable: GlobSet,
}

fn fail(code: &str, detail: impl std::fmt::Display) -> ToolResponse {
    ToolResponse {
        ok: false,
        result: None,
        error: Some(format!("{code}: {detail}")),
    }
}

impl RepoWriteBroker {
    /// Whether a repository-relative path is inside this task's writable scope.
    pub fn is_writable(&self, relative: &str) -> bool {
        self.writable.is_match(relative.trim_start_matches("./"))
    }

    /// `assigned_paths` are the task's candidate paths: exact files, globs, or directories
    /// (a path also matches everything beneath it).
    pub fn new(
        worktree: &Path,
        allowed_tools: &[String],
        assigned_paths: &[String],
    ) -> Result<Self, PathError> {
        let mut builder = GlobSetBuilder::new();
        for p in assigned_paths {
            let normalized: String = p.nfc().collect();
            let p = normalized.trim_end_matches('/');
            for pattern in [p.to_owned(), format!("{p}/**")] {
                let glob = GlobBuilder::new(&pattern)
                    .literal_separator(true)
                    .build()
                    .map_err(|e| PathError::Denied(format!("bad assigned path {p:?}: {e}")))?;
                builder.add(glob);
            }
        }
        Ok(Self {
            read: RepoReadBroker::new(worktree, allowed_tools)?,
            policy: PathPolicy::new(worktree)?,
            allow_patch: allowed_tools.iter().any(|t| t == "repo.patch"),
            writable: builder
                .build()
                .map_err(|e| PathError::Denied(e.to_string()))?,
        })
    }

    fn patch(&mut self, request: &ToolRequest) -> ToolResponse {
        let args: PatchArgs = match serde_json::from_value(Value::Object(request.arguments.clone()))
        {
            Ok(a) => a,
            Err(e) => return fail("bad_arguments", e),
        };
        let rel = match self.policy.check_relative(&args.path) {
            Ok(r) => r.to_string_lossy().replace('\\', "/"),
            Err(e) => return fail("error", e),
        };
        let rel = rel.trim_start_matches("./").to_owned();
        if !self.writable.is_match(&rel) {
            return fail(
                "error",
                "path_not_assigned: path is outside this task's assigned paths",
            );
        }
        let full = match self.policy.resolve_for_write(&args.path) {
            Ok(p) => p,
            Err(e) => return fail("error", e),
        };

        let previous = read_text(&full).ok();
        let new_text = match (&args.content, &args.old, &args.new, &args.edits) {
            (Some(content), None, None, None) if !args.replace_all => {
                match std::fs::metadata(&full) {
                    Ok(_) => {
                        let current = match read_text(&full) {
                            Ok(text) => text,
                            Err(r) => return r,
                        };
                        if let Err(reason) = self.read.ledger.check(&full, current.as_bytes(), true)
                        {
                            return ToolResponse {
                                ok: false,
                                result: None,
                                error: Some(reason.into()),
                            };
                        }
                    }
                    Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                        return fail("io_error", error);
                    }
                    _ => {}
                }
                content.clone()
            }
            (None, Some(old), Some(new), None) => {
                if old.is_empty() {
                    return fail("bad_arguments", "old must not be empty");
                }
                let current = match read_text(&full) {
                    Ok(t) => t,
                    Err(r) => return r,
                };
                if let Err(reason) = self.read.ledger.check(&full, current.as_bytes(), false) {
                    return ToolResponse {
                        ok: false,
                        result: None,
                        error: Some(reason.into()),
                    };
                }
                match replace(&current, old, new, args.replace_all) {
                    Ok(text) => text,
                    Err(r) => return r,
                }
            }
            (None, None, None, Some(edits)) if !args.replace_all => {
                if edits.is_empty() || edits.len() > 100 {
                    return fail("bad_arguments", "edits must contain 1..100 replacements");
                }
                let mut current = match read_text(&full) {
                    Ok(t) => t,
                    Err(r) => return r,
                };
                if let Err(reason) = self.read.ledger.check(&full, current.as_bytes(), false) {
                    return ToolResponse {
                        ok: false,
                        result: None,
                        error: Some(reason.into()),
                    };
                }
                for edit in edits {
                    current = match replace(&current, &edit.old, &edit.new, edit.replace_all) {
                        Ok(t) => t,
                        Err(r) => return r,
                    };
                }
                current
            }
            _ => {
                return fail(
                    "bad_arguments",
                    "provide content, old/new with optional replace_all, or edits[]",
                );
            }
        };
        if new_text.len() > MAX_WRITE_BYTES {
            return fail(
                "too_large",
                format!("file would exceed {MAX_WRITE_BYTES} bytes"),
            );
        }
        if let Some(parent) = full.parent()
            && let Err(e) = std::fs::create_dir_all(parent)
        {
            return fail("io_error", e);
        }
        // Recheck after creating directories, then atomically replace the entry.
        // This does not follow a swapped final symlink or overwrite a hardlink's inode.
        // Parent-directory TOCTOU still requires trusted-local or a real OS sandbox.
        if let Err(e) = self.policy.resolve_for_write(&args.path) {
            return fail("error", e);
        }
        if let Err(e) = atomic_write(&full, new_text.as_bytes()) {
            return fail("io_error", e);
        }
        let start = previous.as_ref().map_or(0, |old| {
            old.lines()
                .zip(new_text.lines())
                .take_while(|(a, b)| a == b)
                .count()
        });
        // The agent knows what it just wrote, so its next edit of this file needs no
        // fresh Read: a whole-file write (or an edit of a fully read file) counts as a
        // full read, and any other edit as a read of the lines shown back below.
        let lines = new_text.lines().count();
        let shown = (
            start.saturating_sub(2),
            (start.saturating_sub(2) + 8).min(lines),
        );
        let full_read = args.content.is_some() || self.read.ledger.read_all(&full);
        self.read.ledger.record(
            &full,
            new_text.as_bytes(),
            lines,
            if full_read { (0, lines) } else { shown },
        );
        let snippet = new_text
            .lines()
            .enumerate()
            .skip(start.saturating_sub(2))
            .take(8)
            .map(|(n, line)| {
                format!(
                    "{:>6}\t{}",
                    n + 1,
                    line.chars().take(2000).collect::<String>()
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        ToolResponse {
            ok: true,
            result: Some(json!({"path": rel, "bytes_written": new_text.len(), "snippet": snippet})),
            error: None,
        }
    }
}

fn atomic_write(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    let temporary = path.with_file_name(format!(".harness-write-{}", uuid::Uuid::new_v4()));
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&temporary)?;
    let result = (|| {
        if let Ok(metadata) = std::fs::metadata(path) {
            file.set_permissions(metadata.permissions())?;
        }
        file.write_all(contents)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

fn read_text(path: &Path) -> Result<String, ToolResponse> {
    let meta = std::fs::metadata(path).map_err(|_| fail("not_found", "file does not exist"))?;
    if meta.len() > MAX_SCAN_BYTES {
        return Err(fail("too_large", "file too large for a replacement edit"));
    }
    String::from_utf8(std::fs::read(path).map_err(|e| fail("io_error", e))?)
        .map_err(|_| fail("binary_file", "file is not valid UTF-8"))
}

impl ToolBroker for RepoWriteBroker {
    async fn handle(&mut self, request: &ToolRequest) -> ToolResponse {
        if request.tool == "repo.patch" {
            if !self.allow_patch {
                return fail("tool_not_allowed", "repo.patch");
            }
            return self.patch(request);
        }
        self.read.handle(request).await
    }
}
