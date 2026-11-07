use crate::{Store, StoreError};
use harness_core::domain::ProjectId;
impl Store {
    /// Called only from an explicit authenticated local-user registration decision.
    pub async fn set_project_trust(
        &self,
        project: &ProjectId,
        trusted_local: bool,
    ) -> Result<(), StoreError> {
        sqlx::query("INSERT INTO project_trust(project_id,trusted_local) VALUES(?,?) ON CONFLICT(project_id) DO UPDATE SET trusted_local=excluded.trusted_local").bind(project.as_str()).bind(trusted_local).execute(self.pool()).await?;
        Ok(())
    }
    pub async fn project_is_trusted(&self, project: &ProjectId) -> Result<bool, StoreError> {
        let trusted: Option<bool> =
            sqlx::query_scalar("SELECT trusted_local FROM project_trust WHERE project_id=?")
                .bind(project.as_str())
                .fetch_optional(self.pool())
                .await?;
        Ok(trusted.unwrap_or(false))
    }
}

/// What removing a project did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectRemoval {
    /// No runs existed, so the registration was deleted.
    Deleted,
    /// Run history is retained for audit; the project and its runs are hidden.
    Archived,
}

impl Store {
    /// Remove a project from clients in one step. Files on disk are never touched.
    ///
    /// Refused while any agent holds a lease on one of its runs. Unfinished runs and
    /// tasks are cancelled (with audit events) and local-execution trust is revoked, so
    /// nothing hidden can run later.
    pub async fn remove_project(&self, project: &ProjectId) -> Result<ProjectRemoval, StoreError> {
        let mut tx = self.pool().begin().await?;
        let exists: Option<Option<String>> =
            sqlx::query_scalar("SELECT archived_at FROM projects WHERE id=?")
                .bind(project.as_str())
                .fetch_optional(&mut *tx)
                .await?;
        if !matches!(exists, Some(None)) {
            return Err(StoreError::NotFound("project"));
        }
        let working: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM leases l JOIN runs r ON r.id=l.run_id WHERE r.project_id=? AND l.released_at IS NULL")
            .bind(project.as_str())
            .fetch_one(&mut *tx)
            .await?;
        if working != 0 {
            return Err(StoreError::PlanNotDecidable(
                "agents are still working on this project; cancel its run first",
            ));
        }
        sqlx::query("DELETE FROM project_trust WHERE project_id=?")
            .bind(project.as_str())
            .execute(&mut *tx)
            .await?;
        let runs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM runs WHERE project_id=?")
            .bind(project.as_str())
            .fetch_one(&mut *tx)
            .await?;
        if runs == 0 {
            sqlx::query("DELETE FROM projects WHERE id=?")
                .bind(project.as_str())
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            return Ok(ProjectRemoval::Deleted);
        }
        let open = "('completed','failed','cancelled')";
        sqlx::query(&format!("INSERT INTO events(run_id,task_id,kind,from_state,to_state,attempt) SELECT t.run_id,t.id,'task.transition',t.state,'cancelled',t.attempt FROM tasks t JOIN runs r ON r.id=t.run_id WHERE r.project_id=? AND t.state NOT IN {open}"))
            .bind(project.as_str())
            .execute(&mut *tx)
            .await?;
        sqlx::query(&format!("UPDATE tasks SET state='cancelled',revision=revision+1 WHERE state NOT IN {open} AND run_id IN (SELECT id FROM runs WHERE project_id=?)"))
            .bind(project.as_str())
            .execute(&mut *tx)
            .await?;
        sqlx::query(&format!("INSERT INTO events(run_id,kind,from_state,to_state,payload_json) SELECT id,'run.transition',state,'cancelled','{{\"reason\":\"project removed\"}}' FROM runs WHERE project_id=? AND state NOT IN {open}"))
            .bind(project.as_str())
            .execute(&mut *tx)
            .await?;
        sqlx::query(&format!("UPDATE runs SET state='cancelled',revision=revision+1 WHERE project_id=? AND state NOT IN {open}"))
            .bind(project.as_str())
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "UPDATE projects SET archived_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id=?",
        )
        .bind(project.as_str())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(ProjectRemoval::Archived)
    }
}
