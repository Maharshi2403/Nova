use harness_runtime::profile::{self, Section};

#[test]
fn sections_round_trip_and_forget() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    assert_eq!(profile::read(data, Section::About), "");
    profile::write(data, Section::About, "I am a backend engineer.\n").unwrap();
    profile::write(data, Section::Learning, "- Rust: intermediate\n").unwrap();
    assert_eq!(
        profile::read(data, Section::About),
        "I am a backend engineer."
    );
    assert!(profile::write(data, Section::Resume, "x").is_err());
    assert!(profile::write(data, Section::About, &"x".repeat(40_001)).is_err());
    let block = profile::prompt_block(data, &[Section::About, Section::Learning]);
    assert!(block.starts_with("# User profile\n"), "{block}");
    assert!(block.contains("## about\nI am a backend engineer."));
    assert!(block.contains("## learning\n- Rust: intermediate"));
    assert_eq!(profile::prompt_block(data, &[]), "");
    profile::forget(data, Some(Section::Learning)).unwrap();
    assert_eq!(profile::read(data, Section::Learning), "");
    profile::forget(data, None).unwrap();
    profile::forget(data, None).unwrap();
    assert_eq!(profile::read(data, Section::About), "");
}

#[test]
fn resumes_are_copied_numbered_and_reset_the_parsed_form() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let source = dir.path().join("cv.md");
    std::fs::write(&source, "# Jane Doe\nBackend engineer at Acme\n").unwrap();
    profile::add_resume(&data, &source).unwrap();
    profile::write_resume_json(&data, "{\"roles\":[]}").unwrap();
    let text = profile::read(&data, Section::Resume);
    assert!(text.contains("<resume-source file=\"cv.md\">"), "{text}");
    assert!(text.contains("   2\tBackend engineer at Acme"), "{text}");
    assert!(text.contains("<resume-json>\n{\"roles\":[]}"), "{text}");
    profile::add_resume(&data, &source).unwrap();
    assert!(
        profile::resume_json(&data).is_none(),
        "a new source invalidates resume.json"
    );
    let bad = dir.path().join("cv.exe");
    std::fs::write(&bad, "x").unwrap();
    assert!(profile::add_resume(&data, &bad).is_err());
}

#[test]
fn private_terms_cover_the_list_emails_and_phones() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    profile::write(
        &data,
        Section::About,
        "---\nprivate:\n  - Jane Q. Doe\n  - Initech\n  - ab\n---\nContact jane@example.com.\n",
    )
    .unwrap();
    let source = dir.path().join("cv.txt");
    std::fs::write(
        &source,
        "Phone +1 (613) 555-0199\nWorked 2015-2019 at Acme\n",
    )
    .unwrap();
    profile::add_resume(&data, &source).unwrap();
    let terms = profile::private_terms(&data);
    for term in [
        "Jane Q. Doe",
        "Initech",
        "jane@example.com",
        "+1 (613) 555-0199",
    ] {
        assert!(terms.contains(&term.to_owned()), "{term} not in {terms:?}");
    }
    assert!(!terms.contains(&"ab".to_owned()));
    assert!(!terms.iter().any(|t| t.contains("2015")), "{terms:?}");
}
