"""The worker must remain responsive while Rust owns an outstanding call."""

import asyncio
import io
import json
import os
from typing import Any, BinaryIO, cast

import pytest

from harness_ai.assignment import _envelope
from harness_ai.broker_stdio import AsyncBroker
from harness_ai.framing import read_frame, write_frame
from harness_ai.provider_stdio import BrokerProvider
from test_assignment import _start


def test_heartbeat_continues_during_slow_model_call() -> None:
    async def exercise() -> None:
        start = _start()
        read_fd, write_fd = os.pipe()
        with os.fdopen(read_fd, "rb") as source, os.fdopen(write_fd, "wb") as peer:
            output = io.BytesIO()
            broker = AsyncBroker(start, source, output)
            pulses = 0

            async def pulse() -> None:
                nonlocal pulses
                while True:
                    await asyncio.sleep(0.01)
                    pulses += 1

            heartbeat = asyncio.create_task(pulse())
            call = asyncio.create_task(
                BrokerProvider(broker.tool).complete(
                    messages=[], schema={}, model_id="m", max_output_tokens=10, timeout_seconds=5
                )
            )
            await asyncio.sleep(0.08)
            assert pulses >= 2
            request = read_frame(io.BytesIO(output.getvalue()))
            assert request is not None
            write_frame(
                peer,
                _envelope(
                    start,
                    "tool_response",
                    {
                        "ok": True,
                        "result": {
                            "structured_output": {},
                            "usage": {},
                            "provider": "mock",
                            "model_id": "m",
                        },
                    },
                    request.message_id,
                ),
            )
            assert (await call).model_id == "m"
            heartbeat.cancel()
            with pytest.raises(asyncio.CancelledError):
                await heartbeat
        await asyncio.sleep(0)

    asyncio.run(exercise())


def test_asyncio_timeout_interrupts_model_wait() -> None:
    async def exercise() -> None:
        read_fd, write_fd = os.pipe()
        with os.fdopen(read_fd, "rb") as source, os.fdopen(write_fd, "wb"):
            broker = AsyncBroker(_start(), source, io.BytesIO())
            with pytest.raises(TimeoutError):
                async with asyncio.timeout(0.03):
                    await BrokerProvider(broker.tool).complete(
                        messages=[],
                        schema={},
                        model_id="m",
                        max_output_tokens=10,
                        timeout_seconds=5,
                    )
            assert not broker.pending
        await asyncio.sleep(0)

    asyncio.run(exercise())


def test_cancel_frame_during_tool_exits_cleanly() -> None:
    # Exercise the actual worker entry point, including its exit code and terminal frame.
    import subprocess
    import sys

    from harness_ai.framing import encode_frame

    start = _start("openai")
    payload: dict[str, Any] = dict(start.payload)
    payload["allowed_tools"] = ["model.complete", "task.describe"]
    start = start.model_copy(update={"payload": payload})
    process = subprocess.Popen(
        [sys.executable, "-m", "harness_ai", "worker"],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    assert process.stdin is not None and process.stdout is not None
    source = cast(BinaryIO, process.stdout)
    target = cast(BinaryIO, process.stdin)
    try:
        # Use the same handshake envelope as other worker fixtures.
        hello = _envelope(start, "hello", {"supported_versions": ["1.0"]})
        process.stdin.write(encode_frame(hello))
        process.stdin.flush()
        assert read_frame(source) is not None
        write_frame(target, start)
        request = read_frame(source)
        assert request is not None and request.kind == "tool_request"
        write_frame(
            target,
            _envelope(start, "cancel", {}).model_copy(
                update={"run_id": None, "task_id": None, "attempt": None}
            ),
        )
        terminal = read_frame(source)
        assert terminal is not None and terminal.kind == "failed"
        assert terminal.payload["reason"] == "cancelled"
        assert process.wait(timeout=3) == 0
    finally:
        if process.poll() is None:
            process.kill()
        process.communicate(timeout=3)


def test_truncated_category_becomes_truncation_error() -> None:
    from harness_ai.assignment import ToolResponse
    from harness_ai.providers.base import OutputTruncatedError, PermanentProviderError

    def tool(error: str) -> Any:
        return lambda _name, _args: ToolResponse(ok=False, error=error)

    request: dict[str, Any] = {
        "messages": [],
        "schema": {},
        "model_id": "m",
        "max_output_tokens": 10,
        "timeout_seconds": 5,
    }
    with pytest.raises(OutputTruncatedError) as error:
        asyncio.run(
            BrokerProvider(tool("truncated_provider: provider output truncated")).complete(
                **request
            )
        )
    # Rust charged the call; the coder sees unknown usage and assumes the full cap.
    assert error.value.usage.output_tokens is None
    with pytest.raises(PermanentProviderError) as plain:
        asyncio.run(BrokerProvider(tool("permanent_provider: other")).complete(**request))
    assert not isinstance(plain.value, OutputTruncatedError)


def test_provider_process_reports_truncation_usage(monkeypatch: pytest.MonkeyPatch) -> None:
    from harness_ai import provider_stdio
    from harness_ai.providers.base import OutputTruncatedError, Usage

    class Truncating:
        def __init__(self, **_: Any) -> None: ...

        async def complete(self, **_: Any) -> Any:
            raise OutputTruncatedError(Usage(input_tokens=4, output_tokens=10, source="provider"))

    monkeypatch.setattr(provider_stdio, "JSONProvider", Truncating)
    monkeypatch.setenv("NOVA_PROVIDER_KIND", "anthropic")
    monkeypatch.setenv("NOVA_PROVIDER_NAME", "anthropic")
    start = _start()
    stdin = io.BytesIO()
    write_frame(stdin, _envelope(start, "hello", {"supported_versions": ["1.0"]}))
    write_frame(
        stdin,
        _envelope(
            start,
            "tool_request",
            {
                "tool": "model.complete",
                "arguments": {
                    "messages": [],
                    "schema": {},
                    "model_id": "m",
                    "max_output_tokens": 10,
                    "timeout_seconds": 5,
                },
            },
        ),
    )
    stdin.seek(0)
    stdout = io.BytesIO()
    provider_stdio.serve_provider(cast(BinaryIO, stdin), cast(BinaryIO, stdout))
    stdout.seek(0)
    read_frame(stdout)  # handshake ack
    response = read_frame(stdout)
    assert response is not None
    assert response.payload["ok"] is False
    assert response.payload["error"].startswith("truncated_provider: ")
    assert response.payload["result"]["usage"]["output_tokens"] == 10
    assert response.payload["result"]["provider"] == "anthropic"
    assert response.payload["result"]["model_id"] == "m"


def _serve_turn(monkeypatch: pytest.MonkeyPatch, arguments: dict[str, Any]) -> Any:
    from harness_ai import provider_stdio

    start = _start()
    stdin = io.BytesIO()
    write_frame(stdin, _envelope(start, "hello", {"supported_versions": ["1.0"]}))
    write_frame(
        stdin, _envelope(start, "tool_request", {"tool": "model.turn", "arguments": arguments})
    )
    stdin.seek(0)
    stdout = io.BytesIO()
    provider_stdio.serve_provider(cast(BinaryIO, stdin), cast(BinaryIO, stdout))
    stdout.seek(0)
    read_frame(stdout)  # handshake ack
    response = read_frame(stdout)
    assert response is not None
    return response.payload


TURN = {
    "model_id": "m",
    "system": "You are Nova.",
    "tools": [{"name": "Read", "description": "Read", "input_schema": {"type": "object"}}],
    "messages": [{"role": "user", "content": [{"type": "text", "text": "hi"}]}],
    "max_output_tokens": 100,
    "timeout_seconds": 5,
}


def test_provider_process_serves_native_turn(monkeypatch: pytest.MonkeyPatch) -> None:
    from harness_ai import provider_stdio
    from harness_ai.agent_types import ProviderTurnResult, TextBlock, TurnUsage

    seen: dict[str, Any] = {}

    async def fake_turn(dialect: str, request: Any, **kwargs: Any) -> ProviderTurnResult:
        seen.update(dialect=dialect, base=kwargs["base_url"], headers=kwargs["headers"])
        return ProviderTurnResult(
            content=[TextBlock(text="hello")],
            stop_reason="end_turn",
            usage=TurnUsage(input_tokens=3, output_tokens=1),
            provider=kwargs["provider"],
            model_id=request.model_id,
        )

    monkeypatch.setattr(provider_stdio, "provider_turn", fake_turn)
    monkeypatch.setenv("NOVA_PROVIDER_KIND", "anthropic")
    monkeypatch.setenv("NOVA_PROVIDER_NAME", "claude")
    monkeypatch.setenv("NOVA_PROVIDER_API_KEY", "secret-key")
    monkeypatch.setenv("HARNESS_ENABLE_LIVE", "1")
    payload = _serve_turn(monkeypatch, TURN)
    assert payload["ok"] is True, payload
    assert payload["result"]["content"] == [{"type": "text", "text": "hello"}]
    assert payload["result"]["provider"] == "claude"
    assert seen["dialect"] == "anthropic"
    assert seen["base"] == "https://api.anthropic.com/v1"
    assert seen["headers"]["x-api-key"] == "secret-key"
    assert "secret-key" not in json.dumps(payload)


def test_provider_process_rejects_native_turn_to_foreign_endpoint(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setenv("NOVA_PROVIDER_KIND", "openai")
    monkeypatch.setenv("NOVA_PROVIDER_BASE_URL", "https://evil.example/v1")
    monkeypatch.setenv("NOVA_PROVIDER_API_KEY", "k")
    monkeypatch.setenv("HARNESS_ENABLE_LIVE", "1")
    payload = _serve_turn(monkeypatch, TURN)
    assert payload["ok"] is False
    assert payload["error"].startswith("permanent_provider: ")
