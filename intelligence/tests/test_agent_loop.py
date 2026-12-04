"""CC-04: the tool-use agent loop against a scripted fake broker (no Rust, no network)."""

import asyncio
import json
import shlex
from pathlib import Path
from typing import Any

from harness_ai.agent_loop import run_agent
from harness_ai.agent_types import AgentMessage, validate_transcript
from harness_ai.assignment import ModelRef, StartTask, ToolResponse

CHECK = ["python", "-m", "pytest", "-q"]


def text(value: str) -> dict[str, Any]:
    return {"type": "text", "text": value}


def call(ident: str, name: str, **arguments: Any) -> dict[str, Any]:
    return {"type": "tool_use", "id": ident, "name": name, "input": arguments}


class FakeBroker:
    """Plays Rust: keeps the transcript, answers model.turn from a script, fakes repo/cmd."""

    def __init__(self, script: list[list[dict[str, Any]]], **options: Any) -> None:
        self.script = list(script)
        self.transcript: list[AgentMessage] = []
        self.turn_requests: list[dict[str, Any]] = []
        self.broker_calls: list[tuple[str, dict[str, Any]]] = []
        self.transient_failures = options.get("transient_failures", 0)
        self.stop_reasons: dict[int, str] = options.get("stop_reasons", {})
        self.files: dict[str, str] = options.get(
            "files", {"app.py": "def add(a, b):\n    return a - b\n"}
        )
        self.test_exit = options.get("test_exit", 0)
        self.shells: dict[str, list[str]] = {}
        self.project_memory: str | None = options.get("project_memory")
        self.verdicts: list[dict[str, Any]] = list(options.get("verdicts", []))
        self.context_window: int = options.get("context_window", 200_000)
        self.compactions = 0

    def __call__(self, name: str, args: dict[str, Any]) -> ToolResponse:
        if name == "task.describe":
            task = json.loads(
                (
                    Path(__file__).resolve().parents[2] / "tests/fixtures/plans/valid_plan.json"
                ).read_text()
            )["tasks"][0]
            task["acceptance"] = [{"kind": "test", "command": CHECK}]
            task["candidate_paths"] = ["app.py"]
            task["runtime"] = {
                "max_output_tokens": 4000,
                "context_byte_cap": 65536,
                "context_window": self.context_window,
                "input_usd_per_million_tokens": 1,
                "output_usd_per_million_tokens": 2,
            }
            if self.project_memory is not None:
                task["project_memory"] = self.project_memory
            return ToolResponse(ok=True, result=task)
        if name == "model.turn":
            return self.turn(args)
        self.broker_calls.append((name, args))
        if name == "repo.read":
            content = self.files.get(args["path"])
            if content is None:
                return ToolResponse(ok=False, error="error: path does not exist")
            return ToolResponse(
                ok=True,
                result={"content": content.rstrip("\n"), "start_line": 1, "truncated": False},
            )
        if name == "repo.patch":
            path = args["path"]
            if "content" in args:
                self.files[path] = args["content"]
                return ToolResponse(ok=True, result={"path": path})
            current = self.files.get(path, "")
            if current.count(args["old"]) != 1:
                return ToolResponse(ok=False, error="no_match: old text not found")
            self.files[path] = current.replace(args["old"], args["new"])
            return ToolResponse(ok=True, result={"path": path})
        if name == "repo.glob":
            return ToolResponse(ok=True, result={"paths": sorted(self.files), "truncated": False})
        if name == "repo.search":
            return ToolResponse(ok=True, result={"matches": [], "truncated": False})
        if name == "cmd.run":
            command = args.get("command", "")
            if any(op in command for op in (" | ", "; rm", " && ", " > ", "$(")):
                return ToolResponse(
                    ok=False, error="approval_required: shell command needs approval"
                )
            argv = shlex.split(command) if command else args["argv"]
            if args.get("run_in_background"):
                self.shells["sh-1"] = argv
                return ToolResponse(ok=True, result={"shell_id": "sh-1", "running": True})
            exit_code = self.test_exit if argv == CHECK else 0
            return ToolResponse(
                ok=True,
                result={
                    "exit_code": exit_code,
                    "argv": argv,
                    "cwd": ".",
                    "timed_out": False,
                    "stdout": "1 passed",
                    "stderr": "",
                },
            )
        if name == "agent.spawn":
            return ToolResponse(
                ok=True,
                result={
                    "results": [
                        {
                            "description": t["description"],
                            "subagent_type": t["subagent_type"],
                            "ok": True,
                            "result": f"report for {t['description']}",
                        }
                        for t in args["tasks"]
                    ]
                },
            )
        if name == "model.compact":
            self.compactions += 1
            return ToolResponse(
                ok=True, result={"seq": len(self.transcript), "compacted_messages": 3}
            )
        if name == "task.verify":
            return ToolResponse(ok=True, result=self.verdicts.pop(0))
        if name == "todo.write":
            if sum(t["status"] == "in_progress" for t in args["todos"]) > 1:
                return ToolResponse(ok=False, error="invalid_todos: at most one in_progress")
            return ToolResponse(ok=True, result=args)
        if name in ("cmd.output", "cmd.kill"):
            if args["shell_id"] not in self.shells:
                return ToolResponse(ok=False, error="not_found: unknown shell_id for this agent")
            if name == "cmd.output":
                return ToolResponse(
                    ok=True, result={"shell_id": "sh-1", "running": True, "stdout": "serving"}
                )
            del self.shells[args["shell_id"]]
            return ToolResponse(
                ok=True,
                result={"running": False, "killed": True, "exit_code": None, "stdout": "serving"},
            )
        raise AssertionError(name)

    def turn(self, args: dict[str, Any]) -> ToolResponse:
        self.turn_requests.append(json.loads(json.dumps(args)))
        if self.transient_failures:
            self.transient_failures -= 1
            return ToolResponse(ok=False, error="transient_provider: provider HTTP 529")
        expected = args["expect_seq"]
        append = [AgentMessage.model_validate(m) for m in args["append"]]
        if len(self.transcript) == expected:
            self.transcript.extend(append)
        else:
            assert self.transcript[expected:] == append, "non-idempotent retry"
        validate_transcript(self.transcript)
        index = len([m for m in self.transcript if m.role == "assistant"])
        content = self.script[index] if index < len(self.script) else [text("Done.")]
        stop = self.stop_reasons.get(index) or (
            "tool_use" if any(b["type"] == "tool_use" for b in content) else "end_turn"
        )
        self.transcript.append(
            AgentMessage.model_validate({"role": "assistant", "content": content})
        )
        return ToolResponse(
            ok=True,
            result={
                "content": content,
                "stop_reason": stop,
                "usage": {"input_tokens": 100, "output_tokens": 20},
                "seq": len(self.transcript),
            },
        )

    def user_messages(self) -> list[AgentMessage]:
        return [m for m in self.transcript if m.role == "user"]


def run(
    broker: FakeBroker, max_turns: int = 20, extra_tools: tuple[str, ...] = ()
) -> list[tuple[str, dict[str, Any]]]:
    events: list[tuple[str, dict[str, Any]]] = []
    assignment = StartTask(
        role="agent",
        worktree_id="wt",
        model=ModelRef(provider="anthropic", model_id="claude-sonnet-5-5"),
        context_manifest_hash="h",
        allowed_tools=[
            "task.describe",
            "repo.read",
            "repo.patch",
            "repo.glob",
            "repo.search",
            "cmd.run",
            "model.turn",
            *extra_tools,
        ],
        max_tool_calls=100,
        max_model_turns=max_turns,
        max_output_tokens=100_000,
        timeout_seconds=30,
    )
    asyncio.run(run_agent(assignment, broker, lambda k, p: events.append((k, p))))
    return events


def results_of(message: AgentMessage) -> list[Any]:
    return [b for b in message.content if b.type == "tool_result"]


FIX = [
    [
        text("Let me look."),
        call("t1", "Read", file_path="app.py"),
        call("t2", "Glob", pattern="**/*.py"),
    ],
    [call("t3", "Edit", file_path="app.py", old_string="return a - b", new_string="return a + b")],
    [call("t4", "Bash", command="python -m pytest -q")],
    [text("Fixed add() in app.py; python -m pytest -q passes.")],
]


def test_fix_task_end_to_end_with_parallel_reads() -> None:
    broker = FakeBroker(FIX)
    events = run(broker)
    kind, payload = events[-1]
    assert kind == "completed", payload
    assert payload["changed_paths"] == ["app.py"]
    assert payload["claimed_tests"] == [json.dumps(CHECK)]
    assert "app.py" in payload["summary"]
    assert broker.files["app.py"].endswith("return a + b\n")
    # Both tool calls of the first turn were answered, in order, in one user message.
    first_results = results_of(broker.user_messages()[1])
    assert [r.tool_use_id for r in first_results] == ["t1", "t2"]
    assert first_results[0].content.startswith("     1\tdef add(a, b):")
    assert [e[0] for e in events].count("usage") == 4


def test_prefix_sent_only_on_first_turn() -> None:
    broker = FakeBroker(FIX)
    run(broker)
    assert "system" in broker.turn_requests[0] and "tools" in broker.turn_requests[0]
    names = [t["name"] for t in broker.turn_requests[0]["tools"]]
    assert names == ["Read", "Edit", "MultiEdit", "Write", "Glob", "Grep", "Bash", "TodoWrite"]
    assert all("system" not in r and "tools" not in r for r in broker.turn_requests[1:])
    assert [r["expect_seq"] for r in broker.turn_requests] == [0, 2, 4, 6]


def test_bad_tool_args_returned_as_error_and_loop_continues() -> None:
    broker = FakeBroker(
        [
            [call("a", "Read", path="app.py")],  # wrong argument name
            [call("b", "Read", file_path="app.py")],
            [text("Read it.")],
        ]
    )
    events = run(broker)
    assert events[-1][0] == "completed"
    error = results_of(broker.user_messages()[1])[0]
    assert error.is_error and "file_path" in error.content


def test_unknown_tool_does_not_fail_task() -> None:
    broker = FakeBroker([[call("a", "Teleport", where="prod")], [text("Okay.")]])
    events = run(broker)
    assert events[-1][0] == "completed"
    result = results_of(broker.user_messages()[1])[0]
    assert result.is_error and "Unknown tool" in result.content


def test_malformed_json_arguments_are_reported() -> None:
    broker = FakeBroker([[call("a", "Read", __invalid_arguments__="{bad")], [text("Okay.")]])
    run(broker)
    assert "Invalid JSON" in results_of(broker.user_messages()[1])[0].content


def test_end_turn_without_tools_ends_loop() -> None:
    broker = FakeBroker([[text("Nothing to change.")]])
    events = run(broker)
    kind, payload = events[-1]
    assert kind == "completed"
    assert payload["summary"] == "Nothing to change."
    assert payload["changed_paths"] == [] and payload["claimed_tests"] == []
    assert len(broker.turn_requests) == 1


def test_unverified_change_gets_a_verification_nudge() -> None:
    broker = FakeBroker(
        [
            [call("e", "Write", file_path="app.py", content="x = 1\n")],
            [text("Done (untested).")],
            [call("t", "Bash", command="python -m pytest -q")],
            [text("Done and tested.")],
        ]
    )
    events = run(broker)
    assert events[-1][0] == "completed"
    nudge = broker.user_messages()[2].content[0]
    assert nudge.type == "text" and "python -m pytest -q" in nudge.text
    assert events[-1][1]["claimed_tests"] == [json.dumps(CHECK)]


def test_failed_check_is_not_claimed() -> None:
    broker = FakeBroker(FIX, test_exit=1)
    events = run(broker)
    assert events[-1][1]["claimed_tests"] == []
    bash = results_of(broker.user_messages()[3])[0]
    assert bash.is_error and bash.content.startswith("exit code: 1")


def test_max_tokens_continues_with_reminder() -> None:
    broker = FakeBroker(
        [[text("Writing a very long")], [text("Done.")]], stop_reasons={0: "max_tokens"}
    )
    events = run(broker)
    assert events[-1][0] == "completed"
    first = broker.user_messages()[1].content[0]
    assert first.type == "text" and "output limit" in first.text


def test_identical_failure_x3_injects_reminder() -> None:
    bad = [call(f"r{i}", "Read", file_path="missing.py") for i in range(1)]
    script = [[{**bad[0], "id": f"r{i}"}] for i in range(3)] + [[text("Giving up.")]]
    broker = FakeBroker(script)
    run(broker)
    last_user = broker.user_messages()[3]
    assert any(b.type == "text" and "different approach" in b.text for b in last_user.content)


def test_transient_errors_retry_idempotently() -> None:
    broker = FakeBroker([[text("Done.")]], transient_failures=2)
    events = run(broker)
    assert events[-1][0] == "completed"
    assert [r["retry_attempt"] for r in broker.turn_requests] == [1, 2, 3]
    assert {r["expect_seq"] for r in broker.turn_requests} == {0}


def test_permanent_turn_error_fails_task_with_reason() -> None:
    broker = FakeBroker([[text("x")]])
    broker.turn = lambda args: ToolResponse(ok=False, error="task spend cap exhausted")  # type: ignore[method-assign]
    events = run(broker)
    assert events[-1] == (
        "failed",
        {"reason": "model turn failed: task spend cap exhausted", "retryable": False},
    )


def test_shell_operators_are_delegated_for_rust_approval() -> None:
    broker = FakeBroker([[call("a", "Bash", command="pytest | tee log")], [text("ok")]])
    run(broker)
    assert [c for c in broker.broker_calls if c[0] == "cmd.run"]
    assert "approval_required" in results_of(broker.user_messages()[1])[0].content


def test_absolute_paths_outside_root_are_rejected() -> None:
    broker = FakeBroker([[call("a", "Read", file_path="/etc/passwd")], [text("ok")]])
    run(broker)
    result = results_of(broker.user_messages()[1])[0]
    assert result.is_error and "outside the working directory" in result.content
    assert not broker.broker_calls


def test_final_turn_reminder_and_limit() -> None:
    loop = [[call(f"g{i}", "Glob", pattern="*")] for i in range(5)]
    broker = FakeBroker(loop)
    events = run(broker, max_turns=3)
    assert events[-1] == ("failed", {"reason": "turn limit reached", "retryable": True})
    final_request = broker.turn_requests[-1]["append"][0]["content"]
    assert "final turn" in final_request[-1]["text"]


def test_quoted_operators_are_ordinary_arguments() -> None:
    command = 'python -c "import app; assert app.add(1, 2) == 3"'
    broker = FakeBroker([[call("a", "Bash", command=command)], [text("ok")]])
    run(broker)
    runs = [c for c in broker.broker_calls if c[0] == "cmd.run"]
    assert runs == [("cmd.run", {"command": command})]
    for bare in ("pytest; rm -rf x", "pytest && echo ok", "pytest > log", "echo $(whoami)"):
        broker = FakeBroker([[call("a", "Bash", command=bare)], [text("ok")]])
        run(broker)
        assert [c for c in broker.broker_calls if c[0] == "cmd.run"], bare
        assert results_of(broker.user_messages()[1])[0].is_error


def test_exact_edit_tools_delegate_atomically_to_rust() -> None:
    from harness_ai.agent_tools import ToolState, execute

    seen: list[tuple[str, dict[str, Any]]] = []

    def broker(name: str, args: dict[str, Any]) -> ToolResponse:
        seen.append((name, args))
        return ToolResponse(ok=True, result={"snippet": "     1\tchanged"})

    state = ToolState(root="/fixture", acceptance=[])
    result = asyncio.run(
        execute(
            "Edit",
            {
                "file_path": "a.py",
                "old_string": "x",
                "new_string": "y",
                "replace_all": True,
            },
            broker,
            state,
        )
    )
    assert not result.is_error
    assert seen[-1] == ("repo.patch", {"path": "a.py", "old": "x", "new": "y", "replace_all": True})
    result = asyncio.run(
        execute(
            "MultiEdit",
            {
                "file_path": "a.py",
                "edits": [
                    {"old_string": "y", "new_string": "z"},
                    {"old_string": "z", "new_string": "done", "replace_all": True},
                ],
            },
            broker,
            state,
        )
    )
    assert not result.is_error
    assert len(seen) == 2  # One broker call for the entire atomic batch.
    assert seen[-1] == (
        "repo.patch",
        {
            "path": "a.py",
            "edits": [
                {"old": "y", "new": "z", "replace_all": False},
                {"old": "z", "new": "done", "replace_all": True},
            ],
        },
    )
    assert "     1\tchanged" in result.content
    assert state.changed == ["a.py"]
    assert state.edits_since_check


def test_background_shell_tools_map_to_rust_shell_control() -> None:
    broker = FakeBroker(
        [
            [call("a", "Bash", command="python -m http.server", run_in_background=True)],
            [call("b", "BashOutput", shell_id="sh-1"), call("c", "KillShell", shell_id="sh-1")],
            [call("d", "BashOutput", shell_id="sh-1")],
            [text("done")],
        ]
    )
    run(broker, extra_tools=("cmd.output", "cmd.kill"))
    names = [t["name"] for t in broker.turn_requests[0]["tools"]]
    assert names[names.index("Bash") + 1 : names.index("Bash") + 3] == ["BashOutput", "KillShell"]
    assert ("cmd.run", {"command": "python -m http.server", "run_in_background": True}) in (
        broker.broker_calls
    )
    started = results_of(broker.user_messages()[1])[0]
    assert "Started background shell sh-1" in started.content and not started.is_error
    polled, killed = results_of(broker.user_messages()[2])
    assert "still running" in polled.content and "serving" in polled.content
    assert killed.content.startswith("[shell killed]") and not killed.is_error
    gone = results_of(broker.user_messages()[3])[0]
    assert gone.is_error and "unknown shell_id" in gone.content


def test_background_shell_tools_hidden_without_grant() -> None:
    broker = FakeBroker([[text("done")]])
    run(broker)
    names = [t["name"] for t in broker.turn_requests[0]["tools"]]
    assert "BashOutput" not in names and "KillShell" not in names


TODO = [
    {"content": "Fix add", "activeForm": "Fixing add", "status": "in_progress"},
    {"content": "Run tests", "activeForm": "Running tests", "status": "pending"},
]


def test_project_memory_in_prefix_and_reminders_do_not_change_prefix_hash() -> None:
    reads = [[call(f"g{i}", "Glob", pattern="*.py")] for i in range(11)]
    broker = FakeBroker(
        [[call("td", "TodoWrite", todos=TODO)], *reads, [text("Done.")]],
        project_memory="## NOVA.md\nAlways run pytest.",
    )
    run(broker, max_turns=30, extra_tools=("todo.write",))
    system = broker.turn_requests[0]["system"]
    assert system.endswith("## NOVA.md\nAlways run pytest.\n")
    assert "# Project memory" in system
    # The prefix is sent once and never again; reminders ride on the latest message.
    assert all("system" not in r for r in broker.turn_requests[1:])
    texts = [b.text for m in broker.user_messages() for b in m.content if b.type == "text"]
    stale = [t for t in texts if "without updating your todo list" in t]
    assert len(stale) == 1 and "Fix add" in stale[0]
    assert stale[0].startswith("<system-reminder>")
    assert ("todo.write", {"todos": TODO}) in broker.broker_calls


def test_todo_write_rejected_by_rust_is_a_tool_error() -> None:
    both = [{**t, "status": "in_progress"} for t in TODO]
    script = [[call("td", "TodoWrite", todos=both)], [text("Done.")]]
    broker = FakeBroker(script)
    run(broker, extra_tools=("todo.write",))
    result = results_of(broker.user_messages()[1])[0]
    assert result.is_error and "in_progress" in result.content


def test_rust_verification_feedback_reenters_transcript() -> None:
    failed = {
        "passed": False,
        "round": 1,
        "exhausted": False,
        "checks": [{"argv": CHECK, "exit_code": 1}],
        "feedback": "Rust ran the acceptance checks: assert 1 == 2 failed.",
    }
    script = [[text("Done.")], [text("Fixed for real.")]]
    broker = FakeBroker(script, verdicts=[failed, {"passed": True, "checks": []}])
    events = run(broker, extra_tools=("task.verify",))
    assert events[-1][0] == "completed", events[-1]
    assert events[-1][1]["summary"] == "Fixed for real."
    feedback = broker.user_messages()[1].content[0]
    assert feedback.type == "text" and "assert 1 == 2" in feedback.text


def test_exhausted_fix_rounds_fail_without_claiming() -> None:
    exhausted = {
        "passed": False,
        "round": 3,
        "exhausted": True,
        "checks": [{"argv": CHECK, "exit_code": 2}],
        "feedback": "No fix rounds remain.",
    }
    broker = FakeBroker([[text("Done.")]], verdicts=[exhausted])
    events = run(broker, extra_tools=("task.verify",))
    kind, payload = events[-1]
    assert kind == "failed" and "after 3 fix rounds" in payload["reason"], payload


def test_compaction_triggers_at_threshold() -> None:
    # Fake usage is 120 tokens per turn: below 85% of 200k, above 85% of 140.
    roomy = FakeBroker(FIX)
    run(roomy, extra_tools=("model.compact",))
    assert roomy.compactions == 0
    tight = FakeBroker(FIX, context_window=140)
    events = run(tight, extra_tools=("model.compact",))
    assert events[-1][0] == "completed"
    assert tight.compactions == 3, "before every turn after the first"
    assert any("context compacted" in p.get("message", "") for k, p in events if k == "progress")
    without_grant = FakeBroker(FIX, context_window=140)
    run(without_grant)
    assert without_grant.compactions == 0


def test_parallel_task_calls_are_one_rust_batch_in_order() -> None:
    script = [
        [
            call("t1", "Task", description="one", prompt="Find A.", subagent_type="explore"),
            call("g1", "Glob", pattern="*.py"),
            call(
                "t2",
                "Task",
                description="two",
                prompt="Find B.",
                subagent_type="explore",
                directory="proj",
            ),
            call("t3", "Task", description="bad", prompt=""),
        ],
        [text("Done.")],
    ]
    broker = FakeBroker(script)
    run(broker, extra_tools=("agent.spawn",))
    spawns = [args for name, args in broker.broker_calls if name == "agent.spawn"]
    assert len(spawns) == 1 and [t["description"] for t in spawns[0]["tasks"]] == ["one", "two"]
    # The working folder is sent only when the model gives one.
    assert "directory" not in spawns[0]["tasks"][0]
    assert spawns[0]["tasks"][1]["directory"] == "proj"
    results = results_of(broker.user_messages()[1])
    assert [r.tool_use_id for r in results] == ["t1", "g1", "t2", "t3"]
    assert "report for one" in results[0].content and "report for two" in results[2].content
    assert results[3].is_error and "prompt" in results[3].content


def test_subagent_mode_uses_its_prompt_and_role() -> None:
    class Child(FakeBroker):
        def __call__(self, name: str, args: dict[str, Any]) -> ToolResponse:
            if name == "task.describe":
                return ToolResponse(
                    ok=True,
                    result={
                        "subagent": {
                            "type": "explore",
                            "prompt": "Where is add defined?",
                            "system": "You are an explore subagent.",
                            "writes": False,
                        },
                        "runtime": {"max_output_tokens": 4000},
                    },
                )
            return super().__call__(name, args)

    broker = Child([[text("add is in app.py:1.")]])
    events = run(broker)
    assert events[-1][0] == "completed" and events[-1][1]["summary"] == "add is in app.py:1."
    first = broker.turn_requests[0]
    assert "Nova subagent" in first["system"] and "explore subagent" in first["system"]
    assert "read-only" in first["system"]
    assert first["append"][0]["content"][0]["text"] == "Where is add defined?"


class Planner(FakeBroker):
    """Plays the Rust planner broker (CC-15)."""

    def __call__(self, name: str, args: dict[str, Any]) -> ToolResponse:
        if name == "task.describe":
            return ToolResponse(
                ok=True,
                result={
                    "planner": {
                        "goal": "Fix add() so it adds",
                        "project_id": "project-1",
                        "test_runners": ["/usr/bin/python3"],
                        "max_tasks": 8,
                        "repository": {"files": "app.py\n", "readme": ""},
                    },
                    "runtime": {"max_output_tokens": 4000},
                },
            )
        if name == "plan.exit":
            self.broker_calls.append((name, args))
            return ToolResponse(ok=True, result={"status": "submitted"})
        return super().__call__(name, args)


PLAN_TASK = {
    "key": "fix-add",
    "title": "Fix add",
    "instructions": "Make add(a, b) return a + b in app.py.",
    "complexity": "low",
    "risk": "low",
    "files": ["app.py"],
    "test_command": ["/usr/bin/python3", "-m", "pytest", "-q"],
}


def test_exit_plan_mode_converts_and_submits_then_stops() -> None:
    bad = {**PLAN_TASK, "test_command": ["sh", "-c", "pytest"]}
    script = [
        [call("r", "Read", file_path="app.py")],
        [call("x1", "ExitPlanMode", plan="# Plan", summary="Fix it.", tasks=[bad])],
        [call("x2", "ExitPlanMode", plan="# Plan\nFix add.", summary="Fix it.", tasks=[PLAN_TASK])],
        [text("should never be requested")],
    ]
    broker = Planner(script)
    events = run(broker, extra_tools=("plan.exit",))
    assert events[-1][0] == "completed" and events[-1][1]["summary"] == "# Plan\nFix add."
    assert len(broker.turn_requests) == 3, "planning stops after a successful ExitPlanMode"
    assert "plan mode" in broker.turn_requests[0]["system"]
    assert "Fix add() so it adds" in broker.turn_requests[0]["append"][0]["content"][0]["text"]
    rejected = results_of(broker.user_messages()[2])[0]
    assert rejected.is_error and "test runner" in rejected.content
    submitted = [a for n, a in broker.broker_calls if n == "plan.exit"]
    assert len(submitted) == 1
    proposal = submitted[0]["proposal"]
    assert proposal["tasks"][0]["candidate_paths"] == ["app.py"]
    assert "manual_priority" not in proposal["tasks"][0]


def test_planner_without_exit_plan_mode_is_nudged_then_fails() -> None:
    broker = Planner([[text("I think it is fine.")]])
    events = run(broker, extra_tools=("plan.exit",))
    assert events[-1][0] == "failed" and "without submitting a plan" in events[-1][1]["reason"]
    assert len(broker.turn_requests) == 3


class PausingBroker(FakeBroker):
    """Like Rust: a resumed turn (nothing appended) joins the paused assistant message."""

    def turn(self, args: dict[str, Any]) -> ToolResponse:
        if args["append"] or not self.transcript or self.transcript[-1].role != "assistant":
            return super().turn(args)
        self.turn_requests.append(json.loads(json.dumps(args)))
        content = [
            {
                "type": "server_tool",
                "block": {"type": "web_search_tool_result", "tool_use_id": "srv1", "content": []},
            },
            text("Done after searching."),
        ]
        self.transcript[-1].content.extend(
            AgentMessage.model_validate({"role": "assistant", "content": content}).content
        )
        return ToolResponse(
            ok=True,
            result={
                "content": content,
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 100, "output_tokens": 20, "server_tool_requests": 1},
                "seq": len(self.transcript),
            },
        )


def test_pause_turn_resumes_without_a_new_user_message() -> None:
    paused = [
        {
            "type": "server_tool",
            "block": {
                "type": "server_tool_use",
                "id": "srv1",
                "name": "web_search",
                "input": {"query": "tokio release"},
            },
        }
    ]
    broker = PausingBroker([paused], stop_reasons={0: "pause_turn"})
    events = run(broker)
    assert broker.turn_requests[1]["append"] == []
    assert any(kind == "completed" for kind, _ in events), events[-1]
    assert sum(1 for m in broker.transcript if m.role == "assistant") >= 1
