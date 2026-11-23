//! The user's local profile (F-06, HANDOVER_V5_TEAMS.md): who they are, their resume
//! and what they already know. It lives in `data_dir/profile/` and never leaves the
//! machine except as part of a model prompt for a team that declares the section.
//!
//! - `about.md`: free text. Optional frontmatter `private:` lists terms that must never
//!   appear in a web query (names, employers). Emails and phone numbers found in the
//!   profile are added automatically.
//! - `learning.md`: topics, levels and noted misconceptions (written by the explain team).
//! - `resume/`: source documents (PDF, DOCX, Markdown or text) and `resume.json`, the
//!   parsed form written by the career team.

use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Section {
    About,
    Learning,
    Resume,
}

impl Section {
    pub fn parse(name: &str) -> Result<Self, String> {
        match name {
            "about" => Ok(Self::About),
            "learning" => Ok(Self::Learning),
            "resume" => Ok(Self::Resume),
            other => Err(format!(
                "unknown profile section {other}; use about, learning or resume"
            )),
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::About => "about",
            Self::Learning => "learning",
            Self::Resume => "resume",
        }
    }
}

/// Text of one section shown to a model.
const MAX_SECTION_CHARS: usize = 40_000;

pub fn dir(data_dir: &Path) -> PathBuf {
    data_dir.join("profile")
}

fn file(data_dir: &Path, section: Section) -> PathBuf {
    match section {
        Section::About => dir(data_dir).join("about.md"),
        Section::Learning => dir(data_dir).join("learning.md"),
        Section::Resume => dir(data_dir).join("resume"),
    }
}

/// Source documents in `resume/` (not `resume.json`), sorted by name.
pub fn resume_sources(data_dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(file(data_dir, Section::Resume)) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file())
        .filter(|p| {
            matches!(
                p.extension()
                    .and_then(|e| e.to_str())
                    .map(str::to_ascii_lowercase)
                    .as_deref(),
                Some("pdf" | "docx" | "md" | "txt")
            )
        })
        .collect();
    files.sort();
    files
}

/// Extracted text of one resume source.
pub fn source_text(path: &Path) -> Result<String, String> {
    match crate::documents::kind(path) {
        Some(kind) => crate::documents::extract(path, kind),
        None => std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read {}: {e}", path.display())),
    }
}

/// Every resume source's extracted text, one after another.
pub fn resume_text(data_dir: &Path) -> String {
    resume_sources(data_dir)
        .iter()
        .filter_map(|p| source_text(p).ok())
        .collect::<Vec<_>>()
        .join("\n")
}

/// The parsed resume, when the career team has written one.
pub fn resume_json(data_dir: &Path) -> Option<String> {
    std::fs::read_to_string(file(data_dir, Section::Resume).join("resume.json")).ok()
}

fn clip(text: &str) -> String {
    if text.chars().count() <= MAX_SECTION_CHARS {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(MAX_SECTION_CHARS).collect();
    out.push_str("\n[section truncated]");
    out
}

/// One section as text for the model (empty when there is nothing).
pub fn read(data_dir: &Path, section: Section) -> String {
    match section {
        Section::About | Section::Learning => std::fs::read_to_string(file(data_dir, section))
            .map(|t| clip(t.trim()))
            .unwrap_or_default(),
        Section::Resume => {
            let mut out = String::new();
            for path in resume_sources(data_dir) {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                match source_text(&path) {
                    Ok(text) => {
                        out.push_str(&format!("<resume-source file=\"{name}\">\n"));
                        for (n, line) in text.lines().enumerate() {
                            out.push_str(&format!("{:>4}\t{line}\n", n + 1));
                        }
                        out.push_str("</resume-source>\n");
                    }
                    Err(e) => out.push_str(&format!("[{name}: {e}]\n")),
                }
            }
            if let Some(json) = resume_json(data_dir) {
                out.push_str(&format!("<resume-json>\n{}\n</resume-json>\n", json.trim()));
            }
            clip(out.trim())
        }
    }
}

/// The labelled block appended to a team's system prompt for its declared sections.
pub fn prompt_block(data_dir: &Path, sections: &[Section]) -> String {
    let mut parts = Vec::new();
    for section in sections {
        let text = read(data_dir, *section);
        let body = if text.is_empty() {
            "(empty)".to_owned()
        } else {
            text
        };
        parts.push(format!("## {}\n{body}", section.as_str()));
    }
    if parts.is_empty() {
        return String::new();
    }
    format!(
        "# User profile\nWhat the user saved about themselves, on this machine only. Use it to \
         tailor your work. Never put it in web searches. Change it only with ProfileUpdate.\n\n{}",
        parts.join("\n\n")
    )
}

/// Replace `about` or `learning` (the resume changes through `nova profile add-resume`).
pub fn write(data_dir: &Path, section: Section, content: &str) -> Result<(), String> {
    if section == Section::Resume {
        return Err("the resume section is changed with `nova profile add-resume`".into());
    }
    if content.chars().count() > MAX_SECTION_CHARS {
        return Err(format!(
            "a profile section holds at most {MAX_SECTION_CHARS} characters"
        ));
    }
    std::fs::create_dir_all(dir(data_dir)).map_err(|e| format!("cannot create profile: {e}"))?;
    let path = file(data_dir, section);
    let tmp = path.with_extension("md.tmp");
    std::fs::write(&tmp, content)
        .and_then(|()| std::fs::rename(&tmp, &path))
        .map_err(|e| format!("cannot save profile: {e}"))
}

/// Save the parsed resume (validated by the caller).
pub fn write_resume_json(data_dir: &Path, json: &str) -> Result<(), String> {
    let dir = file(data_dir, Section::Resume);
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create profile: {e}"))?;
    std::fs::write(dir.join("resume.json"), json)
        .map_err(|e| format!("cannot save resume.json: {e}"))
}

/// Copy a resume document into the profile.
pub fn add_resume(data_dir: &Path, source: &Path) -> Result<PathBuf, String> {
    let name = source
        .file_name()
        .ok_or("the resume path has no file name")?;
    let dir = file(data_dir, Section::Resume);
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create profile: {e}"))?;
    let target = dir.join(name);
    if !matches!(
        target
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("pdf" | "docx" | "md" | "txt")
    ) {
        return Err("a resume must be a PDF, DOCX, Markdown or text file".into());
    }
    source_text(source)?;
    std::fs::copy(source, &target).map_err(|e| format!("cannot copy the resume: {e}"))?;
    // A new source invalidates the parsed form.
    let _ = std::fs::remove_file(dir.join("resume.json"));
    Ok(target)
}

/// Delete one section (or all with `None`).
pub fn forget(data_dir: &Path, section: Option<Section>) -> Result<(), String> {
    let result = match section {
        None => std::fs::remove_dir_all(dir(data_dir)),
        Some(Section::Resume) => std::fs::remove_dir_all(file(data_dir, Section::Resume)),
        Some(s) => std::fs::remove_file(file(data_dir, s)),
    };
    match result {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("cannot delete: {e}")),
    }
}

/// Terms that must never appear in an outgoing web query: the `private:` list in
/// `about.md` plus every email address and phone number in the profile.
pub fn private_terms(data_dir: &Path) -> Vec<String> {
    let about = std::fs::read_to_string(file(data_dir, Section::About)).unwrap_or_default();
    let mut terms = Vec::new();
    if let Some(rest) = about.strip_prefix("---")
        && let Some((front, _)) = rest.split_once("\n---")
        && let Ok(value) = serde_yaml_ng::from_str::<serde_yaml_ng::Value>(front)
        && let Some(list) = value.get("private").and_then(|v| v.as_sequence())
    {
        terms.extend(list.iter().filter_map(|v| v.as_str()).map(str::to_owned));
    }
    let mut text = about;
    for path in resume_sources(data_dir) {
        if let Ok(source) = source_text(&path) {
            text.push('\n');
            text.push_str(&source);
        }
    }
    let email =
        regex::Regex::new(r"[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}").expect("regex");
    let phone = regex::Regex::new(r"\+?\d[\d ().-]{7,}\d").expect("regex");
    terms.extend(email.find_iter(&text).map(|m| m.as_str().to_owned()));
    terms.extend(
        phone
            .find_iter(&text)
            .map(|m| m.as_str().to_owned())
            .filter(|p| p.chars().filter(char::is_ascii_digit).count() >= 9),
    );
    terms.retain(|t| t.trim().chars().count() >= 3);
    terms.sort();
    terms.dedup();
    terms
}
