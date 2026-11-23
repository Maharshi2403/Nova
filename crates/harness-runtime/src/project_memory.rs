//! Project memory (CC-09): `NOVA.md`, `CLAUDE.md` and `AGENTS.md` loaded
//! from `~/.nova/NOVA.md`, then from the repository root down to the working directory.
//! Loaded by Rust, size-capped, then redacted, and placed in the pinned (cached) prefix.

use std::path::{Path, PathBuf};

/// Bytes kept from each memory file.
pub const MAX_FILE_BYTES: usize = 40 * 1024;
/// Bytes kept across all memory files.
pub const MAX_TOTAL_BYTES: usize = 128 * 1024;
/// File names checked in every directory, in this order.
pub const FILE_NAMES: [&str; 5] = [
    "NOVA.md",
    "CLAUDE.md",
    "AGENTS.md",
    "CLAUDE.local.md",
    ".claude/CLAUDE.md",
];
/// How many `@file` imports deep a memory file may reach.
const MAX_IMPORT_DEPTH: u8 = 5;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryFile {
    /// Display label: `~/.nova/NOVA.md` or a root-relative path.
    pub label: String,
    pub content: String,
}

/// Memory files in prefix order: user file first, then root → `cwd`.
/// Symlinks and non-files are ignored; `cwd` outside `root` loads only the root.
pub fn load(root: &Path, cwd: &Path, home: Option<&Path>) -> Vec<MemoryFile> {
    let mut files = Vec::new();
    let mut total = 0usize;
    // `@imports` stay inside the project and Nova/Claude's own home folders, so a
    // repository cannot pull `~/.ssh` or similar into the prompt.
    let mut allowed: Vec<PathBuf> = vec![root.to_path_buf()];
    if let Some(home) = home {
        allowed.push(home.join(".nova"));
        allowed.push(home.join(".claude"));
    }
    let allowed: Vec<PathBuf> = allowed
        .into_iter()
        .filter_map(|p| p.canonicalize().ok())
        .collect();
    if let Some(home) = home {
        let mut user_file = |path: PathBuf, label: &str| {
            push(&mut files, &mut total, &path, label.into(), &allowed, home)
        };
        user_file(home.join(".nova/NOVA.md"), "~/.nova/NOVA.md");
        if crate::claude_compat::enabled() {
            user_file(home.join(".claude/CLAUDE.md"), "~/.claude/CLAUDE.md");
        }
    }
    let home_dir = home.unwrap_or(root);
    let mut dirs: Vec<PathBuf> = vec![root.to_path_buf()];
    if let Ok(relative) = cwd.strip_prefix(root) {
        let mut current = root.to_path_buf();
        for part in relative.components() {
            if !matches!(part, std::path::Component::Normal(_)) {
                break;
            }
            current.push(part);
            dirs.push(current.clone());
        }
    }
    for dir in dirs {
        for name in FILE_NAMES {
            if !crate::claude_compat::enabled() && name.contains("CLAUDE") {
                continue;
            }
            let path = dir.join(name);
            let label = path
                .strip_prefix(root)
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|_| name.into());
            push(&mut files, &mut total, &path, label, &allowed, home_dir);
        }
    }
    files
}

/// Replace lines of the form `@path` with that file, when it may be imported.
fn expand_imports(
    text: &str,
    dir: &Path,
    allowed: &[PathBuf],
    home: &Path,
    depth: u8,
    seen: &mut Vec<PathBuf>,
) -> String {
    let mut out = String::new();
    let mut fenced = false;
    for line in text.lines() {
        fenced ^= line.trim_start().starts_with("```");
        let target = line
            .trim()
            .trim_start_matches("- ")
            .strip_prefix('@')
            .filter(|t| !fenced && !t.is_empty() && !t.contains(char::is_whitespace));
        let imported = target.and_then(|target| {
            if depth >= MAX_IMPORT_DEPTH {
                return None;
            }
            let path = match target.strip_prefix("~/") {
                Some(rest) => home.join(rest),
                None => dir.join(target),
            };
            let path = path.canonicalize().ok()?;
            if !path.is_file()
                || seen.contains(&path)
                || !allowed.iter().any(|root| path.starts_with(root))
            {
                return None;
            }
            let bytes = std::fs::read(&path).ok()?;
            seen.push(path.clone());
            let text = String::from_utf8_lossy(&bytes).into_owned();
            Some(expand_imports(
                &text,
                path.parent()?,
                allowed,
                home,
                depth + 1,
                seen,
            ))
        });
        out.push_str(imported.as_deref().unwrap_or(line));
        out.push('\n');
    }
    out
}

fn push(
    files: &mut Vec<MemoryFile>,
    total: &mut usize,
    path: &Path,
    label: String,
    allowed: &[PathBuf],
    home: &Path,
) {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return;
    };
    if !meta.file_type().is_file() || *total >= MAX_TOTAL_BYTES {
        return;
    }
    let Ok(bytes) = std::fs::read(path) else {
        return;
    };
    let limit = MAX_FILE_BYTES.min(MAX_TOTAL_BYTES - *total);
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let text = expand_imports(
        &text,
        path.parent().unwrap_or(Path::new(".")),
        allowed,
        home,
        0,
        &mut Vec::new(),
    );
    let mut content: String = clip(&text, limit).to_owned();
    if content.len() < text.len() {
        content.push_str("\n[truncated: memory file exceeds the size cap]");
    }
    let content = harness_core::redaction::redact_sensitive(&content);
    if content.trim().is_empty() {
        return;
    }
    *total += content.len();
    files.push(MemoryFile { label, content });
}

fn clip(text: &str, limit: usize) -> &str {
    if text.len() <= limit {
        return text;
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Prefix text for the system prompt; empty when no memory exists.
pub fn render(files: &[MemoryFile]) -> String {
    files
        .iter()
        .map(|f| format!("## {}\n{}", f.label, f.content.trim_end()))
        .collect::<Vec<_>>()
        .join("\n\n")
}
