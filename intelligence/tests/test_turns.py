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
