use harness_runtime::checks::{Activity, Verdict, tests, unverified_section};

fn edit(path: &str) -> Activity {
    Activity::Edit { path: path.into() }
}
fn run(argv: &[&str], code: Option<i64>) -> Activity {
    Activity::Command {
        argv: argv.iter().map(|a| (*a).to_owned()).collect(),
        exit_code: code,
    }
}

#[test]
fn no_edits_need_no_checks() {
    assert_eq!(tests(&[]), Verdict::Pass);
    assert_eq!(tests(&[run(&["ls"], Some(0))]), Verdict::Pass);
}

#[test]
fn a_passing_check_after_the_last_edit_is_required() {
    assert_eq!(
        tests(&[edit("a.py"), run(&["pytest", "-q"], Some(0))]),
        Verdict::Pass
    );
    assert_eq!(
        tests(&[
            edit("a.py"),
            run(&["sh", "-c", "cargo test --quiet"], Some(0))
        ]),
        Verdict::Pass
    );
    let Verdict::Fail(feedback) = tests(&[
        run(&["pytest"], Some(0)),
        edit("b.py"),
        edit("a.py"),
        run(&["ls"], Some(0)),
    ]) else {
        panic!("a check before the edit does not count");
    };
    assert!(feedback.contains("a.py, b.py"), "{feedback}");
    let Verdict::Fail(feedback) = tests(&[edit("a.py"), run(&["npm", "test"], Some(1))]) else {
        panic!("a failing check does not count");
    };
    assert!(feedback.contains("`npm test`, exited with 1"), "{feedback}");
    assert!(unverified_section("x").contains("⚠ Unverified"));
}
