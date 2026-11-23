//! Agent-turn contract (CC-01): native tool-use conversations.
//!
//! Mirrors `schemas/agent-turn.schema.json` and `harness_ai.agent_types`. A worker
//! sends a [`TurnRequest`] as the arguments of the brokered `model.turn` tool; Rust owns
//! the transcript, validates every message with [`validate_transcript`], calls the
//! provider adapter with a [`ProviderTurnRequest`] and returns a [`TurnResult`].
//!
//! Transport is the existing `tool_request`/`tool_response` envelope, so protocol 1.0
//! workers that never call `model.turn` are unaffected.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Largest single text or tool-result block (about 128k tokens of ASCII).
pub const MAX_BLOCK_BYTES: usize = 512 * 1024;
pub const MAX_BLOCKS_PER_MESSAGE: usize = 64;
pub const MAX_TOOLS: usize = 64;
pub const MAX_ID_BYTES: usize = 128;
pub const MAX_NAME_BYTES: usize = 64;
pub const MAX_DESCRIPTION_BYTES: usize = 16 * 1024;
pub const MAX_SYSTEM_BYTES: usize = 128 * 1024;
/// Serialized tool input, per call.
pub const MAX_INPUT_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ContentBlock {
    Text {
        text: String,
    },
    ToolUse {
        id: String,
        name: String,
        input: Map<String, Value>,
        /// Opaque provider token that must be sent back with this call (Gemini).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thought_signature: Option<String>,
    },
    ToolResult {
        tool_use_id: String,
        content: String,
        #[serde(default)]
        is_error: bool,
    },
    /// A block a provider ran itself (Anthropic `server_tool_use` and
    /// `web_search_tool_result`). Kept opaque and replayed unchanged; only assistants
    /// produce it (F-04a).
    ServerTool {
        block: Map<String, Value>,
    },
}

/// Provider block types that may travel as [`ContentBlock::ServerTool`].
pub const SERVER_BLOCK_TYPES: [&str; 2] = ["server_tool_use", "web_search_tool_result"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    User,
    Assistant,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentMessage {
    pub role: Role,
    pub content: Vec<ContentBlock>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub input_schema: Map<String, Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    ToolUse,
    EndTurn,
    MaxTokens,
    Refusal,
    PauseTurn,
}

/// Observed counts; `None` means unknown, never zero.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TurnUsage {
    #[serde(default)]
    pub input_tokens: Option<u64>,
    #[serde(default)]
    pub output_tokens: Option<u64>,
    #[serde(default)]
    pub cached_input_tokens: Option<u64>,
    #[serde(default)]
    pub cache_creation_input_tokens: Option<u64>,
    /// Searches and other tool calls the provider ran (billed per request).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_tool_requests: Option<u64>,
}

/// Worker -> Rust, as the arguments of `model.turn`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TurnRequest {
    pub model_id: String,
    /// Number of transcript messages the worker believes exist before `append`.
    /// Makes retries idempotent: a retried request does not append twice.
    pub expect_seq: u32,
    pub append: Vec<AgentMessage>,
    /// Required on the first turn; afterwards optional and must be unchanged.
    #[serde(default)]
    pub system: Option<String>,
    #[serde(default)]
    pub tools: Option<Vec<ToolSpec>>,
    pub max_output_tokens: u32,
    pub timeout_seconds: f64,
    pub retry_attempt: u32,
}

/// Rust -> worker, as the result of `model.turn`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TurnResult {
    pub content: Vec<ContentBlock>,
    pub stop_reason: StopReason,
    pub usage: TurnUsage,
    /// Transcript length after the assistant message was appended.
    pub seq: u32,
}

/// Rust -> provider adapter subprocess (`model.turn` request).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderTurnRequest {
    pub model_id: String,
    pub system: String,
    pub tools: Vec<ToolSpec>,
    pub messages: Vec<AgentMessage>,
    pub max_output_tokens: u32,
    pub timeout_seconds: f64,
}

/// Provider adapter subprocess -> Rust.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderTurnResult {
    pub content: Vec<ContentBlock>,
    pub stop_reason: StopReason,
    pub usage: TurnUsage,
    pub provider: String,
    pub model_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContractError {
    FirstNotUser,
    RolesNotAlternating(usize),
    BlockCount(usize),
    Block(usize, &'static str),
    DuplicateToolUse(usize),
    UnmatchedToolResult(usize),
    UnansweredToolUse(usize),
    Tool(&'static str),
    System,
}

impl std::fmt::Display for ContractError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::FirstNotUser => write!(f, "transcript must start with a user message"),
            Self::RolesNotAlternating(i) => {
                write!(f, "message {i} has the same role as the previous message")
            }
            Self::BlockCount(i) => write!(
                f,
                "message {i} has no content or more than {MAX_BLOCKS_PER_MESSAGE} blocks"
            ),
            Self::Block(i, why) => write!(f, "message {i}: {why}"),
            Self::DuplicateToolUse(i) => write!(f, "message {i}: tool_use id is not unique"),
            Self::UnmatchedToolResult(i) => write!(
                f,
                "message {i}: tool_result does not answer a tool_use from the previous message"
            ),
            Self::UnansweredToolUse(i) => write!(
                f,
                "message {i}: tool_use calls were not all answered by the next message"
            ),
            Self::Tool(why) => write!(f, "invalid tool specification: {why}"),
            Self::System => write!(f, "system prompt is empty or too large"),
        }
    }
}

impl std::error::Error for ContractError {}

/// Provider tool-name rule (Anthropic and OpenAI): `^[A-Za-z0-9_-]{1,64}$`.
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME_BYTES
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_ID_BYTES
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn check_block(index: usize, role: Role, block: &ContentBlock) -> Result<(), ContractError> {
    let fail = |why| Err(ContractError::Block(index, why));
    match (role, block) {
        (_, ContentBlock::Text { text }) => {
            if text.len() > MAX_BLOCK_BYTES {
                return fail("text block too large");
            }
        }
        (
            Role::Assistant,
            ContentBlock::ToolUse {
                id, name, input, ..
            },
        ) => {
            if !valid_id(id) {
                return fail("invalid tool_use id");
            }
            if !valid_name(name) {
                return fail("invalid tool name");
            }
            if serde_json::to_vec(input).map_or(true, |v| v.len() > MAX_INPUT_BYTES) {
                return fail("tool input too large");
            }
        }
        (
            Role::User,
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                ..
            },
        ) => {
            if !valid_id(tool_use_id) {
                return fail("invalid tool_use_id");
            }
            if content.len() > MAX_BLOCK_BYTES {
                return fail("tool_result too large");
            }
        }
        (Role::Assistant, ContentBlock::ServerTool { block }) => {
            let kind = block.get("type").and_then(Value::as_str).unwrap_or("");
            if !SERVER_BLOCK_TYPES.contains(&kind) {
                return fail("unknown server tool block");
            }
            if serde_json::to_vec(block).map_or(true, |v| v.len() > MAX_BLOCK_BYTES) {
                return fail("server tool block too large");
            }
        }
        (Role::User, ContentBlock::ServerTool { .. }) => {
            return fail("user cannot send server tool blocks");
        }
        (Role::User, ContentBlock::ToolUse { .. }) => return fail("user cannot send tool_use"),
        (Role::Assistant, ContentBlock::ToolResult { .. }) => {
            return fail("assistant cannot send tool_result");
        }
    }
    Ok(())
}

fn tool_use_ids(message: &AgentMessage) -> Vec<&str> {
    message
        .content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::ToolUse { id, .. } => Some(id.as_str()),
            _ => None,
        })
        .collect()
}

/// Structural rules shared with the providers: alternating roles starting with the
/// user, bounded blocks, unique tool_use ids, and every tool_use answered exactly by
/// tool_result blocks in the following user message. A trailing assistant message with
/// unanswered tool_use calls is allowed (the worker is about to answer it).
pub fn validate_transcript(messages: &[AgentMessage]) -> Result<(), ContractError> {
    let mut seen_ids: HashSet<&str> = HashSet::new();
    for (index, message) in messages.iter().enumerate() {
        if index == 0 && message.role != Role::User {
            return Err(ContractError::FirstNotUser);
        }
        if index > 0 && messages[index - 1].role == message.role {
            return Err(ContractError::RolesNotAlternating(index));
        }
        if message.content.is_empty() || message.content.len() > MAX_BLOCKS_PER_MESSAGE {
            return Err(ContractError::BlockCount(index));
        }
        for block in &message.content {
            check_block(index, message.role, block)?;
        }
        if message.role == Role::Assistant {
            for id in tool_use_ids(message) {
                if !seen_ids.insert(id) {
                    return Err(ContractError::DuplicateToolUse(index));
                }
            }
            continue;
        }
        // User message: its tool_results must answer exactly the previous assistant's calls.
        let asked: Vec<&str> = if index > 0 {
            tool_use_ids(&messages[index - 1])
        } else {
            Vec::new()
        };
        let mut answered: Vec<&str> = Vec::new();
        for block in &message.content {
            if let ContentBlock::ToolResult { tool_use_id, .. } = block {
                if !asked.contains(&tool_use_id.as_str())
                    || answered.contains(&tool_use_id.as_str())
                {
                    return Err(ContractError::UnmatchedToolResult(index));
                }
                answered.push(tool_use_id);
            }
        }
        if answered.len() != asked.len() {
            return Err(ContractError::UnansweredToolUse(index - 1));
        }
    }
    Ok(())
}

pub fn validate_tools(tools: &[ToolSpec]) -> Result<(), ContractError> {
    if tools.len() > MAX_TOOLS {
        return Err(ContractError::Tool("too many tools"));
    }
    let mut names = HashSet::new();
    for tool in tools {
        if !valid_name(&tool.name) {
            return Err(ContractError::Tool("invalid tool name"));
        }
        if !names.insert(tool.name.as_str()) {
            return Err(ContractError::Tool("duplicate tool name"));
        }
        if tool.description.is_empty() || tool.description.len() > MAX_DESCRIPTION_BYTES {
            return Err(ContractError::Tool("description empty or too large"));
        }
        if tool.input_schema.get("type").and_then(Value::as_str) != Some("object") {
            return Err(ContractError::Tool("input_schema must be an object schema"));
        }
    }
    Ok(())
}

pub fn validate_system(system: &str) -> Result<(), ContractError> {
    if system.trim().is_empty() || system.len() > MAX_SYSTEM_BYTES {
        return Err(ContractError::System);
    }
    Ok(())
}

/// Assistant output from a provider: one well-formed assistant message whose tool_use
/// blocks only name offered tools, with a stop reason consistent with its content.
pub fn validate_assistant_turn(
    content: &[ContentBlock],
    stop_reason: StopReason,
    tools: &[ToolSpec],
) -> Result<(), ContractError> {
    let message = AgentMessage {
        role: Role::Assistant,
        content: content.to_vec(),
    };
    if content.len() > MAX_BLOCKS_PER_MESSAGE {
        return Err(ContractError::BlockCount(0));
    }
    let mut ids = HashSet::new();
    for block in content {
        check_block(0, Role::Assistant, block)?;
        if let ContentBlock::ToolUse { id, name, .. } = block {
            if !ids.insert(id.as_str()) {
                return Err(ContractError::DuplicateToolUse(0));
            }
            if !tools.iter().any(|t| &t.name == name) {
                return Err(ContractError::Block(
                    0,
                    "tool_use names a tool that was not offered",
                ));
            }
        }
    }
    let calls = !tool_use_ids(&message).is_empty();
    if stop_reason == StopReason::ToolUse && !calls {
        return Err(ContractError::Block(
            0,
            "stop_reason tool_use without tool calls",
        ));
    }
    Ok(())
}
