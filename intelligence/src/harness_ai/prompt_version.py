"""Stable version of the reviewed prompt template and model-facing tool definitions."""

from __future__ import annotations

import hashlib
import json
from pathlib import Path

from harness_ai.agent_types import ToolSpec


def load_prompt(name: str = "agent") -> str:
    # The wheel packages prompts beside this module; an editable source tree keeps
    # the reviewable assets in intelligence/prompts.
    packaged = Path(__file__).with_name("prompts") / f"{name}.md"
    source = Path(__file__).resolve().parents[2] / "prompts" / f"{name}.md"
    return (packaged if packaged.is_file() else source).read_text(encoding="utf-8")


def prompt_version(tools: list[ToolSpec], name: str = "agent", overlay: str = "") -> str:
    prefix: dict[str, object] = {
        "template": load_prompt(name),
        "tools": [tool.model_dump(mode="json") for tool in tools],
    }
    if overlay:
        # A team's instructions are part of the reviewed prompt; older hashes stay put.
        prefix["overlay"] = overlay
    return hashlib.sha256(
        json.dumps(prefix, ensure_ascii=False, sort_keys=True, separators=(",", ":")).encode()
    ).hexdigest()
