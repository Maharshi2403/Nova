use harness_runtime::teams::{self, Checker, route};

fn write_team(dir: &std::path::Path, name: &str, front: &str, body: &str) {
    let folder = dir.join(".nova/teams").join(name);
    std::fs::create_dir_all(folder.join("agents")).unwrap();
    std::fs::write(
        folder.join("team.md"),
        format!("---\nname: {name}\n{front}---\n{body}\n"),
    )
    .unwrap();
}

#[test]
fn the_builtin_dev_team_loads() {
    let dir = tempfile::tempdir().unwrap();
    let (teams, warnings) = teams::load(dir.path(), None);
    assert!(warnings.is_empty(), "{warnings:?}");
    let dev = teams.iter().find(|t| t.name == "dev").unwrap();
    assert_eq!(dev.source, "built-in");
    assert_eq!(dev.checker, Checker::Tests);
    assert!(dev.roles.is_empty(), "built-in roles are shared");
    assert!(dev.prompt.contains("software development team"));
    assert!(dev.prompt.contains("team loop"));
    assert!(dev.keywords.contains(&"bug".to_owned()));
}

#[test]
fn project_teams_override_and_report_mistakes() {
    let dir = tempfile::tempdir().unwrap();
    write_team(
        dir.path(),
        "dev",
        "description: Our dev\n",
        "Project dev rules.",
    );
    write_team(
        dir.path(),
        "study",
        "description: Study helper\nuse_case: explain\ntools: [Read, WebFetch, Task]\nprofile: [about, learning]\nchecker: citations\ntier: fast\nbudget_usd: 0.5\nkeywords: [Explain, how does]\n",
        "Teach well.",
    );
    std::fs::write(
        dir.path().join(".nova/teams/study/agents/finder.md"),
        "---\nname: finder\ndescription: Finds sources\ntools: WebFetch, WebSearch, Read\nmodel: fast\n---\nFind sources.\n",
    )
    .unwrap();
    write_team(dir.path(), "typo", "description: x\ncheckr: none\n", "x");
    write_team(
        dir.path(),
        "badtool",
        "description: x\ntools: [Teleport]\n",
        "x",
    );
    let (teams, warnings) = teams::load(dir.path(), None);
    let dev = teams.iter().find(|t| t.name == "dev").unwrap();
    assert_eq!(dev.prompt, "Project dev rules.");
    assert!(dev.source.ends_with(".nova/teams/dev"), "{}", dev.source);
    let study = teams.iter().find(|t| t.name == "study").unwrap();
    assert_eq!(study.checker, Checker::Citations);
    // `budget_usd` above is a removed setting: older team files still load.
    assert_eq!(study.keywords, ["explain", "how does"]);
    assert_eq!(study.roles.len(), 1);
    assert_eq!(study.roles[0].tools, ["WebFetch", "WebSearch", "Read"]);
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("typo") && w.contains("unknown field"))
    );
    assert!(warnings.iter().any(|w| w.contains("Teleport")));
    assert!(
        teams::find("nope", dir.path(), None)
            .unwrap_err()
            .contains("available")
    );
}

#[test]
fn the_router_needs_a_clear_keyword_winner() {
    let dir = tempfile::tempdir().unwrap();
    write_team(
        dir.path(),
        "explain",
        "description: x\nkeywords: [explain, how does, what is]\n",
        "x",
    );
    write_team(
        dir.path(),
        "research",
        "description: x\nkeywords: [research, compare, sources, latest]\n",
        "x",
    );
    let (teams, _) = teams::load(dir.path(), None);
    let pick = |m: &str, repo: bool| route(m, &teams, repo).team;
    assert_eq!(
        pick("Explain how does TCP congestion control work?", true),
        "explain"
    );
    assert_eq!(
        pick("Research and compare the latest vector databases", false),
        "research"
    );
    assert_eq!(pick("fix the bug in the login test", false), "dev");
    let tie = route("hello there", &teams, true);
    assert_eq!(tie.team, "dev");
    assert!(!tie.matched);
    assert_eq!(
        pick("hello there", false),
        "explain",
        "outside a repository"
    );
}

#[test]
fn the_builtin_research_team_has_its_roles_and_checker() {
    let dir = tempfile::tempdir().unwrap();
    let research = teams::find("research", dir.path(), None).unwrap();
    assert_eq!(research.checker, Checker::Citations);
    let roles: Vec<String> = teams::spawnable_roles(&research)
        .into_iter()
        .map(|r| r.name)
        .collect();
    assert!(roles.contains(&"searcher".to_owned()));
    assert!(roles.contains(&"critic".to_owned()));
    assert_eq!(
        route(
            "Research the latest vector databases and compare them",
            &teams::load(dir.path(), None).0,
            true
        )
        .team,
        "research"
    );
}

#[test]
fn the_builtin_explain_team_reads_the_learning_profile() {
    use harness_runtime::profile::Section;
    let dir = tempfile::tempdir().unwrap();
    let explain = teams::find("explain", dir.path(), None).unwrap();
    assert_eq!(explain.profile, [Section::About, Section::Learning]);
    assert_eq!(explain.checker, Checker::Citations);
    assert!(
        teams::spawnable_roles(&explain)
            .iter()
            .any(|r| r.name == "searcher")
    );
    assert!(explain.prompt.contains("check questions"));
    let (all, _) = teams::load(dir.path(), None);
    assert_eq!(
        route(
            "Can you explain how does TLS work, in simple terms?",
            &all,
            true
        )
        .team,
        "explain"
    );
    assert_eq!(
        route("hi", &all, false).team,
        "explain",
        "default outside a repository"
    );
}

#[test]
fn explain_and_research_teams_can_save_files() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["explain", "research"] {
        let team = teams::find(name, dir.path(), None).unwrap();
        let tools = team.tools.clone().unwrap_or_default();
        assert!(tools.iter().any(|t| t == "Write"), "{name}: {tools:?}");
        assert!(team.prompt.contains("create the file with Write"), "{name}");
    }
}

#[test]
fn every_team_can_start_every_shared_role() {
    let dir = tempfile::tempdir().unwrap();
    let shared: Vec<String> = teams::shared_roles().into_iter().map(|r| r.name).collect();
    assert_eq!(
        shared,
        [
            "architect",
            "implementer",
            "test-writer",
            "security-reviewer",
            "searcher",
            "critic",
            "experimenter"
        ]
    );
    let (all, warnings) = teams::load(dir.path(), None);
    assert!(warnings.is_empty(), "{warnings:?}");
    for team in &all {
        let names: Vec<String> = teams::spawnable_roles(team)
            .into_iter()
            .map(|r| r.name)
            .collect();
        assert_eq!(names, shared, "team {}", team.name);
    }
    let role = |name: &str| {
        teams::shared_roles()
            .into_iter()
            .find(|r| r.name == name)
            .unwrap()
    };
    // Who may edit, and who reads the web.
    assert!(!role("implementer").read_only);
    assert!(role("implementer").tools.contains(&"WebSearch".to_owned()));
    assert!(role("security-reviewer").read_only);
    assert!(role("searcher").read_only);
    assert!(!role("experimenter").read_only);
}

#[test]
fn a_team_role_replaces_the_shared_role_of_the_same_name() {
    let dir = tempfile::tempdir().unwrap();
    write_team(dir.path(), "study", "description: Study\n", "Teach.");
    std::fs::write(
        dir.path().join(".nova/teams/study/agents/searcher.md"),
        "---\nname: searcher\ndescription: Our own searcher\ntools: WebFetch\n---\nSearch.\n",
    )
    .unwrap();
    let study = teams::find("study", dir.path(), None).unwrap();
    let roles = teams::spawnable_roles(&study);
    let searchers: Vec<_> = roles.iter().filter(|r| r.name == "searcher").collect();
    assert_eq!(searchers.len(), 1);
    assert_eq!(searchers[0].description, "Our own searcher");
    assert_eq!(roles.len(), teams::shared_roles().len());
}
