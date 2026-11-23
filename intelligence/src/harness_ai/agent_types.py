"""Agent-turn contract (CC-01). Mirrors harness_core::agent and agent-turn.schema.json.

Workers send TurnRequest as the arguments of the brokered `model.turn` tool. Rust owns
the transcript and re-validates everything; these checks fail fast on the Python side.
"""

from __future__ import annotations

import json
import re
from typing import Annotated, Any, Literal

from pydantic import BaseModel, ConfigDict, Field

MAX_BLOCK_BYTES = 512 * 1024
MAX_BLOCKS_PER_MESSAGE = 64
MAX_TOOLS = 64
MAX_DESCRIPTION_BYTES = 16 * 1024
MAX_SYSTEM_BYTES = 128 * 1024
MAX_INPUT_BYTES = 1024 * 1024

_NAME = re.compile(r"^[A-Za-z0-9_-]{1,64}$")
_ID = re.compile(r"^[A-Za-z0-9_-]{1,128}$")

StopReason = Literal["tool_use", "end_turn", "max_tokens", "refusal", "pause_turn"]


class ContractError(ValueError):
    """A message, tool list or transcript violates the agent-turn contract."""


class _Strict(BaseModel):
    model_config = ConfigDict(extra="forbid")


class TextBlock(_Strict):
    type: Literal["text"] = "text"
    text: str


class ToolUseBlock(_Strict):
    type: Literal["tool_use"] = "tool_use"
    id: str
    name: str
    input: dict[str, Any]
    thought_signature: str | None = None  # opaque; replayed to the provider (Gemini)


class ToolResultBlock(_Strict):
    type: Literal["tool_result"] = "tool_result"
    tool_use_id: str
    content: str
    is_error: bool = False


class ServerToolBlock(_Strict):
    """A block the provider ran itself (Anthropic web search); replayed unchanged."""

    type: Literal["server_tool"] = "server_tool"
    block: dict[str, Any]


ContentBlock = Annotated[
    TextBlock | ToolUseBlock | ToolResultBlock | ServerToolBlock, Field(discriminator="type")
]
SERVER_BLOCK_TYPES = ("server_tool_use", "web_search_tool_result")
NATIVE_SEARCH_MARKER = "x-nova-native"
NATIVE_SEARCH_TOOL = "web_search_20250305"
NATIVE_SEARCH_MAX_USES = 5


class AgentMessage(_Strict):
    role: Literal["user", "assistant"]
    content: list[ContentBlock]


class ToolSpec(_Strict):
    name: str
    description: str
    input_schema: dict[str, Any]


class TurnUsage(_Strict):
    input_tokens: int | None = Field(default=None, ge=0)
    output_tokens: int | None = Field(default=None, ge=0)
    cached_input_tokens: int | None = Field(default=None, ge=0)
    cache_creation_input_tokens: int | None = Field(default=None, ge=0)
    server_tool_requests: int | None = Field(default=None, ge=0)


class TurnRequest(_Strict):
    model_id: str = Field(min_length=1)
    expect_seq: int = Field(ge=0)
    append: list[AgentMessage]
    system: str | None = None
    tools: list[ToolSpec] | None = None
    max_output_tokens: int = Field(ge=1)
    timeout_seconds: float = Field(gt=0)
    retry_attempt: int = Field(ge=1, le=3)


class TurnResult(_Strict):
    content: list[ContentBlock]
    stop_reason: StopReason
    usage: TurnUsage
    seq: int = Field(ge=0)


class ProviderTurnRequest(_Strict):
    model_id: str
    system: str
    tools: list[ToolSpec]
    messages: list[AgentMessage]
    max_output_tokens: int = Field(ge=1)
    timeout_seconds: float = Field(gt=0)


class ProviderTurnResult(_Strict):
    content: list[ContentBlock]
    stop_reason: StopReason
    usage: TurnUsage
    provider: str
    model_id: str


def _check_block(
    index: int, role: str, block: TextBlock | ToolUseBlock | ToolResultBlock | ServerToolBlock
) -> None:
    def fail(why: str) -> ContractError:
        return ContractError(f"message {index}: {why}")

    if isinstance(block, TextBlock):
        if len(block.text.encode()) > MAX_BLOCK_BYTES:
            raise fail("text block too large")
    elif isinstance(block, ToolUseBlock):
        if role != "assistant":
            raise fail("user cannot send tool_use")
        if not _ID.match(block.id):
            raise fail("invalid tool_use id")
        if not _NAME.match(block.name):
            raise fail("invalid tool name")
        if len(json.dumps(block.input).encode()) > MAX_INPUT_BYTES:
            raise fail("tool input too large")
    elif isinstance(block, ServerToolBlock):
        if role != "assistant":
            raise fail("user cannot send server tool blocks")
        if block.block.get("type") not in SERVER_BLOCK_TYPES:
            raise fail("unknown server tool block")
        if len(json.dumps(block.block).encode()) > MAX_BLOCK_BYTES:
            raise fail("server tool block too large")
    else:
        if role != "user":
            raise fail("assistant cannot send tool_result")
        if not _ID.match(block.tool_use_id):
            raise fail("invalid tool_use_id")
        if len(block.content.encode()) > MAX_BLOCK_BYTES:
            raise fail("tool_result too large")


def _tool_use_ids(message: AgentMessage) -> list[str]:
    return [b.id for b in message.content if isinstance(b, ToolUseBlock)]


def validate_transcript(messages: list[AgentMessage]) -> None:
    """Same rules as harness_core::agent::validate_transcript."""
    seen: set[str] = set()
    for index, message in enumerate(messages):
        if index == 0 and message.role != "user":
            raise ContractError("transcript must start with a user message")
        if index > 0 and messages[index - 1].role == message.role:
            raise ContractError(f"message {index} has the same role as the previous message")
        if not message.content or len(message.content) > MAX_BLOCKS_PER_MESSAGE:
            raise ContractError(f"message {index} has no content or too many blocks")
        for block in message.content:
            _check_block(index, message.role, block)
        if message.role == "assistant":
            for ident in _tool_use_ids(message):
                if ident in seen:
                    raise ContractError(f"message {index}: tool_use id is not unique")
                seen.add(ident)
            continue
        asked = _tool_use_ids(messages[index - 1]) if index > 0 else []
        answered: list[str] = []
        for block in message.content:
            if isinstance(block, ToolResultBlock):
                if block.tool_use_id not in asked or block.tool_use_id in answered:
                    raise ContractError(
                        f"message {index}: tool_result does not answer a previous tool_use"
                    )
                answered.append(block.tool_use_id)
        if len(answered) != len(asked):
            raise ContractError(f"message {index - 1}: tool_use calls were not all answered")


def validate_tools(tools: list[ToolSpec]) -> None:
    if len(tools) > MAX_TOOLS:
        raise ContractError("too many tools")
    names: set[str] = set()
    for tool in tools:
        if not _NAME.match(tool.name):
            raise ContractError("invalid tool name")
        if tool.name in names:
            raise ContractError("duplicate tool name")
        names.add(tool.name)
        if not tool.description or len(tool.description.encode()) > MAX_DESCRIPTION_BYTES:
            raise ContractError("tool description empty or too large")
        if tool.input_schema.get("type") != "object":
            raise ContractError("input_schema must be an object schema")


def validate_system(system: str) -> None:
    if not system.strip() or len(system.encode()) > MAX_SYSTEM_BYTES:
        raise ContractError("system prompt is empty or too large")


def validate_assistant_turn(
    content: list[ContentBlock], stop_reason: StopReason, tools: list[ToolSpec]
) -> None:
    if len(content) > MAX_BLOCKS_PER_MESSAGE:
        raise ContractError("assistant message has too many blocks")
    offered = {t.name for t in tools}
    ids: set[str] = set()
    for block in content:
        _check_block(0, "assistant", block)
        if isinstance(block, ToolUseBlock):
            if block.id in ids:
                raise ContractError("tool_use id is not unique")
            ids.add(block.id)
            if block.name not in offered:
                raise ContractError("tool_use names a tool that was not offered")
    if stop_reason == "tool_use" and not ids:
        raise ContractError("stop_reason tool_use without tool calls")
