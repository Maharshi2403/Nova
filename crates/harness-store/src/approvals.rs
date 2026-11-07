//! Single-use approvals bound to exact argv, cwd and task attempt; every decision audited.
use crate::{Store, StoreError};
use harness_core::{
    approval::Action,
    domain::{RunId, TaskId},
};
use serde::Serialize;
use sqlx::Row;
#[derive(Debug, Clone, Serialize)]
pub struct Approval {
    pub id: String,
    pub run_id: String,
    pub task_id: String,
    pub attempt: u32,
    pub action: Action,
    pub state: String,
    pub revision: i64,
}
impl Store {
    pub async fn list_approvals(&self, run: &RunId) -> Result<Vec<Approval>, StoreError> {
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM approvals WHERE run_id=? ORDER BY created_at,id LIMIT 1000",
        )
        .bind(run.as_str())
        .fetch_all(self.pool())
        .await?;
        let mut records = Vec::new();
        for id in ids {
            records.push(self.get_approval(&id).await?);
        }
        Ok(records)
    }
    pub async fn request_approval(
        &self,
        id: &str,
        run: &RunId,
        task: &TaskId,
        attempt: u32,
        action: &Action,
    ) -> Result<Approval, StoreError> {
        if id.is_empty()
            || action.argv.is_empty()
            || action.argv.len() > 64
            || action.argv.iter().any(|s| {
                s.len() > 8192 || s.contains('\0') || harness_core::redaction::redact(s) != *s
            })
        {
            return Err(StoreError::Corrupt(
                "invalid approval or credential material in argv".into(),
            ));
        }
        let json = serde_json::to_string(action)?;
        let mut tx = self.pool().begin().await?;
        let row = sqlx::query("SELECT attempt,state FROM tasks WHERE run_id=? AND id=?")
            .bind(run.as_str())
            .bind(task.as_str())
            .fetch_one(&mut *tx)
            .await?;
        let current: i64 = row.try_get("attempt")?;
        let state: String = row.try_get("state")?;
        if current != i64::from(attempt)
            || matches!(state.as_str(), "completed" | "failed" | "cancelled")
        {
            return Err(StoreError::PlanNotDecidable("stale approval attempt"));
        }
        let existing: Option<String> = sqlx::query_scalar(
            "SELECT id FROM approvals WHERE run_id=? AND task_id=? AND attempt=? AND action_json=?",
        )
        .bind(run.as_str())
        .bind(task.as_str())
        .bind(i64::from(attempt))
        .bind(&json)
        .fetch_optional(&mut *tx)
        .await?;
        if existing.is_none()
            && let Some(source) = carried_approval(&mut tx, run, task, attempt, action).await?
        {
            // The previous attempt was resumed because a human approved this exact command;
            // its fresh worktree gets that decision once instead of a second prompt.
            sqlx::query("UPDATE approvals SET state='consumed',revision=revision+1 WHERE id=? AND state='approved'").bind(&source).execute(&mut *tx).await?;
            sqlx::query("INSERT INTO approvals(id,run_id,task_id,attempt,action_json,state,decided_by) VALUES(?,?,?,?,?,'approved','local_user')").bind(id).bind(run.as_str()).bind(task.as_str()).bind(i64::from(attempt)).bind(&json).execute(&mut *tx).await?;
            sqlx::query("INSERT INTO events(run_id,task_id,kind,attempt,idempotency_key,payload_json) VALUES(?,?,'approval.carried',?,?,?)").bind(run.as_str()).bind(task.as_str()).bind(i64::from(attempt)).bind(format!("approval:carry:{id}")).bind(serde_json::json!({"approval_id":id,"from_approval_id":source,"operation":action.operation}).to_string()).execute(&mut *tx).await?;
            tx.commit().await?;
            return self.get_approval(id).await;
        }
        let inserted = sqlx::query("INSERT INTO approvals(id,run_id,task_id,attempt,action_json) VALUES(?,?,?,?,?) ON CONFLICT(run_id,task_id,attempt,action_json) DO NOTHING").bind(id).bind(run.as_str()).bind(task.as_str()).bind(i64::from(attempt)).bind(&json).execute(&mut *tx).await?;
        if inserted.rows_affected() > 0 {
            sqlx::query("INSERT INTO events(run_id,task_id,kind,idempotency_key,payload_json) VALUES(?,?,'approval.requested',?,?)").bind(run.as_str()).bind(task.as_str()).bind(format!("approval:request:{id}")).bind(serde_json::json!({"approval_id":id,"operation":action.operation}).to_string()).execute(&mut *tx).await?;
        }
        let key: String = sqlx::query_scalar(
            "SELECT id FROM approvals WHERE run_id=? AND task_id=? AND attempt=? AND action_json=?",
        )
        .bind(run.as_str())
        .bind(task.as_str())
        .bind(i64::from(attempt))
        .bind(json)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        self.get_approval(&key).await
    }
    pub async fn get_approval(&self, id: &str) -> Result<Approval, StoreError> {
        let row = sqlx::query("SELECT * FROM approvals WHERE id=?")
            .bind(id)
            .fetch_optional(self.pool())
            .await?
            .ok_or(StoreError::NotFound("approval"))?;
        Ok(Approval {
            id: row.try_get("id")?,
            run_id: row.try_get("run_id")?,
            task_id: row.try_get("task_id")?,
            attempt: u32::try_from(row.try_get::<i64, _>("attempt")?)
                .map_err(|_| StoreError::Corrupt("approval attempt".into()))?,
            action: serde_json::from_str(row.try_get("action_json")?)?,
            state: row.try_get("state")?,
            revision: row.try_get("revision")?,
        })
    }
    pub async fn decide_approval(
        &self,
        id: &str,
        revision: i64,
        approved: bool,
    ) -> Result<Approval, StoreError> {
        let a = self.get_approval(id).await?;
        let state = if approved { "approved" } else { "denied" };
        let mut tx = self.pool().begin().await?;
        let changed = sqlx::query("UPDATE approvals SET state=?,revision=revision+1,decided_by='local_user' WHERE id=? AND revision=? AND state='pending' AND EXISTS(SELECT 1 FROM tasks t WHERE t.run_id=approvals.run_id AND t.id=approvals.task_id AND t.attempt=approvals.attempt AND t.state NOT IN ('completed','failed','cancelled'))").bind(state).bind(id).bind(revision).execute(&mut *tx).await?;
        if changed.rows_affected() == 0 {
            return Err(StoreError::PlanNotDecidable(
                "stale or already decided approval",
            ));
        }
        sqlx::query("INSERT INTO events(run_id,task_id,kind,idempotency_key,payload_json) VALUES(?,?,'approval.decided',?,?)").bind(&a.run_id).bind(&a.task_id).bind(format!("approval:decision:{id}")).bind(serde_json::json!({"approval_id":id,"decision":state,"actor":"local_user"}).to_string()).execute(&mut *tx).await?;
        if approved {
            resume_approved(&mut tx, &a.run_id, &a.task_id, a.attempt).await?;
        }
        tx.commit().await?;
        self.get_approval(id).await
    }
    /// Requeue a task that blocked waiting for approvals once none are pending and at least
    /// one was approved. Covers decisions made before the worker finished blocking.
    pub async fn resume_approved_block(
        &self,
        run: &RunId,
        task: &TaskId,
        attempt: u32,
    ) -> Result<bool, StoreError> {
        let mut tx = self.pool().begin().await?;
        let resumed = resume_approved(&mut tx, run.as_str(), task.as_str(), attempt).await?;
        tx.commit().await?;
        Ok(resumed)
    }
    pub async fn consume_approval(&self, id: &str, action: &Action) -> Result<bool, StoreError> {
        let a = self.get_approval(id).await?;
        if &a.action != action {
            return Ok(false);
        }
        let mut tx = self.pool().begin().await?;
        let changed = sqlx::query("UPDATE approvals SET state='consumed',revision=revision+1 WHERE id=? AND state='approved' AND EXISTS(SELECT 1 FROM tasks t WHERE t.run_id=approvals.run_id AND t.id=approvals.task_id AND t.attempt=approvals.attempt AND t.state NOT IN ('completed','failed','cancelled'))").bind(id).execute(&mut *tx).await?;
        if changed.rows_affected() == 0 {
            return Ok(false);
        }
        sqlx::query("INSERT INTO events(run_id,task_id,kind,idempotency_key,payload_json) VALUES(?,?,'approval.consumed',?,?)").bind(a.run_id).bind(a.task_id).bind(format!("approval:consume:{id}")).bind(serde_json::json!({"approval_id":id}).to_string()).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(true)
    }
}

type Tx<'a> = sqlx::Transaction<'a, sqlx::Sqlite>;

async fn resume_approved(
    tx: &mut Tx<'_>,
    run: &str,
    task: &str,
    attempt: u32,
) -> Result<bool, StoreError> {
    let changed = sqlx::query("UPDATE tasks SET state='ready',revision=revision+1 WHERE run_id=? AND id=? AND attempt=? AND state='blocked' AND EXISTS(SELECT 1 FROM approvals a WHERE a.run_id=tasks.run_id AND a.task_id=tasks.id AND a.attempt=tasks.attempt AND a.state='approved') AND NOT EXISTS(SELECT 1 FROM approvals a WHERE a.run_id=tasks.run_id AND a.task_id=tasks.id AND a.attempt=tasks.attempt AND a.state='pending')").bind(run).bind(task).bind(i64::from(attempt)).execute(&mut **tx).await?;
    if changed.rows_affected() == 0 {
        return Ok(false);
    }
    sqlx::query("INSERT INTO events(run_id,task_id,kind,from_state,to_state,attempt) VALUES(?,?,'task.transition','blocked','ready',?)").bind(run).bind(task).bind(i64::from(attempt)).execute(&mut **tx).await?;
    Ok(true)
}

/// An approved, unused decision from the immediately previous attempt for the same
/// operation and argv, at the same location inside that attempt's worktree.
async fn carried_approval(
    tx: &mut Tx<'_>,
    run: &RunId,
    task: &TaskId,
    attempt: u32,
    action: &Action,
) -> Result<Option<String>, StoreError> {
    let Some(previous) = attempt.checked_sub(1).filter(|p| *p > 0) else {
        return Ok(None);
    };
    let rows = sqlx::query("SELECT id,action_json FROM approvals WHERE run_id=? AND task_id=? AND attempt=? AND state='approved' ORDER BY created_at,id")
        .bind(run.as_str())
        .bind(task.as_str())
        .bind(i64::from(previous))
        .fetch_all(&mut **tx)
        .await?;
    for row in rows {
        let prior: Action = serde_json::from_str(row.try_get("action_json")?)?;
        if prior.operation == action.operation
            && prior.argv == action.argv
            && same_place_next_attempt(&prior.cwd, &action.cwd, task.as_str(), previous, attempt)
        {
            return Ok(Some(row.try_get("id")?));
        }
    }
    Ok(None)
}

/// True when `current` is `prior` with exactly the `<task>-a<previous>` worktree component
/// replaced by `<task>-a<attempt>`.
pub(crate) fn same_place_next_attempt(
    prior: &str,
    current: &str,
    task: &str,
    previous: u32,
    attempt: u32,
) -> bool {
    let from = format!("{task}-a{previous}");
    let to = format!("{task}-a{attempt}");
    let prior: Vec<_> = std::path::Path::new(prior).components().collect();
    let current: Vec<_> = std::path::Path::new(current).components().collect();
    if prior.len() != current.len() {
        return false;
    }
    let mut swapped = 0;
    for (p, c) in prior.iter().zip(&current) {
        if p == c {
            continue;
        }
        if p.as_os_str() == from.as_str() && c.as_os_str() == to.as_str() {
            swapped += 1;
        } else {
            return false;
        }
    }
    swapped == 1
}
