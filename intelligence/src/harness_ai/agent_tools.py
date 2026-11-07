"""Model-facing tools for the agent loop (CC-04) and their mapping onto Rust brokers.

The model sees Claude Code-style tools (Read, Edit, Write, Glob, Grep, Bash, TodoWrite).
Each call is validated here, translated to a brokered repo.*/cmd.* request, and its
result rendered as tool_result text. Rust still enforces scope, paths, approvals and
budgets on every brokered call; nothing here grants privilege.
"""

from __future__ import annotations

import json
import os
import shlex
from dataclasses import dataclass, field
from typing import Any, Literal

from pydantic import AliasChoices, BaseModel, ConfigDict, Field, ValidationError

from harness_ai.agent_types import ToolSpec
from harness_ai.assignment import ToolResponse
from harness_ai.broker_stdio import Tool, call_tool

MAX_RESULT_CHARS = 30_000
# Unquoted shell syntax the argv-only command broker cannot honour (D4; CC-07).
_OPERATOR_CHARS = frozenset("();<>|&")


class _Input(BaseModel):
    model_config = ConfigDict(extra="forbid")


class ReadInput(_Input):
    file_path: str = Field(min_length=1)
    offset: int | None = Field(default=None, ge=1)
    limit: int | None = Field(default=None, ge=1, le=2000)


class WriteInput(_Input):
    file_path: str = Field(min_length=1)
    content: str


class ReplacementInput(_Input):
    old_string: str = Field(min_length=1)
    new_string: str
    replace_all: bool = False


class EditInput(ReplacementInput):
    file_path: str = Field(min_length=1)


class MultiEditInput(_Input):
    file_path: str = Field(min_length=1)
    edits: list[ReplacementInput] = Field(min_length=1, max_length=100)


class GlobInput(_Input):
    pattern: str = Field(min_length=1)
    path: str | None = None


class GrepInput(_Input):
    pattern: str = Field(min_length=1)
    path: str | None = None
    glob: str | None = None
    type: str | None = None
    output_mode: Literal["files_with_matches", "content", "count"] = "files_with_matches"
    case_insensitive: bool = Field(
        default=False, validation_alias=AliasChoices("case_insensitive", "-i")
    )
    line_numbers: bool = Field(default=True, validation_alias=AliasChoices("line_numbers", "-n"))
    max_results: int | None = Field(default=None, ge=1, le=200)
    head_limit: int | None = Field(default=None, ge=1, le=200)
    before: int | None = Field(
        default=None, ge=0, le=200, validation_alias=AliasChoices("before", "-B")
    )
    after: int | None = Field(
        default=None, ge=0, le=200, validation_alias=AliasChoices("after", "-A")
    )
    context: int | None = Field(
        default=None, ge=0, le=200, validation_alias=AliasChoices("context", "-C")
    )
    multiline: bool = False


class BashInput(_Input):
    command: str = Field(min_length=1)
    timeout: int | None = Field(default=None, ge=1, le=600)
    description: str | None = None


class Todo(_Input):
    content: str = Field(min_length=1, max_length=500)
    status: Literal["pending", "in_progress", "completed"]
    activeForm: str = Field(default="", max_length=500)  # noqa: N815 - model-facing name


class TodoWriteInput(_Input):
    todos: list[Todo] = Field(max_length=50)


def _schema(model: type[BaseModel]) -> dict[str, Any]:
    schema = model.model_json_schema()
    schema.pop("title", None)
    return schema


SPECS: dict[str, tuple[str, type[_Input], str]] = {
    # name: (broker tool required, input model, description)
    "Read": (
        "repo.read",
        ReadInput,
        "Read a text file from the repository. file_path is relative to the working "
        "directory (absolute paths inside it are also accepted). Output uses cat -n "
        "format: each line is prefixed with its 1-based line number and a tab. By default "
        "up to 2000 lines are returned from the start; for large files pass offset (first "
        "line, 1-based) and limit. Always Read a file before you Edit or overwrite it, and "
        "do not re-read a file you already read unless it changed. When several files are "
        "relevant, request all the Reads in one response.",
    ),
    "Edit": (
        "repo.patch",
        EditInput,
        "Replace an exact string in a file. old_string must match the file exactly, "
        "including whitespace and indentation, and must occur exactly once: include enough "
        "surrounding lines to make it unique. Never include the line-number prefix from Read "
        "output. Read the file first. Prefer Edit for changes to existing files; make "
        "several small Edits rather than rewriting a file. Only files in the task scope can "
        "be changed. Set replace_all=true only when every occurrence should change. "
        "If the file changed since Read, Read it again before retrying.",
    ),
    "MultiEdit": (
        "repo.patch",
        MultiEditInput,
        "Apply 1-100 exact edits to one file sequentially and atomically. Each edit uses "
        "old_string, new_string and optional replace_all. Later edits see earlier edits. "
        "If any edit fails the whole file stays unchanged. Read first; use Edit for a "
        "single replacement and Write for a new file. The same scope and stale-file "
        "checks apply as Edit.",
    ),
    "Write": (
        "repo.patch",
        WriteInput,
        "Create a new file, or replace an existing file's entire content. For existing "
        "files prefer Edit. Overwriting any existing file is refused unless you read it "
        "completely first. Only files in the task scope can be written. Do not create "
        "documentation files unless the task asks for them.",
    ),
    "Glob": (
        "repo.glob",
        GlobInput,
        "Find files by glob pattern, such as **/*.py or src/**/test_*.ts. Respects "
        ".gitignore and returns newest files first. Optional path restricts the search "
        "inside the worktree. Use this to locate files by name; use Grep to search contents.",
    ),
    "Grep": (
        "repo.search",
        GrepInput,
        "Search file contents with a regular expression (Rust regex syntax; escape "
        "literal braces and parentheses). Default output_mode=files_with_matches returns "
        "paths; content returns numbered matching lines, count returns matching-line counts "
        "per file. Use before/after/context for surrounding lines, type (such as py or rust) "
        "or glob to filter files, path to restrict the worktree search, case_insensitive, "
        "and multiline for patterns spanning lines (dot also matches newlines). head_limit "
        "caps results at 200. Respects .gitignore. Prefer this over grep through Bash.",
    ),
    "Bash": (
        "cmd.run",
        BashInput,
        "Run one command from the repository root and return its exit code, stdout and "
        "stderr. The command is split into arguments like a POSIX shell, but no shell runs: "
        "pipes, redirects, &&, ;, globs, variables and subshells are not available, so run "
        "one program per call. Use it to run tests, linters, type checkers and builds. Use "
        "Read, Glob and Grep instead of cat, find or grep. The task's acceptance commands "
        "are pre-approved; other commands may need human approval, and a pending approval "
        "is returned as an error. Default timeout 120 seconds; set timeout (seconds) for "
        "slow commands.",
    ),
    "TodoWrite": (
        "",
        TodoWriteInput,
        "Create or update your task list. Use it for any task with three or more steps: "
        "write the steps up front, mark exactly one in_progress before starting it, and "
        "mark it completed as soon as it is done. Each call replaces the whole list.",
    ),
}


def tool_specs(allowed_broker_tools: list[str]) -> list[ToolSpec]:
    """Offer only tools whose broker operation Rust granted for this assignment."""
    return [
        ToolSpec(name=name, description=description, input_schema=_schema(model))
        for name, (broker, model, description) in SPECS.items()
        if not broker or broker in allowed_broker_tools
    ]


@dataclass
class ToolOutcome:
    content: str
    is_error: bool = False


@dataclass
class ToolState:
    """Per-agent facts the loop needs: changes, verification, todos."""

    root: str
    acceptance: list[list[str]]
    changed: list[str] = field(default_factory=list)
    passed_checks: list[list[str]] = field(default_factory=list)
    todos: list[dict[str, str]] = field(default_factory=list)
    edits_since_check: bool = False


def _relative(state: ToolState, path: str) -> str:
    if os.path.isabs(path):
        relative = os.path.relpath(os.path.normpath(path), state.root)
        if relative == ".." or relative.startswith(".." + os.sep):
            raise ValueError(f"{path} is outside the working directory {state.root}")
        return relative.replace(os.sep, "/")
    return path.removeprefix("./")


def _clip(text: str) -> str:
    if len(text) <= MAX_RESULT_CHARS:
        return text
    half = MAX_RESULT_CHARS // 2
    omitted = len(text) - 2 * half
    return f"{text[:half]}\n... [{omitted} characters omitted] ...\n{text[-half:]}"


def _numbered(content: str, start: int) -> str:
    lines = content.split("\n")
    return "\n".join(f"{n:>6}\t{line}" for n, line in enumerate(lines, start=start))


def _error(response: ToolResponse) -> ToolOutcome:
    return ToolOutcome(response.error or "tool failed", is_error=True)


async def execute(name: str, raw: dict[str, Any], tool: Tool, state: ToolState) -> ToolOutcome:
    """Run one model tool call. Never raises for model mistakes: they become errors."""
    if "__invalid_arguments__" in raw:
        return ToolOutcome(f"Invalid JSON arguments for {name}; send a JSON object.", True)
    if name not in SPECS:
        return ToolOutcome(f"Unknown tool {name}.", True)
    model = SPECS[name][1]
    try:
        args: Any = model.model_validate(raw)
    except ValidationError as exc:
        problems = "; ".join(
            f"{'.'.join(str(p) for p in e['loc']) or 'input'}: {e['msg']}" for e in exc.errors()
        )
        return ToolOutcome(f"Invalid input for {name}: {problems[:1000]}", True)
    try:
        return await _dispatch(name, args, tool, state)
    except ValueError as exc:
        return ToolOutcome(str(exc)[:1000], True)


async def _dispatch(name: str, args: Any, tool: Tool, state: ToolState) -> ToolOutcome:
    if isinstance(args, ReadInput):
        path = _relative(state, args.file_path)
        request: dict[str, Any] = {"path": path}
        if args.offset is not None:
            request["start_line"] = args.offset
        if args.limit is not None:
            request["max_lines"] = args.limit
        response = await call_tool(tool, "repo.read", request)
        if not response.ok or not isinstance(response.result, dict):
            return _error(response)
        content = str(response.result.get("content", ""))
        if not content:
            return ToolOutcome(f"{path} is empty (or the offset is past the end of the file).")
        text = str(
            response.result.get("numbered_content")
            or _numbered(content, int(response.result.get("start_line", 1)))
        )
        if response.result.get("truncated"):
            end = response.result.get("end_line")
            text += f"\n[output truncated at line {end}; Read again with offset to continue]"
        return ToolOutcome(text)
    if isinstance(args, (EditInput, WriteInput, MultiEditInput)):
        path = _relative(state, args.file_path)
        if isinstance(args, EditInput):
            if args.old_string == args.new_string:
                return ToolOutcome("old_string and new_string are identical; nothing to do.", True)
            request = {"path": path, "old": args.old_string, "new": args.new_string}
            if args.replace_all:
                request["replace_all"] = True
        elif isinstance(args, MultiEditInput):
            request = {
                "path": path,
                "edits": [
                    {"old": e.old_string, "new": e.new_string, "replace_all": e.replace_all}
                    for e in args.edits
                ],
            }
        else:
            request = {"path": path, "content": args.content}
        response = await call_tool(tool, "repo.patch", request)
        if not response.ok:
            outcome = _error(response)
            if "no_match" in outcome.content or "not found" in outcome.content:
                outcome.content += (
                    ". Read the file again and copy old_string exactly, without line numbers."
                )
            return outcome
        if path not in state.changed:
            state.changed.append(path)
        state.passed_checks.clear()
        state.edits_since_check = True
        snippet = response.result.get("snippet", "") if isinstance(response.result, dict) else ""
        return ToolOutcome(f"{path} updated.\n{snippet}".rstrip())
    if isinstance(args, GlobInput):
        request = {"pattern": args.pattern}
        if args.path is not None:
            request["path"] = _relative(state, args.path)
        response = await call_tool(tool, "repo.glob", request)
        if not response.ok or not isinstance(response.result, dict):
            return _error(response)
        paths = [str(p) for p in response.result.get("paths", [])]
        text = "\n".join(paths) if paths else "No files found."
        if response.result.get("truncated"):
            text += "\n[results truncated; use a more specific pattern]"
        return ToolOutcome(_clip(text))
    if isinstance(args, GrepInput):
        request = args.model_dump(exclude_none=True)
        if args.path is not None:
            request["path"] = _relative(state, args.path)
        response = await call_tool(tool, "repo.search", request)
        if not response.ok or not isinstance(response.result, dict):
            return _error(response)
        if args.output_mode == "files_with_matches":
            text = "\n".join(str(p) for p in response.result.get("paths", []))
        elif args.output_mode == "count":
            text = "\n".join(
                f"{m.get('path')}:{m.get('count')}" for m in response.result.get("counts", [])
            )
        else:
            text = "\n".join(
                (
                    f"{m.get('path')}:{m.get('line')}:{m.get('text')}"
                    if args.line_numbers
                    else f"{m.get('path')}:{m.get('text')}"
                )
                for m in response.result.get("matches", [])
            )
        text = text or "No matches found."
        if response.result.get("truncated"):
            text += "\n[results truncated; narrow the pattern or glob]"
        return ToolOutcome(_clip(text))
    if isinstance(args, BashInput):
        return await _bash(args, tool, state)
    if isinstance(args, TodoWriteInput):
        if sum(t.status == "in_progress" for t in args.todos) > 1:
            return ToolOutcome("At most one todo can be in_progress.", True)
        state.todos = [t.model_dump() for t in args.todos]
        return ToolOutcome(
            "Todos updated. Keep working through them; mark each completed when done."
        )
    raise AssertionError(name)


async def _bash(args: BashInput, tool: Tool, state: ToolState) -> ToolOutcome:
    try:
        lexer = shlex.shlex(args.command, posix=True, punctuation_chars=True)
        lexer.whitespace_split = True
        tokens = list(lexer)
        argv = shlex.split(args.command)
    except ValueError as exc:
        return ToolOutcome(f"Could not parse command: {exc}", True)
    # Operators inside quotes are ordinary argument text; only bare ones are shell syntax.
    if any(token and set(token) <= _OPERATOR_CHARS for token in tokens):
        return ToolOutcome(
            "Shell operators (pipes, redirects, &&, ;, subshells) are not available. Run "
            "one program per Bash call, with its arguments; quote arguments that contain "
            "these characters.",
            True,
        )
    if not argv:
        return ToolOutcome("Empty command.", True)
    if argv[0] == "cd":
        return ToolOutcome("cd is not available; commands always run from the repo root.", True)
    request: dict[str, Any] = {"argv": argv}
    if args.timeout is not None:
        request["timeout_seconds"] = args.timeout
    response = await call_tool(tool, "cmd.run", request)
    if not response.ok or not isinstance(response.result, dict):
        return _error(response)
    result = response.result
    code = result.get("exit_code")
    if argv in state.acceptance:
        if argv in state.passed_checks:
            state.passed_checks.remove(argv)
        if code == 0 and not result.get("timed_out"):
            state.passed_checks.append(argv)
            state.edits_since_check = False
    parts = [f"exit code: {code}"]
    if result.get("timed_out"):
        parts.append("[command timed out and was killed]")
    for stream in ("stdout", "stderr"):
        value = str(result.get(stream) or "")
        if value:
            parts.append(f"{stream}:\n{value}")
    if result.get("truncated"):
        parts.append("[output truncated]")
    return ToolOutcome(_clip("\n".join(parts)), is_error=code != 0)


def describe_acceptance(acceptance: list[list[str]]) -> str:
    return "\n".join("- " + shlex.join(argv) for argv in acceptance) or "- (none)"


def render_todos(todos: list[dict[str, str]]) -> str:
    return json.dumps(todos, ensure_ascii=False)
