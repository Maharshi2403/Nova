//! Text from PDF and DOCX documents (F-05, HANDOVER_V5_TEAMS.md). `Read` and WebFetch
//! use it so the agent can read resumes, papers and specifications. Extraction is
//! local and offline. Line numbers of the extracted text stay stable, so evidence can
//! cite `resume.pdf` page and line.

use std::{io::Read, path::Path};

/// Largest document file that is extracted.
pub const MAX_DOCUMENT_BYTES: u64 = 20 * 1024 * 1024;
/// Pages of a PDF that are extracted.
pub const MAX_PAGES: usize = 200;
/// Largest uncompressed `word/document.xml` (guards against zip bombs).
const MAX_DOCX_XML_BYTES: u64 = 32 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Pdf,
    Docx,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pdf => "pdf",
            Self::Docx => "docx",
        }
    }
}

/// The document kind of `path`, by extension.
pub fn kind(path: &Path) -> Option<Kind> {
    match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "pdf" => Some(Kind::Pdf),
        "docx" => Some(Kind::Docx),
        _ => None,
    }
}

/// Extracted text of the document at `path`.
pub fn extract(path: &Path, kind: Kind) -> Result<String, String> {
    let size = std::fs::metadata(path)
        .map_err(|e| format!("cannot read document: {e}"))?
        .len();
    if size > MAX_DOCUMENT_BYTES {
        return Err(format!(
            "document is larger than {} MB",
            MAX_DOCUMENT_BYTES / 1024 / 1024
        ));
    }
    let bytes = std::fs::read(path).map_err(|e| format!("cannot read document: {e}"))?;
    match kind {
        Kind::Pdf => pdf_text(bytes),
        Kind::Docx => docx_text(&bytes),
    }
}

/// Text of a PDF, one `--- page N ---` marker before each page.
pub fn pdf_text(bytes: Vec<u8>) -> Result<String, String> {
    // The PDF parser can panic on malformed files; keep that off the caller's thread.
    let pages = std::thread::spawn(move || pdf_extract::extract_text_from_mem_by_pages(&bytes))
        .join()
        .map_err(|_| "the PDF could not be parsed".to_owned())?
        .map_err(|e| {
            let text = e.to_string();
            if text.to_ascii_lowercase().contains("encrypt") {
                "the PDF is encrypted".to_owned()
            } else {
                format!("the PDF could not be read: {text}")
            }
        })?;
    if pages.iter().all(|p| p.trim().is_empty()) {
        return Err(
            "the PDF has no extractable text (it may be scanned); OCR is not supported".into(),
        );
    }
    let total = pages.len();
    let mut out = String::new();
    for (index, page) in pages.into_iter().take(MAX_PAGES).enumerate() {
        out.push_str(&format!("--- page {} ---\n", index + 1));
        let lines: Vec<&str> = page.lines().map(str::trim_end).collect();
        let mut blank = 0;
        for line in lines {
            if line.trim().is_empty() {
                blank += 1;
                if blank > 1 {
                    continue;
                }
            } else {
                blank = 0;
            }
            out.push_str(line);
            out.push('\n');
        }
    }
    if total > MAX_PAGES {
        out.push_str(&format!("[stopped after {MAX_PAGES} of {total} pages]\n"));
    }
    Ok(out)
}

/// Text of a DOCX: one line per paragraph, `#` for headings, `- ` for list items and
/// ` | ` between table cells.
pub fn docx_text(bytes: &[u8]) -> Result<String, String> {
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes))
        .map_err(|_| "the file is not a valid DOCX (zip) document".to_owned())?;
    let mut xml = String::new();
    archive
        .by_name("word/document.xml")
        .map_err(|_| "the DOCX has no word/document.xml".to_owned())?
        .take(MAX_DOCX_XML_BYTES)
        .read_to_string(&mut xml)
        .map_err(|e| format!("cannot read the DOCX: {e}"))?;
    let text = docx_xml_to_text(&xml);
    if text.trim().is_empty() {
        return Err("the DOCX has no text".into());
    }
    Ok(text)
}

/// Paragraph text from WordprocessingML.
pub fn docx_xml_to_text(xml: &str) -> String {
    let mut out = String::new();
    let mut paragraph = String::new();
    let mut prefix = String::new();
    let mut in_text = false;
    let mut row: Vec<String> = Vec::new();
    let mut in_cell = false;
    let mut rest = xml;
    while let Some(lt) = rest.find('<') {
        if in_text {
            paragraph.push_str(&crate::web::decode_entities(&rest[..lt]));
        }
        rest = &rest[lt..];
        let Some(gt) = rest.find('>') else { break };
        let tag = &rest[1..gt];
        rest = &rest[gt + 1..];
        let closing = tag.starts_with('/');
        let name = tag
            .trim_start_matches('/')
            .split(|c: char| c.is_whitespace() || c == '/')
            .next()
            .unwrap_or("");
        match (name, closing) {
            ("w:t", false) => in_text = !tag.ends_with('/'),
            ("w:t", true) => in_text = false,
            ("w:tab", false) => paragraph.push('\t'),
            ("w:br" | "w:cr", false) => paragraph.push('\n'),
            ("w:pStyle", false) => {
                let value = tag
                    .split("w:val=\"")
                    .nth(1)
                    .and_then(|v| v.split('"').next())
                    .unwrap_or("");
                let lower = value.to_ascii_lowercase();
                if let Some(level) = lower
                    .strip_prefix("heading")
                    .and_then(|l| l.trim().parse::<usize>().ok())
                {
                    prefix = format!("{} ", "#".repeat(level.clamp(1, 6)));
                } else if lower == "title" {
                    prefix = "# ".into();
                }
            }
            ("w:numPr", false) if prefix.is_empty() => prefix = "- ".into(),
            ("w:p", true) => {
                let line = paragraph.trim().to_owned();
                if in_cell {
                    if !line.is_empty() {
                        row.push(line);
                    }
                } else if !line.is_empty() {
                    out.push_str(&prefix);
                    out.push_str(&line);
                    out.push('\n');
                }
                paragraph.clear();
                prefix.clear();
            }
            ("w:tc", false) => in_cell = true,
            ("w:tc", true) => in_cell = false,
            ("w:tr", true) => {
                if !row.is_empty() {
                    out.push_str(&row.join(" | "));
                    out.push('\n');
                }
                row.clear();
            }
            _ => {}
        }
    }
    out
}
