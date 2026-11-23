//! Career team tools (J-01..J-05, HANDOVER_V5_TEAMS.md). The model proposes structured
//! data; Rust validates it against its sources and computes every number:
//!
//! - J-01 `ResumeSave`: the parsed resume. Every bullet must occur in the resume text.
//! - J-02 `JobSave`: a job description analysis. Every requirement must occur in the
//!   posting (a fetched page or the user's messages).
//! - J-03 `MatchScore`: requirement-to-bullet evidence. Rust checks the evidence and
//!   computes the score.
//! - J-04 `grounding`: rewritten bullets may not add numbers, tools or names absent
//!   from the bullets they rewrite.
//! - J-05 `AtsCheck`: deterministic resume checks, no model.

use crate::checks::{Verdict, quote_found};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Bullet {
    pub id: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Role {
    pub id: String,
    pub title: String,
    pub org: String,
    #[serde(default)]
    pub start: Option<String>,
    #[serde(default)]
    pub end: Option<String>,
    #[serde(default)]
    pub bullets: Vec<Bullet>,
}

/// `schemas/resume.schema.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Resume {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub roles: Vec<Role>,
    /// Projects use the same shape as roles (`org` may be empty).
    #[serde(default)]
    pub projects: Vec<Role>,
    #[serde(default)]
    pub skills: Vec<String>,
    #[serde(default)]
    pub education: Vec<String>,
    #[serde(default)]
    pub certifications: Vec<String>,
}

impl Resume {
    pub fn bullets(&self) -> impl Iterator<Item = &Bullet> {
        self.roles
            .iter()
            .chain(&self.projects)
            .flat_map(|r| r.bullets.iter())
    }
    pub fn bullet(&self, id: &str) -> Option<&Bullet> {
        self.bullets().find(|b| b.id == id)
    }
    /// Everything the resume says, for vocabulary checks.
    pub fn all_text(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        parts.extend(self.name.clone());
        parts.extend(self.summary.clone());
        for role in self.roles.iter().chain(&self.projects) {
            parts.push(format!("{} {}", role.title, role.org));
            parts.extend(role.bullets.iter().map(|b| b.text.clone()));
        }
        parts.extend(self.skills.clone());
        parts.extend(self.education.clone());
        parts.extend(self.certifications.clone());
        parts.join("\n")
    }
}

/// Validate a parsed resume against the resume's source text (J-01).
pub fn validate_resume(json: &str, source: &str) -> Result<Resume, String> {
    let resume: Resume =
        serde_json::from_str(json).map_err(|e| format!("resume does not match the schema: {e}"))?;
    let mut problems = Vec::new();
    let mut ids = std::collections::BTreeSet::new();
    if resume.roles.is_empty() && resume.projects.is_empty() {
        problems.push("the resume has no roles or projects".to_owned());
    }
    for role in resume.roles.iter().chain(&resume.projects) {
        if !ids.insert(role.id.clone()) {
            problems.push(format!("id {} is used twice", role.id));
        }
        for bullet in &role.bullets {
            if !ids.insert(bullet.id.clone()) {
                problems.push(format!("id {} is used twice", bullet.id));
            }
            if !quote_found(&bullet.text, source) {
                problems.push(format!(
                    "bullet {} (\"{}\") is not in the resume text; copy bullets exactly",
                    bullet.id,
                    bullet.text.chars().take(120).collect::<String>()
                ));
            }
        }
    }
    if problems.is_empty() {
        Ok(resume)
    } else {
        Err(format!("resume rejected:\n- {}", problems.join("\n- ")))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Must,
    Nice,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Requirement {
    pub id: String,
    pub text: String,
    pub kind: Kind,
    /// skill | experience | education | domain | soft
    pub category: String,
    #[serde(default)]
    pub years: Option<f64>,
}

/// `schemas/job.schema.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Job {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub company: Option<String>,
    #[serde(default)]
    pub seniority: Option<String>,
    pub requirements: Vec<Requirement>,
    #[serde(default)]
    pub keywords: Vec<String>,
}

/// Validate a job analysis against the posting text (J-02).
pub fn validate_job(json: &str, posting: &str) -> Result<Job, String> {
    let job: Job =
        serde_json::from_str(json).map_err(|e| format!("job does not match the schema: {e}"))?;
    let mut problems = Vec::new();
    if !job
        .id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        || job.id.is_empty()
        || job.id.len() > 64
    {
        problems.push("job id must be 1-64 letters, digits, - or _".to_owned());
    }
    if job.requirements.is_empty() {
        problems.push("the job has no requirements".to_owned());
    }
    let mut ids = std::collections::BTreeSet::new();
    for req in &job.requirements {
        if !ids.insert(req.id.clone()) {
            problems.push(format!("requirement id {} is used twice", req.id));
        }
        if !matches!(
            req.category.as_str(),
            "skill" | "experience" | "education" | "domain" | "soft"
        ) {
            problems.push(format!(
                "requirement {} has unknown category {}",
                req.id, req.category
            ));
        }
        if !quote_found(&req.text, posting) {
            problems.push(format!(
                "requirement {} (\"{}\") is not in the posting; quote the posting's own words",
                req.id,
                req.text.chars().take(120).collect::<String>()
            ));
        }
    }
    if problems.is_empty() {
        Ok(job)
    } else {
        Err(format!(
            "job analysis rejected:\n- {}",
            problems.join("\n- ")
        ))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Strength {
    Strong,
    Partial,
    None,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Evidence {
    pub strength: Strength,
    #[serde(default)]
    pub bullets: Vec<String>,
    #[serde(default)]
    pub note: Option<String>,
}

/// Lowercase words, for keyword coverage.
fn word_set(text: &str) -> String {
    format!(
        " {} ",
        text.to_lowercase()
            .chars()
            .map(|c| if c.is_alphanumeric() || "+#.".contains(c) {
                c
            } else {
                ' '
            })
            .collect::<String>()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    )
}

/// The computed match (J-03).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MatchReport {
    pub score: u32,
    pub must_coverage: f64,
    pub nice_coverage: f64,
    pub keyword_coverage: f64,
    pub missing_keywords: Vec<String>,
    /// Must-have requirements with no evidence.
    pub hard_gaps: Vec<String>,
    pub table: String,
}

/// Check the evidence map and compute the score: must-haves 70%, nice-to-haves 20%,
/// keyword coverage 10%. Strong evidence counts 1, partial 0.5. Evidence must name
/// bullets that exist; strong or partial evidence needs at least one bullet.
pub fn score(
    resume: &Resume,
    job: &Job,
    evidence: &BTreeMap<String, Evidence>,
) -> Result<MatchReport, String> {
    let mut problems = Vec::new();
    for req in &job.requirements {
        match evidence.get(&req.id) {
            None => problems.push(format!("requirement {} has no evidence entry", req.id)),
            Some(e) => {
                if e.strength != Strength::None && e.bullets.is_empty() {
                    problems.push(format!(
                        "requirement {} is {:?} but names no resume bullet",
                        req.id, e.strength
                    ));
                }
                for id in &e.bullets {
                    if resume.bullet(id).is_none() {
                        problems.push(format!("requirement {} cites unknown bullet {id}", req.id));
                    }
                }
            }
        }
    }
    for id in evidence.keys() {
        if !job.requirements.iter().any(|r| &r.id == id) {
            problems.push(format!("evidence for unknown requirement {id}"));
        }
    }
    if !problems.is_empty() {
        return Err(format!("match rejected:\n- {}", problems.join("\n- ")));
    }
    let value = |s: Strength| match s {
        Strength::Strong => 1.0,
        Strength::Partial => 0.5,
        Strength::None => 0.0,
    };
    let coverage = |kind: Kind| {
        let reqs: Vec<&Requirement> = job.requirements.iter().filter(|r| r.kind == kind).collect();
        if reqs.is_empty() {
            return 1.0;
        }
        reqs.iter()
            .map(|r| value(evidence[&r.id].strength))
            .sum::<f64>()
            / reqs.len() as f64
    };
    let must = coverage(Kind::Must);
    let nice = coverage(Kind::Nice);
    let text = word_set(&resume.all_text());
    let keywords: Vec<&String> = job
        .keywords
        .iter()
        .filter(|k| !k.trim().is_empty())
        .collect();
    let missing: Vec<String> = keywords
        .iter()
        .filter(|k| !text.contains(&word_set(k)))
        .map(|k| (*k).clone())
        .collect();
    let keyword = if keywords.is_empty() {
        1.0
    } else {
        (keywords.len() - missing.len()) as f64 / keywords.len() as f64
    };
    let score = ((must * 70.0 + nice * 20.0 + keyword * 10.0).round()) as u32;
    let hard_gaps: Vec<String> = job
        .requirements
        .iter()
        .filter(|r| r.kind == Kind::Must && evidence[&r.id].strength == Strength::None)
        .map(|r| format!("{}: {}", r.id, r.text))
        .collect();
    let mut table =
        String::from("| Requirement | Kind | Evidence | Strength |\n|---|---|---|---|\n");
    for req in &job.requirements {
        let e = &evidence[&req.id];
        let quotes: Vec<String> = e
            .bullets
            .iter()
            .filter_map(|id| resume.bullet(id))
            .map(|b| format!("{}: \"{}\"", b.id, b.text.replace('|', "/")))
            .collect();
        table.push_str(&format!(
            "| {} | {} | {} | {} |\n",
            req.text.replace('|', "/"),
            if req.kind == Kind::Must {
                "must"
            } else {
                "nice"
            },
            if quotes.is_empty() {
                "none".to_owned()
            } else {
                quotes.join("; ")
            },
            match e.strength {
                Strength::Strong => "strong",
                Strength::Partial => "partial",
                Strength::None => "none",
            }
        ));
    }
    Ok(MatchReport {
        score,
        must_coverage: must,
        nice_coverage: nice,
        keyword_coverage: keyword,
        missing_keywords: missing,
        hard_gaps,
        table,
    })
}

/// Rewritten bullets in an answer's `## Rewritten bullets` section:
/// `- new text [from r1.b2, r1.b3]`.
pub fn parse_rewrites(answer: &str) -> Vec<(String, Vec<String>)> {
    let re = regex::Regex::new(r"^\s*[-*]\s+(.+?)\s*\[from\s+([^\]]+)\]\s*$").expect("regex");
    let mut in_section = false;
    let mut out = Vec::new();
    for line in answer.lines() {
        let heading = line
            .trim()
            .trim_start_matches('#')
            .trim()
            .to_ascii_lowercase();
        if line.trim_start().starts_with('#') {
            in_section = heading.starts_with("rewritten bullets");
            continue;
        }
        if !in_section {
            continue;
        }
        if let Some(c) = re.captures(line) {
            let ids = c[2]
                .split(',')
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect();
            out.push((c[1].to_owned(), ids));
        }
    }
    out
}

/// Numbers, money and percentages in `text` (`40%`, `$1.2M`, `3x`, `2019`).
fn numbers(text: &str) -> Vec<String> {
    let re = regex::Regex::new(r"\$?\d[\d,.]*\s*(?:%|[kKmMbB]\b|x\b)?").expect("regex");
    re.find_iter(text)
        .map(|m| {
            m.as_str()
                .trim()
                .trim_end_matches(['.', ','])
                .replace(',', "")
                .to_lowercase()
        })
        .filter(|n| n.chars().any(|c| c.is_ascii_digit()))
        .collect()
}

/// Name-like terms: words with a capital after the first word, or with digits, `+`,
/// `#` or `.` inside (Rust, AWS, C++, Node.js, Kubernetes, Acme).
fn named_terms(text: &str) -> Vec<String> {
    text.split_whitespace()
        .enumerate()
        .filter_map(|(i, raw)| {
            let word = raw.trim_matches(|c: char| !c.is_alphanumeric() && !"+#".contains(c));
            if word.chars().count() < 2 {
                return None;
            }
            let inner = word.chars().skip(1).any(|c| c.is_ascii_uppercase())
                || word.contains(['+', '#'])
                || (word.contains('.') && word.chars().any(char::is_alphabetic));
            let capital = i > 0 && word.chars().next().is_some_and(|c| c.is_uppercase());
            (inner || capital).then(|| word.to_owned())
        })
        .collect()
}

/// `grounding` (J-04): every rewritten bullet names existing source bullets and adds no
/// number, tool, employer or other name that the sources and the resume do not contain.
pub fn grounding(answer: &str, resume: Option<&Resume>) -> Verdict {
    let rewrites = parse_rewrites(answer);
    if rewrites.is_empty() {
        return Verdict::Pass;
    }
    let Some(resume) = resume else {
        return Verdict::Fail(
            "You rewrote bullets but no parsed resume is saved; parse it with ResumeSave first."
                .into(),
        );
    };
    let resume_words = word_set(&resume.all_text());
    let mut problems = Vec::new();
    for (text, ids) in &rewrites {
        let shown: String = text.chars().take(80).collect();
        if ids.is_empty() {
            problems.push(format!("\"{shown}\" names no source bullet"));
            continue;
        }
        let mut sources = String::new();
        for id in ids {
            match resume.bullet(id) {
                Some(b) => {
                    sources.push_str(&b.text);
                    sources.push('\n');
                }
                None => problems.push(format!("\"{shown}\" cites unknown bullet {id}")),
            }
        }
        let source_numbers = numbers(&sources);
        for n in numbers(text) {
            if !source_numbers.contains(&n) {
                problems.push(format!(
                    "\"{shown}\" adds the number {n}, which its source bullets do not contain"
                ));
            }
        }
        let source_words = word_set(&sources);
        for term in named_terms(text) {
            let key = word_set(&term);
            if !source_words.contains(&key) && !resume_words.contains(&key) {
                problems.push(format!(
                    "\"{shown}\" adds \"{term}\", which the resume does not mention"
                ));
            }
        }
    }
    if problems.is_empty() {
        Verdict::Pass
    } else {
        Verdict::Fail(format!(
            "Grounding check failed: rewrites may rephrase and reorder, never add facts.\n- {}\n\
             Remove what the user's resume does not support, or ask the user whether it is true.",
            problems.join("\n- ")
        ))
    }
}

/// One line of the ATS report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AtsItem {
    pub check: String,
    /// pass | warn | fail
    pub status: String,
    pub detail: String,
}

/// Deterministic ATS checks on the resume's extracted text (J-05).
pub fn ats(source_name: &str, text: &str, job: Option<&Job>) -> Vec<AtsItem> {
    let item = |check: &str, ok: Option<bool>, detail: String| AtsItem {
        check: check.into(),
        status: match ok {
            Some(true) => "pass",
            Some(false) => "fail",
            None => "warn",
        }
        .into(),
        detail,
    };
    let mut items = Vec::new();
    let words = text.split_whitespace().count();
    items.push(item(
        "Text extraction",
        Some(words >= 50),
        format!("{words} words extracted from {source_name}"),
    ));
    let lower = text.to_lowercase();
    let sections = ["experience", "education", "skills"];
    let missing: Vec<&str> = sections
        .iter()
        .copied()
        .filter(|s| {
            !lower
                .lines()
                .any(|l| l.trim().trim_start_matches('#').trim().starts_with(s))
        })
        .collect();
    items.push(item(
        "Standard section headings",
        match missing.len() {
            0 => Some(true),
            1 => None,
            _ => Some(false),
        },
        if missing.is_empty() {
            "Experience, Education and Skills found".into()
        } else {
            format!("missing: {}", missing.join(", "))
        },
    ));
    let table_rows = text
        .lines()
        .filter(|l| l.matches(" | ").count() >= 2)
        .count();
    items.push(item(
        "No tables or columns",
        if table_rows == 0 { Some(true) } else { None },
        if table_rows == 0 {
            "plain single-column text".into()
        } else {
            format!("{table_rows} table-like rows; many ATS parsers read tables out of order")
        },
    ));
    let pages = text.matches("--- page ").count();
    items.push(if pages > 0 {
        item(
            "Length",
            if (1..=2).contains(&pages) {
                Some(true)
            } else {
                None
            },
            format!("{pages} pages"),
        )
    } else {
        item(
            "Length",
            if (250..=1100).contains(&words) {
                Some(true)
            } else {
                None
            },
            format!("{words} words (about 1-2 pages is typical)"),
        )
    });
    let email =
        regex::Regex::new(r"[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}").expect("regex");
    let phone = regex::Regex::new(r"\+?\d[\d ().-]{7,}\d").expect("regex");
    let contact = [email.is_match(text), phone.is_match(text)];
    items.push(item(
        "Contact details",
        if contact == [true, true] {
            Some(true)
        } else {
            None
        },
        match contact {
            [true, true] => "email and phone found".into(),
            [true, false] => "no phone number found".into(),
            [false, true] => "no email address found".into(),
            [false, false] => "no email address or phone number found".into(),
        },
    ));
    let year = regex::Regex::new(r"\b(19[5-9]\d|20\d\d)\b").expect("regex");
    let range = regex::Regex::new(r"\b(19[5-9]\d|20\d\d)\s*(?:-|–|—|to)\s*(19[5-9]\d|20\d\d)\b")
        .expect("regex");
    let backwards: Vec<String> = range
        .captures_iter(text)
        .filter(|c| c[1].parse::<u32>().unwrap_or(0) > c[2].parse::<u32>().unwrap_or(0))
        .map(|c| c[0].to_owned())
        .collect();
    items.push(item(
        "Dates",
        if !backwards.is_empty() {
            Some(false)
        } else if year.is_match(text) {
            Some(true)
        } else {
            None
        },
        if !year.is_match(text) {
            "no years found; ATS and recruiters expect dates for each role".into()
        } else if backwards.is_empty() {
            "date ranges read correctly".into()
        } else {
            format!(
                "ranges that end before they start: {}",
                backwards.join(", ")
            )
        },
    ));
    if let Some(job) = job {
        let haystack = word_set(text);
        let missing: Vec<&String> = job
            .keywords
            .iter()
            .filter(|k| !haystack.contains(&word_set(k)))
            .collect();
        let total = job.keywords.len();
        let found = total - missing.len();
        items.push(item(
            "Job keywords",
            if total == 0 || found * 10 >= total * 7 {
                Some(true)
            } else {
                None
            },
            if missing.is_empty() {
                format!("all {total} keywords found")
            } else {
                format!(
                    "{found} of {total} found; missing: {}",
                    missing
                        .iter()
                        .map(|k| k.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            },
        ));
    }
    items
}

/// The ATS report as a Markdown table.
pub fn ats_table(items: &[AtsItem]) -> String {
    let mut out = String::from("| Check | Result | Detail |\n|---|---|---|\n");
    for i in items {
        out.push_str(&format!(
            "| {} | {} | {} |\n",
            i.check,
            i.status,
            i.detail.replace('|', "/")
        ));
    }
    out
}
