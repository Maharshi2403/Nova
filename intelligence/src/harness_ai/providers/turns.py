"""Native tool-use turns (CC-03) for Anthropic Messages, OpenAI Responses and
OpenAI-compatible chat completions.

Pure request builders and response parsers, plus `provider_turn`, which performs one
bounded HTTP call. Rust validates the transcript before the call and the assistant
turn after it; this module translates faithfully and never executes tools.

Shapes follow the providers' public docs:
- https://platform.claude.com/docs/en/agents-and-tools/tool-use/overview
- https://platform.claude.com/docs/en/build-with-claude/prompt-caching
- https://platform.openai.com/docs/guides/function-calling (Responses API)
- https://platform.openai.com/docs/api-reference/chat/create (tools/tool_calls)
"""

from __future__ import annotations

import json
from collections.abc import Callable
from typing import Any, Literal

import httpx

from harness_ai.agent_types import (
    NATIVE_SEARCH_MARKER,
    NATIVE_SEARCH_MAX_USES,
    SERVER_BLOCK_TYPES,
    ContentBlock,
    ProviderTurnRequest,
    ProviderTurnResult,
    ServerToolBlock,
    StopReason,
    TextBlock,
    ToolResultBlock,
    ToolSpec,
    ToolUseBlock,
    TurnUsage,
    validate_assistant_turn,
)
from harness_ai.providers.base import PermanentProviderError
from harness_ai.providers.http_json import request_json
from harness_ai.providers.sse import (
    IDLE_TIMEOUT_SECONDS,
    Event,
    assemble_anthropic,
    assemble_responses,
    request_stream,
    text_delta,
)

Dialect = Literal["anthropic", "openai", "compatible"]
MAX_TURN_RESPONSE_BYTES = 8 * 1024 * 1024
EPHEMERAL = {"type": "ephemeral"}


class InvalidTurnError(PermanentProviderError):
    """The provider's response cannot be expressed as a valid assistant turn."""

    def __init__(self, why: str) -> None:
        super().__init__(f"provider returned an invalid turn: {why}")


# ---------------------------------------------------------------- Anthropic Messages


def _omit_empty_tools(body: dict[str, Any]) -> dict[str, Any]:
    """Providers reject an empty tools array; tool-free calls (compaction) omit it."""
    if not body.get("tools"):
        body.pop("tools", None)
    return body


def _native(tool: ToolSpec) -> str | None:
    """The provider tool type a spec stands for (F-04a native web search), if any."""
    value = tool.input_schema.get(NATIVE_SEARCH_MARKER)
    return value if isinstance(value, str) else None


def _function_tools(tools: list[ToolSpec]) -> list[ToolSpec]:
    return [t for t in tools if _native(t) is None]


def anthropic_body(request: ProviderTurnRequest, *, cache: bool) -> dict[str, Any]:
    system: dict[str, Any] = {"type": "text", "text": request.system}
    if cache:
        # Breakpoint 1: tools + system (stable prefix).
        system["cache_control"] = EPHEMERAL
    messages: list[dict[str, Any]] = []
    for message in request.messages:
        blocks: list[dict[str, Any]] = []
        for block in message.content:
            if isinstance(block, TextBlock):
                blocks.append({"type": "text", "text": block.text})
            elif isinstance(block, ToolUseBlock):
                blocks.append(
                    {"type": "tool_use", "id": block.id, "name": block.name, "input": block.input}
                )
            elif isinstance(block, ServerToolBlock):
                blocks.append(dict(block.block))
            else:
                item: dict[str, Any] = {
                    "type": "tool_result",
                    "tool_use_id": block.tool_use_id,
                    "content": block.content,
                }
                if block.is_error:
                    item["is_error"] = True
                blocks.append(item)
        messages.append({"role": message.role, "content": blocks})
    if cache and messages and messages[-1]["content"][-1].get("type") not in SERVER_BLOCK_TYPES:
        # Breakpoint 2 rolls forward with the conversation so each turn reads the
        # previous turn's cache entry.
        messages[-1]["content"][-1]["cache_control"] = EPHEMERAL
    return _omit_empty_tools(
        {
            "model": request.model_id,
            "max_tokens": request.max_output_tokens,
            "system": [system],
            "tools": [
                {"type": kind, "name": "web_search", "max_uses": NATIVE_SEARCH_MAX_USES}
                if (kind := _native(t))
                else {"name": t.name, "description": t.description, "input_schema": t.input_schema}
                for t in request.tools
            ],
            "messages": messages,
        }
    )


_ANTHROPIC_STOP: dict[str, StopReason] = {
    "end_turn": "end_turn",
    "stop_sequence": "end_turn",
    "tool_use": "tool_use",
    "max_tokens": "max_tokens",
    "model_context_window_exceeded": "max_tokens",
    "refusal": "refusal",
    "pause_turn": "pause_turn",
}


def parse_anthropic(data: dict[str, Any]) -> tuple[list[ContentBlock], StopReason, TurnUsage]:
    raw = data.get("usage") or {}
    cached = raw.get("cache_read_input_tokens") or 0
    created = raw.get("cache_creation_input_tokens") or 0
    base = raw.get("input_tokens")
    server = raw.get("server_tool_use") or {}
    searches = server.get("web_search_requests") if isinstance(server, dict) else None
    usage = TurnUsage(
        input_tokens=None if base is None else base + cached + created,
        output_tokens=raw.get("output_tokens"),
        cached_input_tokens=cached,
        cache_creation_input_tokens=created,
        server_tool_requests=searches if isinstance(searches, int) and searches > 0 else None,
    )
    stop = _ANTHROPIC_STOP.get(str(data.get("stop_reason")))
    if stop is None:
        raise InvalidTurnError("unknown stop_reason")
    content: list[ContentBlock] = []
    for block in data.get("content") or []:
        kind = block.get("type")
        if kind == "text" and block.get("text"):
            content.append(TextBlock(text=block["text"]))
        elif kind == "tool_use":
            if not isinstance(block.get("input"), dict):
                raise InvalidTurnError("tool_use input is not an object")
            content.append(ToolUseBlock(id=block["id"], name=block["name"], input=block["input"]))
        elif kind in SERVER_BLOCK_TYPES:
            # Native web search (F-04a): kept whole so the next request can replay it.
            content.append(ServerToolBlock(block=dict(block)))
        # Thinking blocks are not requested by Nova and are not replayed.
    return content, stop, usage


# ------------------------------------------------------------- OpenAI chat (compatible)


def _chat_call(block: ToolUseBlock) -> dict[str, Any]:
    call: dict[str, Any] = {
        "id": block.id,
        "type": "function",
        "function": {"name": block.name, "arguments": json.dumps(block.input)},
    }
    if block.thought_signature:
        # Gemini 3 rejects a replayed call whose signature is missing.
        call["extra_content"] = {"google": {"thought_signature": block.thought_signature}}
    return call


def _thought_signature(call: dict[str, Any]) -> str | None:
    extra = call.get("extra_content")
    google = extra.get("google") if isinstance(extra, dict) else None
    signature = google.get("thought_signature") if isinstance(google, dict) else None
    return signature if isinstance(signature, str) and len(signature) <= 65536 else None


def chat_body(request: ProviderTurnRequest) -> dict[str, Any]:
    messages: list[dict[str, Any]] = [{"role": "system", "content": request.system}]
    for message in request.messages:
        texts = [b.text for b in message.content if isinstance(b, TextBlock)]
        if message.role == "assistant":
            calls = [_chat_call(b) for b in message.content if isinstance(b, ToolUseBlock)]
            item: dict[str, Any] = {"role": "assistant", "content": "\n".join(texts) or None}
            if calls:
                item["tool_calls"] = calls
            messages.append(item)
            continue
        # Tool results must directly follow the assistant message that requested them.
        for block in message.content:
            if isinstance(block, ToolResultBlock):
                content = ("[error] " if block.is_error else "") + block.content
                messages.append(
                    {"role": "tool", "tool_call_id": block.tool_use_id, "content": content}
                )
        if texts:
            messages.append({"role": "user", "content": "\n".join(texts)})
    return _omit_empty_tools(
        {
            "model": request.model_id,
            "messages": messages,
            "max_tokens": request.max_output_tokens,
            "stream": False,
            "tools": [
                {
                    "type": "function",
                    "function": {
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.input_schema,
                    },
                }
                for t in _function_tools(request.tools)
            ],
        }
    )


def _arguments(text: Any) -> dict[str, Any]:
    if text in (None, ""):
        return {}
    try:
        value = json.loads(text) if isinstance(text, str) else text
    except ValueError:
        # Malformed arguments are passed to the agent loop, which reports a tool error.
        return {"__invalid_arguments__": str(text)[:2000]}
    return value if isinstance(value, dict) else {"__invalid_arguments__": str(text)[:2000]}


def parse_chat(data: dict[str, Any]) -> tuple[list[ContentBlock], StopReason, TurnUsage]:
    raw = data.get("usage") or {}
    usage = TurnUsage(
        input_tokens=raw.get("prompt_tokens"),
        output_tokens=raw.get("completion_tokens"),
        cached_input_tokens=(raw.get("prompt_tokens_details") or {}).get("cached_tokens"),
    )
    choice = (data.get("choices") or [None])[0]
    if not isinstance(choice, dict) or not isinstance(choice.get("message"), dict):
        raise InvalidTurnError("missing choice")
    message = choice["message"]
    content: list[ContentBlock] = []
    if isinstance(message.get("content"), str) and message["content"]:
        content.append(TextBlock(text=message["content"]))
    for call in message.get("tool_calls") or []:
        function = call.get("function") or {}
        content.append(
            ToolUseBlock(
                id=call.get("id") or "",
                name=function.get("name") or "",
                input=_arguments(function.get("arguments")),
                thought_signature=_thought_signature(call),
            )
        )
    finish = choice.get("finish_reason")
    stop: StopReason
    if message.get("refusal") or finish == "content_filter":
        stop = "refusal"
    elif finish == "length":
        stop = "max_tokens"
    elif any(isinstance(b, ToolUseBlock) for b in content):
        stop = "tool_use"
    elif finish in ("stop", "tool_calls"):
        stop = "end_turn"
    else:
        raise InvalidTurnError("unknown finish_reason")
    return content, stop, usage


# ------------------------------------------------------------------- OpenAI Responses


def responses_body(request: ProviderTurnRequest) -> dict[str, Any]:
    items: list[dict[str, Any]] = []
    for message in request.messages:
        for block in message.content:
            if isinstance(block, TextBlock):
                kind = "output_text" if message.role == "assistant" else "input_text"
                items.append(
                    {"role": message.role, "content": [{"type": kind, "text": block.text}]}
                )
            elif isinstance(block, ToolUseBlock):
                items.append(
                    {
                        "type": "function_call",
                        "call_id": block.id,
                        "name": block.name,
                        "arguments": json.dumps(block.input),
                    }
                )
            elif isinstance(block, ServerToolBlock):
                continue  # only Anthropic runs server tools
            else:
                output = ("[error] " if block.is_error else "") + block.content
                items.append(
                    {"type": "function_call_output", "call_id": block.tool_use_id, "output": output}
                )
    return _omit_empty_tools(
        {
            "model": request.model_id,
            "instructions": request.system,
            "input": items,
            "max_output_tokens": request.max_output_tokens,
            "store": False,
            "tools": [
                {
                    "type": "function",
                    "name": t.name,
                    "description": t.description,
                    "parameters": t.input_schema,
                    "strict": False,
                }
                for t in _function_tools(request.tools)
            ],
        }
    )


def parse_responses(data: dict[str, Any]) -> tuple[list[ContentBlock], StopReason, TurnUsage]:
    raw = data.get("usage") or {}
    usage = TurnUsage(
        input_tokens=raw.get("input_tokens"),
        output_tokens=raw.get("output_tokens"),
        cached_input_tokens=(raw.get("input_tokens_details") or {}).get("cached_tokens"),
    )
    content: list[ContentBlock] = []
    for item in data.get("output") or []:
        kind = item.get("type")
        if kind == "message":
            for part in item.get("content") or []:
                if part.get("type") == "output_text" and part.get("text"):
                    content.append(TextBlock(text=part["text"]))
                elif part.get("type") == "refusal":
                    return content, "refusal", usage
        elif kind == "function_call":
            content.append(
                ToolUseBlock(
                    id=item.get("call_id") or "",
                    name=item.get("name") or "",
                    input=_arguments(item.get("arguments")),
                )
            )
    status = data.get("status")
    reason = (data.get("incomplete_details") or {}).get("reason")
    stop: StopReason
    if status == "incomplete" and reason == "max_output_tokens":
        stop = "max_tokens"
    elif status == "incomplete" and reason == "content_filter":
        stop = "refusal"
    elif status != "completed":
        raise InvalidTurnError("response not completed")
    elif any(isinstance(b, ToolUseBlock) for b in content):
        stop = "tool_use"
    else:
        stop = "end_turn"
    return content, stop, usage


# ---------------------------------------------------------------------------- call


def _finish(
    request: ProviderTurnRequest,
    parsed: tuple[list[ContentBlock], StopReason, TurnUsage],
    provider: str,
) -> ProviderTurnResult:
    content, stop, usage = parsed
    if stop == "max_tokens":
        # A tool call cut off by the output cap has incomplete input; drop it so the
        # transcript never contains a call that cannot be answered faithfully.
        content = [b for b in content if not isinstance(b, ToolUseBlock)]
    if not content:
        content = [TextBlock(text="(no content)")]
    try:
        validate_assistant_turn(content, stop, request.tools)
    except ValueError as exc:
        raise InvalidTurnError(str(exc)[:200]) from None
    if usage.output_tokens is not None and usage.output_tokens > request.max_output_tokens:
        raise InvalidTurnError("output tokens exceed the granted cap")
    return ProviderTurnResult(
        content=content, stop_reason=stop, usage=usage, provider=provider, model_id=request.model_id
    )


async def provider_turn(
    dialect: Dialect,
    request: ProviderTurnRequest,
    *,
    base_url: str,
    headers: dict[str, str],
    provider: str,
    cache: bool = False,
    transport: httpx.AsyncBaseTransport | None = None,
    idle_timeout: float = IDLE_TIMEOUT_SECONDS,
    on_text: Callable[[str], None] | None = None,
) -> ProviderTurnResult:
    if dialect == "anthropic":
        body, path, parse = anthropic_body(request, cache=cache), "/messages", parse_anthropic
    elif dialect == "openai":
        body, path, parse = responses_body(request), "/responses", parse_responses
    else:
        body, path, parse = chat_body(request), "/chat/completions", parse_chat
    url = base_url.rstrip("/") + path
    data: dict[str, Any]
    if dialect in ("anthropic", "openai"):
        # CC-03b: native providers stream; a stalled stream fails fast as transient.
        streamed = await request_stream(
            url,
            headers=headers,
            body={**body, "stream": True},
            timeout=request.timeout_seconds,
            limit=MAX_TURN_RESPONSE_BYTES,
            idle_timeout=idle_timeout,
            transport=transport,
            on_event=(
                None if on_text is None else lambda event: _forward_text(dialect, event, on_text)
            ),
        )
        if isinstance(streamed, dict):
            data = streamed
        elif dialect == "anthropic":
            data = assemble_anthropic(streamed)
        else:
            data = assemble_responses(streamed)
    else:
        # Compatible servers do not all report usage when streaming; Rust needs it.
        data = await request_json(
            "POST",
            url,
            headers=headers,
            body=body,
            timeout=request.timeout_seconds,
            limit=MAX_TURN_RESPONSE_BYTES,
            transport=transport,
        )
    try:
        parsed = parse(data)
    except (KeyError, TypeError, AttributeError, ValueError) as exc:
        if isinstance(exc, InvalidTurnError):
            raise
        raise InvalidTurnError(type(exc).__name__) from None
    return _finish(request, parsed, provider)


def _forward_text(dialect: str, event: Event, on_text: Callable[[str], None]) -> None:
    text = text_delta(dialect, event)
    if text:
        on_text(text)
