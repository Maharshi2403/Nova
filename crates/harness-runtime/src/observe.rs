//! Agent observability for chat front ends: one typed event stream covering the lead
//! agent and every subagent, so a terminal dashboard (or `--output-format stream-json`)
//! can show each agent's identity, current activity, usage and outcome.
//!
//! Events are reports only. They never grant anything and nothing reads them back.

use serde::Serialize;

/// The lead (team) agent's id in [`AgentEvent`]s.
pub const LEAD: &str = "lead";

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum AgentEvent {
    /// A subagent was created; it may still wait for a free slot.
    Spawned {
        id: String,
        parent: String,
        agent_type: String,
        tier: String,
        model: String,
        description: String,
        /// Whether it may edit files.
        writes: bool,
        /// Its own git worktree, when it edits in parallel with others.
        worktree: Option<String>,
    },
    /// It got a slot and its worker is starting.
    Running { id: String },
    /// A model turn is starting.
    Turn { id: String },
    /// What it said in the turn that just ended (its reasoning before tools, or answer).
    Said { id: String, text: String },
    /// A tool call is running.
    Tool {
        id: String,
        tool: String,
        summary: String,
    },
    /// The call ended.
    ToolDone {
        id: String,
        ok: bool,
        summary: String,
    },
    /// Running totals after a model turn.
    Usage {
        id: String,
        turns: u32,
        output_tokens: u64,
        est_usd: f64,
        /// Estimated tokens in its context and its model's context window.
        context_tokens: u64,
        context_window: u64,
    },
    /// It ended.
    Finished {
        id: String,
        ok: bool,
        summary: String,
    },
    /// Its worktree changes were merged into the checkout (or kept on a branch).
    Merged {
        id: String,
        ok: bool,
        summary: String,
    },
}

impl AgentEvent {
    pub fn id(&self) -> &str {
        match self {
            Self::Spawned { id, .. }
            | Self::Running { id }
            | Self::Turn { id }
            | Self::Said { id, .. }
            | Self::Tool { id, .. }
            | Self::ToolDone { id, .. }
            | Self::Usage { id, .. }
            | Self::Finished { id, .. }
            | Self::Merged { id, .. } => id,
        }
    }
}

/// Usage event for an agent's live broker.
pub fn usage(id: &str, live: &crate::live::LiveBroker) -> AgentEvent {
    let (est_usd, output_tokens) = live.spent();
    let (context_tokens, context_window) = live.context_usage();
    AgentEvent::Usage {
        id: id.to_owned(),
        turns: live.turns(),
        output_tokens,
        est_usd,
        context_tokens,
        context_window,
    }
}

/// The text of the last assistant message, if the transcript ends with one.
pub fn last_said(live: &crate::live::LiveBroker) -> Option<String> {
    let message = live.transcript().last()?;
    if message.role != harness_core::agent::Role::Assistant {
        return None;
    }
    let text: Vec<&str> = message
        .content
        .iter()
        .filter_map(|block| match block {
            harness_core::agent::ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    let text = text.join("\n");
    let text = text.trim();
    (!text.is_empty()).then(|| text.chars().take(2000).collect())
}
