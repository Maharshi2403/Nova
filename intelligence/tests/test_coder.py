import asyncio
import json
from pathlib import Path
from typing import Any

from harness_ai.assignment import ModelRef, StartTask, ToolResponse
from harness_ai.coder import code_task
from harness_ai.providers.mock import MockModelProvider


def exercise(
    *,
    denied: bool = False,
    run_acceptance: bool = False,
    test_exit_code: int = 0,
    reads: int = 1,
    max_tool_calls: int = 10,
    max_model_turns: int | None = None,
    errors: dict[int, Any] | None = None,
    budget: int = 2000,
    task_budget: int | None = None,
    grants: list[int] | None = None,
    context_byte_cap: int = 16000,
) -> tuple[list[str], list[tuple[str, dict[str, Any]]], MockModelProvider]:
    task = json.loads(
        (Path(__file__).resolve().parents[2] / "tests/fixtures/plans/valid_plan.json").read_text()
    )["tasks"][0]
    task["runtime"] = {
        "max_output_tokens": budget,
        "context_byte_cap": context_byte_cap,
        "input_usd_per_million_tokens": 1,
        "output_usd_per_million_tokens": 2,
    }
    check = ["python", "-m", "pytest"]
    if run_acceptance:
        task["acceptance"] = [{"kind": "test", "command": check}]
    calls: list[str] = []
    events: list[tuple[str, dict[str, Any]]] = []

    def tool(name: str, args: dict[str, Any]) -> ToolResponse:
        calls.append(name)
        if name == "model.authorize" and grants is not None:
            grants.append(args["max_output_tokens"])
        if name == "task.describe":
            return ToolResponse(ok=True, result=task)
        if name == "cmd.run":
            assert args["argv"] == check
            return ToolResponse(ok=True, result={"exit_code": test_exit_code, "timed_out": False})
        return ToolResponse(ok=not denied, result={"content": "bounded repo text"})

    provider = MockModelProvider(
        errors=errors,
        queue=[
            *[
                {
                    "action": "tool",
                    "tool": "cmd.run" if run_acceptance else "repo.read",
                    "arguments_json": json.dumps({"argv": check})
                    if run_acceptance
                    else '{"path":"README.md"}',
                    "summary": f"inspect {index}",
                }
                for index in range(reads)
            ],
            {"action": "completed", "tool": None, "arguments_json": None, "summary": "finished"},
        ],
    )
    assignment = StartTask(
        role="coder",
        worktree_id="wt",
        model=ModelRef(provider="openai", model_id="configured"),
        context_manifest_hash="h",
        allowed_tools=["task.describe", "model.authorize", "repo.read", "cmd.run"],
        max_tool_calls=max_tool_calls,
        max_model_turns=max_model_turns,
        max_output_tokens=budget if task_budget is None else task_budget,
        timeout_seconds=10,
        cost_cap_usd=1,
    )
    asyncio.run(code_task(assignment, provider, tool, lambda k, p: events.append((k, p))))
    return calls, events, provider


def test_live_coder_uses_broker_and_preserves_usage_offline() -> None:
    calls, events, provider = exercise()
    assert calls == ["task.describe", "model.authorize", "repo.read", "model.authorize"]
    assert [e[0] for e in events] == ["usage", "usage", "completed"]
    assert events[0][1]["price_source"] == "registry_estimate"
    assert len(provider.calls) == 2
    assert provider.calls[0]["messages"][0] == provider.calls[1]["messages"][0]


def test_live_coder_spend_denied_before_any_provider_call() -> None:
    calls, events, provider = exercise(denied=True)
    assert calls == ["task.describe", "model.authorize"]
    assert not provider.calls
    assert events[-1][0] == "failed"


def test_live_coder_can_use_task_turn_budget_beyond_sixteen() -> None:
    calls, events, provider = exercise(reads=17, max_tool_calls=18)
    assert len(provider.calls) == 18
    assert calls.count("repo.read") == 17
    assert events[-1][0] == "completed"


def test_coder_ends_cleanly_on_turn_budget() -> None:
    calls, events, provider = exercise(reads=2, max_tool_calls=10, max_model_turns=1)
    assert len(provider.calls) == 1
    assert calls.count("repo.read") == 1
    assert events[-1] == ("failed", {"reason": "turn budget exhausted", "retryable": True})
    assert "final model turn" in provider.calls[0]["messages"][1]["content"].lower()


def test_coder_sends_bounded_transcript() -> None:
    _, events, provider = exercise(reads=8)
    prompt = json.loads(provider.calls[-1]["messages"][1]["content"])
    memory = json.loads(prompt["previous_summary"])
    assert len(memory["recent"]) == 6
    assert memory["summary"]["files_read"][0]["path"] == "README.md"
    assert events[-1][0] == "completed"


def test_action_notes_enforce_utf8_byte_cap() -> None:
    import pytest
    from pydantic import ValidationError

    from harness_ai.coder import Action

    data = {"action": "completed", "tool": None, "arguments_json": None, "summary": "done"}
    assert len(Action.model_validate({**data, "notes": "🔒" * 512}).notes.encode()) == 2048
    with pytest.raises(ValidationError):
        Action.model_validate({**data, "notes": "🔒" * 513})


def test_coder_runs_tests_before_completing() -> None:
    calls, events, provider = exercise(run_acceptance=True)
    assert calls == ["task.describe", "model.authorize", "cmd.run", "model.authorize"]
    assert json.loads(events[-1][1]["claimed_tests"][0]) == ["python", "-m", "pytest"]
    assert "Before completed" in provider.calls[0]["messages"][1]["content"]


def test_failed_checks_are_not_claimed_as_passed() -> None:
    _, events, _ = exercise(run_acceptance=True, test_exit_code=1)
    assert events[-1][1]["claimed_tests"] == []


def truncated(output_tokens: int | None = 500) -> Any:
    from harness_ai.providers.base import OutputTruncatedError, Usage

    return OutputTruncatedError(
        Usage(input_tokens=50, output_tokens=output_tokens, cached_input_tokens=0, source="mock")
    )


def test_truncated_response_is_charged_and_coder_recovers() -> None:
    _, events, provider = exercise(errors={0: truncated()})
    assert [e[0] for e in events] == ["usage", "usage", "usage", "completed"]
    assert events[0][1]["output_tokens"] == 500
    retry_prompt = provider.calls[1]["messages"][1]["content"]
    assert "cut off" in retry_prompt and "old/new" in retry_prompt


def test_repeated_truncation_stops_with_a_specific_reason() -> None:
    _, events, provider = exercise(errors={0: truncated(), 1: truncated()})
    assert len(provider.calls) == 2
    assert events[-1][0] == "failed"
    assert "truncated at max_output_tokens" in events[-1][1]["reason"]
    assert "invalid or incomplete structured output" not in events[-1][1]["reason"]


def test_truncation_with_unknown_usage_charges_the_full_cap() -> None:
    # Live coders never see exact usage for a truncated call; assume the cap was spent.
    _, events, provider = exercise(errors={0: truncated(None)})
    assert events[0] == ("usage", {**events[0][1], "output_tokens": 2000})
    # The 2000-token fixture budget is now spent, so no further model call is made.
    assert len(provider.calls) == 1
    assert events[-1][0] == "failed"


def test_one_turn_cannot_spend_the_whole_output_budget() -> None:
    # A 16k task budget allows 4k per turn, so a truncated turn leaves room to recover.
    grants: list[int] = []
    _, events, _ = exercise(budget=16_000, grants=grants, errors={0: truncated(None)})
    assert grants[0] == 4000
    assert events[0][1]["output_tokens"] == 4000
    assert events[-1][0] == "completed"
    small: list[int] = []
    exercise(grants=small)
    assert small[0] == 2000  # small budgets keep their whole cap


def test_coder_is_told_how_to_recover_from_a_cut_off_response() -> None:
    _, _, provider = exercise()
    assert (
        "If a response is ever cut off, split the file"
        in provider.calls[0]["messages"][1]["content"]
    )


def test_large_task_budgets_allow_full_size_responses() -> None:
    grants: list[int] = []
    exercise(budget=1_000_000, grants=grants)
    assert grants[0] == 32_000


def test_the_production_context_ceiling_is_accepted() -> None:
    # Rust grants up to 256 KiB for 1M-token models; the prompt builder must accept it.
    _, events, _ = exercise(context_byte_cap=256 * 1024)
    assert events[-1][0] == "completed", events[-1]


def test_task_output_budget_is_not_capped_by_per_response_maximum() -> None:
    # CC-00 regression: the model's per-response maximum (runtime budget) must limit each
    # turn, not the whole task. 40 turns of ~30-token actions exceed a 300-token response
    # maximum in total but fit easily in the task's own budget.
    grants: list[int] = []
    calls, events, provider = exercise(
        reads=40, max_tool_calls=50, budget=300, task_budget=100_000, grants=grants
    )
    assert events[-1][0] == "completed", events[-1]
    assert len(provider.calls) == 41
    assert max(grants) <= 300
