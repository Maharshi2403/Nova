"""Bounded structured coder. All repository tools and provider spend need Rust approval.

Uses the existing Responses adapter, never an SDK session or a database connection.
Contract: https://developers.openai.com/api/docs/guides/structured-outputs
"""

from __future__ import annotations

import asyncio
import json
from collections.abc import Callable
from typing import Any, Literal

from pydantic import BaseModel, ConfigDict, Field, field_validator

from harness_ai.assignment import Completed, Failed, StartTask, Usage
from harness_ai.broker_stdio import Tool, call_tool
from harness_ai.context import build_prompt, task_handoff
from harness_ai.memory import WorkingMemory
from harness_ai.plan import TaskProposal
from harness_ai.providers.base import (
    ModelProvider,
    OutputTruncatedError,
    PermanentProviderError,
    ProviderError,
    estimate_cost,
)
from harness_ai.providers.base import (
    Usage as ProviderUsage,
)
from harness_ai.providers.retry import RetryingProvider


class Action(BaseModel):
    model_config = ConfigDict(extra="forbid")
    action: Literal["tool", "completed", "failed"]
    tool: str | None
    arguments_json: str | None
    summary: str = Field(max_length=2000)
    notes: str = Field(
        default="", max_length=2048, description="Optional scratchpad, at most 2048 UTF-8 bytes"
    )

    @field_validator("notes")
    @classmethod
    def notes_within_byte_cap(cls, value: str) -> str:
        if len(value.encode()) > 2048:
            raise ValueError("notes exceed 2 KiB")
        return value


Emit = Callable[[str, dict[str, Any]], None]


async def code_task(assignment: StartTask, provider: ModelProvider, tool: Tool, emit: Emit) -> None:
    """One bounded assignment, including retries. Unknown usage prevents further calls."""
    heartbeat: asyncio.Task[None] | None = None

    async def pulse() -> None:
        while True:
            await asyncio.sleep(2)
            emit("heartbeat", {})

    def report_usage(usage: ProviderUsage, provider_name: str, model_id: str) -> None:
        cost = estimate_cost(usage, runtime)
        emit(
            "usage",
            Usage(
                provider=provider_name,
                model_id=model_id,
                input_tokens=usage.input_tokens,
                output_tokens=usage.output_tokens,
                cached_input_tokens=usage.cached_input_tokens,
                cost_usd=cost,
                price_source="registry_estimate" if cost is not None else "unknown",
            ).model_dump(),
        )

    runtime: dict[str, Any] = {}
    try:
        description = await call_tool(tool, "task.describe", {})
        if not description.ok or not isinstance(description.result, dict):
            raise PermanentProviderError("task context denied")
        data = dict(description.result)
        runtime = data.pop("runtime")
        task = TaskProposal.model_validate(data)
        required = task_handoff(task)
        required["available_tools"] = assignment.allowed_tools
        required["tool_arguments"] = {
            "repo.read": "path, optional start_line/max_lines",
            "repo.patch": "path and content, or path and old/new exact replacement",
            "repo.glob": "pattern",
            "repo.search": "query, optional path",
            "cmd.run": "argv array, optional cwd; human approval may be required",
        }
        approved_commands = [
            check.command
            for check in task.acceptance
            if check.kind == "test" and check.command is not None
        ]
        passed_checks: list[list[str]] = []
        required["action_contract"] = (
            "Before completed, run each acceptance command via cmd.run; "
            "if it fails, fix and rerun. "
            "Rust independently re-verifies every acceptance command. "
            "Choose a tool action with tool name and JSON-encoded arguments, or completed/failed. "
            "Inspect relevant files before editing. Preserve exact acceptance and assigned scope. "
            "Never request extra privilege. If approval is pending, return failed with its ID. "
            "Write complete, high-quality content. If a response is ever cut off, split the "
            "file: write a skeleton, then add sections with old/new replacements."
        )
        truncations = 0
        # Whole-task output-token limit. The model's per-response maximum limits each turn
        # (below), not the task: capping the task by it would stop long tasks early.
        remaining = assignment.max_output_tokens
        # Keep tokens for a smaller retry after a cut-off response, but never limit one
        # response below what a large file needs (matches Rust MAX_RESPONSE_TOKENS).
        turn_cap = min(32_000, max(2048, remaining // 4))
        context_cap = int(runtime["context_byte_cap"])
        required_bytes = build_prompt("coder", required, byte_cap=context_cap).byte_size
        # History is serialized inside two JSON strings; reserve worst-case escaping.
        available = (context_cap - required_bytes - 1024) // 4
        if available < 1024:
            raise ValueError("context cannot fit bounded working memory")
        memory = WorkingMemory(byte_cap=min(64 * 1024, available))
        changed: list[str] = []
        schema = Action.model_json_schema()
        max_model_turns = assignment.max_model_turns or assignment.max_tool_calls
        heartbeat = asyncio.create_task(pulse())
        async with asyncio.timeout(assignment.timeout_seconds):
            for turn in range(max_model_turns):
                if turn == max_model_turns - 1:
                    required["turn_limit"] = (
                        "This is the final model turn. Return completed or failed; "
                        "do not request a tool."
                    )
                prompt = build_prompt(
                    "coder",
                    required,
                    previous_summary=memory.render(),
                    previous_summary_byte_cap=memory.byte_cap,
                    byte_cap=context_cap,
                )
                limit = min(remaining, int(runtime["max_output_tokens"]), turn_cap)
                if limit <= 0:
                    raise PermanentProviderError("output token limit reached")

                bound = prompt.byte_size + len(json.dumps(schema).encode()) + 512

                async def authorize(
                    model: str, attempt: int, output_limit: int = limit, input_bound: int = bound
                ) -> bool:
                    response = await call_tool(
                        tool,
                        "model.authorize",
                        {
                            "model_id": model,
                            "max_output_tokens": output_limit,
                            "input_byte_bound": input_bound,
                            "retry_attempt": attempt,
                        },
                    )
                    return response.ok

                retried = RetryingProvider(provider, authorize=authorize)
                try:
                    result = await retried.complete(
                        messages=prompt.messages,
                        schema=schema,
                        model_id=assignment.model.model_id,
                        max_output_tokens=limit,
                        timeout_seconds=min(600, assignment.timeout_seconds),
                    )
                except OutputTruncatedError as exc:
                    # The response hit the output cap (typically a whole large file in one
                    # repo.patch). Charge it, tell the model, and let it try smaller steps.
                    # Truncation means the cap was reached, so unknown usage counts as `limit`.
                    spent = exc.usage.model_copy(
                        update={"output_tokens": exc.usage.output_tokens or limit}
                    )
                    report_usage(spent, assignment.model.provider, assignment.model.model_id)
                    truncations += 1
                    if truncations >= 2:
                        raise
                    remaining -= spent.output_tokens or limit
                    memory.append(
                        "truncated",
                        "",
                        {},
                        {"ok": False, "error": "response exceeded output-token cap; discarded"},
                        f"Previous response was cut off at {limit} output tokens and discarded. "
                        "Use a much smaller action: write a short skeleton file, then add "
                        "one section per repo.patch with old/new replacement.",
                    )
                    continue
                truncations = 0
                usage = result.usage
                report_usage(usage, result.provider, result.model_id)
                action = Action.model_validate(result.structured_output)
                if action.action == "completed":
                    emit(
                        "completed",
                        Completed(
                            summary=action.summary,
                            changed_paths=changed,
                            claimed_tests=[
                                json.dumps(command, ensure_ascii=False) for command in passed_checks
                            ],
                        ).model_dump(),
                    )
                    return
                if action.action == "failed":
                    emit("failed", Failed(reason=action.summary, retryable=False).model_dump())
                    return
                if action.tool not in assignment.allowed_tools or action.tool in (
                    "task.describe",
                    "model.authorize",
                    "model.complete",
                ):
                    raise PermanentProviderError("model requested unauthorized tool")
                arguments = json.loads(action.arguments_json or "null")
                if not isinstance(arguments, dict):
                    raise PermanentProviderError("tool arguments must be an object")
                response = await call_tool(tool, str(action.tool), arguments)
                if action.tool == "cmd.run":
                    argv = arguments.get("argv")
                    if isinstance(argv, list) and argv in approved_commands:
                        if argv in passed_checks:
                            passed_checks.remove(argv)
                        if (
                            response.ok
                            and isinstance(response.result, dict)
                            and response.result.get("exit_code") == 0
                            and not response.result.get("timed_out", False)
                            and arguments.get("cwd") in (None, ".", "./")
                        ):
                            passed_checks.append(list(argv))
                if response.ok and action.tool == "repo.patch":
                    path = str(arguments.get("path", ""))
                    if path not in changed:
                        changed.append(path)
                memory.append(
                    action.action,
                    str(action.tool),
                    arguments,
                    response.model_dump(),
                    action.summary,
                    notes=action.notes,
                )
                if usage.output_tokens is None:
                    raise PermanentProviderError("unknown output usage prevents another model call")
                remaining -= usage.output_tokens
        emit("failed", Failed(reason="turn limit reached", retryable=True).model_dump())
    except (ProviderError, ValueError, KeyError, TypeError, TimeoutError) as exc:
        # Provider errors carry fixed messages (never bodies, prompts or credentials).
        # Other exceptions may embed model output or task data, so report only their class.
        if isinstance(exc, ProviderError):
            cause = f"provider: {str(exc)[:200]}"
        elif isinstance(exc, TimeoutError):
            cause = "task timeout"
        else:
            cause = f"invalid model action ({type(exc).__name__})"
        emit("failed", Failed(reason=f"coder stopped: {cause}", retryable=False).model_dump())
    finally:
        if heartbeat is not None:
            heartbeat.cancel()
            try:
                await heartbeat
            except asyncio.CancelledError:
                pass
