//! CC-13: subagent policy (types, tiers, budget carving, grants, custom definitions).
use harness_core::routing_tiers::ModelTier;
use harness_runtime::subagents::*;

#[test]
fn child_budget_carved_from_parent() {
    assert_eq!(carve_budget(1.0, 1), 0.25);
    assert_eq!(carve_budget(1.0, 2), 0.125, "a batch shares one quarter");
    assert_eq!(carve_budget(0.0, 1), 0.0);
    assert_eq!(carve_budget(f64::NAN, 1), 0.0);
    assert_eq!(carve_budget(1.0, 0), 0.0);
}

#[test]
fn child_cannot_raise_own_budget_or_tier() {
    let strong = parse_definition(
        "---\nname: auditor\ndescription: audits\nmodel: strong\n---\nAudit things.",
    )
    .unwrap();
    assert_eq!(child_tier(&strong, ModelTier::Main), ModelTier::Main);
    assert_eq!(child_tier(&strong, ModelTier::Strong), ModelTier::Strong);
    let inherit =
        parse_definition("---\nname: twin\ndescription: d\nmodel: inherit\n---\nBe me.").unwrap();
    assert_eq!(child_tier(&inherit, ModelTier::Fast), ModelTier::Fast);
    let explore = builtin("explore").unwrap();
    assert_eq!(child_tier(&explore, ModelTier::Strong), ModelTier::Fast);
    // Grants come from Rust's type definition, never from the request.
    let grants = broker_grants(&explore.tools, false, false);
    assert!(
        !grants
            .iter()
            .any(|g| g == "repo.patch" || g == "agent.spawn")
    );
}

#[test]
fn depth_limit_enforced() {
    assert_eq!(MAX_DEPTH, 2);
    let general = builtin("general").unwrap();
    // A depth-1 writer may spawn; its depth-2 child may not.
    assert!(broker_grants(&general.tools, true, 1 < MAX_DEPTH).contains(&"agent.spawn".into()));
    assert!(!broker_grants(&general.tools, true, 2 < MAX_DEPTH).contains(&"agent.spawn".into()));
}

#[test]
fn explore_child_cannot_write_by_grant_or_command() {
    let explore = builtin("explore").unwrap();
    assert!(explore.read_only);
    let grants = broker_grants(&explore.tools, false, false);
    assert!(grants.contains(&"repo.read".into()) && grants.contains(&"cmd.run".into()));
    let argv = |s: &str| s.split(' ').map(str::to_owned).collect::<Vec<_>>();
    for ok in [
        "ls -la",
        "git status",
        "git log -5",
        "grep -rn foo src",
        "find . -name x",
    ] {
        assert!(is_read_only_command(&argv(ok)), "{ok}");
    }
    for bad in [
        "touch x",
        "rm -rf .",
        "git commit -m x",
        "find . -delete",
        "sh -c ls",
        "git diff --output=x",
        "python -c 1",
    ] {
        assert!(!is_read_only_command(&argv(bad)), "{bad}");
    }
}

#[test]
fn child_result_capped() {
    use harness_core::agent::{AgentMessage, ContentBlock, Role};
    let long = "a".repeat(MAX_RESULT_BYTES + 100);
    let transcript = vec![
        AgentMessage {
            role: Role::User,
            content: vec![ContentBlock::Text { text: "go".into() }],
        },
        AgentMessage {
            role: Role::Assistant,
            content: vec![ContentBlock::Text { text: long }],
        },
    ];
    let text = final_text(&transcript);
    assert!(text.len() < MAX_RESULT_BYTES + 64);
    assert!(text.ends_with("[subagent report truncated at 16 KB]"));
}

#[test]
fn custom_agent_frontmatter_loaded() {
    let dir = tempfile::tempdir().unwrap();
    let agents = dir.path().join(".nova/agents");
    std::fs::create_dir_all(&agents).unwrap();
    std::fs::write(
        agents.join("docs.md"),
        "---\nname: docs\ndescription: Writes docs\ntools: Read, Grep, Edit\nmodel: fast\n---\nYou write documentation.\n",
    )
    .unwrap();
    std::fs::write(agents.join("bad.md"), "no frontmatter").unwrap();
    std::fs::write(
        agents.join("shadow.md"),
        "---\nname: explore\ndescription: x\n---\nbody",
    )
    .unwrap();
    std::fs::write(
        agents.join("tools.md"),
        "---\nname: net\ndescription: x\ntools: WebFetch\n---\nbody",
    )
    .unwrap();
    let (defs, errors) = load_custom(dir.path());
    assert_eq!(defs.len(), 1, "{errors:?}");
    let docs = &defs[0];
    assert_eq!(docs.name, "docs");
    assert_eq!(docs.tools, ["Read", "Grep", "Edit"]);
    assert_eq!(docs.tier, TierChoice::Fixed(ModelTier::Fast));
    assert!(!docs.read_only);
    assert_eq!(docs.system, "You write documentation.");
    assert_eq!(errors.len(), 3, "{errors:?}");
    assert!(resolve("docs", &defs).is_some() && resolve("explore", &defs).unwrap().read_only);
}
