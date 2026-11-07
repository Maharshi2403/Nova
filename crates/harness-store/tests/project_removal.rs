use harness_core::domain::*;
use harness_store::{Store, StoreError, repository::Repository, trust::ProjectRemoval};

async fn store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("db")).await.unwrap();
    (dir, store)
}

async fn project(store: &Store, id: &str) -> Project {
    let p = Project::new(ProjectId::new(id).unwrap(), id, "/fixture").unwrap();
    store.create_project(&p).await.unwrap();
    store.set_project_trust(&p.id, true).await.unwrap();
    p
}

async fn run_with_task(store: &Store, p: &Project, id: &str, state: TaskState) -> (Run, Task) {
    let run = Run::new(RunId::new(id).unwrap(), p.id.clone());
    store.create_run(&run).await.unwrap();
    let mut plan: harness_core::plan::PlanProposal = serde_json::from_str(include_str!(
        "../../../tests/fixtures/plans/valid_plan.json"
    ))
    .unwrap();
    let mut task = Task::new(run.id.clone(), plan.tasks.remove(0)).unwrap();
    task.state = state;
    store.insert_task(&task).await.unwrap();
    (run, task)
}

#[tokio::test]
async fn a_project_without_runs_is_deleted() {
    let (_dir, store) = store().await;
    let p = project(&store, "empty").await;
    assert_eq!(
        store.remove_project(&p.id).await.unwrap(),
        ProjectRemoval::Deleted
    );
    assert!(store.get_project(&p.id).await.is_err());
    assert!(matches!(
        store.remove_project(&p.id).await,
        Err(StoreError::NotFound(_))
    ));
}

#[tokio::test]
async fn a_project_with_history_is_archived_hidden_and_its_open_work_cancelled() {
    let (_dir, store) = store().await;
    let keep = project(&store, "keep").await;
    run_with_task(&store, &keep, "kept-run", TaskState::Ready).await;
    let old = project(&store, "old").await;
    let (run, task) = run_with_task(&store, &old, "old-run", TaskState::Blocked).await;
    let before = store.list_events(&run.id, 0, 100).await.unwrap().len();

    assert_eq!(
        store.remove_project(&old.id).await.unwrap(),
        ProjectRemoval::Archived
    );

    let dashboard = store.dashboard(0, 50).await.unwrap();
    assert_eq!(dashboard.project_count, 1);
    assert_eq!(dashboard.run_count, 1);
    assert!(dashboard.projects.iter().all(|p| p.project.id == keep.id));
    assert!(dashboard.runs.iter().all(|r| r.run.project_id == keep.id));
    // History is kept and the cancellation is audited.
    assert_eq!(
        store.get_run(&run.id).await.unwrap().state,
        RunState::Cancelled
    );
    assert_eq!(
        store.get_task(&run.id, task.id()).await.unwrap().state,
        TaskState::Cancelled
    );
    assert_eq!(
        store.list_events(&run.id, 0, 100).await.unwrap().len(),
        before + 2
    );
    // Nothing hidden can run again.
    assert!(!store.project_is_trusted(&old.id).await.unwrap());
    let late = Run::new(RunId::new("late").unwrap(), old.id.clone());
    assert!(store.create_run(&late).await.is_err());
    assert!(matches!(
        store.remove_project(&old.id).await,
        Err(StoreError::NotFound(_))
    ));
}

#[tokio::test]
async fn a_project_with_working_agents_is_not_removed() {
    let (_dir, store) = store().await;
    let p = project(&store, "busy").await;
    let (run, task) = run_with_task(&store, &p, "busy-run", TaskState::Running).await;
    sqlx::query("INSERT INTO leases (id, run_id, task_id, worker_id, attempt, granted_at, expires_at) VALUES ('l', ?, ?, 'w', 1, 0, 9999999999)")
        .bind(run.id.as_str())
        .bind(task.id().as_str())
        .execute(store.pool())
        .await
        .unwrap();
    assert!(matches!(
        store.remove_project(&p.id).await,
        Err(StoreError::PlanNotDecidable(_))
    ));
    assert_eq!(store.dashboard(0, 50).await.unwrap().project_count, 1);
    assert_eq!(
        store.get_task(&run.id, task.id()).await.unwrap().state,
        TaskState::Running
    );
}
