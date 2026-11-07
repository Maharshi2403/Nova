use harness_core::agent::{AgentMessage, ContentBlock, Role};
use harness_store::{
    Store,
    agents::{AgentPrefix, AgentRecord},
};
use tempfile::TempDir;
fn message(role: Role, text: &str) -> AgentMessage {
    AgentMessage {
        role,
        content: vec![ContentBlock::Text { text: text.into() }],
    }
}
async fn fixture() -> (TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let s = Store::open(dir.path().join("db")).await.unwrap();
    sqlx::query("INSERT INTO projects(id,name,repo_path) VALUES('p','demo','/fixture')")
        .execute(s.pool())
        .await
        .unwrap();
    sqlx::query("INSERT INTO runs(id,project_id,state) VALUES('r','p','planning')")
        .execute(s.pool())
        .await
        .unwrap();
    s.ensure_agent(&AgentRecord {
        id: "a",
        run_id: "r",
        task_id: None,
        parent_id: None,
        agent_type: "main",
        tier: "main",
        model: "fixture",
    })
    .await
    .unwrap();
    (dir, s)
}
#[tokio::test]
async fn transcript_append_only_and_ordered() {
    let (_d, s) = fixture().await;
    let messages = vec![
        message(Role::User, "first"),
        message(Role::Assistant, "second"),
    ];
    assert_eq!(s.append_blocks("a", 0, &messages).await.unwrap(), 2);
    assert_eq!(s.append_blocks("a", 0, &messages).await.unwrap(), 2);
    assert!(
        s.append_blocks("a", 0, &[message(Role::User, "changed")])
            .await
            .is_err()
    );
    assert_eq!(s.load_agent("a").await.unwrap().messages, messages);
    assert!(
        sqlx::query("DELETE FROM transcript_blocks WHERE agent_id='a'")
            .execute(s.pool())
            .await
            .is_err()
    );
    assert!(
        sqlx::query("UPDATE transcript_blocks SET json='{}' WHERE agent_id='a'")
            .execute(s.pool())
            .await
            .is_err()
    );
}
#[tokio::test]
async fn compaction_hides_superseded_blocks() {
    let (_d, s) = fixture().await;
    let messages = vec![
        message(Role::User, "old"),
        message(Role::Assistant, "old reply"),
        message(Role::User, "current"),
        message(Role::Assistant, "latest"),
    ];
    s.append_blocks("a", 0, &messages).await.unwrap();
    let summary = vec![
        message(Role::User, "summary"),
        message(Role::Assistant, "continue"),
    ];
    s.compact_transcript("a", 2, &summary).await.unwrap();
    let expected: Vec<_> = summary.iter().chain(&messages[2..]).cloned().collect();
    assert_eq!(s.load_agent("a").await.unwrap().messages, expected);
    s.append_blocks(
        "a",
        4,
        &[
            message(Role::User, "after compaction"),
            message(Role::Assistant, "after reply"),
        ],
    )
    .await
    .unwrap();
    s.compact_transcript("a", 2, &summary).await.unwrap();
    assert_eq!(s.load_agent("a").await.unwrap().messages.len(), 4);
    let count: i64 =
        sqlx::query_scalar("SELECT count(DISTINCT seq) FROM transcript_blocks WHERE agent_id='a'")
            .fetch_one(s.pool())
            .await
            .unwrap();
    assert_eq!(count, 10, "historical blocks remain immutable");
}
#[tokio::test]
async fn transcript_redacts_registered_secret() {
    let (_d, s) = fixture().await;
    let secret = "synthetic-cc02-private-value";
    harness_core::redaction::register_secret(secret);
    let text = format!("{} {} end", "a".repeat(70000), secret);
    s.append_blocks("a", 0, &[message(Role::User, &text)])
        .await
        .unwrap();
    let messages = s.load_agent("a").await.unwrap().messages;
    let ContentBlock::Text { text } = &messages[0].content[0] else {
        panic!()
    };
    assert!(!text.contains(secret));
    assert!(text.contains("[REDACTED]"));
    assert!(
        text.len() > 70000,
        "transcript redaction must not use the 64KiB log cap"
    );
    let raw: String = sqlx::query_scalar("SELECT json FROM transcript_blocks WHERE agent_id='a'")
        .fetch_one(s.pool())
        .await
        .unwrap();
    assert!(!raw.contains(secret));
}
#[tokio::test]
async fn prefix_is_pinned_and_usage_survives_reopen() {
    let (d, s) = fixture().await;
    let prefix = AgentPrefix {
        system: "You are Nova. [Nova prompt version: fixture]".into(),
        tools: vec![],
    };
    s.pin_agent_prefix("a", &prefix).await.unwrap();
    s.pin_agent_prefix("a", &prefix).await.unwrap();
    assert!(
        s.pin_agent_prefix(
            "a",
            &AgentPrefix {
                system: "changed".into(),
                tools: vec![]
            }
        )
        .await
        .is_err()
    );
    s.reserve_agent_call("a", 0.1, 100).await.unwrap();
    s.settle_agent_call("a", 0.1, Some(0.02), 100, Some(20))
        .await
        .unwrap();
    s.reserve_agent_call("a", 0.1, 100).await.unwrap(); // Interrupted call stays reserved.
    s.close().await;
    let again = Store::open(d.path().join("db")).await.unwrap();
    let snapshot = again.load_agent("a").await.unwrap();
    assert_eq!(snapshot.prefix, Some(prefix));
    assert_eq!(snapshot.calls, 2);
    assert!((snapshot.reserved_usd - 0.12).abs() < 1e-9);
    assert_eq!(snapshot.output_tokens, 120);
    assert!(again.transcript_tokens_estimate("a").await.unwrap() > 0);
}
#[tokio::test]
async fn migration_upgrades_previous_version_without_losing_data() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("db");
    let pool = sqlx::SqlitePool::connect(&format!("sqlite:{}?mode=rwc", path.display()))
        .await
        .unwrap();
    for sql in [
        include_str!("../migrations/0001_core.sql"),
        include_str!("../migrations/0002_events.sql"),
        include_str!("../migrations/0003_leases.sql"),
        include_str!("../migrations/0004_plans.sql"),
        include_str!("../migrations/0005_test_results.sql"),
        include_str!("../migrations/0006_git_artifacts.sql"),
        include_str!("../migrations/0007_budgets.sql"),
        include_str!("../migrations/0008_usage.sql"),
        include_str!("../migrations/0009_approvals.sql"),
        include_str!("../migrations/0010_project_trust.sql"),
        include_str!("../migrations/0011_provider_calls.sql"),
        include_str!("../migrations/0012_project_archive.sql"),
    ] {
        sqlx::raw_sql(sql).execute(&pool).await.unwrap();
    }
    sqlx::query("INSERT INTO projects(id,name,repo_path) VALUES('keep','original','/fixture')")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../migrations/0013_agent_transcripts.sql"))
        .execute(&pool)
        .await
        .unwrap();
    let name: String = sqlx::query_scalar("SELECT name FROM projects WHERE id='keep'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(name, "original");
    for table in ["agents", "transcript_blocks", "compactions"] {
        let n: i64 =
            sqlx::query_scalar("SELECT count(*) FROM sqlite_master WHERE type='table' AND name=?")
                .bind(table)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(n, 1);
    }
}
