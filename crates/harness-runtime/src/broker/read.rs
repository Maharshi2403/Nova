//! Read-only repository tools exposed to workers: `repo.read`, `repo.glob`, `repo.search`.
//!
//! Every result is bounded. Paths are resolved by [`PathPolicy`], and protected files
//! (Git internals, key material, dotenv files) never appear in results.

use std::cmp::Reverse;
use std::collections::BTreeSet;
use std::io::Read;
use std::path::Path;

use globset::GlobBuilder;
use harness_core::messages::{ToolRequest, ToolResponse};
use ignore::WalkBuilder;
use ignore::types::{Types, TypesBuilder};
use regex::RegexBuilder;
use serde::Deserialize;
use serde_json::{Value, json};

use super::ledger::ReadLedger;
use super::paths::{PathPolicy, is_denied_relative};
use crate::supervisor::ToolBroker;

pub const MAX_SCAN_BYTES: u64 = 1024 * 1024;
/// About 25k tokens per read, matching Claude Code.
pub const MAX_OUTPUT_BYTES: usize = 100 * 1024;
pub const DEFAULT_MAX_LINES: u32 = 2000;
pub const MAX_LINES: u32 = 2000;
pub const MAX_GLOB_RESULTS: usize = 500;
pub const MAX_SEARCH_RESULTS: u32 = 200;
const MAX_MATCH_TEXT: usize = 300;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    path: String,
    start_line: Option<u32>,
    max_lines: Option<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GlobArgs {
    pattern: String,
    path: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchArgs {
    pattern: String,
    path: Option<String>,
    glob: Option<String>,
    max_results: Option<u32>,
    #[serde(alias = "-i")]
    case_insensitive: Option<bool>,
    // Rendering is performed by native Grep; broker results always retain line metadata.
    #[serde(rename = "line_numbers", alias = "-n")]
    _line_numbers: Option<bool>,
    output_mode: Option<SearchMode>,
    #[serde(rename = "type")]
    file_type: Option<String>,
    multiline: Option<bool>,
    head_limit: Option<u32>,
    #[serde(alias = "-B")]
    before: Option<u32>,
    #[serde(alias = "-A")]
    after: Option<u32>,
    #[serde(alias = "-C")]
    context: Option<u32>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum SearchMode {
    FilesWithMatches,
    Content,
    Count,
}

pub struct RepoReadBroker {
    policy: PathPolicy,
    allowed: BTreeSet<String>,
    pub(super) ledger: ReadLedger,
}

fn fail(code: &str, detail: impl std::fmt::Display) -> ToolResponse {
    ToolResponse {
        ok: false,
        result: None,
        error: Some(format!("{code}: {detail}")),
    }
}

fn success(value: Value) -> ToolResponse {
    ToolResponse {
        ok: true,
        result: Some(value),
        error: None,
    }
}

fn parse<T: for<'de> Deserialize<'de>>(request: &ToolRequest) -> Result<T, ToolResponse> {
    serde_json::from_value(Value::Object(request.arguments.clone()))
        .map_err(|e| fail("bad_arguments", e))
}

/// Cut `text` to at most `max` bytes on a character boundary.
fn clip(text: &mut String, max: usize) -> bool {
    if text.len() <= max {
        return false;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    true
}

fn read_bounded(path: &Path) -> Result<(Vec<u8>, bool), String> {
    let file = std::fs::File::open(path).map_err(|e| format!("io_error: {e}"))?;
    let meta = file.metadata().map_err(|e| format!("io_error: {e}"))?;
    if !meta.is_file() {
        return Err("not_a_file: path is not a regular file".into());
    }
    let mut buf = Vec::new();
    file.take(MAX_SCAN_BYTES)
        .read_to_end(&mut buf)
        .map_err(|e| format!("io_error: {e}"))?;
    Ok((buf, meta.len() > MAX_SCAN_BYTES))
}

impl RepoReadBroker {
    pub fn new(worktree: &Path, allowed_tools: &[String]) -> Result<Self, super::paths::PathError> {
        Ok(Self {
            policy: PathPolicy::new(worktree)?,
            allowed: allowed_tools.iter().cloned().collect(),
            ledger: ReadLedger::default(),
        })
    }

    fn read(&mut self, request: &ToolRequest) -> ToolResponse {
        let args: ReadArgs = match parse(request) {
            Ok(a) => a,
            Err(r) => return r,
        };
        let full = match self.policy.resolve_existing(&args.path) {
            Ok(p) => p,
            Err(e) => return fail("error", e),
        };
        // PDF and DOCX files are read as their extracted text (F-05). They never enter
        // the read-before-edit ledger, so they cannot be edited as text.
        let document = crate::documents::kind(&full);
        let (bytes, file_truncated) = match document {
            Some(kind) => match crate::documents::extract(&full, kind) {
                Ok(text) => (text.into_bytes(), false),
                Err(e) => return fail("unreadable_document", e),
            },
            None => match read_bounded(&full) {
                Ok(v) => v,
                Err(e) => return fail("error", e),
            },
        };
        if document.is_none() && bytes.contains(&0) {
            return fail("binary_file", "binary files cannot be read as text");
        }
        let start = args.start_line.unwrap_or(1).max(1);
        let max_lines = args
            .max_lines
            .unwrap_or(DEFAULT_MAX_LINES)
            .clamp(1, MAX_LINES);
        let text = String::from_utf8_lossy(&bytes);
        let lines: Vec<&str> = text.lines().collect();
        let from = (start as usize - 1).min(lines.len());
        let to = (from + max_lines as usize).min(lines.len());
        let mut content = String::new();
        let mut numbered = String::new();
        let mut visible_to = from;
        let mut output_to = from;
        let mut line_clipped = false;
        for (index, line) in lines.iter().enumerate().take(to).skip(from) {
            let mut shown = line.chars().take(2000).collect::<String>();
            let clipped = shown.len() < line.len();
            if clipped {
                shown.push_str("… [line truncated]");
            }
            let numbered_line = format!("{:>6}\t{shown}", index + 1);
            if numbered.len() + numbered_line.len() + 1 > MAX_OUTPUT_BYTES {
                break;
            }
            if index > from {
                content.push('\n');
                numbered.push('\n');
            }
            content.push_str(&shown);
            numbered.push_str(&numbered_line);
            output_to = index + 1;
            if !clipped && !line_clipped {
                visible_to = index + 1;
            }
            line_clipped |= clipped;
        }
        let truncated = file_truncated || visible_to < lines.len() || line_clipped;
        let unchanged =
            if document.is_none() && !file_truncated && std::str::from_utf8(&bytes).is_ok() {
                self.ledger
                    .record(&full, &bytes, lines.len(), (from, visible_to))
            } else {
                false
            };
        // Keep content for v1 consumers; native Read uses numbered_content.
        if unchanged && !line_clipped {
            numbered = "Unchanged since last read (same range).".into();
        }

        let mut result = json!({
            "content": content,
            "numbered_content": numbered,
            "unchanged": unchanged,
            "start_line": start,
            "end_line": output_to,
            "truncated": truncated,
        });
        if let Some(kind) = document {
            result["document"] = kind.as_str().into();
        }
        success(result)
    }

    fn walk(&self) -> WalkBuilder {
        let mut b = WalkBuilder::new(self.policy.root());
        b.hidden(false)
            .require_git(false)
            .parents(false)
            .follow_links(false)
            .max_depth(Some(32));
        let root = self.policy.root().to_path_buf();
        b.filter_entry(move |e| {
            e.path()
                .strip_prefix(&root)
                .map(|rel| !is_denied_relative(rel))
                .unwrap_or(false)
        });
        b
    }

    fn glob(&self, request: &ToolRequest) -> ToolResponse {
        let args: GlobArgs = match parse(request) {
            Ok(a) => a,
            Err(r) => return r,
        };
        let matcher = match GlobBuilder::new(&args.pattern)
            .literal_separator(true)
            .build()
        {
            Ok(g) => g.compile_matcher(),
            Err(e) => return fail("bad_arguments", e),
        };
        let target = match self
            .policy
            .resolve_existing(args.path.as_deref().unwrap_or("."))
        {
            Ok(p) => p,
            Err(e) => return fail("error", e),
        };
        let mut paths = BTreeSet::new();
        let mut truncated = false;
        for entry in self.walk().build().flatten() {
            if !entry.path().starts_with(&target) {
                continue;
            }
            if !entry.file_type().is_some_and(|t| t.is_file()) {
                continue;
            }
            let Ok(rel) = entry.path().strip_prefix(self.policy.root()) else {
                continue;
            };
            let rel = rel.to_string_lossy().replace('\\', "/");
            if matcher.is_match(&rel) {
                let modified = entry
                    .metadata()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .unwrap_or(std::time::UNIX_EPOCH);
                paths.insert((Reverse(modified), rel));
                if paths.len() > MAX_GLOB_RESULTS {
                    paths.pop_last();
                    truncated = true;
                }
            }
        }
        let mut bytes = 0;
        let paths: Vec<_> = paths
            .into_iter()
            .map(|(_, path)| path)
            .take_while(|path| {
                bytes += path.len() + 8;
                if bytes > MAX_OUTPUT_BYTES {
                    truncated = true;
                    false
                } else {
                    true
                }
            })
            .collect();
        success(json!({"paths": paths, "truncated": truncated}))
    }

    fn search(&self, request: &ToolRequest) -> ToolResponse {
        let args: SearchArgs = match parse(request) {
            Ok(a) => a,
            Err(r) => return r,
        };
        let regex = match RegexBuilder::new(&args.pattern)
            .case_insensitive(args.case_insensitive.unwrap_or(false))
            .multi_line(true)
            .dot_matches_new_line(args.multiline.unwrap_or(false))
            .size_limit(1 << 20)
            .build()
        {
            Ok(r) => r,
            Err(e) => return fail("bad_arguments", e),
        };
        let filter = match args
            .glob
            .as_deref()
            .map(|g| GlobBuilder::new(g).literal_separator(true).build())
        {
            None => None,
            Some(Ok(g)) => Some(g.compile_matcher()),
            Some(Err(e)) => return fail("bad_arguments", e),
        };
        let target = match self
            .policy
            .resolve_existing(args.path.as_deref().unwrap_or("."))
        {
            Ok(p) => p,
            Err(e) => return fail("error", e),
        };
        let types: Option<Types> = if let Some(name) = &args.file_type {
            let mut builder = TypesBuilder::new();
            builder.add_defaults();
            builder.select(name);
            match builder.build() {
                Ok(t) => Some(t),
                Err(_) => return fail("bad_arguments", "unknown file type"),
            }
        } else {
            None
        };
        // Omitted mode retains the v1 broker's content contract. Native Grep always
        // sends its explicit default, files_with_matches.
        let mode = args.output_mode.unwrap_or(SearchMode::Content);
        let limit = args
            .head_limit
            .or(args.max_results)
            .unwrap_or(100)
            .clamp(1, MAX_SEARCH_RESULTS) as usize;
        let before = args.context.or(args.before).unwrap_or(0).min(200) as usize;
        let after = args.context.or(args.after).unwrap_or(0).min(200) as usize;
        let mut rows = Vec::new();
        let mut paths = Vec::new();
        let mut counts = Vec::new();
        let mut truncated = false;
        let mut output_bytes = 0;
        let mut scanned = 0;
        let mut scanned_bytes = 0usize;
        let mut walker = self.walk();
        walker.sort_by_file_path(|a, b| a.cmp(b));
        'files: for entry in walker.build().flatten() {
            if !entry.file_type().is_some_and(|t| t.is_file()) || !entry.path().starts_with(&target)
            {
                continue;
            }
            if scanned >= 10_000 {
                truncated = true;
                break;
            }
            scanned += 1;
            let Ok(rel) = entry.path().strip_prefix(self.policy.root()) else {
                continue;
            };
            let rel = rel.to_string_lossy().replace('\\', "/");
            if filter
                .as_ref()
                .is_some_and(|g| !g.is_match(&rel) && !g.is_match(entry.file_name()))
                || types
                    .as_ref()
                    .is_some_and(|t| t.matched(entry.path(), false).is_ignore())
            {
                continue;
            }
            let Ok((bytes, file_truncated)) = read_bounded(entry.path()) else {
                continue;
            };
            scanned_bytes += bytes.len();
            if scanned_bytes > 32 * 1024 * 1024 {
                truncated = true;
                break;
            }
            truncated |= file_truncated;
            if bytes.contains(&0) {
                continue;
            }
            let text = String::from_utf8_lossy(&bytes);
            let lines: Vec<_> = text.lines().collect();
            let mut hit = vec![false; lines.len()];
            if args.multiline.unwrap_or(false) {
                let mut starts = vec![0];
                starts.extend(text.match_indices('\n').map(|(i, _)| i + 1));
                for m in regex.find_iter(&text) {
                    let from = starts
                        .partition_point(|&i| i <= m.start())
                        .saturating_sub(1);
                    let to = starts
                        .partition_point(|&i| i <= m.end().saturating_sub(1))
                        .saturating_sub(1);
                    for value in hit.iter_mut().take(to + 1).skip(from) {
                        *value = true;
                    }
                }
            } else {
                for (i, line) in lines.iter().enumerate() {
                    hit[i] = regex.is_match(line);
                }
            }
            let count = hit.iter().filter(|&&v| v).count();
            if count == 0 {
                continue;
            }
            match mode {
                SearchMode::FilesWithMatches | SearchMode::Count => {
                    if paths.len() + counts.len() >= limit
                        || output_bytes + rel.len() + 64 > MAX_OUTPUT_BYTES
                    {
                        truncated = true;
                        break;
                    }
                    output_bytes += rel.len() + 64;
                    if matches!(mode, SearchMode::FilesWithMatches) {
                        paths.push(rel);
                    } else {
                        counts.push(json!({"path":rel, "count":count}));
                    }
                }
                SearchMode::Content => {
                    let mut selected = BTreeSet::new();
                    for (i, matched) in hit.iter().enumerate() {
                        if *matched {
                            selected.extend(
                                i.saturating_sub(before)..=(i + after).min(lines.len() - 1),
                            );
                        }
                    }
                    for i in selected {
                        let mut line = lines[i].to_owned();
                        let clipped = clip(&mut line, MAX_MATCH_TEXT);
                        truncated |= clipped;
                        if rows.len() >= limit
                            || output_bytes + rel.len() + line.len() + 64 > MAX_OUTPUT_BYTES
                        {
                            truncated = true;
                            break 'files;
                        }
                        output_bytes += rel.len() + line.len() + 64;
                        rows.push(json!({"path":rel, "line":i+1, "text":line, "is_match":hit[i]}));
                    }
                }
            }
        }
        success(
            json!({"matches":rows, "paths":paths, "counts":counts, "truncated":truncated,
            "note": if truncated { "results truncated; narrow the pattern, path, or glob" } else { "" }}),
        )
    }
}

impl ToolBroker for RepoReadBroker {
    async fn handle(&mut self, request: &ToolRequest) -> ToolResponse {
        if !self.allowed.contains(&request.tool) {
            return fail("tool_not_allowed", &request.tool);
        }
        match request.tool.as_str() {
            "repo.read" => self.read(request),
            "repo.glob" => self.glob(request),
            "repo.search" => self.search(request),
            other => fail("unknown_tool", other),
        }
    }
}
