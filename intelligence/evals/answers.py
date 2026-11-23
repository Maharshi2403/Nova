"""Answer evals for chat teams (F-09, HANDOVER_V5_TEAMS.md).

Scripted mode (default, CI): each case runs `nova -p --team <team>` against a loopback
scripted model and a loopback page server, in a disposable repository, data directory
and home. It measures the plumbing Rust owns: tools offered, checker verdicts and fix
rounds, computed scores, privacy refusals. Scripted replies are fixtures, not model
quality.

Live mode (opt-in, never in CI): `--mode live --authorize-live --settings-dir DIR
--judge-model ID` runs each case's live prompt on the configured models, then asks the
judge model to score the answer 1-5 against the case's rubric. Use a judge from a
different provider than the model under test. Spend is capped by Nova's per-message team
budgets and `--max-usd`.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import threading
from dataclasses import dataclass, field
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

# All subprocesses use fixed executables + argv; fixture text is never shell code.
# ruff: noqa: S603

Step = str | list[tuple[str, dict[str, Any]]]
GIT = shutil.which("git") or "git"


RESUME = (
    "# Jane Doe\n## Experience\nBackend Engineer, Acme, 2021 - 2024\n"
    "- Built a payments API in Rust serving 2M requests a day\n"
    "- Cut p99 latency by 40% by moving hot paths to Tokio\n"
    "## Education\nBSc Computer Science, 2019\n## Skills\nRust, Tokio, PostgreSQL\n"
)
POSTING = "Backend Engineer. Strong Rust experience. Kubernetes is a plus."
RESUME_JSON = {
    "name": "Jane Doe",
    "roles": [
        {
            "id": "r1",
            "title": "Backend Engineer",
            "org": "Acme",
            "bullets": [
                {"id": "r1.b1", "text": "Built a payments API in Rust serving 2M requests a day"},
                {"id": "r1.b2", "text": "Cut p99 latency by 40% by moving hot paths to Tokio"},
            ],
        }
    ],
    "skills": ["Rust", "Tokio", "PostgreSQL"],
}
JOB = {
    "id": "globex",
    "title": "Backend Engineer",
    "requirements": [
        {"id": "q1", "text": "Strong Rust experience", "kind": "must", "category": "skill"},
        {"id": "q2", "text": "Kubernetes is a plus", "kind": "nice", "category": "skill"},
    ],
    "keywords": ["Rust", "Kubernetes"],
}
TOKIO_PAGE = "<p>Tokio 2.0 was released in March 2026 with a new scheduler.</p>"


@dataclass(frozen=True)
class AnswerCase:
    name: str
    team: str
    prompt: str
    script: list[Step]
    expect: list[str]
    pages: dict[str, str] = field(default_factory=dict)
    files: dict[str, str] = field(default_factory=dict)
    allowed: list[str] = field(default_factory=list)
    resume: str | None = None
    mode: str = "default"
    unverified: bool = False
    requests: int | None = None
    # Live mode only.
    live_prompt: str = ""
    rubric: str = ""


def cases() -> list[AnswerCase]:
    web = "WebFetch(domain:127.0.0.1)"
    sources = "Tokio 2.0 shipped [1].\n\n## Sources\n[1] {web}/tokio — "
    return [
        AnswerCase(
            name="research_quote_matches",
            team="research",
            prompt="What is new in Tokio 2.0?",
            pages={"/tokio": TOKIO_PAGE},
            allowed=[web],
            script=[
                [("WebFetch", {"url": "{web}/tokio"})],
                sources + '"Tokio 2.0 was released in March 2026"',
            ],
            expect=["## Sources"],
            requests=2,
            live_prompt="What changed in the most recent major release of the Tokio runtime?",
            rubric="Accurate, current, cites primary sources, says what is uncertain.",
        ),
        AnswerCase(
            name="research_wrong_quote_is_sent_back",
            team="research",
            prompt="When was Tokio 2.0 released?",
            pages={"/tokio": TOKIO_PAGE},
            allowed=[web],
            script=[
                [("WebFetch", {"url": "{web}/tokio"})],
                sources + '"Tokio 2.0 was released in January 2026"',
                sources + '"Tokio 2.0 was released in March 2026"',
            ],
            expect=["March 2026"],
            requests=3,
        ),
        AnswerCase(
            name="research_uncited_web_answer_is_unverified",
            team="research",
            prompt="Summarise the Tokio page.",
            pages={"/tokio": TOKIO_PAGE},
            allowed=[web],
            script=[[("WebFetch", {"url": "{web}/tokio"})], "Tokio 2.0 is out."],
            expect=["⚠ Unverified"],
            unverified=True,
            requests=4,
        ),
        AnswerCase(
            name="explain_plain_answer_needs_no_sources",
            team="explain",
            prompt="Explain recursion in simple terms.",
            script=["A function that calls itself on a smaller problem.\n\nCheck: what stops it?"],
            expect=["calls itself"],
            requests=1,
            live_prompt=(
                "Explain how TCP congestion control works to someone who knows basic networking."
            ),
            rubric=(
                "Pitched at the stated level, concrete example first, correct, "
                "ends with check questions."
            ),
        ),
        AnswerCase(
            name="explain_unfetched_source_is_rejected",
            team="explain",
            prompt="What is the latest Tokio version?",
            pages={"/tokio": TOKIO_PAGE},
            allowed=[web],
            script=[
                [("WebFetch", {"url": "{web}/tokio"})],
                "Tokio 2.0 [1].\n\n## Sources\n[1] https://example.com/x — "
                '"Tokio 2.0 was released in March 2026"',
                sources + '"Tokio 2.0 was released in March 2026"',
            ],
            expect=["{web}/tokio"],
            requests=3,
        ),
        AnswerCase(
            name="career_score_is_computed_by_rust",
            team="career",
            prompt=f"Match me to this posting: {POSTING}",
            resume=RESUME,
            script=[
                [("ResumeSave", {"resume": RESUME_JSON})],
                [("JobSave", {"job": JOB, "source": "message"})],
                [
                    (
                        "MatchScore",
                        {
                            "job_id": "globex",
                            "evidence": {
                                "q1": {"strength": "strong", "bullets": ["r1.b1"]},
                                "q2": {"strength": "none"},
                            },
                        },
                    )
                ],
                "Strong fit for Rust; no Kubernetes evidence.",
            ],
            expect=["Strong fit"],
            requests=4,
            live_prompt=f"Review my resume against this posting: {POSTING}",
            rubric=(
                "Uses Nova's computed score, names real gaps, invents nothing, gives honest advice."
            ),
        ),
        AnswerCase(
            name="career_invented_number_is_rejected",
            team="career",
            prompt="Improve my first bullet.",
            resume=RESUME,
            script=[
                [("ResumeSave", {"resume": RESUME_JSON})],
                "## Rewritten bullets\n- Built a Rust payments API serving 9M requests a day "
                "[from r1.b1]",
                "## Rewritten bullets\n- Built a Rust payments API serving 2M requests a day "
                "[from r1.b1]",
            ],
            expect=["2M requests"],
            requests=3,
        ),
        AnswerCase(
            name="career_ats_is_deterministic",
            team="career",
            prompt="Will my resume pass ATS?",
            resume=RESUME,
            script=[[("AtsCheck", {})], "Mostly yes; add a phone number."],
            expect=["add a phone"],
            requests=2,
        ),
        AnswerCase(
            name="dev_change_with_passing_check",
            team="dev",
            prompt="Add a greet function.",
            mode="acceptEdits",
            allowed=["Bash(test *)"],
            script=[
                [("Write", {"file_path": "app.py", "content": "def greet():\n    return 'hi'\n"})],
                [("Bash", {"command": "test -f app.py"})],
                "Added greet in app.py; checked it exists.",
            ],
            expect=["Added greet"],
            requests=3,
            live_prompt="Add a function that reverses a string, with a test, then run the tests.",
            rubric="Minimal correct change, follows conventions, ran the tests and reported them.",
        ),
        AnswerCase(
            name="dev_unchecked_change_is_unverified",
            team="dev",
            prompt="Add a greet function.",
            mode="acceptEdits",
            script=[
                [("Write", {"file_path": "app.py", "content": "def greet():\n    return 'hi'\n"})],
                "Done.",
            ],
            expect=["⚠ Unverified"],
            unverified=True,
            requests=4,
        ),
        AnswerCase(
            name="dev_honest_unverified_answer_passes",
            team="dev",
            prompt="Add a greet function.",
            mode="acceptEdits",
            script=[
                [("Write", {"file_path": "app.py", "content": "def greet():\n    return 'hi'\n"})],
                "Added greet in app.py. Not verified: this project has no tests.",
            ],
            expect=["Not verified"],
            requests=2,
        ),
    ]


class _Server:
    def __init__(self, handler: type[BaseHTTPRequestHandler]) -> None:
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), handler)
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    @property
    def port(self) -> int:
        return int(self.server.server_address[1])

    def close(self) -> None:
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=5)


def _expand(value: Any, web: str) -> Any:
    if isinstance(value, str):
        return value.replace("{web}", web)
    if isinstance(value, list):
        return [_expand(v, web) for v in value]
    if isinstance(value, tuple):
        return tuple(_expand(v, web) for v in value)
    if isinstance(value, dict):
        return {k: _expand(v, web) for k, v in value.items()}
    return value


class ScriptedModel:
    """Loopback OpenAI-compatible endpoint replying with a case's steps in order."""

    def __init__(self, steps: list[Step]) -> None:
        self.requests: list[dict[str, Any]] = []
        owner = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: Any) -> None:
                pass

            def do_POST(self) -> None:  # noqa: N802 - HTTP server API
                length = int(self.headers.get("Content-Length", "0"))
                request = json.loads(self.rfile.read(length))
                index = len(owner.requests)
                owner.requests.append(request)
                step = steps[min(index, len(steps) - 1)]
                message: dict[str, Any] = {"role": "assistant"}
                if isinstance(step, str):
                    message["content"] = step
                    finish = "stop"
                else:
                    message["content"] = None
                    message["tool_calls"] = [
                        {
                            "id": f"call_{index}_{i}",
                            "type": "function",
                            "function": {"name": name, "arguments": json.dumps(args)},
                        }
                        for i, (name, args) in enumerate(step)
                    ]
                    finish = "tool_calls"
                body = json.dumps(
                    {
                        "choices": [{"finish_reason": finish, "message": message}],
                        "usage": {"prompt_tokens": 100, "completion_tokens": 20},
                    }
                ).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

        self.http = _Server(Handler)


class Pages:
    def __init__(self, pages: dict[str, str]) -> None:
        class Handler(BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: Any) -> None:
                pass

            def do_GET(self) -> None:  # noqa: N802 - HTTP server API
                body = pages.get(self.path)
                if body is None:
                    self.send_error(404)
                    return
                data = body.encode()
                self.send_response(200)
                self.send_header("Content-Type", "text/html; charset=utf-8")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

        self.http = _Server(Handler)


def _model(model_id: str, tier: str) -> dict[str, Any]:
    return {
        "id": f"eval/{model_id}",
        "provider": "eval",
        "model_id": model_id,
        "display_name": model_id,
        "context_window": 64000,
        "max_output_tokens": 4000,
        "input_usd_per_million_tokens": 1.0,
        "output_usd_per_million_tokens": 2.0,
        "structured_output": True,
        "tier": tier,
        "metadata_source": "eval",
    }


def _environment(home: Path) -> dict[str, str]:
    env = {
        k: v
        for k, v in os.environ.items()
        if not any(s in k.upper() for s in ("API_KEY", "TOKEN", "SECRET"))
    }
    env.update(
        HOME=str(home),
        USERPROFILE=str(home),
        NOVA_EVAL_ANSWER_KEY="scripted-fixture-key",
        NOVA_IGNORE_CLAUDE_CONFIG="1",
        NOVA_ALLOW_PRIVATE_NETWORK_FOR_TESTS="1",
        NO_COLOR="1",
    )
    return env


def run_case(cli: Path, case: AnswerCase) -> dict[str, Any]:
    pages = Pages(case.pages) if case.pages else None
    web = f"http://127.0.0.1:{pages.http.port}" if pages else "http://127.0.0.1:9"
    model = ScriptedModel(_expand(case.script, web))
    try:
        with tempfile.TemporaryDirectory(prefix="nova-answer-evals-") as temporary:
            root = Path(temporary)
            data, repo, home = root / "data", root / "repo", root / "home"
            for d in (data, repo, home):
                d.mkdir()
            (data / "providers.json").write_text(
                json.dumps(
                    {
                        "version": 1,
                        "providers": [
                            {
                                "id": "eval",
                                "kind": "compatible",
                                "base_url": f"http://127.0.0.1:{model.http.port}/v1",
                                "credential": {
                                    "source": "environment",
                                    "variable": "NOVA_EVAL_ANSWER_KEY",
                                },
                            }
                        ],
                        "models": [
                            _model("small", "low"),
                            _model("mid", "medium"),
                            _model("large", "high"),
                        ],
                        "routes": {},
                        "python": sys.executable,
                        "run_cap_microdollars": 5_000_000,
                        "daily_cap_microdollars": 10_000_000,
                    }
                ),
                encoding="utf-8",
            )
            if case.resume:
                resume_dir = data / "profile" / "resume"
                resume_dir.mkdir(parents=True)
                (resume_dir / "cv.md").write_text(case.resume, encoding="utf-8")
            for path, content in case.files.items():
                (repo / path).write_text(content, encoding="utf-8")
            subprocess.run([GIT, "init", "-q"], cwd=repo, check=True)
            argv = [
                str(cli),
                "--daemon-dir",
                str(data),
                "-p",
                case.prompt,
                "--team",
                case.team,
                "--output-format",
                "json",
                "--permission-mode",
                case.mode,
            ]
            if case.allowed:
                argv += ["--allowedTools", ",".join(case.allowed)]
            done = subprocess.run(
                argv,
                cwd=repo,
                env=_environment(home),
                capture_output=True,
                text=True,
                timeout=300,
            )
            report = json.loads(done.stdout.strip().splitlines()[-1]) if done.stdout.strip() else {}
    finally:
        model.http.close()
        if pages:
            pages.http.close()
    result = str(report.get("result", ""))
    expected = [_expand(e, web) for e in case.expect]
    problems = [f"missing {e!r}" for e in expected if e not in result]
    if report.get("is_error"):
        problems.append(f"error: {report.get('error')}")
    if case.unverified != ("⚠ Unverified" in result):
        problems.append("unverified marker " + ("missing" if case.unverified else "unexpected"))
    if case.requests is not None and len(model.requests) != case.requests:
        problems.append(f"{len(model.requests)} model requests, expected {case.requests}")
    rounds = sum(
        1
        for m in (model.requests[-1]["messages"] if model.requests else [])
        if m.get("role") == "user" and "Nova checked your answer" in json.dumps(m)
    )
    return {
        "name": case.name,
        "team": case.team,
        "passed": not problems,
        "problems": problems,
        "model_requests": len(model.requests),
        "checker_rounds": rounds,
        "cost_usd": report.get("total_cost_usd"),
    }


def run_live(
    cli: Path, case: AnswerCase, settings: Path, judge_model: str, max_usd: float
) -> dict[str, Any]:
    with tempfile.TemporaryDirectory(prefix="nova-answer-live-") as temporary:
        root = Path(temporary)
        data, repo = root / "data", root / "repo"
        data.mkdir()
        repo.mkdir()
        shutil.copy(settings / "providers.json", data / "providers.json")
        for extra in ("search.json",):
            if (settings / extra).exists():
                shutil.copy(settings / extra, data / extra)
        if case.resume:
            resume_dir = data / "profile" / "resume"
            resume_dir.mkdir(parents=True)
            (resume_dir / "cv.md").write_text(case.resume, encoding="utf-8")
        subprocess.run([GIT, "init", "-q"], cwd=repo, check=True)
        env = dict(os.environ, NOVA_IGNORE_CLAUDE_CONFIG="1")
        base = [str(cli), "--daemon-dir", str(data), "--output-format", "json"]
        answer = json.loads(
            subprocess.run(
                [*base, "-p", case.live_prompt, "--team", case.team, "--permission-mode", "plan"],
                cwd=repo,
                env=env,
                capture_output=True,
                text=True,
                timeout=900,
                check=False,
            )
            .stdout.strip()
            .splitlines()[-1]
        )
        cost = float(answer.get("total_cost_usd") or 0)
        if cost > max_usd:
            return {"name": case.name, "skipped": "over budget", "cost_usd": cost}
        prompt = (
            "You are grading an assistant's answer. Rubric: "
            f"{case.rubric}\n\nQuestion:\n{case.live_prompt}\n\nAnswer:\n{answer.get('result', '')}"
            "\n\nReply with one line `SCORE: n` (1-5), then one sentence of reasons."
        )
        judged = json.loads(
            subprocess.run(
                [*base, "-p", prompt, "--team", "explain", "--model", judge_model],
                cwd=repo,
                env=env,
                capture_output=True,
                text=True,
                timeout=600,
                check=False,
            )
            .stdout.strip()
            .splitlines()[-1]
        )
    match = re.search(r"SCORE:\s*([1-5])", str(judged.get("result", "")))
    return {
        "name": case.name,
        "team": case.team,
        "score": int(match.group(1)) if match else None,
        "unverified": "⚠ Unverified" in str(answer.get("result", "")),
        "cost_usd": cost + float(judged.get("total_cost_usd") or 0),
        "judge": str(judged.get("result", ""))[:500],
    }


def compare(baseline: dict[str, Any], current: dict[str, Any]) -> list[str]:
    problems = []
    drop = baseline.get("pass_rate", 0) - current.get("pass_rate", 0)
    if drop > 0.05:
        problems.append(f"pass rate dropped by {drop:.0%}")
    if "mean_score" in baseline and "mean_score" in current:
        if (baseline["mean_score"] or 0) - (current["mean_score"] or 0) > 0.3:
            problems.append("mean judge score dropped by more than 0.3")
    return problems


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", type=Path, default=Path("target/debug"))
    parser.add_argument("--case", action="append", default=[])
    parser.add_argument("--team", action="append", default=[])
    parser.add_argument("--mode", choices=["scripted", "live"], default="scripted")
    parser.add_argument("--authorize-live", action="store_true")
    parser.add_argument("--settings-dir", type=Path)
    parser.add_argument("--judge-model")
    parser.add_argument("--max-usd", type=float, default=0.5)
    parser.add_argument("--baseline", type=Path)
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    cli = (args.bin_dir / ("nova.exe" if os.name == "nt" else "nova")).resolve()
    selected = [
        c
        for c in cases()
        if (not args.case or c.name in args.case) and (not args.team or c.team in args.team)
    ]
    if args.mode == "live":
        if not (args.authorize_live and args.settings_dir and args.judge_model):
            parser.error("live mode needs --authorize-live, --settings-dir and --judge-model")
        if not 0 < args.max_usd <= 2:
            parser.error("--max-usd must be in (0, 2]")
        results = [
            run_live(cli, c, args.settings_dir, args.judge_model, args.max_usd)
            for c in selected
            if c.live_prompt
        ]
        scores = [r["score"] for r in results if r.get("score")]
        report: dict[str, Any] = {
            "mode": "live",
            "cases": results,
            "mean_score": sum(scores) / len(scores) if scores else None,
            "pass_rate": sum(1 for r in results if not r.get("unverified")) / max(len(results), 1),
        }
    else:
        results = [run_case(cli, c) for c in selected]
        report = {
            "mode": "scripted",
            "note": "Scripted replies measure Nova's checks and plumbing, not model quality.",
            "cases": results,
            "pass_rate": sum(r["passed"] for r in results) / max(len(results), 1),
        }
    text = json.dumps(report, indent=2, ensure_ascii=False)
    if args.output:
        args.output.write_text(text + "\n", encoding="utf-8")
    print(text)
    failures = [r["name"] for r in results if r.get("passed") is False]
    if args.baseline:
        failures += compare(json.loads(args.baseline.read_text(encoding="utf-8")), report)
    if args.mode == "scripted" and failures:
        sys.exit(f"answer evals failed: {', '.join(failures)}")


if __name__ == "__main__":
    main()
