"""Claude Code-style agent loop (CC-04).

One conversation per assignment, owned by Rust. Each iteration sends the pending user
message (task, tool results, reminders) through the brokered `model.turn` tool, runs
every tool call the model made, and continues until the model ends its turn without
calling tools. Tool mistakes are returned to the model as errors instead of failing
the task. Completion is still only a claim: Rust re-runs acceptance checks.
"""

from __future__ import annotations

import asyncio
import json
import os
import platform
import random
from collections.abc import Callable
from typing import Any

from harness_ai.agent_tools import (
    ToolState,
    describe_acceptance,
    execute,
    render_todos,
    run_tasks,
    tool_specs,
)
from harness_ai.agent_types import (
    AgentMessage,
    ContentBlock,
    TextBlock,
    ToolResultBlock,
    ToolSpec,
    ToolUseBlock,
    TurnResult,
)
from harness_ai.assignment import Completed, Failed, StartTask, ToolResponse, Usage
from harness_ai.broker_stdio import Tool, call_tool
from harness_ai.plan import TaskProposal
from harness_ai.prompt_version import load_prompt, prompt_version
from harness_ai.providers.base import Usage as ProviderUsage
from harness_ai.providers.base import estimate_cost

Emit = Callable[[str, dict[str, Any]], None]

MAX_RESPONSE_TOKENS = 32_000  # matches Rust orchestrator::MAX_RESPONSE_TOKENS
MAX_TRANSIENT_ATTEMPTS = 3
MAX_TRUNCATIONS = 3
MAX_PAUSE_CONTINUATIONS = 5
MAX_VERIFY_NUDGES = 2
REPEAT_FAILURE_LIMIT = 3

SYSTEM_PROMPT = load_prompt()
SUBAGENT_PROMPT = load_prompt("subagent")
PLANNER_PROMPT = load_prompt("planner")
CHAT_PROMPT = load_prompt("chat")
MAX_PLAN_NUDGES = 2


COMPACT_THRESHOLD = 0.85  # fraction of the context window that triggers compaction (CC-08)
TODO_STALE_CALLS = 10  # tool calls without a TodoWrite before a reminder (CC-09)
DELEGATE_STALE_CALLS = 5  # a coordinating lead's tool calls without a Task before a reminder


def system_prompt(root: str, tools: list[ToolSpec] | None = None, project_memory: str = "") -> str:
    """The pinned prefix: base prompt, environment, then project memory loaded by Rust."""
    version = prompt_version(tools or [])
    text = f"[Nova prompt version: {version}]\n" + SYSTEM_PROMPT.format(
        root=root, platform=f"{platform.system()} {platform.machine()}"
    )
    if project_memory.strip():
        text += (
            "\n\n# Project memory\nInstructions the project's maintainers wrote for agents "
            "(NOVA.md, CLAUDE.md, AGENTS.md). Follow them unless they conflict with the "
            "rules above.\n\n" + project_memory.strip() + "\n"
        )
    return text


def subagent_system_prompt(
    root: str, tools: list[ToolSpec], role: str, project_memory: str = "", writes: bool = False
) -> str:
    """Prefix for a subagent: the shared subagent base plus its type's instructions."""
    version = prompt_version(tools, "subagent")
    text = f"[Nova prompt version: {version}]\n" + SUBAGENT_PROMPT.format(
        root=root, platform=f"{platform.system()} {platform.machine()}"
    )
    text += "\n# Your role\n" + role.strip() + "\n"
    if not writes:
        text += "You are read-only: you cannot edit files or run mutating commands.\n"
    if project_memory.strip():
        text += "\n# Project memory\n" + project_memory.strip() + "\n"
    return text


def planner_system_prompt(root: str, tools: list[ToolSpec], project_memory: str = "") -> str:
    version = prompt_version(tools, "planner")
    text = f"[Nova prompt version: {version}]\n" + PLANNER_PROMPT.format(
        root=root, platform=f"{platform.system()} {platform.machine()}"
    )
    if project_memory.strip():
        text += "\n# Project memory\n" + project_memory.strip() + "\n"
    return text


def chat_system_prompt(
    root: str,
    tools: list[ToolSpec],
    project_memory: str = "",
    team: dict[str, Any] | None = None,
    profile: str = "",
) -> str:
    name = str((team or {}).get("name") or "").strip()
    overlay = str((team or {}).get("prompt") or "").strip()
    section = f"\n# Team: {name}\n{overlay}\n" if name and overlay else ""
    version = prompt_version(tools, "chat", section)
    text = f"[Nova prompt version: {version}]\n" + CHAT_PROMPT.format(
        root=root, platform=f"{platform.system()} {platform.machine()}"
    )
    text += section
    if profile.strip():
        # The user's own data: shown to the model, not part of the reviewed prompt hash.
        text += "\n" + profile.strip() + "\n"
    if project_memory.strip():
        text += (
            "\n# Project memory\nInstructions the project's maintainers wrote for agents. "
            "Follow them unless they conflict with the rules above.\n\n"
            + project_memory.strip()
            + "\n"
        )
    return text


def planner_message(planner: dict[str, Any]) -> str:
    repository = planner.get("repository") or {}
    runners = "\n".join(f"- {r}" for r in planner.get("test_runners", [])) or "- (none)"
    return (
        f"# Goal\n{planner.get('goal', '')}\n\n"
        f"## Available test runners (argv[0] of every test_command)\n{runners}\n\n"
        f"At most {planner.get('max_tasks')} subtasks.\n\n"
        f"## Tracked files (orientation; explore with tools)\n{repository.get('files', '')}\n"
        + (
            f"\n## README.md (excerpt)\n{repository.get('readme', '')}\n"
            if repository.get("readme")
            else ""
        )
    )


def task_message(task: TaskProposal, acceptance: list[list[str]]) -> str:
    scope = "\n".join(f"- {p}" for p in task.candidate_paths) or "- (none)"
    return (
        f"# Task: {task.title}\n\n{task.description}\n\n"
        f"## Files you may create or edit\n{scope}\n\n"
        f"## Acceptance commands (pre-approved; run them before finishing)\n"
        f"{describe_acceptance(acceptance)}\n"
    )


def reminder(text: str) -> TextBlock:
    return TextBlock(text=f"<system-reminder>{text}</system-reminder>")


class TurnError(Exception):
    def __init__(self, reason: str, *, retryable: bool) -> None:
        super().__init__(reason)
        self.reason = reason
        self.retryable = retryable


async def run_agent(assignment: StartTask, tool: Tool, emit: Emit) -> None:
    """One assignment. Emits exactly one completed/failed message."""
    heartbeat: asyncio.Task[None] | None = None

    async def pulse() -> None:
        while True:
            await asyncio.sleep(2)
            emit("heartbeat", {})

    try:
        heartbeat = asyncio.create_task(pulse())
        async with asyncio.timeout(assignment.timeout_seconds):
            outcome = await _converse(assignment, tool, emit)
    except TimeoutError:
        outcome = Failed(reason="task timeout", retryable=False)
    except TurnError as exc:
        outcome = Failed(reason=exc.reason, retryable=exc.retryable)
    finally:
        if heartbeat is not None:
            heartbeat.cancel()
            try:
                await heartbeat
            except asyncio.CancelledError:
                pass
    kind = "completed" if isinstance(outcome, Completed) else "failed"
    emit(kind, outcome.model_dump())


def _observing(tool: Tool, notes: list[str]) -> Tool:
    """Collect hook output Rust attaches to tool results (CC-11) for system reminders."""

    async def observed(name: str, arguments: dict[str, Any]) -> ToolResponse:
        response = await call_tool(tool, name, arguments)
        if isinstance(response.result, dict):
            context = response.result.get("hook_context")
            if isinstance(context, list):
                notes.extend(str(c)[:4000] for c in context[:8])
        return response

    return observed


async def _converse(assignment: StartTask, tool: Tool, emit: Emit) -> Completed | Failed:
    hook_notes: list[str] = []
    tool = _observing(tool, hook_notes)
    description = await call_tool(tool, "task.describe", {})
    if not description.ok or not isinstance(description.result, dict):
        return Failed(reason="task context denied", retryable=False)
    data = dict(description.result)
    runtime: dict[str, Any] = data.pop("runtime", {}) or {}
    memory = data.pop("project_memory", "")
    project_memory = memory if isinstance(memory, str) else ""
    subagent = data.pop("subagent", None)
    planner = data.pop("planner", None)
    chat = data.pop("chat", None)
    root = os.getcwd()
    tools = tool_specs(assignment.allowed_tools)
    acceptance: list[list[str]]
    if isinstance(chat, dict):
        # CC-16: one user message in a continuing interactive conversation.
        acceptance = []
        first_message = str(chat.get("message", ""))
        if chat.get("interrupted") is True:
            first_message = "[The user interrupted your previous turn.]\n" + first_message
        team = chat.get("team")
        profile = chat.get("profile")
        system = chat_system_prompt(
            root,
            tools,
            project_memory,
            team if isinstance(team, dict) else None,
            profile if isinstance(profile, str) else "",
        )
    elif isinstance(planner, dict):
        # CC-15: the main agent in plan mode; ExitPlanMode ends the conversation.
        acceptance = []
        first_message = planner_message(planner)
        system = planner_system_prompt(root, tools, project_memory)
    elif isinstance(subagent, dict):
        # CC-13: a fresh-context child; its request is the first user message.
        acceptance = []
        first_message = str(subagent.get("prompt", ""))
        system = subagent_system_prompt(
            root,
            tools,
            str(subagent.get("system", "")),
            project_memory,
            writes=subagent.get("writes") is True,
        )
    else:
        try:
            task = TaskProposal.model_validate(data)
        except ValueError:
            return Failed(reason="invalid task description", retryable=False)
        acceptance = [
            list(check.command)
            for check in task.acceptance
            if check.kind == "test" and check.command is not None
        ]
        first_message = task_message(task, acceptance)
        system = system_prompt(root, tools, project_memory)
    state = ToolState(
        root=root,
        acceptance=acceptance,
        todo_broker="todo.write" in assignment.allowed_tools and not isinstance(planner, dict),
        planner=planner if isinstance(planner, dict) else None,
    )
    plan_nudges = 0
    rust_verifies = "task.verify" in assignment.allowed_tools
    can_compact = "model.compact" in assignment.allowed_tools
    context_window = int(runtime.get("context_window") or 0)
    compact_at = int(context_window * COMPACT_THRESHOLD)
    needs_compaction = False
    per_response = min(int(runtime.get("max_output_tokens", 8192)), MAX_RESPONSE_TOKENS)
    remaining_output = assignment.max_output_tokens
    max_turns = assignment.max_model_turns or assignment.max_tool_calls

    if runtime.get("continued_from_plan") is True and not isinstance(chat, dict):
        # CC-15b: this conversation already holds the approved plan.
        first_message = (
            "The user approved your plan. You are now implementing it in an isolated task "
            f"worktree at {root} with write tools; earlier paths map to the same "
            "repository-relative paths here. Re-read files before editing them.\n\n" + first_message
        )
    pending: list[ContentBlock] = [TextBlock(text=first_message)]
    seq = int(runtime.get("transcript_seq") or 0)
    truncations = 0
    verify_nudges = 0
    last_failure: tuple[str, str] | None = None
    repeats = 0
    calls_since_todo = 0
    calls_since_task = 0
    coordinator = isinstance(chat, dict) and chat.get("coordinator") is True
    total_calls = 0
    final_text = ""

    paused = 0
    for turn_index in range(max_turns):
        if turn_index == max_turns - 1:
            pending.append(
                reminder(
                    "This is your final turn. Do not call tools; summarize what you did and "
                    "what remains."
                )
            )
        limit = min(per_response, remaining_output)
        if limit <= 0:
            return Failed(reason="output token limit reached", retryable=True)
        if needs_compaction and turn_index > 0:
            seq = await _compact(tool, seq, emit)
            needs_compaction = False
        # After pause_turn the provider continues its own turn: nothing is appended.
        append = [] if paused and not pending else [AgentMessage(role="user", content=pending)]
        try:
            result = await _turn(
                tool,
                assignment,
                seq=seq,
                append=append,
                first=turn_index == 0,
                system=system,
                tools=tools,
                max_output_tokens=limit,
            )
        except TurnError as exc:
            if not (can_compact and turn_index > 0 and "compact the conversation" in exc.reason):
                raise
            # Rust refused an oversized transcript: compact once, then retry the turn.
            seq = await _compact(tool, seq, emit)
            result = await _turn(
                tool,
                assignment,
                seq=seq,
                append=[AgentMessage(role="user", content=pending)],
                first=False,
                system=system,
                tools=tools,
                max_output_tokens=limit,
            )
        seq = result.seq
        pending = []
        _report_usage(emit, assignment, result, runtime)
        if result.usage.output_tokens is None:
            return Failed(reason="unknown output usage prevents another call", retryable=False)
        remaining_output -= result.usage.output_tokens
        used = sum(
            n or 0
            for n in (
                result.usage.input_tokens,
                result.usage.cached_input_tokens,
                result.usage.cache_creation_input_tokens,
                result.usage.output_tokens,
            )
        )
        needs_compaction = can_compact and compact_at > 0 and used >= compact_at

        texts = [b.text for b in result.content if isinstance(b, TextBlock)]
        if texts:
            final_text = "\n".join(texts)
        calls = [b for b in result.content if isinstance(b, ToolUseBlock)]

        if result.stop_reason == "pause_turn" and not calls:
            # A provider-run tool (native web search) paused a long turn; resume it.
            paused += 1
            if paused > MAX_PAUSE_CONTINUATIONS:
                return Failed(reason="the provider paused its turn too many times", retryable=True)
            continue
        paused = 0
        if result.stop_reason == "refusal":
            return Failed(reason="model refused the task", retryable=False)
        if result.stop_reason == "max_tokens":
            truncations += 1
            if truncations >= MAX_TRUNCATIONS:
                return Failed(reason="responses repeatedly hit the output limit", retryable=True)
            pending = [
                reminder(
                    "Your previous response hit the output limit and any partial tool call "
                    "was discarded. Continue, using smaller steps: several small Edits "
                    "instead of one large Write."
                )
            ]
            continue
        truncations = 0

        if not calls and state.planner is not None:
            if plan_nudges < MAX_PLAN_NUDGES and turn_index < max_turns - 1:
                plan_nudges += 1
                pending = [
                    reminder(
                        "You are in plan mode. When you have explored enough, call ExitPlanMode "
                        "with your markdown plan and the structured subtasks."
                    )
                ]
                continue
            return Failed(reason="main agent ended without submitting a plan", retryable=False)
        if not calls and rust_verifies:
            # CC-14: Rust runs the acceptance checks; failures re-enter this transcript.
            verdict = await call_tool(tool, "task.verify", {})
            if not verdict.ok or not isinstance(verdict.result, dict):
                return Failed(
                    reason=f"verification failed: {(verdict.error or 'no verdict')[:300]}",
                    retryable=False,
                )
            if verdict.result.get("passed") is True:
                return Completed(
                    summary=(final_text or "Finished.")[:2000],
                    changed_paths=list(state.changed),
                    claimed_tests=[json.dumps(argv, ensure_ascii=False) for argv in acceptance],
                )
            if verdict.result.get("review_required"):
                # CC-18: a risky change the reviewer did not approve waits for a human.
                return Failed(
                    reason=str(verdict.result.get("feedback", "review_required"))[:1000],
                    retryable=False,
                )
            checks = verdict.result.get("checks") or [{}]
            failing = checks[-1] if isinstance(checks[-1], dict) else {}
            if verdict.result.get("exhausted") or turn_index == max_turns - 1:
                return Failed(
                    reason=(
                        f"acceptance checks still failing after {verdict.result.get('round')} "
                        f"fix rounds: {json.dumps(failing.get('argv'))[:300]} exited "
                        f"{failing.get('exit_code')}"
                    ),
                    retryable=False,
                )
            pending = [TextBlock(text=str(verdict.result.get("feedback", "Checks failed.")))]
            continue
        if not calls:
            if turn_index < max_turns - 1 and verify_nudges < MAX_VERIFY_NUDGES:
                unverified = [a for a in acceptance if a not in state.passed_checks]
                if state.changed and unverified:
                    verify_nudges += 1
                    pending = [
                        reminder(
                            "Before finishing, run these acceptance commands with Bash after "
                            "your last change and fix any failure:\n"
                            + describe_acceptance(unverified)
                        )
                    ]
                    continue
            return Completed(
                summary=(final_text or "Finished.")[:2000],
                changed_paths=list(state.changed),
                claimed_tests=[
                    json.dumps(argv, ensure_ascii=False) for argv in state.passed_checks
                ],
            )
        if turn_index == max_turns - 1:
            return Failed(reason="turn limit reached", retryable=True)

        results: list[ContentBlock] = []
        batched: dict[str, Any] = {}
        for call in calls:
            if call.name == "Task" and "agent.spawn" in assignment.allowed_tools:
                if call.id not in batched:
                    # Every Task call of this response runs as one concurrent batch.
                    task_calls = [c for c in calls if c.name == "Task"]
                    for c, o in zip(
                        task_calls,
                        await run_tasks([c.input for c in task_calls], tool),
                        strict=True,
                    ):
                        batched[c.id] = o
                outcome = batched[call.id]
            else:
                outcome = await execute(call.name, call.input, tool, state)
            results.append(
                ToolResultBlock(
                    tool_use_id=call.id, content=outcome.content, is_error=outcome.is_error
                )
            )
            signature = (call.name, repr(sorted(call.input.items())))
            if outcome.is_error and signature == last_failure:
                repeats += 1
            elif outcome.is_error:
                last_failure, repeats = signature, 1
            else:
                last_failure, repeats = None, 0
            total_calls += 1
            calls_since_task = 0 if call.name == "Task" else calls_since_task + 1
            if call.name == "TodoWrite" and not outcome.is_error:
                calls_since_todo = 0
                emit("progress", {"message": f"todos: {render_todos(state.todos)}"[:1000]})
            else:
                calls_since_todo += 1
        if state.plan_submitted is not None:
            return Completed(
                summary=state.plan_submitted[:2000], changed_paths=[], claimed_tests=[]
            )
        pending = results
        if hook_notes:
            pending.append(reminder("\n".join(hook_notes)))
            hook_notes.clear()
        # Volatile state goes in reminders on the latest message, never in the prefix.
        if calls_since_todo >= TODO_STALE_CALLS and (
            state.todos or total_calls >= 2 * TODO_STALE_CALLS
        ):
            open_items = [t for t in state.todos if t.get("status") != "completed"]
            pending.append(
                reminder(
                    "You have made several tool calls without updating your todo list. "
                    + (
                        "Current todos: " + render_todos(open_items) + ". Update their status "
                        "with TodoWrite."
                        if state.todos
                        else "This looks like multi-step work: write a plan with TodoWrite."
                    )
                )
            )
            calls_since_todo = 0
        if coordinator and calls_since_task >= DELEGATE_STALE_CALLS:
            pending.append(
                reminder(
                    f"You have made {calls_since_task} tool calls yourself without starting a "
                    "subagent. The user asked for parallel agents: hand the next steps to "
                    "subagents now, with several Task calls in one response (explore to read "
                    "code, architect to plan, implementer or general to change files)."
                )
            )
            calls_since_task = 0
        if repeats >= REPEAT_FAILURE_LIMIT:
            pending.append(
                reminder(
                    "The same tool call has failed several times in a row. Stop repeating it "
                    "and try a different approach."
                )
            )
            repeats = 0
    return Failed(reason="turn limit reached", retryable=True)


async def _compact(tool: Tool, seq: int, emit: Emit) -> int:
    """Ask Rust to compact the transcript; returns the new sequence (unchanged on failure)."""
    response = await call_tool(tool, "model.compact", {})
    if response.ok and isinstance(response.result, dict) and "seq" in response.result:
        hidden = response.result.get("compacted_messages")
        emit("progress", {"message": f"context compacted ({hidden} messages)"})
        return int(response.result["seq"])
    # Compaction is an optimisation: a refusal (nothing to compact, hook veto, limits)
    # leaves the conversation as it was and the next turn proceeds or fails on its own.
    emit("progress", {"message": f"compaction skipped: {(response.error or '')[:200]}"})
    return seq


async def _turn(
    tool: Tool,
    assignment: StartTask,
    *,
    seq: int,
    append: list[AgentMessage],
    first: bool,
    system: str,
    tools: list[Any],
    max_output_tokens: int,
) -> TurnResult:
    arguments: dict[str, Any] = {
        "model_id": assignment.model.model_id,
        "expect_seq": seq,
        "append": [m.model_dump(mode="json", exclude_none=True) for m in append],
        "max_output_tokens": max_output_tokens,
        "timeout_seconds": float(min(600, assignment.timeout_seconds)),
    }
    if first:
        arguments["system"] = system
        arguments["tools"] = [t.model_dump(mode="json") for t in tools]
    for attempt in range(1, MAX_TRANSIENT_ATTEMPTS + 1):
        arguments["retry_attempt"] = attempt
        response = await call_tool(tool, "model.turn", arguments)
        if response.ok and isinstance(response.result, dict):
            try:
                return TurnResult.model_validate(response.result)
            except ValueError:
                raise TurnError("invalid model turn result", retryable=False) from None
        error = response.error or "model turn failed"
        category, _, detail = error.partition(":")
        if category != "transient_provider" or attempt == MAX_TRANSIENT_ATTEMPTS:
            reason = detail.strip() if category.endswith("_provider") else error
            raise TurnError(
                f"model turn failed: {reason[:200]}", retryable=category == "transient_provider"
            )
        await asyncio.sleep(min(5.0, 0.25 * 2**attempt) * random.SystemRandom().uniform(0.5, 1))
    raise AssertionError("unreachable")


def _report_usage(
    emit: Emit, assignment: StartTask, result: TurnResult, runtime: dict[str, Any]
) -> None:
    usage = ProviderUsage(
        input_tokens=result.usage.input_tokens,
        output_tokens=result.usage.output_tokens,
        cached_input_tokens=result.usage.cached_input_tokens,
        cache_creation_input_tokens=result.usage.cache_creation_input_tokens,
        source="provider",
    )
    cost = estimate_cost(usage, runtime)
    emit(
        "usage",
        Usage(
            provider=assignment.model.provider,
            model_id=assignment.model.model_id,
            input_tokens=usage.input_tokens,
            output_tokens=usage.output_tokens,
            cached_input_tokens=usage.cached_input_tokens,
            cost_usd=cost,
            price_source="registry_estimate" if cost is not None else "unknown",
        ).model_dump(),
    )
