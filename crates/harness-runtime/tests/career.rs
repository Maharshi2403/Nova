use harness_runtime::{
    career::{self, Evidence, Strength},
    checks::Verdict,
};
use std::collections::BTreeMap;

const RESUME_TEXT: &str = "Jane Doe\njane@example.com +1 613 555 0199\n\nExperience\n\
Backend Engineer, Acme Corp, 2021 - 2024\n\
- Built a payments API in Rust serving 2M requests a day\n\
- Cut p99 latency by 40% by moving hot paths to Tokio\n\
Junior Developer, Initech, 2019 - 2021\n\
- Maintained Python ETL jobs on PostgreSQL\n\n\
Education\nBSc Computer Science, Carleton University, 2019\n\nSkills\nRust, Tokio, Python, PostgreSQL, Docker\n";

fn resume_json() -> String {
    serde_json::json!({
        "name": "Jane Doe",
        "roles": [
            {"id":"r1","title":"Backend Engineer","org":"Acme Corp","start":"2021","end":"2024",
             "bullets":[
                {"id":"r1.b1","text":"Built a payments API in Rust serving 2M requests a day"},
                {"id":"r1.b2","text":"Cut p99 latency by 40% by moving hot paths to Tokio"}]},
            {"id":"r2","title":"Junior Developer","org":"Initech","start":"2019","end":"2021",
             "bullets":[{"id":"r2.b1","text":"Maintained Python ETL jobs on PostgreSQL"}]}
        ],
        "skills": ["Rust","Tokio","Python","PostgreSQL","Docker"],
        "education": ["BSc Computer Science, Carleton University, 2019"]
    })
    .to_string()
}

const POSTING: &str = "Senior Backend Engineer at Globex. You have 4+ years building \
backend services in Rust. Experience with PostgreSQL is required. Kubernetes experience \
is a plus. Keywords: Rust, PostgreSQL, Kubernetes, gRPC.";

fn job_json() -> String {
    serde_json::json!({
        "id":"globex-backend","title":"Senior Backend Engineer","company":"Globex",
        "requirements":[
            {"id":"q1","text":"4+ years building backend services in Rust","kind":"must","category":"experience","years":4},
            {"id":"q2","text":"Experience with PostgreSQL is required","kind":"must","category":"skill"},
            {"id":"q3","text":"Kubernetes experience is a plus","kind":"nice","category":"skill"}
        ],
        "keywords":["Rust","PostgreSQL","Kubernetes","gRPC"]
    })
    .to_string()
}

#[test]
fn resumes_must_quote_their_source() {
    let resume = career::validate_resume(&resume_json(), RESUME_TEXT).unwrap();
    assert_eq!(resume.bullets().count(), 3);
    let invented = resume_json().replace(
        "Maintained Python ETL jobs on PostgreSQL",
        "Led a team of 12 data engineers at Initech",
    );
    let error = career::validate_resume(&invented, RESUME_TEXT).unwrap_err();
    assert!(
        error.contains("r2.b1") && error.contains("not in the resume text"),
        "{error}"
    );
    let duplicate = resume_json().replace("\"r2.b1\"", "\"r1.b1\"");
    assert!(
        career::validate_resume(&duplicate, RESUME_TEXT)
            .unwrap_err()
            .contains("used twice")
    );
    assert!(career::validate_resume("{\"roles\":[],\"extra\":1}", RESUME_TEXT).is_err());
}

#[test]
fn job_requirements_must_quote_the_posting() {
    let job = career::validate_job(&job_json(), POSTING).unwrap();
    assert_eq!(job.requirements.len(), 3);
    let invented = job_json().replace("Kubernetes experience is a plus", "10 years of Java");
    let error = career::validate_job(&invented, POSTING).unwrap_err();
    assert!(
        error.contains("q3") && error.contains("not in the posting"),
        "{error}"
    );
}

fn evidence(entries: &[(&str, Strength, &[&str])]) -> BTreeMap<String, Evidence> {
    entries
        .iter()
        .map(|(id, strength, bullets)| {
            (
                (*id).to_owned(),
                Evidence {
                    strength: *strength,
                    bullets: bullets.iter().map(|b| (*b).to_owned()).collect(),
                    note: None,
                },
            )
        })
        .collect()
}

#[test]
fn rust_computes_the_score_from_checked_evidence() {
    let resume = career::validate_resume(&resume_json(), RESUME_TEXT).unwrap();
    let job = career::validate_job(&job_json(), POSTING).unwrap();
    let report = career::score(
        &resume,
        &job,
        &evidence(&[
            ("q1", Strength::Partial, &["r1.b1"]),
            ("q2", Strength::Strong, &["r2.b1"]),
            ("q3", Strength::None, &[]),
        ]),
    )
    .unwrap();
    // must (0.5 + 1) / 2 = 0.75 -> 52.5; nice 0; keywords 2 of 4 -> 5.
    assert_eq!(report.score, 58);
    assert_eq!(report.missing_keywords, ["Kubernetes", "gRPC"]);
    assert!(report.hard_gaps.is_empty());
    assert!(
        report
            .table
            .contains("r2.b1: \"Maintained Python ETL jobs on PostgreSQL\"")
    );
    let error = career::score(
        &resume,
        &job,
        &evidence(&[
            ("q1", Strength::Strong, &["r9.b9"]),
            ("q2", Strength::Strong, &[]),
        ]),
    )
    .unwrap_err();
    for expected in [
        "unknown bullet r9.b9",
        "q2 is Strong but names no resume bullet",
        "q3 has no evidence",
    ] {
        assert!(error.contains(expected), "{expected} in {error}");
    }
}

#[test]
fn grounding_rejects_invented_numbers_and_names() {
    let resume = career::validate_resume(&resume_json(), RESUME_TEXT).unwrap();
    let ok = "Verdict.\n\n## Rewritten bullets\n\
              - Designed and built a Rust payments API handling 2M requests a day [from r1.b1]\n\
              - Reduced p99 latency 40% with Tokio [from r1.b2]\n";
    assert_eq!(career::grounding(ok, Some(&resume)), Verdict::Pass);
    let bad = "## Rewritten bullets\n\
               - Built a payments API serving 5M requests a day on Kubernetes [from r1.b1]\n\
               - Mentored engineers [from r7.b1]\n\
               - Led platform work [from ]\n";
    let Verdict::Fail(feedback) = career::grounding(bad, Some(&resume)) else {
        panic!("should fail");
    };
    for expected in [
        "adds the number 5m",
        "adds \"Kubernetes\"",
        "unknown bullet r7.b1",
    ] {
        assert!(feedback.contains(expected), "{expected} in {feedback}");
    }
    assert_eq!(career::grounding("No rewrites here.", None), Verdict::Pass);
    assert!(matches!(career::grounding(ok, None), Verdict::Fail(_)));
}

#[test]
fn ats_checks_are_deterministic() {
    let job = career::validate_job(&job_json(), POSTING).unwrap();
    let items = career::ats("cv.txt", RESUME_TEXT, Some(&job));
    let status = |check: &str| {
        items
            .iter()
            .find(|i| i.check == check)
            .map(|i| (i.status.as_str(), i.detail.as_str()))
            .unwrap()
    };
    assert_eq!(status("Standard section headings").0, "pass");
    assert_eq!(status("Contact details").0, "pass");
    assert_eq!(status("Dates").0, "pass");
    assert_eq!(
        status("Job keywords"),
        ("warn", "2 of 4 found; missing: Kubernetes, gRPC")
    );
    let broken = "Jane\nExperience\nDev 2024 - 2020\nTools | Rust | Go\nA | B | C\n";
    let items = career::ats("cv.docx", broken, None);
    let find = |c: &str| items.iter().find(|i| i.check == c).unwrap().status.clone();
    assert_eq!(find("Dates"), "fail");
    assert_eq!(find("No tables or columns"), "warn");
    assert_eq!(find("Standard section headings"), "fail");
    assert!(career::ats_table(&items).starts_with("| Check | Result | Detail |"));
}
