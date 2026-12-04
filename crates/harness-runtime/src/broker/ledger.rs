//! Per-broker (therefore per-agent attempt) read evidence. Never shared across agents.
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::SystemTime,
};

#[derive(Default)]
pub(super) struct ReadLedger(HashMap<PathBuf, Entry>);

struct Entry {
    hash: [u8; 32],
    modified: Option<SystemTime>,
    lines: usize,
    ranges: Vec<(usize, usize)>,
}

impl ReadLedger {
    pub fn check(&self, path: &Path, bytes: &[u8], full: bool) -> Result<(), &'static str> {
        let entry = self
            .0
            .get(path)
            .ok_or("not_read: Read the file before editing it")?;
        if entry.lines > 0 && !entry.ranges.iter().any(|(a, b)| a < b) {
            return Err("not_read: Read file contents before editing it");
        }
        if entry.hash != <[u8; 32]>::from(Sha256::digest(bytes))
            || entry.modified != std::fs::metadata(path).ok().and_then(|m| m.modified().ok())
        {
            return Err("stale: file changed since Read; Read it again");
        }
        if full && entry.ranges.first() != Some(&(0, entry.lines)) {
            return Err("not_fully_read: Read the whole file before overwriting it");
        }
        Ok(())
    }

    /// Whether every line of the file was read since its last change.
    pub fn read_all(&self, path: &Path) -> bool {
        self.0
            .get(path)
            .is_some_and(|e| e.ranges.first() == Some(&(0, e.lines)))
    }

    /// Record only lines actually returned without clipping; hashes cover the whole file.
    pub fn record(
        &mut self,
        path: &Path,
        bytes: &[u8],
        lines: usize,
        range: (usize, usize),
    ) -> bool {
        if self.0.len() >= 500 && !self.0.contains_key(path) {
            return false;
        }
        let hash = Sha256::digest(bytes).into();
        let modified = std::fs::metadata(path).ok().and_then(|m| m.modified().ok());
        let entry = self.0.entry(path.to_owned()).or_insert_with(|| Entry {
            hash,
            modified,
            lines,
            ranges: vec![],
        });
        if entry.hash != hash || entry.modified != modified {
            *entry = Entry {
                hash,
                modified,
                lines,
                ranges: vec![],
            };
        }
        let unchanged = entry
            .ranges
            .iter()
            .any(|&(a, b)| a <= range.0 && b >= range.1);
        entry.ranges.push(range);
        entry.ranges.sort_unstable();
        let mut merged: Vec<(usize, usize)> = Vec::new();
        for &(a, b) in &entry.ranges {
            if let Some(last) = merged.last_mut()
                && a <= last.1
            {
                last.1 = last.1.max(b);
            } else {
                merged.push((a, b));
            }
        }
        entry.ranges = merged;
        unchanged
    }
}
