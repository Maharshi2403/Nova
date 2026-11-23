"""CC-03: native tool-use turns per provider dialect, over fake HTTP transports."""

import asyncio
import json
from typing import Any

import httpx
import pytest

from harness_ai.agent_types import (
    AgentMessage,
    ProviderTurnRequest,
    TextBlock,
    ToolResultBlock,
    ToolSpec,
    ToolUseBlock,
)
from harness_ai.providers.base import TransientProviderError
from harness_ai.providers.turns import (
    InvalidTurnError,
    anthropic_body,
    chat_body,
    provider_turn,
    responses_body,
)

TOOLS = [
    ToolSpec(
        name="Read",
        description="Read a file",
        input_schema={"type": "object", "properties": {"file_path": {"type": "string"}}},
    ),
    ToolSpec(name="Grep", description="Search", input_schema={"type": "object"}),
]


def request(messages: list[AgentMessage] | None = None, cap: int = 1000) -> ProviderTurnRequest:
    return ProviderTurnRequest(
        model_id="m",
        system="You are Nova.",
        tools=TOOLS,
        messages=messages
        or [AgentMessage(role="user", content=[TextBlock(text="look at app.py")])],
        max_output_tokens=cap,
        timeout_seconds=30,
    )


def history() -> list[AgentMessage]:
    return [
        AgentMessage(role="user", content=[TextBlock(text="go")]),
        AgentMessage(
            role="assistant",
            content=[
                TextBlock(text="Reading."),
                ToolUseBlock(id="t1", name="Read", input={"file_path": "a.py"}),
                ToolUseBlock(id="t2", name="Grep", input={"pattern": "x"}),
            ],
        ),
        AgentMessage(
            role="user",
            content=[
                ToolResultBlock(tool_use_id="t1", content="1\tprint(1)"),
                ToolResultBlock(tool_use_id="t2", content="no match", is_error=True),
                TextBlock(text="<system-reminder>budget ok</system-reminder>"),
            ],
        ),
    ]


def run(dialect: str, reply: dict[str, Any], req: ProviderTurnRequest | None = None) -> Any:
    seen: list[dict[str, Any]] = []

    def handler(http: httpx.Request) -> httpx.Response:
        seen.append({"url": str(http.url), "body": json.loads(http.content)})
        return httpx.Response(200, json=reply)

    result = asyncio.run(
        provider_turn(
            dialect,  # type: ignore[arg-type]
            req or request(),
            base_url="http://127.0.0.1:9/v1",
            headers={"Authorization": "Bearer k"},
            provider="p",
            transport=httpx.MockTransport(handler),
        )
    )
    return result, seen


def test_anthropic_parallel_tool_uses_parsed() -> None:
    result, seen = run(
        "anthropic",
        {
            "content": [
                {"type": "text", "text": "Both files."},
                {"type": "tool_use", "id": "toolu_1", "name": "Read", "input": {"file_path": "a"}},
                {"type": "tool_use", "id": "toolu_2", "name": "Grep", "input": {"pattern": "b"}},
            ],
            "stop_reason": "tool_use",
            "usage": {"input_tokens": 10, "output_tokens": 20},
        },
    )
    assert seen[0]["url"].endswith("/messages")
    assert result.stop_reason == "tool_use"
    assert [b.type for b in result.content] == ["text", "tool_use", "tool_use"]
    assert result.content[2].input == {"pattern": "b"}


def test_usage_with_cache_fields_null_safe() -> None:
    result, _ = run(
        "anthropic",
        {
            "content": [{"type": "text", "text": "done"}],
            "stop_reason": "end_turn",
            "usage": {
                "input_tokens": 10,
                "output_tokens": 5,
                "cache_read_input_tokens": None,
                "cache_creation_input_tokens": 90,
            },
        },
    )
    assert result.usage.input_tokens == 100
    assert result.usage.cached_input_tokens == 0
    assert result.usage.cache_creation_input_tokens == 90


def test_cache_control_on_prefix_and_last_block() -> None:
    body = anthropic_body(request(history()), cache=True)
    assert body["system"][0]["cache_control"] == {"type": "ephemeral"}
    marked = [
        block
        for message in body["messages"]
        for block in message["content"]
        if "cache_control" in block
    ]
    assert marked == [body["messages"][-1]["content"][-1]]
    assert "cache_control" not in json.dumps(anthropic_body(request(history()), cache=False))
    # Tool results keep their error flag and ids.
    results = body["messages"][2]["content"]
    assert results[1] == {
        "type": "tool_result",
        "tool_use_id": "t2",
        "content": "no match",
        "is_error": True,
    }


def test_compatible_tool_calls_parsed_and_history_translated() -> None:
    result, seen = run(
        "compatible",
        {
            "choices": [
                {
                    "finish_reason": "tool_calls",
                    "message": {
                        "role": "assistant",
                        "content": None,
                        "tool_calls": [
                            {
                                "id": "call_1",
                                "type": "function",
                                "function": {"name": "Read", "arguments": '{"file_path":"a"}'},
                            }
                        ],
                    },
                }
            ],
            "usage": {"prompt_tokens": 7, "completion_tokens": 3},
        },
        request(history()),
    )
    assert result.stop_reason == "tool_use"
    assert result.content[0].input == {"file_path": "a"}
    messages = seen[0]["body"]["messages"]
    assert [m["role"] for m in messages] == ["system", "user", "assistant", "tool", "tool", "user"]
    assert messages[2]["tool_calls"][1]["function"]["arguments"] == '{"pattern": "x"}'
    assert messages[4] == {"role": "tool", "tool_call_id": "t2", "content": "[error] no match"}


def test_openai_responses_function_calls_parsed() -> None:
    result, seen = run(
        "openai",
        {
            "status": "completed",
            "output": [
                {"type": "reasoning", "id": "r1", "summary": []},
                {
                    "type": "function_call",
                    "id": "fc_1",
                    "call_id": "call_9",
                    "name": "Grep",
                    "arguments": '{"pattern":"def"}',
                },
            ],
            "usage": {
                "input_tokens": 50,
                "output_tokens": 9,
                "input_tokens_details": {"cached_tokens": 40},
            },
        },
        request(history()),
    )
    assert seen[0]["url"].endswith("/responses")
    body = seen[0]["body"]
    assert body["instructions"] == "You are Nova."
    assert body["store"] is False
    kinds = [item.get("type", item.get("role")) for item in body["input"]]
    assert kinds == [
        "user",
        "assistant",
        "function_call",
        "function_call",
        "function_call_output",
        "function_call_output",
        "user",
    ]
    assert result.stop_reason == "tool_use"
    assert result.content[0] == ToolUseBlock(id="call_9", name="Grep", input={"pattern": "def"})
    assert result.usage.cached_input_tokens == 40


def test_max_tokens_drops_incomplete_tool_call() -> None:
    result, _ = run(
        "anthropic",
        {
            "content": [
                {"type": "text", "text": "Writing the file now"},
                {"type": "tool_use", "id": "toolu_1", "name": "Read", "input": {}},
            ],
            "stop_reason": "max_tokens",
            "usage": {"input_tokens": 1, "output_tokens": 1000},
        },
    )
    assert result.stop_reason == "max_tokens"
    assert all(b.type == "text" for b in result.content)


def test_malformed_arguments_reach_the_loop_as_data() -> None:
    result, _ = run(
        "compatible",
        {
            "choices": [
                {
                    "finish_reason": "tool_calls",
                    "message": {
                        "tool_calls": [
                            {"id": "c1", "function": {"name": "Read", "arguments": "{bad json"}}
                        ]
                    },
                }
            ]
        },
    )
    assert result.content[0].input == {"__invalid_arguments__": "{bad json"}


def test_unoffered_tool_is_an_invalid_turn() -> None:
    with pytest.raises(InvalidTurnError):
        run(
            "anthropic",
            {
                "content": [{"type": "tool_use", "id": "x", "name": "Bash", "input": {}}],
                "stop_reason": "tool_use",
                "usage": {},
            },
        )


def test_server_errors_are_transient() -> None:
    def handler(_: httpx.Request) -> httpx.Response:
        return httpx.Response(529, json={"error": {"type": "overloaded_error"}})

    with pytest.raises(TransientProviderError, match="overloaded_error"):
        asyncio.run(
            provider_turn(
                "anthropic",
                request(),
                base_url="http://127.0.0.1:9/v1",
                headers={},
                provider="p",
                transport=httpx.MockTransport(handler),
            )
        )


def test_bodies_offer_every_tool() -> None:
    for body, key in (
        (anthropic_body(request(), cache=False), "tools"),
        (chat_body(request()), "tools"),
        (responses_body(request()), "tools"),
    ):
        assert len(body[key]) == len(TOOLS)


# ------------------------------------------------------------------ CC-03b streaming


def sse(*events: tuple[str, dict[str, Any]]) -> bytes:
    return (
        b"".join(
            f"event: {name}\r\ndata: {json.dumps(data)}\r\n\r\n".encode() for name, data in events
        )
        + b": keep-alive\n\n"
    )


def run_stream(
    dialect: str,
    chunks: list[bytes],
    *,
    delay: float = 0.0,
    idle_timeout: float = 5.0,
) -> tuple[Any, list[dict[str, Any]]]:
    seen: list[dict[str, Any]] = []

    async def body() -> Any:
        for chunk in chunks:
            if delay:
                await asyncio.sleep(delay)
            yield chunk

    def handler(http: httpx.Request) -> httpx.Response:
        seen.append(json.loads(http.content))
        return httpx.Response(200, headers={"content-type": "text/event-stream"}, content=body())

    result = asyncio.run(
        provider_turn(
            dialect,  # type: ignore[arg-type]
            request(),
            base_url="http://127.0.0.1:9/v1",
            headers={"Authorization": "Bearer k"},
            provider="p",
            transport=httpx.MockTransport(handler),
            idle_timeout=idle_timeout,
        )
    )
    return result, seen


ANTHROPIC_STREAM = sse(
    (
        "message_start",
        {
            "type": "message_start",
            "message": {"usage": {"input_tokens": 40, "cache_read_input_tokens": 10}},
        },
    ),
    (
        "content_block_start",
        {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}},
    ),
    (
        "content_block_delta",
        {
            "type": "content_block_delta",
            "index": 0,
            "delta": {"type": "text_delta", "text": "Read"},
        },
    ),
    (
        "content_block_delta",
        {
            "type": "content_block_delta",
            "index": 0,
            "delta": {"type": "text_delta", "text": "ing."},
        },
    ),
    (
        "content_block_start",
        {
            "type": "content_block_start",
            "index": 1,
            "content_block": {"type": "tool_use", "id": "toolu_1", "name": "Read", "input": {}},
        },
    ),
    (
        "content_block_delta",
        {
            "type": "content_block_delta",
            "index": 1,
            "delta": {"type": "input_json_delta", "partial_json": '{"file_'},
        },
    ),
    (
        "content_block_delta",
        {
            "type": "content_block_delta",
            "index": 1,
            "delta": {"type": "input_json_delta", "partial_json": 'path": "a.py"}'},
        },
    ),
    (
        "content_block_start",
        {
            "type": "content_block_start",
            "index": 2,
            "content_block": {"type": "tool_use", "id": "toolu_2", "name": "Grep", "input": {}},
        },
    ),
    (
        "content_block_delta",
        {
            "type": "content_block_delta",
            "index": 2,
            "delta": {"type": "input_json_delta", "partial_json": '{"pattern": "x"'},
        },
    ),
    (
        "message_delta",
        {
            "type": "message_delta",
            "delta": {"stop_reason": "tool_use"},
            "usage": {"output_tokens": 25},
        },
    ),
    ("message_stop", {"type": "message_stop"}),
)


def test_partial_tool_json_accumulates() -> None:
    # Split mid-frame and mid-CRLF to exercise reassembly.
    chunks = [ANTHROPIC_STREAM[i : i + 37] for i in range(0, len(ANTHROPIC_STREAM), 37)]
    result, seen = run_stream("anthropic", chunks)
    assert seen[0]["stream"] is True
    assert result.content[0] == TextBlock(text="Reading.")
    assert result.content[1] == ToolUseBlock(id="toolu_1", name="Read", input={"file_path": "a.py"})
    # Truncated JSON reaches the agent loop as a tool error, not a failed turn.
    assert result.content[2].input == {"__invalid_arguments__": '{"pattern": "x"'}
    assert result.stop_reason == "tool_use"
    assert result.usage.input_tokens == 50 and result.usage.output_tokens == 25
    assert result.usage.cached_input_tokens == 10


def test_responses_stream_uses_completed_response() -> None:
    final = {
        "status": "completed",
        "output": [
            {
                "type": "function_call",
                "call_id": "c1",
                "name": "Read",
                "arguments": '{"file_path":"b"}',
            }
        ],
        "usage": {"input_tokens": 12, "output_tokens": 3},
    }
    stream = sse(
        ("response.created", {"type": "response.created", "response": {"status": "in_progress"}}),
        (
            "response.function_call_arguments.delta",
            {"type": "response.function_call_arguments.delta", "delta": "{"},
        ),
        ("response.completed", {"type": "response.completed", "response": final}),
    )
    result, seen = run_stream("openai", [stream])
    assert seen[0]["stream"] is True
    assert result.content == [ToolUseBlock(id="c1", name="Read", input={"file_path": "b"})]
    assert result.stop_reason == "tool_use"


def test_sse_idle_timeout_is_transient() -> None:
    with pytest.raises(TransientProviderError, match="idle"):
        run_stream(
            "anthropic", [ANTHROPIC_STREAM[:50], ANTHROPIC_STREAM[50:]], delay=0.3, idle_timeout=0.1
        )


def test_stream_errors_and_early_end_are_classified() -> None:
    overloaded = sse(("error", {"type": "error", "error": {"type": "overloaded_error"}}))
    with pytest.raises(TransientProviderError, match="overloaded_error"):
        run_stream("anthropic", [overloaded])
    with pytest.raises(TransientProviderError, match="before the response completed"):
        run_stream("openai", [sse(("response.created", {"type": "response.created"}))])


def test_compatible_chat_is_not_streamed() -> None:
    _, seen = run(
        "compatible",
        {
            "choices": [
                {"finish_reason": "stop", "message": {"role": "assistant", "content": "hi"}}
            ],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1},
        },
    )
    assert seen[0]["body"].get("stream") is False


def test_live_text_deltas_reach_the_callback() -> None:
    seen: list[str] = []

    async def body() -> Any:
        yield ANTHROPIC_STREAM

    def handler(http: httpx.Request) -> httpx.Response:
        return httpx.Response(200, headers={"content-type": "text/event-stream"}, content=body())

    result = asyncio.run(
        provider_turn(
            "anthropic",
            request(),
            base_url="http://127.0.0.1:9/v1",
            headers={},
            provider="p",
            transport=httpx.MockTransport(handler),
            on_text=seen.append,
        )
    )
    assert seen == ["Read", "ing."], "tool-input JSON is never shown as text"
    assert result.content[0] == TextBlock(text="Reading.")


def test_chat_dialect_round_trips_gemini_thought_signature() -> None:
    from harness_ai.agent_types import ProviderTurnRequest, ToolUseBlock
    from harness_ai.providers.turns import _chat_call, parse_chat

    data = {
        "choices": [
            {
                "finish_reason": "tool_calls",
                "message": {
                    "tool_calls": [
                        {
                            "id": "c1",
                            "function": {"name": "Read", "arguments": "{}"},
                            "extra_content": {"google": {"thought_signature": "sig"}},
                        },
                        {"id": "c2", "function": {"name": "Read", "arguments": "{}"}},
                    ]
                },
            }
        ]
    }
    content, _, _ = parse_chat(data)
    first, second = content
    assert isinstance(first, ToolUseBlock) and first.thought_signature == "sig"
    assert isinstance(second, ToolUseBlock) and second.thought_signature is None
    assert _chat_call(first)["extra_content"] == {"google": {"thought_signature": "sig"}}
    assert "extra_content" not in _chat_call(second)
    assert ProviderTurnRequest is not None


NATIVE = ToolSpec(
    name="web_search",
    description="Search the web (run by the model provider).",
    input_schema={"type": "object", "x-nova-native": "web_search_20250305"},
)


def test_native_search_is_an_anthropic_server_tool_only() -> None:
    from harness_ai.agent_types import ServerToolBlock

    used = ServerToolBlock(
        block={
            "type": "server_tool_use",
            "id": "srv1",
            "name": "web_search",
            "input": {"query": "q"},
        }
    )
    found = ServerToolBlock(
        block={"type": "web_search_tool_result", "tool_use_id": "srv1", "content": []}
    )
    req = ProviderTurnRequest(
        model_id="m",
        system="You are Nova.",
        tools=[*TOOLS, NATIVE],
        messages=[
            AgentMessage(role="user", content=[TextBlock(text="search")]),
            AgentMessage(role="assistant", content=[used, found, TextBlock(text="found")]),
            AgentMessage(role="user", content=[TextBlock(text="thanks")]),
        ],
        max_output_tokens=100,
        timeout_seconds=30,
    )
    body = anthropic_body(req, cache=True)
    assert body["tools"][-1] == {"type": "web_search_20250305", "name": "web_search", "max_uses": 5}
    assert body["messages"][1]["content"][:2] == [used.block, found.block]
    assert all(t.get("function", {}).get("name") != "web_search" for t in chat_body(req)["tools"])
    assert all(t.get("name") != "web_search" for t in responses_body(req)["tools"])
    assert all(i.get("type") != "server_tool_use" for i in responses_body(req)["input"])


def test_anthropic_server_blocks_and_search_usage_are_parsed() -> None:
    from harness_ai.agent_types import ServerToolBlock
    from harness_ai.providers.turns import parse_anthropic

    content, stop, usage = parse_anthropic(
        {
            "stop_reason": "pause_turn",
            "usage": {
                "input_tokens": 10,
                "output_tokens": 5,
                "server_tool_use": {"web_search_requests": 2},
            },
            "content": [
                {
                    "type": "server_tool_use",
                    "id": "srv1",
                    "name": "web_search",
                    "input": {"query": "q"},
                },
                {"type": "web_search_tool_result", "tool_use_id": "srv1", "content": []},
                {"type": "text", "text": "partial"},
            ],
        }
    )
    assert stop == "pause_turn"
    assert usage.server_tool_requests == 2
    assert [type(b) for b in content] == [ServerToolBlock, ServerToolBlock, TextBlock]


def test_streamed_server_tool_input_is_assembled() -> None:
    from harness_ai.providers.sse import assemble_anthropic

    events: list[tuple[str, dict[str, Any]]] = [
        ("message_start", {"type": "message_start", "message": {"usage": {"input_tokens": 3}}}),
        (
            "content_block_start",
            {
                "type": "content_block_start",
                "index": 0,
                "content_block": {
                    "type": "server_tool_use",
                    "id": "srv1",
                    "name": "web_search",
                    "input": {},
                },
            },
        ),
        (
            "content_block_delta",
            {
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "input_json_delta", "partial_json": '{"query": "tokio"}'},
            },
        ),
        (
            "content_block_start",
            {
                "type": "content_block_start",
                "index": 1,
                "content_block": {
                    "type": "web_search_tool_result",
                    "tool_use_id": "srv1",
                    "content": [],
                },
            },
        ),
        (
            "message_delta",
            {
                "type": "message_delta",
                "delta": {"stop_reason": "end_turn"},
                "usage": {"output_tokens": 4},
            },
        ),
    ]
    message = assemble_anthropic(events)
    assert message["content"][0]["input"] == {"query": "tokio"}
    assert message["content"][1]["type"] == "web_search_tool_result"
