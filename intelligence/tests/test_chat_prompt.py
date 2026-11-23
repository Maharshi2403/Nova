from harness_ai.agent_loop import chat_system_prompt
from harness_ai.agent_tools import tool_specs
from harness_ai.prompt_version import prompt_version


def test_team_overlay_is_appended_and_versioned() -> None:
    tools = tool_specs(["repo.read", "repo.glob"])
    base = chat_system_prompt("/r", tools)
    team = chat_system_prompt("/r", tools, team={"name": "dev", "prompt": "Write code."})
    assert "# Team:" not in base
    assert "\n# Team: dev\nWrite code.\n" in team
    assert base.splitlines()[0] != team.splitlines()[0]
    assert base.splitlines()[0] == f"[Nova prompt version: {prompt_version(tools, 'chat')}]"


def test_incomplete_team_adds_nothing() -> None:
    tools = tool_specs(["repo.read"])
    base = chat_system_prompt("/r", tools)
    assert chat_system_prompt("/r", tools, team={"name": "dev", "prompt": " "}) == base
    assert chat_system_prompt("/r", tools, team={"prompt": "x"}) == base


def test_base_chat_prompt_is_not_coding_specific() -> None:
    text = chat_system_prompt("/r", tool_specs([]))
    assert "coding agent" not in text
    assert "Working directory: /r" in text


def test_web_fetch_is_offered_only_with_its_broker_grant() -> None:
    names = [spec.name for spec in tool_specs(["web.fetch"])]
    assert "WebFetch" in names
    assert "WebFetch" not in [spec.name for spec in tool_specs(["repo.read"])]
    spec = next(s for s in tool_specs(["web.fetch"]) if s.name == "WebFetch")
    assert spec.input_schema["required"] == ["url"]


def test_profile_is_shown_but_not_hashed() -> None:
    tools = tool_specs(["profile.read"])
    plain = chat_system_prompt("/r", tools, team={"name": "career", "prompt": "Help."})
    with_profile = chat_system_prompt(
        "/r", tools, team={"name": "career", "prompt": "Help."}, profile="# User profile\nJane"
    )
    assert with_profile.endswith("# User profile\nJane\n")
    assert plain.splitlines()[0] == with_profile.splitlines()[0]
    names = [t.name for t in tool_specs(["profile.read", "profile.update"])]
    assert "ProfileRead" in names and "ProfileUpdate" in names
