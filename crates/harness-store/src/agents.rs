//! Append-only, redacted agent conversations. Compaction changes visibility, never history.
use crate::{Store, StoreError};
use harness_core::agent::{
    AgentMessage, ContentBlock, Role, ToolSpec, validate_system, validate_tools,
    validate_transcript,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use sqlx::{Row, Sqlite, Transaction};

const MAX_TRANSCRIPT_BYTES: usize = 6 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct AgentRecord<'a> {
    pub id: &'a str,
    pub run_id: &'a str,
    pub task_id: Option<&'a str>,
    pub parent_id: Option<&'a str>,
    pub agent_type: &'a str,
    pub tier: &'a str,
    pub model: &'a str,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentSummary {
    pub id: String,
    pub task_id: Option<String>,
    pub parent_id: Option<String>,
    pub agent_type: String,
    pub tier: String,
    pub model: String,
    pub state: String,
    pub calls: i64,
    pub reserved_usd: f64,
    /// Messages ever stored, including ones hidden by compaction.
    pub stored_messages: i64,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentPrefix {
    pub system: String,
    pub tools: Vec<ToolSpec>,
}
#[derive(Debug, Clone)]
pub struct AgentSnapshot {
    pub prefix: Option<AgentPrefix>,
    pub messages: Vec<AgentMessage>,
    pub calls: u32,
    pub reserved_usd: f64,
    pub output_tokens: u64,
}
fn invalid(message: &str) -> StoreError {
    StoreError::Corrupt(message.into())
}

/// Sanitize string values and object keys without diagnostic-log truncation. This is
/// also used by the broker before request assembly so disk and provider see identical data.
pub fn sanitize<T: Serialize + DeserializeOwned>(input: &T) -> Result<T, StoreError> {
    let mut value = serde_json::to_value(input)?;
    if serde_json::to_vec(&value)?.len() > MAX_TRANSCRIPT_BYTES {
        return Err(invalid("transcript payload exceeds byte cap"));
    }
    fn walk(value: &mut Value) -> Result<(), StoreError> {
        match value {
            Value::String(s) => *s = harness_core::redaction::redact_sensitive(s),
            Value::Array(a) => {
                for v in a {
                    walk(v)?;
                }
            }
            Value::Object(o) => {
                let old = std::mem::take(o);
                for (key, mut v) in old {
                    if v.is_string()
                        && matches!(
                            key.to_ascii_lowercase().as_str(),
                            "api_key" | "authorization" | "password" | "secret" | "token"
                        )
                    {
                        v = Value::String("[REDACTED]".into());
                    } else {
                        walk(&mut v)?;
                    }
                    if o.insert(harness_core::redaction::redact_sensitive(&key), v)
                        .is_some()
                    {
                        return Err(invalid("redaction produced duplicate object keys"));
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
    walk(&mut value)?;
    Ok(serde_json::from_value(value)?)
}

async fn load_messages(
    tx: &mut Transaction<'_, Sqlite>,
    id: &str,
) -> Result<(Vec<AgentMessage>, Vec<i64>), StoreError> {
    let compact = sqlx::query("SELECT summary_end_seq,visible_sequences_json FROM compactions WHERE agent_id=? ORDER BY summary_seq DESC LIMIT 1").bind(id).fetch_optional(&mut **tx).await?;
    let (mut visible, after) = if let Some(row) = compact {
        (
            serde_json::from_str::<Vec<i64>>(row.try_get("visible_sequences_json")?)?,
            row.try_get::<i64, _>("summary_end_seq")?,
        )
    } else {
        (Vec::new(), -1)
    };
    let rows = sqlx::query(
        "SELECT seq,role,json FROM transcript_blocks WHERE agent_id=? AND (seq>? OR seq IN (SELECT value FROM json_each(?))) ORDER BY seq,block_index",
    )
    .bind(id)
    .bind(after)
    .bind(serde_json::to_string(&visible)?)
    .fetch_all(&mut **tx)
    .await?;
    let mut by_seq = std::collections::BTreeMap::<i64, AgentMessage>::new();
    for row in rows {
        let seq: i64 = row.try_get("seq")?;
        if seq <= after && !visible.contains(&seq) {
            continue;
        }
        let role = match row.try_get::<&str, _>("role")? {
            "user" => Role::User,
            "assistant" => Role::Assistant,
            _ => return Err(invalid("invalid stored role")),
        };
        by_seq
            .entry(seq)
            .or_insert_with(|| AgentMessage {
                role,
                content: vec![],
            })
            .content
            .push(serde_json::from_str(row.try_get("json")?)?);
    }
    visible.extend(by_seq.keys().copied().filter(|s| *s > after));
    let messages: Vec<_> = visible
        .iter()
        .map(|s| {
            by_seq
                .remove(s)
                .ok_or_else(|| invalid("compaction references missing message"))
        })
        .collect::<Result<_, _>>()?;
    validate_transcript(&messages).map_err(|_| invalid("invalid stored transcript"))?;
    Ok((messages, visible))
}
async fn insert_messages(
    tx: &mut Transaction<'_, Sqlite>,
    id: &str,
    start: i64,
    messages: &[AgentMessage],
) -> Result<(), StoreError> {
    for (offset, message) in messages.iter().enumerate() {
        let role = if message.role == Role::User {
            "user"
        } else {
            "assistant"
        };
        for (index, block) in message.content.iter().enumerate() {
            let kind = match block {
                ContentBlock::Text { .. } => "text",
                ContentBlock::ToolUse { .. } => "tool_use",
                ContentBlock::ToolResult { .. } => "tool_result",
                ContentBlock::ServerTool { .. } => "server_tool",
            };
            let json = serde_json::to_string(block)?;
            sqlx::query("INSERT INTO transcript_blocks(agent_id,seq,block_index,role,kind,json,bytes) VALUES(?,?,?,?,?,?,?)").bind(id).bind(start + offset as i64).bind(index as i64).bind(role).bind(kind).bind(&json).bind(json.len() as i64).execute(&mut **tx).await?;
        }
    }
    Ok(())
}

impl Store {
    pub async fn ensure_agent(&self, agent: &AgentRecord<'_>) -> Result<(), StoreError> {
        if [
            agent.id,
            agent.run_id,
            agent.agent_type,
            agent.tier,
            agent.model,
        ]
        .iter()
        .any(|s| s.is_empty() || s.len() > 1024)
        {
            return Err(invalid("invalid agent identity"));
        }
        let mut tx = self.pool().begin().await?;
        sqlx::query("INSERT INTO agents(id,run_id,task_id,parent_id,type,tier,model) VALUES(?,?,?,?,?,?,?) ON CONFLICT(id) DO NOTHING").bind(agent.id).bind(agent.run_id).bind(agent.task_id).bind(agent.parent_id).bind(agent.agent_type).bind(agent.tier).bind(agent.model).execute(&mut *tx).await?;
        let row =
            sqlx::query("SELECT run_id,task_id,parent_id,type,tier,model FROM agents WHERE id=?")
                .bind(agent.id)
                .fetch_one(&mut *tx)
                .await?;
        if row.try_get::<&str, _>("run_id")? != agent.run_id
            || row.try_get::<Option<&str>, _>("task_id")? != agent.task_id
            || row.try_get::<Option<&str>, _>("parent_id")? != agent.parent_id
            || row.try_get::<&str, _>("type")? != agent.agent_type
            || row.try_get::<&str, _>("tier")? != agent.tier
            || row.try_get::<&str, _>("model")? != agent.model
        {
            return Err(invalid("agent identity cannot change"));
        }
        tx.commit().await?;
        Ok(())
    }

    pub async fn pin_agent_prefix(&self, id: &str, prefix: &AgentPrefix) -> Result<(), StoreError> {
        let prefix = sanitize(prefix)?;
        validate_system(&prefix.system).map_err(|_| invalid("invalid agent system"))?;
        validate_tools(&prefix.tools).map_err(|_| invalid("invalid agent tools"))?;
        let json = serde_json::to_string(&prefix)?;
        let mut tx = self.pool().begin().await?;
        sqlx::query("UPDATE agents SET prefix_json=? WHERE id=? AND prefix_json IS NULL")
            .bind(&json)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        let current: Option<String> =
            sqlx::query_scalar("SELECT prefix_json FROM agents WHERE id=?")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?
                .flatten();
        if current.as_deref() != Some(json.as_str()) {
            return Err(invalid("agent prefix is missing or changed"));
        }
        tx.commit().await?;
        Ok(())
    }

    /// Agents of a run (task agents and subagents), oldest first, for inspection.
    pub async fn list_run_agents(&self, run_id: &str) -> Result<Vec<AgentSummary>, StoreError> {
        let rows = sqlx::query(
            "SELECT id,task_id,parent_id,type,tier,model,state,calls,reserved_usd,next_seq FROM agents WHERE run_id=? ORDER BY rowid",
        )
        .bind(run_id)
        .fetch_all(self.pool())
        .await?;
        rows.iter()
            .map(|row| {
                Ok(AgentSummary {
                    id: row.try_get("id")?,
                    task_id: row.try_get("task_id")?,
                    parent_id: row.try_get("parent_id")?,
                    agent_type: row.try_get("type")?,
                    tier: row.try_get("tier")?,
                    model: row.try_get("model")?,
                    state: row.try_get("state")?,
                    calls: row.try_get("calls")?,
                    reserved_usd: row.try_get("reserved_usd")?,
                    stored_messages: row.try_get("next_seq")?,
                })
            })
            .collect()
    }

    pub async fn load_agent(&self, id: &str) -> Result<AgentSnapshot, StoreError> {
        let mut tx = self.pool().begin().await?;
        let row = sqlx::query(
            "SELECT prefix_json,calls,reserved_usd,output_tokens FROM agents WHERE id=?",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(StoreError::NotFound("agent"))?;
        let snapshot = AgentSnapshot {
            prefix: row
                .try_get::<Option<&str>, _>("prefix_json")?
                .map(serde_json::from_str)
                .transpose()?,
            messages: load_messages(&mut tx, id).await?.0,
            calls: u32::try_from(row.try_get::<i64, _>("calls")?)
                .map_err(|_| invalid("invalid stored call count"))?,
            reserved_usd: row.try_get("reserved_usd")?,
            output_tokens: u64::try_from(row.try_get::<i64, _>("output_tokens")?)
                .map_err(|_| invalid("invalid stored output usage"))?,
        };
        tx.commit().await?;
        Ok(snapshot)
    }
    /// Expected sequence is the visible message count. A repeat of exactly the same
    /// already-appended delta is idempotent; stale/different deltas fail closed.
    pub async fn append_blocks(
        &self,
        id: &str,
        expected: usize,
        messages: &[AgentMessage],
    ) -> Result<usize, StoreError> {
        let messages = sanitize(&messages.to_vec())?;
        let mut tx = self.pool().begin().await?;
        let next: i64 =
            sqlx::query_scalar("UPDATE agents SET next_seq=next_seq WHERE id=? RETURNING next_seq")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or(StoreError::NotFound("agent"))?;
        let (mut current, _) = load_messages(&mut tx, id).await?;
        if expected < current.len()
            && current.len() == expected + messages.len()
            && current[expected..] == messages[..]
        {
            return Ok(current.len());
        }
        if expected != current.len() {
            return Err(invalid("transcript out of sync"));
        }
        current.extend(messages.clone());
        validate_transcript(&current).map_err(|_| invalid("invalid transcript append"))?;
        if serde_json::to_vec(&current)?.len() > MAX_TRANSCRIPT_BYTES {
            return Err(invalid("transcript exceeds byte cap"));
        }
        insert_messages(&mut tx, id, next, &messages).await?;
        sqlx::query("UPDATE agents SET next_seq=? WHERE id=?")
            .bind(next + messages.len() as i64)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(current.len())
    }
    pub async fn transcript_tokens_estimate(&self, id: &str) -> Result<u64, StoreError> {
        let snapshot = self.load_agent(id).await?;
        let bytes = serde_json::to_vec(&snapshot.messages)?.len()
            + serde_json::to_vec(&snapshot.prefix)?.len();
        Ok((bytes as u64).div_ceil(3))
    }
    /// Persist worst-case usage before dispatch. Interrupted calls retain the full
    /// reservation, so restoring a broker never forgets estimated spend.
    pub async fn reserve_agent_call(
        &self,
        id: &str,
        dollars: f64,
        output: u32,
    ) -> Result<(), StoreError> {
        if !dollars.is_finite() || dollars < 0.0 {
            return Err(invalid("invalid agent reservation"));
        }
        let result = sqlx::query("UPDATE agents SET calls=calls+1,reserved_usd=reserved_usd+?,output_tokens=output_tokens+? WHERE id=?").bind(dollars).bind(i64::from(output)).bind(id).execute(self.pool()).await?;
        if result.rows_affected() != 1 {
            return Err(StoreError::NotFound("agent"));
        }
        Ok(())
    }
    pub async fn settle_agent_call(
        &self,
        id: &str,
        reserved: f64,
        actual: Option<f64>,
        output_cap: u32,
        output: Option<u64>,
    ) -> Result<(), StoreError> {
        let actual = actual.unwrap_or(reserved);
        let output = output.unwrap_or(u64::from(output_cap));
        if !reserved.is_finite()
            || reserved < 0.0
            || !actual.is_finite()
            || actual < 0.0
            || output > u64::from(output_cap)
        {
            return Err(invalid("invalid agent settlement"));
        }
        let result = sqlx::query("UPDATE agents SET reserved_usd=MAX(0,reserved_usd-?+?),output_tokens=output_tokens-?+? WHERE id=? AND reserved_usd>=? AND output_tokens>=?").bind(reserved).bind(actual).bind(i64::from(output_cap)).bind(output as i64).bind(id).bind(reserved).bind(i64::from(output_cap)).execute(self.pool()).await?;
        if result.rows_affected() != 1 {
            return Err(invalid("agent reservation missing"));
        }
        Ok(())
    }
    /// Summary must form a valid transcript together with the retained tail. Keep
    /// complete user/assistant pairs; a summary pair avoids adjacent user roles.
    pub async fn compact_transcript(
        &self,
        id: &str,
        keep_last: usize,
        summary: &[AgentMessage],
    ) -> Result<(), StoreError> {
        let summary = sanitize(&summary.to_vec())?;
        if summary.is_empty() {
            return Err(invalid("empty compaction summary"));
        }
        let mut tx = self.pool().begin().await?;
        let next: i64 =
            sqlx::query_scalar("UPDATE agents SET next_seq=next_seq WHERE id=? RETURNING next_seq")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or(StoreError::NotFound("agent"))?;
        let (messages, sequences) = load_messages(&mut tx, id).await?;
        if keep_last >= messages.len() {
            return Err(invalid("compaction must hide old messages"));
        }
        let mut visible: Vec<i64> = (next..next + summary.len() as i64).collect();
        visible.extend_from_slice(&sequences[sequences.len() - keep_last..]);
        let candidate: Vec<_> = summary
            .iter()
            .chain(&messages[messages.len() - keep_last..])
            .cloned()
            .collect();
        validate_transcript(&candidate).map_err(|_| invalid("invalid compacted transcript"))?;
        if serde_json::to_vec(&candidate)?.len() > MAX_TRANSCRIPT_BYTES {
            return Err(invalid("compacted transcript exceeds byte cap"));
        }
        insert_messages(&mut tx, id, next, &summary).await?;
        let end = next + summary.len() as i64 - 1;
        sqlx::query("INSERT INTO compactions(agent_id,upto_seq,summary_seq,summary_end_seq,visible_sequences_json) VALUES(?,?,?,?,?)").bind(id).bind(next-1).bind(next).bind(end).bind(serde_json::to_string(&visible)?).execute(&mut *tx).await?;
        sqlx::query("UPDATE agents SET next_seq=? WHERE id=?")
            .bind(end + 1)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }
}
