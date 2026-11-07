"""CC-01: the same cross-language fixtures as crates/harness-core/tests/agent_contract.rs."""

import json
from pathlib import Path
from typing import Any

import pytest
from jsonschema import Draft202012Validator
from pydantic import ValidationError

from harness_ai.agent_types import (
    MAX_BLOCK_BYTES,
    AgentMessage,
    ContractError,
    TextBlock,
    ToolSpec,
    ToolUseBlock,
    TurnRequest,
    TurnResult,
    validate_assistant_turn,
    validate_system,
    validate_tools,
    validate_transcript,
)

ROOT = Path(__file__).resolve().parents[2]


def fixtures(kind: str) -> list[tuple[str, str, Any]]:
    out = []
    for path in sorted((ROOT / "tests/fixtures/agent" / kind).glob("*.json")):
        doc = json.loads(path.read_text())
        out.append((path.name, doc["kind"], doc["value"]))
    assert out
    return out


def schema_accepts(kind: str, value: Any) -> bool:
    schema = json.loads((ROOT / "schemas/agent-turn.schema.json").read_text())
    schema["$ref"] = f"#/$defs/{kind}"
    return Draft202012Validator(schema).is_valid(value)


def python_accepts(kind: str, value: Any) -> Any:
    if kind == "turn_request":
        request = TurnRequest.model_validate(value)
        if request.tools is not None:
            validate_tools(request.tools)
        if request.system is not None:
            validate_system(request.system)
        if request.expect_seq == 0:
            validate_transcript(request.append)
        return request.model_dump(mode="json", exclude_none=True)
    if kind == "turn_result":
        return TurnResult.model_validate(value).model_dump(mode="json", exclude_none=True)
    if kind == "transcript":
        messages = [AgentMessage.model_validate(m) for m in value]
        validate_transcript(messages)
        return [m.model_dump(mode="json") for m in messages]
    raise AssertionError(kind)


def normalized(value: Any) -> Any:
    if isinstance(value, dict):
        return {
            k: normalized(v)
            for k, v in value.items()
            if v is not None and not (k == "is_error" and v is False)
        }
    if isinstance(value, list):
        return [normalized(v) for v in value]
    if isinstance(value, float) and value.is_integer():
        return int(value)
    return value


@pytest.mark.parametrize(("name", "kind", "value"), fixtures("valid"))
def test_valid_agent_fixtures_pass_schema_and_models(name: str, kind: str, value: Any) -> None:
    assert schema_accepts(kind, value), name
    assert normalized(python_accepts(kind, value)) == normalized(value), name


@pytest.mark.parametrize(("name", "kind", "value"), fixtures("invalid"))
def test_invalid_agent_fixtures_rejected_by_python(name: str, kind: str, value: Any) -> None:
    with pytest.raises((ContractError, ValidationError)):
        python_accepts(kind, value)


READ = [ToolSpec(name="Read", description="Read a file", input_schema={"type": "object"})]


def test_assistant_cannot_call_unoffered_tool() -> None:
    call = ToolUseBlock(id="a", name="Bash", input={})
    with pytest.raises(ContractError):
        validate_assistant_turn([call], "tool_use", READ)
    validate_assistant_turn([ToolUseBlock(id="a", name="Read", input={})], "tool_use", READ)


def test_tool_use_stop_requires_calls() -> None:
    with pytest.raises(ContractError):
        validate_assistant_turn([TextBlock(text="done")], "tool_use", READ)
    validate_assistant_turn([TextBlock(text="done")], "end_turn", READ)


def test_oversize_block_rejected() -> None:
    message = AgentMessage(role="user", content=[TextBlock(text="x" * (MAX_BLOCK_BYTES + 1))])
    with pytest.raises(ContractError):
        validate_transcript([message])
