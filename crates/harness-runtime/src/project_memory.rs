//! Project memory (HANDOVER_V3 CC-09): `NOVA.md`, `CLAUDE.md` and `AGENTS.md` loaded
//! from `~/.nova/NOVA.md`, then from the repository root down to the working directory.
//! Loaded by Rust, size-capped, then redacted, and placed in the pinned (cached) prefix.

use std::path::{Path, PathBuf};

/// Bytes kept from each memory file.
pub const MAX_FILE_BYTES: usize = 40 * 1024;
/// Bytes kept across all memory files.
pub const MAX_TOTAL_BYTES: usize = 128 * 1024;
/// File names checked in every directory, in this order.
pub const FILE_NAMES: [&str; 3] = ["NOVA.md", "CLAUDE.md", "AGENTS.md"];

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
    if let Some(home) = home {
        push(
            &mut files,
            &mut total,
            &home.join(".nova").join("NOVA.md"),
            "~/.nova/NOVA.md".into(),
        );
    }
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
            let path = dir.join(name);
            let label = path
                .strip_prefix(root)
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|_| name.into());
            push(&mut files, &mut total, &path, label);
        }
    }
    files
}

fn push(files: &mut Vec<MemoryFile>, total: &mut usize, path: &Path, label: String) {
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
    let text = String::from_utf8_lossy(&bytes);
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
