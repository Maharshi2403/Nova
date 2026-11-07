//! Supervises one assignment on a handshaken worker: heartbeat/idle timeout, an overall
//! deadline, cooperative cancellation, and separate limits on worker messages and model turns.
//!
//! The worker is read one frame at a time, so a flooding worker is throttled by the OS pipe
//! instead of growing a queue; the message cap and progress cadence end floods.

use std::time::{Duration, Instant};

use harness_core::messages::{
    AssignmentSession, Completed, Failed, SessionError, StartTask, ToolRequest, ToolResponse,
    WorkerMessage,
};
use harness_core::protocol::{Envelope, MessageKind, ProtocolVersion};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tokio::sync::watch;
use uuid::Uuid;

use crate::worker::{Worker, WorkerError};

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Longest silence tolerated between any two worker frames (heartbeats count).
    pub idle_timeout: Duration,
    /// Wall-clock budget for the whole assignment.
    pub deadline: Duration,
    /// Non-progress frames accepted from the worker before the attempt is aborted.
    pub max_messages: u32,
}

#[derive(Debug)]
pub enum Outcome {
    Completed(Completed),
    Failed(Failed),
}

/// Progress/heartbeat frames tolerated at once on top of the 2-per-second average.
const PROGRESS_BURST: u64 = 8;

#[derive(Debug, thiserror::Error)]
pub enum SuperviseError {
    #[error("worker sent nothing for {0:?}")]
    IdleTimeout(Duration),
    #[error("assignment exceeded its {0:?} deadline")]
    DeadlineExceeded(Duration),
    #[error("worker sent more than {0} messages")]
    MessageFlood(u32),
    #[error("worker sent progress or heartbeats faster than 2 per second")]
    ProgressFlood,
    #[error("assignment budget exceeded: {0}")]
    BudgetExceeded(&'static str),
    #[error("assignment cancelled")]
    Cancelled,
    #[error("worker closed its stdout before finishing")]
    ClosedEarly,
    #[error("protocol violation: {0}")]
    Protocol(String),
    #[error(transparent)]
    Session(#[from] SessionError),
    #[error(transparent)]
    Worker(WorkerError),
}

/// Executes brokered tool requests on behalf of a worker.
#[allow(async_fn_in_trait)]
pub trait ToolBroker {
    async fn handle(&mut self, request: &ToolRequest) -> ToolResponse;
    /// Persist each per-call usage frame before processing subsequent worker output.
    async fn record_usage(
        &mut self,
        _message_id: Uuid,
        _usage: &harness_core::messages::Usage,
    ) -> Result<(), String> {
        Ok(())
    }
}

fn now() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .expect("RFC 3339 formatting of the current time cannot fail")
}

fn cancel_envelope() -> Envelope {
    Envelope {
        protocol_version: ProtocolVersion::V1_0,
        kind: MessageKind::Cancel,
        message_id: Uuid::new_v4(),
        correlation_id: None,
        run_id: None,
        task_id: None,
        attempt: None,
        timestamp: now(),
        payload: serde_json::Map::new(),
    }
}

/// Drive the assignment to a terminal message. On any error the worker is killed (except
/// after `Cancelled`, where it has been asked to stop and the caller should `shutdown` it
/// with a grace period). The caller still owns the worker for its exit report.
pub async fn supervise<B: ToolBroker>(
    worker: &mut Worker,
    session: &mut AssignmentSession,
    start: &StartTask,
    limits: Limits,
    broker: &mut B,
    mut cancel: watch::Receiver<bool>,
) -> Result<Outcome, SuperviseError> {
    let result = tokio::time::timeout(
        limits.deadline,
        drive(worker, session, start, limits, broker, &mut cancel),
    )
    .await
    .unwrap_or(Err(SuperviseError::DeadlineExceeded(limits.deadline)));
    if !matches!(result, Ok(_) | Err(SuperviseError::Cancelled)) {
        worker.kill().await;
    }
    result
}

async fn drive<B: ToolBroker>(
    worker: &mut Worker,
    session: &mut AssignmentSession,
    start: &StartTask,
    limits: Limits,
    broker: &mut B,
    cancel: &mut watch::Receiver<bool>,
) -> Result<Outcome, SuperviseError> {
    if start.max_output_tokens == 0
        || start.max_tool_calls == 0
        || start.max_model_turns == Some(0)
        || !start.cost_cap_usd.is_finite()
        || start.cost_cap_usd < 0.0
    {
        return Err(SuperviseError::BudgetExceeded("invalid assignment limits"));
    }
    let mut tool_calls = 0u32;
    let mut model_turns = 0u32;
    let max_model_turns = start.max_model_turns.unwrap_or(start.max_tool_calls);
    let started = Instant::now();
    let mut beats = 0u64;
    let mut output_tokens = 0u64;
    let mut cost = 0.0f64;
    let assignment = session.start_task(start, now());
    worker
        .send(&assignment)
        .await
        .map_err(SuperviseError::Worker)?;
    let mut received = 0u32;
    let mut cancel_open = true;
    loop {
        if *cancel.borrow() {
            return cancelled(worker).await;
        }
        let frame = tokio::select! {
            biased;
            changed = cancel.changed(), if cancel_open => {
                if changed.is_err() { cancel_open = false; }
                if changed.is_ok() && *cancel.borrow() {
                    return cancelled(worker).await;
                }
                continue;
            }
            frame = worker.recv(limits.idle_timeout) => frame,
        };
        let envelope = match frame {
            Ok(Some(e)) => e,
            Ok(None) => return Err(SuperviseError::ClosedEarly),
            Err(WorkerError::Timeout(d)) => return Err(SuperviseError::IdleTimeout(d)),
            Err(WorkerError::Frame(e)) => return Err(SuperviseError::Protocol(e.to_string())),
            Err(e) => return Err(SuperviseError::Worker(e)),
        };
        let message = session.accept(&envelope)?;
        if !matches!(
            message,
            WorkerMessage::Progress(_) | WorkerMessage::Heartbeat
        ) {
            received += 1;
            if received > limits.max_messages {
                return Err(SuperviseError::MessageFlood(limits.max_messages));
            }
        }
        match message {
            WorkerMessage::Progress(_) | WorkerMessage::Heartbeat => {
                // Heartbeats sent while a slow broker call runs queue in the pipe and arrive
                // back to back, so bound the average rate rather than the gap between frames.
                beats += 1;
                let elapsed = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                if beats > PROGRESS_BURST.saturating_add(elapsed / 500) {
                    return Err(SuperviseError::ProgressFlood);
                }
                continue;
            }
            WorkerMessage::Usage(usage) => {
                broker
                    .record_usage(envelope.message_id, &usage)
                    .await
                    .map_err(SuperviseError::Protocol)?;
                output_tokens = output_tokens.saturating_add(usage.output_tokens.unwrap_or(0));
                if let Some(amount) = usage.cost_usd {
                    if !amount.is_finite() || amount < 0.0 {
                        return Err(SuperviseError::BudgetExceeded("invalid reported cost"));
                    }
                    cost += amount;
                }
                if output_tokens > u64::from(start.max_output_tokens) || cost > start.cost_cap_usd {
                    return Err(SuperviseError::BudgetExceeded("reported usage"));
                }
            }
            WorkerMessage::ToolRequest {
                request_id,
                request,
            } => {
                match request.tool.as_str() {
                    "model.authorize" => {
                        if model_turns >= max_model_turns {
                            return Err(SuperviseError::BudgetExceeded("model turns"));
                        }
                    }
                    "model.complete" | "model.turn" | "model.compact" => {
                        if model_turns >= max_model_turns {
                            return Err(SuperviseError::BudgetExceeded("model turns"));
                        }
                        model_turns += 1;
                    }
                    _ => {
                        if tool_calls >= start.max_tool_calls {
                            return Err(SuperviseError::BudgetExceeded("tool calls"));
                        }
                        tool_calls += 1;
                    }
                }
                let response = tokio::select! {
                    response = broker.handle(&request) => response,
                    _ = wait_for_cancel(cancel) => return cancelled(worker).await,
                };
                let reply = session.tool_response(request_id, &response, now())?;
                worker.send(&reply).await.map_err(SuperviseError::Worker)?;
            }
            WorkerMessage::Completed(c) => return Ok(Outcome::Completed(c)),
            WorkerMessage::Failed(f) => return Ok(Outcome::Failed(f)),
        }
    }
}

async fn cancelled(worker: &mut Worker) -> Result<Outcome, SuperviseError> {
    // Best effort: a worker that is already gone just makes this send fail.
    let _ = worker.send(&cancel_envelope()).await;
    Err(SuperviseError::Cancelled)
}

async fn wait_for_cancel(cancel: &mut watch::Receiver<bool>) {
    loop {
        if *cancel.borrow() {
            return;
        }
        if cancel.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}
