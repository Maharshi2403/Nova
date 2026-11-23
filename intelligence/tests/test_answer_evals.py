from evals.answers import AnswerCase, _expand, cases, compare


def test_cases_cover_every_team_with_unique_names() -> None:
    all_cases = cases()
    names = [c.name for c in all_cases]
    assert len(names) == len(set(names))
    assert {c.team for c in all_cases} == {"research", "explain", "career", "dev"}
    assert all(isinstance(c, AnswerCase) and c.expect for c in all_cases)
    assert any(c.unverified for c in all_cases), "failure paths are covered too"


def test_web_placeholders_expand_everywhere() -> None:
    step = [("WebFetch", {"url": "{web}/a"})]
    assert _expand([step, "see {web}/a"], "http://h") == [
        [("WebFetch", {"url": "http://h/a"})],
        "see http://h/a",
    ]


def test_baseline_comparison_flags_regressions() -> None:
    assert compare({"pass_rate": 1.0}, {"pass_rate": 0.96}) == []
    assert compare({"pass_rate": 1.0}, {"pass_rate": 0.9}) == ["pass rate dropped by 10%"]
    assert compare({"pass_rate": 1, "mean_score": 4.5}, {"pass_rate": 1, "mean_score": 4.0}) == [
        "mean judge score dropped by more than 0.3"
    ]
