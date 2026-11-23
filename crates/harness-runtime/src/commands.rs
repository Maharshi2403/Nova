//! Custom slash commands and skills: markdown files from `.nova/commands`,
//! `.claude/commands` and `.claude/skills/<name>/SKILL.md`, in the project and the home
//! directory. Project files win over user files, and `.nova` over `.claude`.

use std::path::{Path, PathBuf};

const MAX_FILE_BYTES: u64 = 64 * 1024;
const MAX_ENTRIES: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomCommand {
    pub name: String,
    pub description: String,
    pub body: String,
    pub skill: bool,
    /// Project-relative file, when the agent can read it itself.
    pub project_path: Option<String>,
}

impl CustomCommand {
    /// The prompt to send, with `$ARGUMENTS` filled in.
    pub fn prompt(&self, arguments: &str) -> String {
        if self.body.contains("$ARGUMENTS") {
            self.body.replace("$ARGUMENTS", arguments)
        } else if arguments.trim().is_empty() {
            self.body.clone()
        } else {
            format!("{}\n\n{arguments}", self.body)
        }
    }
}

/// Split optional `---` frontmatter; returns (description, name, body).
fn parse(text: &str) -> (Option<String>, Option<String>, String) {
    let Some((front, body)) = text
        .strip_prefix("---")
        .and_then(|rest| rest.split_once("\n---"))
    else {
        return (None, None, text.trim().to_owned());
    };
    let value: serde_yaml_ng::Value = serde_yaml_ng::from_str(front).unwrap_or_default();
    let field = |key: &str| value.get(key).and_then(|v| v.as_str()).map(str::to_owned);
    (
        field("description"),
        field("name"),
        body.trim_start_matches(['-', '\r', '\n']).trim().to_owned(),
    )
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':'))
}

fn read_regular(path: &Path) -> Option<String> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() || meta.len() > MAX_FILE_BYTES {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

fn add(
    out: &mut Vec<CustomCommand>,
    name: String,
    text: &str,
    file: &Path,
    root: &Path,
    skill: bool,
) {
    let (description, declared, body) = parse(text);
    let name = if skill {
        declared.unwrap_or(name)
    } else {
        name
    };
    if out.len() >= MAX_ENTRIES || !valid_name(&name) || out.iter().any(|c| c.name == name) {
        return;
    }
    let description = description
        .or_else(|| {
            body.lines()
                .find(|l| !l.trim().is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_default()
        .chars()
        .take(120)
        .collect();
    out.push(CustomCommand {
        name,
        description,
        body,
        skill,
        project_path: file
            .strip_prefix(root)
            .ok()
            .map(|p| p.to_string_lossy().replace('\\', "/")),
    });
}

fn scan(dir: &Path, prefix: &str, root: &Path, out: &mut Vec<CustomCommand>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        let stem = path
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        // Subdirectories namespace a command: `git/fix.md` is `/git:fix`.
        if path.is_dir() && prefix.is_empty() {
            scan(&path, &format!("{stem}:"), root, out);
        } else if path.extension().is_some_and(|e| e == "md")
            && let Some(text) = read_regular(&path)
        {
            add(out, format!("{prefix}{stem}"), &text, &path, root, false);
        }
    }
}

fn scan_skills(dir: &Path, root: &Path, out: &mut Vec<CustomCommand>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        let file = path.join("SKILL.md");
        if let Some(text) = read_regular(&file) {
            let name = path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            add(out, name, &text, &file, root, true);
        }
    }
}

pub fn load(root: &Path, home: Option<&Path>) -> Vec<CustomCommand> {
    let claude = crate::claude_compat::enabled();
    let mut out = Vec::new();
    for base in std::iter::once(root).chain(home) {
        scan(&base.join(".nova/commands"), "", root, &mut out);
        scan_skills(&base.join(".nova/skills"), root, &mut out);
        if claude {
            scan(&base.join(".claude/commands"), "", root, &mut out);
            scan_skills(&base.join(".claude/skills"), root, &mut out);
        }
    }
    out
}

/// Project skills the agent may load on its own, for the system prompt.
pub fn skills_prompt(commands: &[CustomCommand]) -> String {
    let lines: Vec<String> = commands
        .iter()
        .filter(|c| c.skill)
        .filter_map(|c| {
            let path = c.project_path.as_ref()?;
            Some(format!("- {}: {} ({path})", c.name, c.description))
        })
        .collect();
    if lines.is_empty() {
        return String::new();
    }
    format!(
        "## Skills\nWhen a task matches one of these, Read its file first and follow it.\n{}",
        lines.join("\n")
    )
}
