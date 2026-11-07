"""CC-17: prompt versions and the real scripted eval entry point."""

from pathlib import Path

import pytest
from evals.cases import cases
from evals.run import compare_reports, run_suite, script_for

from harness_ai.agent_loop import system_prompt
from harness_ai.agent_tools import tool_specs
from harness_ai.prompt_version import load_prompt, prompt_version


def test_prompt_version_recorded() -> None:
    tools = tool_specs(["repo.read", "repo.patch"])
    version = prompt_version(tools)
    assert len(version) == 64
    assert f"[Nova prompt version: {version}]" in system_prompt("/fixture", tools)
    assert prompt_version(tools) == version
    assert prompt_version(tools[:-1]) != version
    assert "{root}" in load_prompt()
    assert "{root}" not in system_prompt("/fixture", tools)


def test_eval_runner_scripted_mode_deterministic() -> None:
    catalog = cases()
    assert len(catalog) >= 20
    assert len({case.name for case in catalog}) == len(catalog)
    assert {
        "bug_fix",
        "feature",
        "refactor",
        "multi_file",
        "flaky_test",
        "large_file_edit",
        "ambiguous_request",
    } <= {case.category for case in catalog}
    command = ["python", "-c", "assert True"]
    assert [script_for(case, command) for case in catalog] == [
        script_for(case, command) for case in cases()
    ]
    assert all(script_for(case, command)[-1] == [] for case in catalog)
    assert all(script_for(case, command)[-2][0][0] == "Bash" for case in catalog)


def test_live_evals_require_authorization_and_caps_before_starting() -> None:
    with pytest.raises(ValueError, match="explicit authorization"):
        run_suite(Path("missing-binaries"), cases(), mode="live")
    for cap in (0, 0.51, float("nan"), float("inf")):
        with pytest.raises(ValueError, match="caps"):
            run_suite(Path("missing-binaries"), cases(), task_cap=cap)


def test_eval_regressions_block_and_unknown_usage_is_not_zero() -> None:
    baseline = {
        "mode": "scripted",
        "pass_rate": 1.0,
        "cases": [
            {
                "name": "fixture",
                "input_tokens": 100,
                "output_tokens": 20,
            }
        ],
    }
    assert compare_reports(baseline, baseline)["allowed"]
    current = {**baseline, "pass_rate": 0.9}
    assert not compare_reports(baseline, current)["allowed"]
    for tokens in (200, None):
        current = {
            **baseline,
            "cases": [{"name": "fixture", "input_tokens": tokens, "output_tokens": 20}],
        }
        assert not compare_reports(baseline, current)["allowed"]
    with pytest.raises(ValueError, match="same mode"):
        compare_reports(baseline, {**baseline, "mode": "live"})
