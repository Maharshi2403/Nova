use crate::{Store, StoreError};
use harness_core::{domain::ProjectId, permissions::PermissionMode};
use serde::Serialize;
use sqlx::Row;

#[derive(Debug, Serialize)]
pub struct ProjectPermissions {
    pub mode: Option<PermissionMode>,
    pub revision: u64,
}

impl Store {
    pub async fn permission_events(
        &self,
        project: &ProjectId,
    ) -> Result<Vec<serde_json::Value>, StoreError> {
        let rows: Vec<String> = sqlx::query_scalar("SELECT payload_json FROM permission_events WHERE project_id=? ORDER BY sequence DESC LIMIT 100")
            .bind(project.as_str()).fetch_all(self.pool()).await?;
        rows.iter()
            .map(|s| serde_json::from_str(s).map_err(StoreError::from))
            .collect()
    }
    pub async fn project_permissions(
        &self,
        project: &ProjectId,
    ) -> Result<ProjectPermissions, StoreError> {
        let row = sqlx::query("SELECT mode,revision FROM project_permissions WHERE project_id=?")
            .bind(project.as_str())
            .fetch_optional(self.pool())
            .await?;
        match row {
            None => Ok(ProjectPermissions {
                mode: None,
                revision: 0,
            }),
            Some(row) => Ok(ProjectPermissions {
                mode: Some(serde_json::from_value(serde_json::Value::String(
                    row.try_get("mode")?,
                ))?),
                revision: row.try_get::<i64, _>("revision")? as u64,
            }),
        }
    }

    pub async fn set_project_permission_mode(
        &self,
        project: &ProjectId,
        revision: u64,
        mode: PermissionMode,
    ) -> Result<ProjectPermissions, StoreError> {
        let encoded = serde_json::to_value(mode)?;
        let mode_text = encoded
            .as_str()
            .ok_or_else(|| StoreError::Corrupt("permission mode".into()))?;
        let mut tx = self.pool().begin().await?;
        let active: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM projects WHERE id=? AND archived_at IS NULL)",
        )
        .bind(project.as_str())
        .fetch_one(&mut *tx)
        .await?;
        if !active {
            return Err(StoreError::NotFound("project"));
        }
        let trusted: bool = sqlx::query_scalar(
            "SELECT COALESCE((SELECT trusted_local FROM project_trust WHERE project_id=?),0)",
        )
        .bind(project.as_str())
        .fetch_one(&mut *tx)
        .await?;
        if mode == PermissionMode::Trusted && !trusted {
            return Err(StoreError::PlanNotDecidable(
                "trusted mode requires trusted-local registration",
            ));
        }
        // The zero-revision insert is conflict-safe; UPDATE uses optimistic revision.
        let changed = if revision == 0 {
            sqlx::query("INSERT INTO project_permissions(project_id,mode) VALUES(?,?) ON CONFLICT DO NOTHING")
                .bind(project.as_str()).bind(mode_text).execute(&mut *tx).await?
        } else {
            sqlx::query("UPDATE project_permissions SET mode=?,revision=revision+1 WHERE project_id=? AND revision=?")
                .bind(mode_text).bind(project.as_str()).bind(i64::try_from(revision).map_err(|_| StoreError::Corrupt("permission revision".into()))?).execute(&mut *tx).await?
        };
        if changed.rows_affected() == 0 {
            let actual: i64 = sqlx::query_scalar(
                "SELECT COALESCE((SELECT revision FROM project_permissions WHERE project_id=?),0)",
            )
            .bind(project.as_str())
            .fetch_one(&mut *tx)
            .await?;
            return Err(StoreError::RevisionConflict {
                expected: revision,
                actual: actual as u64,
            });
        }
        // A project may have no runs yet; project audit is durable independently of runs.
        sqlx::query("INSERT INTO permission_events(project_id,kind,payload_json) VALUES(?,'permissions.mode_changed',?)")
            .bind(project.as_str())
            .bind(serde_json::json!({"project_id":project.as_str(),"mode":mode,"revision":revision+1,"actor":"local_user"}).to_string()).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(ProjectPermissions {
            mode: Some(mode),
            revision: revision + 1,
        })
    }
}
