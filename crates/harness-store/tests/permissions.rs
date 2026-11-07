use harness_core::{
    domain::{Project, ProjectId},
    permissions::PermissionMode,
};
use harness_store::{Store, StoreError, repository::Repository};

#[tokio::test]
async fn permission_mode_revision_trust_and_audit_are_atomic() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("db")).await.unwrap();
    let project = Project::new(
        ProjectId::new("permission-project").unwrap(),
        "permission project",
        "/fixture",
    )
    .unwrap();
    store.create_project(&project).await.unwrap();
    assert_eq!(
        store
            .project_permissions(&project.id)
            .await
            .unwrap()
            .revision,
        0
    );
    assert!(
        store
            .set_project_permission_mode(&project.id, 0, PermissionMode::Trusted)
            .await
            .is_err()
    );
    assert!(
        store
            .permission_events(&project.id)
            .await
            .unwrap()
            .is_empty()
    );
    let state = store
        .set_project_permission_mode(&project.id, 0, PermissionMode::Plan)
        .await
        .unwrap();
    assert_eq!(state.revision, 1);
    assert!(matches!(
        store
            .set_project_permission_mode(&project.id, 0, PermissionMode::AcceptEdits)
            .await,
        Err(StoreError::RevisionConflict { .. })
    ));
    assert_eq!(store.permission_events(&project.id).await.unwrap().len(), 1);
    store.set_project_trust(&project.id, true).await.unwrap();
    let state = store
        .set_project_permission_mode(&project.id, 1, PermissionMode::Trusted)
        .await
        .unwrap();
    assert_eq!(state.revision, 2);
    assert_eq!(store.permission_events(&project.id).await.unwrap().len(), 2);
    assert!(
        sqlx::query("UPDATE permission_events SET kind='forged'")
            .execute(store.pool())
            .await
            .is_err()
    );
    assert!(
        sqlx::query("DELETE FROM permission_events")
            .execute(store.pool())
            .await
            .is_err()
    );
    drop(store);
    let store = Store::open(dir.path().join("db")).await.unwrap();
    assert_eq!(
        store.project_permissions(&project.id).await.unwrap().mode,
        Some(PermissionMode::Trusted)
    );
}
