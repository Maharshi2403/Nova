"""Model-facing CC-06 argument mapping and output modes; no network."""

import asyncio
from typing import Any

from harness_ai.agent_tools import ToolState, execute
from harness_ai.assignment import ToolResponse


def test_grep_files_with_matches_default() -> None:
    seen: list[dict[str, Any]] = []

    def tool(name: str, args: dict[str, Any]) -> ToolResponse:
        assert name == "repo.search"
        seen.append(args)
        return ToolResponse(ok=True, result={"paths": ["src/a.py", "src/b.py"]})

    result = asyncio.run(execute("Grep", {"pattern": "needle"}, tool, ToolState("/repo", [])))
    assert not result.is_error
    assert result.content == "src/a.py\nsrc/b.py"
    assert seen[0]["output_mode"] == "files_with_matches"


def test_grep_content_count_and_context_mapping() -> None:
    seen: list[dict[str, Any]] = []

    def tool(name: str, args: dict[str, Any]) -> ToolResponse:
        seen.append(args)
        return ToolResponse(
            ok=True,
            result={
                "matches": [{"path": "src/a.py", "line": 2, "text": "needle"}],
                "counts": [{"path": "src/a.py", "count": 3}],
                "truncated": True,
            },
        )

    state = ToolState("/repo", [])
    content = asyncio.run(
        execute(
            "Grep",
            {
                "pattern": "needle",
                "output_mode": "content",
                "path": "/repo/src",
                "context": 2,
                "multiline": True,
                "head_limit": 10,
                "type": "py",
            },
            tool,
            state,
        )
    )
    assert "src/a.py:2:needle" in content.content
    assert "truncated" in content.content
    assert seen[0]["path"] == "src"
    assert seen[0]["context"] == 2
    assert seen[0]["multiline"] is True
    assert seen[0]["type"] == "py"
    count = asyncio.run(execute("Grep", {"pattern": "needle", "output_mode": "count"}, tool, state))
    assert "src/a.py:3" in count.content


def test_search_tools_reject_external_absolute_paths() -> None:
    def tool(name: str, args: dict[str, Any]) -> ToolResponse:
        raise AssertionError("invalid paths must not reach the broker")

    state = ToolState("/repo", [])
    for name in ("Glob", "Grep"):
        result = asyncio.run(execute(name, {"pattern": "x", "path": "/elsewhere"}, tool, state))
        assert result.is_error


def test_grep_flag_aliases_and_line_number_rendering() -> None:
    seen: list[dict[str, Any]] = []

    def tool(name: str, args: dict[str, Any]) -> ToolResponse:
        seen.append(args)
        return ToolResponse(
            ok=True, result={"matches": [{"path": "a.py", "line": 2, "text": "match"}]}
        )

    result = asyncio.run(
        execute(
            "Grep",
            {"pattern": "match", "output_mode": "content", "-n": False, "-i": True, "-A": 2},
            tool,
            ToolState("/repo", []),
        )
    )
    assert result.content == "a.py:match"
    assert seen[0]["case_insensitive"] is True
    assert seen[0]["after"] == 2
