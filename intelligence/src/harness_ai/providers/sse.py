"""Server-sent-event transport for native tool-use turns (CC-03b).

Anthropic Messages and OpenAI Responses stream their turns. A stream that sends no
bytes for `idle_timeout` seconds is a transient failure, so a stalled connection is
detected long before the per-call wall clock. Each stream is reassembled into the
same JSON body the non-streaming parsers accept; a server that answers with plain
JSON (for example a proxy that ignores `stream`) is accepted unchanged.

Reference shapes (verified against the providers' documentation, no live calls):
- https://docs.anthropic.com/en/docs/build-with-claude/streaming
- https://platform.openai.com/docs/api-reference/responses-streaming
"""

from __future__ import annotations

import asyncio
import json
from collections.abc import Callable
from typing import Any

import httpx

from harness_ai.providers.base import PermanentProviderError, TransientProviderError
from harness_ai.providers.http_json import http_error

IDLE_TIMEOUT_SECONDS = 60.0

Event = tuple[str, dict[str, Any]]


async def request_stream(
    url: str,
    *,
    headers: dict[str, str],
    body: dict[str, Any],
    timeout: float,
    limit: int,
    idle_timeout: float = IDLE_TIMEOUT_SECONDS,
    transport: httpx.AsyncBaseTransport | None = None,
    on_event: Callable[[Event], None] | None = None,
) -> dict[str, Any] | list[Event]:
    """POST `body` and return either a plain JSON object or the decoded SSE events."""
    received = 0
    buffer = b""
    events: list[Event] = []
    plain = bytearray()
    is_stream = False
    try:
        async with (
            asyncio.timeout(timeout),
            httpx.AsyncClient(
                trust_env=False, follow_redirects=False, timeout=timeout, transport=transport
            ) as client,
            client.stream("POST", url, headers=headers, json=body) as response,
        ):
            if response.status_code == 429 or 500 <= response.status_code <= 599:
                raise TransientProviderError(await http_error(response))
            if response.status_code != 200:
                raise PermanentProviderError(await http_error(response))
            is_stream = response.headers.get("content-type", "").startswith("text/event-stream")
            chunks = response.aiter_bytes().__aiter__()
            while True:
                try:
                    chunk = await asyncio.wait_for(chunks.__anext__(), idle_timeout)
                except StopAsyncIteration:
                    break
                except TimeoutError:
                    raise TransientProviderError("provider stream idle timeout") from None
                received += len(chunk)
                if received > limit:
                    raise PermanentProviderError("provider response exceeds byte limit")
                if not is_stream:
                    plain.extend(chunk)
                    continue
                # A CRLF split across chunks is normalised once its LF arrives.
                buffer = (buffer + chunk).replace(b"\r\n", b"\n")
                while b"\n\n" in buffer:
                    frame, _, buffer = buffer.partition(b"\n\n")
                    event = _decode(frame)
                    if event is not None:
                        events.append(event)
                        if on_event is not None:
                            on_event(event)
    except (TimeoutError, httpx.TimeoutException, httpx.TransportError):
        raise TransientProviderError("provider transport failed or timed out") from None
    if not is_stream:
        try:
            value = json.loads(plain)
        except ValueError:
            raise PermanentProviderError("provider returned invalid JSON") from None
        if not isinstance(value, dict):
            raise PermanentProviderError("provider returned invalid JSON")
        return value
    if buffer.strip():
        event = _decode(buffer)
        if event is not None:
            events.append(event)
    return events


def _decode(frame: bytes) -> Event | None:
    name = ""
    data: list[str] = []
    for line in frame.decode("utf-8", "replace").split("\n"):
        if line.startswith(":"):
            continue  # comment / keep-alive
        field, _, value = line.partition(":")
        value = value[1:] if value.startswith(" ") else value
        if field == "event":
            name = value
        elif field == "data":
            data.append(value)
    if not data or data == ["[DONE]"]:
        return None
    try:
        payload = json.loads("\n".join(data))
    except ValueError:
        raise PermanentProviderError("provider stream sent invalid JSON") from None
    if not isinstance(payload, dict):
        raise PermanentProviderError("provider stream sent invalid JSON")
    return (name or str(payload.get("type", "")), payload)


def _stream_error(payload: dict[str, Any]) -> Exception:
    error = payload.get("error") if isinstance(payload.get("error"), dict) else payload
    code = str((error or {}).get("type") or (error or {}).get("code") or "error")[:64]
    if code in ("overloaded_error", "api_error", "rate_limit_error", "server_error"):
        return TransientProviderError(f"provider stream error {code}")
    return PermanentProviderError(f"provider stream error {code}")


def assemble_anthropic(events: list[Event]) -> dict[str, Any]:
    """Rebuild a Messages response from its stream, joining partial tool JSON per index."""
    usage: dict[str, Any] = {}
    blocks: dict[int, dict[str, Any]] = {}
    partial: dict[int, str] = {}
    stop_reason: Any = None
    for name, payload in events:
        kind = payload.get("type", name)
        if kind == "error":
            raise _stream_error(payload)
        if kind == "message_start":
            usage.update((payload.get("message") or {}).get("usage") or {})
        elif kind == "content_block_start":
            index = int(payload["index"])
            blocks[index] = dict(payload.get("content_block") or {})
            if blocks[index].get("type") in ("tool_use", "server_tool_use"):
                partial[index] = ""
        elif kind == "content_block_delta":
            index = int(payload["index"])
            delta = payload.get("delta") or {}
            block = blocks.setdefault(index, {"type": "text", "text": ""})
            if delta.get("type") == "text_delta":
                block["text"] = str(block.get("text") or "") + str(delta.get("text") or "")
            elif delta.get("type") == "input_json_delta":
                partial[index] = partial.get(index, "") + str(delta.get("partial_json") or "")
        elif kind == "message_delta":
            stop_reason = (payload.get("delta") or {}).get("stop_reason", stop_reason)
            usage.update(payload.get("usage") or {})
    for index, raw in partial.items():
        if not raw:
            blocks[index]["input"] = blocks[index].get("input") or {}
            continue
        try:
            value = json.loads(raw)
        except ValueError:
            value = None
        blocks[index]["input"] = (
            value if isinstance(value, dict) else {"__invalid_arguments__": raw[:2000]}
        )
    return {
        "content": [blocks[i] for i in sorted(blocks)],
        "stop_reason": stop_reason,
        "usage": usage,
    }


def assemble_responses(events: list[Event]) -> dict[str, Any]:
    """The final Responses object carried by the terminal stream event."""
    for name, payload in reversed(events):
        kind = payload.get("type", name)
        if kind in ("response.completed", "response.incomplete") and isinstance(
            payload.get("response"), dict
        ):
            return dict(payload["response"])
        if kind in ("response.failed", "error"):
            raise _stream_error(payload.get("response", {}).get("error") or payload)
    raise TransientProviderError("provider stream ended before the response completed")


def text_delta(dialect: str, event: Event) -> str | None:
    """Visible reply text carried by one stream event, for live display (CC-16)."""
    name, payload = event
    kind = payload.get("type", name)
    if dialect == "anthropic" and kind == "content_block_delta":
        delta = payload.get("delta") or {}
        if delta.get("type") == "text_delta" and isinstance(delta.get("text"), str):
            return str(delta["text"])
    if dialect == "openai" and kind == "response.output_text.delta":
        if isinstance(payload.get("delta"), str):
            return str(payload["delta"])
    return None
