use harness_core::{
    approval::{Action, Operation},
    domain::*,
};
use harness_store::{Store, repository::Repository};

#[tokio::test]
async fn risky_tool_blocked_without_approval_and_decisions_audited() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("db")).await.unwrap();
    let p = Project::new(ProjectId::new("p").unwrap(), "fixture", "/fixture").unwrap();
    store.create_project(&p).await.unwrap();
    let run = Run::new(RunId::new("r").unwrap(), p.id);
    store.create_run(&run).await.unwrap();
    let mut plan: harness_core::plan::PlanProposal = serde_json::from_str(include_str!(
        "../../../tests/fixtures/plans/valid_plan.json"
    ))
    .unwrap();
    let mut task = Task::new(run.id.clone(), plan.tasks.remove(0)).unwrap();
    task.state = TaskState::Running;
    task.attempt = 1;
    store.insert_task(&task).await.unwrap();
    let action = Action {
        operation: Operation::Push,
        argv: vec!["git".into(), "push".into()],
        cwd: "/fixture".into(),
    };
    let pending = store
        .request_approval("a", &run.id, task.id(), 1, &action)
        .await
        .unwrap();
    assert!(!store.consume_approval(&pending.id, &action).await.unwrap());
    assert_eq!(
        store
            .request_approval("duplicate", &run.id, task.id(), 1, &action)
            .await
            .unwrap()
            .id,
        "a"
    );
    store.decide_approval("a", 0, true).await.unwrap();
    assert!(store.decide_approval("a", 0, false).await.is_err());
    let mut changed = action.clone();
    changed.argv.push("other-remote".into());
    assert!(!store.consume_approval("a", &changed).await.unwrap());
    assert!(store.consume_approval("a", &action).await.unwrap());
    assert!(!store.consume_approval("a", &action).await.unwrap());
    let events = store.list_events(&run.id, 0, 100).await.unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|e| e.kind.starts_with("approval."))
            .count(),
        3
    );
    let mut denied = action;
    denied.argv = vec!["rm".into(), "file".into()];
    denied.operation = Operation::Destructive;
    store
        .request_approval("b", &run.id, task.id(), 1, &denied)
        .await
        .unwrap();
    store.decide_approval("b", 0, false).await.unwrap();
    assert!(!store.consume_approval("b", &denied).await.unwrap());
}

async fn blocked_fixture() -> (tempfile::TempDir, Store, Run, Task) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("db")).await.unwrap();
    let p = Project::new(ProjectId::new("p").unwrap(), "fixture", "/fixture").unwrap();
    store.create_project(&p).await.unwrap();
    let run = Run::new(RunId::new("r").unwrap(), p.id);
    store.create_run(&run).await.unwrap();
    let mut plan: harness_core::plan::PlanProposal = serde_json::from_str(include_str!(
        "../../../tests/fixtures/plans/valid_plan.json"
    ))
    .unwrap();
    let mut task = Task::new(run.id.clone(), plan.tasks.remove(0)).unwrap();
    task.state = TaskState::Blocked;
    task.attempt = 1;
    store.insert_task(&task).await.unwrap();
    (dir, store, run, task)
}

fn check_at(task: &Task, attempt: u32, cwd_suffix: &str) -> Action {
    Action {
        operation: Operation::Command,
        argv: vec!["/usr/bin/python3".into(), "-c".into(), "print(1)".into()],
        cwd: format!(
            "/data/execution/r/r/{}-a{attempt}{cwd_suffix}",
            task.id().as_str()
        ),
    }
}

async fn state(store: &Store, run: &Run, task: &Task) -> TaskState {
    store.get_task(&run.id, task.id()).await.unwrap().state
}

async fn start_attempt(store: &Store, run: &Run, task: &Task, attempt: i64) {
    sqlx::query("UPDATE tasks SET state='running', attempt=? WHERE run_id=? AND id=?")
        .bind(attempt)
        .bind(run.id.as_str())
        .bind(task.id().as_str())
        .execute(store.pool())
        .await
        .unwrap();
}

#[tokio::test]
async fn approving_the_last_pending_request_requeues_a_blocked_task() {
    let (_dir, store, run, task) = blocked_fixture().await;
    let first = check_at(&task, 1, "");
    let mut second = first.clone();
    second.argv.push("again".into());
    store
        .request_approval("a", &run.id, task.id(), 1, &first)
        .await
        .unwrap();
    store
        .request_approval("b", &run.id, task.id(), 1, &second)
        .await
        .unwrap();

    store.decide_approval("a", 0, true).await.unwrap();
    assert_eq!(
        state(&store, &run, &task).await,
        TaskState::Blocked,
        "b still pending"
    );
    store.decide_approval("b", 0, true).await.unwrap();
    assert_eq!(state(&store, &run, &task).await, TaskState::Ready);
    let events = store.list_events(&run.id, 0, 100).await.unwrap();
    assert!(events.iter().any(|e| e.kind == "task.transition"));
}

#[tokio::test]
async fn denial_keeps_the_task_blocked() {
    let (_dir, store, run, task) = blocked_fixture().await;
    store
        .request_approval("a", &run.id, task.id(), 1, &check_at(&task, 1, ""))
        .await
        .unwrap();
    store.decide_approval("a", 0, false).await.unwrap();
    assert_eq!(state(&store, &run, &task).await, TaskState::Blocked);
}

#[tokio::test]
async fn approval_granted_before_blocking_resumes_when_the_worker_blocks() {
    let (_dir, store, run, task) = blocked_fixture().await;
    start_attempt(&store, &run, &task, 1).await;
    store
        .request_approval("a", &run.id, task.id(), 1, &check_at(&task, 1, ""))
        .await
        .unwrap();
    store.decide_approval("a", 0, true).await.unwrap();
    assert_eq!(state(&store, &run, &task).await, TaskState::Running);
    sqlx::query("UPDATE tasks SET state='blocked' WHERE run_id=? AND id=?")
        .bind(run.id.as_str())
        .bind(task.id().as_str())
        .execute(store.pool())
        .await
        .unwrap();
    assert!(
        store
            .resume_approved_block(&run.id, task.id(), 1)
            .await
            .unwrap()
    );
    assert_eq!(state(&store, &run, &task).await, TaskState::Ready);
    // A block with no approved request stays put.
    assert!(
        !store
            .resume_approved_block(&run.id, task.id(), 1)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn the_next_attempt_reuses_the_approval_once_in_its_own_worktree() {
    let (_dir, store, run, task) = blocked_fixture().await;
    store
        .request_approval("a", &run.id, task.id(), 1, &check_at(&task, 1, "/docs"))
        .await
        .unwrap();
    store.decide_approval("a", 0, true).await.unwrap();
    start_attempt(&store, &run, &task, 2).await;

    // Different argv or location in the new worktree still needs a human.
    let mut other = check_at(&task, 2, "/docs");
    other.argv.push("extra".into());
    let pending = store
        .request_approval("x", &run.id, task.id(), 2, &other)
        .await
        .unwrap();
    assert_eq!(pending.state, "pending");
    let moved = check_at(&task, 2, "/src");
    let pending = store
        .request_approval("y", &run.id, task.id(), 2, &moved)
        .await
        .unwrap();
    assert_eq!(pending.state, "pending");

    let same = check_at(&task, 2, "/docs");
    let carried = store
        .request_approval("b", &run.id, task.id(), 2, &same)
        .await
        .unwrap();
    assert_eq!(carried.state, "approved");
    assert!(store.consume_approval("b", &same).await.unwrap());
    assert_eq!(store.get_approval("a").await.unwrap().state, "consumed");

    // Attempt 3 gets nothing: the human decision was used once.
    start_attempt(&store, &run, &task, 3).await;
    let again = check_at(&task, 3, "/docs");
    let pending = store
        .request_approval("c", &run.id, task.id(), 3, &again)
        .await
        .unwrap();
    assert_eq!(pending.state, "pending");
}

#[tokio::test]
async fn approvals_do_not_skip_attempts() {
    let (_dir, store, run, task) = blocked_fixture().await;
    store
        .request_approval("a", &run.id, task.id(), 1, &check_at(&task, 1, ""))
        .await
        .unwrap();
    store.decide_approval("a", 0, true).await.unwrap();
    start_attempt(&store, &run, &task, 3).await;
    let later = check_at(&task, 3, "");
    let pending = store
        .request_approval("b", &run.id, task.id(), 3, &later)
        .await
        .unwrap();
    assert_eq!(pending.state, "pending");
}
