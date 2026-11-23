use harness_core::messages::ToolRequest;
use harness_runtime::{
    broker::read::RepoReadBroker,
    documents::{self, Kind},
    supervisor::ToolBroker,
};
use serde_json::json;
use std::io::Write;

/// A minimal valid PDF with one Helvetica text line per page (None: a blank page).
fn pdf(pages: &[Option<&str>]) -> Vec<u8> {
    let n = pages.len();
    // Objects: 1 catalog, 2 pages, 3 font, then (page, contents) pairs.
    let mut objects: Vec<String> = Vec::new();
    objects.push("<< /Type /Catalog /Pages 2 0 R >>".into());
    let kids: Vec<String> = (0..n).map(|i| format!("{} 0 R", 4 + 2 * i)).collect();
    objects.push(format!(
        "<< /Type /Pages /Kids [{}] /Count {n} >>",
        kids.join(" ")
    ));
    objects.push("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into());
    for (i, text) in pages.iter().enumerate() {
        objects.push(format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] \
             /Resources << /Font << /F1 3 0 R >> >> /Contents {} 0 R >>",
            5 + 2 * i
        ));
        let stream = text
            .map(|t| format!("BT /F1 12 Tf 72 720 Td ({t}) Tj ET"))
            .unwrap_or_default();
        objects.push(format!(
            "<< /Length {} >>\nstream\n{stream}\nendstream",
            stream.len()
        ));
    }
    let mut out = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (i, body) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", i + 1).as_bytes());
    }
    let xref = out.len();
    out.extend_from_slice(
        format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
    );
    for offset in offsets {
        out.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    out
}

fn docx(body: &str) -> Vec<u8> {
    let mut cursor = std::io::Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut cursor);
        let options = zip::write::SimpleFileOptions::default();
        zip.start_file("[Content_Types].xml", options).unwrap();
        zip.write_all(b"<Types/>").unwrap();
        zip.start_file("word/document.xml", options).unwrap();
        zip.write_all(
            format!(
                "<?xml version=\"1.0\"?><w:document xmlns:w=\"x\"><w:body>{body}</w:body></w:document>"
            )
            .as_bytes(),
        )
        .unwrap();
        zip.finish().unwrap();
    }
    cursor.into_inner()
}

fn para(text: &str, style: Option<&str>, list: bool) -> String {
    let mut props = String::new();
    if let Some(style) = style {
        props.push_str(&format!("<w:pStyle w:val=\"{style}\"/>"));
    }
    if list {
        props.push_str("<w:numPr><w:ilvl w:val=\"0\"/></w:numPr>");
    }
    format!("<w:p><w:pPr>{props}</w:pPr><w:r><w:t xml:space=\"preserve\">{text}</w:t></w:r></w:p>")
}

#[test]
fn pdf_pages_are_marked() {
    let text =
        documents::pdf_text(pdf(&[Some("Senior Engineer at Acme"), Some("Skills Rust")])).unwrap();
    let one = text.find("--- page 1 ---").unwrap();
    let two = text.find("--- page 2 ---").unwrap();
    let acme = text.find("Senior Engineer at Acme").unwrap();
    let rust = text.find("Skills Rust").unwrap();
    assert!(one < acme && acme < two && two < rust, "{text}");
}

#[test]
fn scanned_and_broken_pdfs_give_clear_errors() {
    let error = documents::pdf_text(pdf(&[None])).unwrap_err();
    assert!(error.contains("no extractable text"), "{error}");
    let error = documents::pdf_text(b"%PDF-1.4\ngarbage".to_vec()).unwrap_err();
    assert!(error.contains("PDF"), "{error}");
}

#[test]
fn docx_keeps_headings_lists_and_tables() {
    let body = [
        para("Jane Doe", Some("Title"), false),
        para("Experience", Some("Heading1"), false),
        para("Built a payments API &amp; cut latency 40%", None, true),
        para("Plain paragraph", None, false),
        "<w:tbl><w:tr><w:tc>".to_owned()
            + &para("Rust", None, false)
            + "</w:tc><w:tc>"
            + &para("5 years", None, false)
            + "</w:tc></w:tr></w:tbl>",
    ]
    .concat();
    let text = documents::docx_text(&docx(&body)).unwrap();
    assert_eq!(
        text,
        "# Jane Doe\n# Experience\n- Built a payments API & cut latency 40%\nPlain paragraph\nRust | 5 years\n"
    );
    assert!(documents::docx_text(b"not a zip").is_err());
}

#[test]
fn kinds_come_from_the_extension() {
    assert_eq!(documents::kind("cv.PDF".as_ref()), Some(Kind::Pdf));
    assert_eq!(documents::kind("a/b.docx".as_ref()), Some(Kind::Docx));
    assert_eq!(documents::kind("notes.doc".as_ref()), None);
}

#[tokio::test]
async fn read_returns_document_text_with_line_numbers() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("resume.pdf"),
        pdf(&[Some("Jane Doe Engineer")]),
    )
    .unwrap();
    std::fs::write(
        dir.path().join("cv.docx"),
        docx(&para("Led a team of 4", None, true)),
    )
    .unwrap();
    let huge = std::fs::File::create(dir.path().join("huge.pdf")).unwrap();
    huge.set_len(documents::MAX_DOCUMENT_BYTES + 1).unwrap();
    let mut broker = RepoReadBroker::new(dir.path(), &["repo.read".to_owned()]).unwrap();
    let read = |path: &str| ToolRequest {
        tool: "repo.read".into(),
        arguments: json!({ "path": path }).as_object().unwrap().clone(),
    };
    let pdf_result = broker.handle(&read("resume.pdf")).await;
    assert!(pdf_result.ok, "{:?}", pdf_result.error);
    let result = pdf_result.result.unwrap();
    assert_eq!(result["document"], "pdf");
    let numbered = result["numbered_content"].as_str().unwrap();
    assert!(numbered.starts_with("     1\t--- page 1 ---"), "{numbered}");
    assert!(numbered.contains("Jane Doe Engineer"), "{numbered}");
    let docx_result = broker.handle(&read("cv.docx")).await.result.unwrap();
    assert_eq!(docx_result["document"], "docx");
    assert_eq!(docx_result["content"], "- Led a team of 4");
    let huge = broker.handle(&read("huge.pdf")).await;
    assert!(!huge.ok && huge.error.unwrap().contains("larger than 20 MB"));
}
