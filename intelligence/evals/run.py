"""Run actual Nova workers in disposable repos; Rust verifies and commits each task.

Usage: uv run --locked --offline --project intelligence python intelligence/evals/run.py
Scripted token/cache measurements are declared fixture inputs, not real-model savings.
"""

from __future__ import annotations

import argparse
import json
import os
import shlex
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

from harness_ai.agent_tools import tool_specs
from harness_ai.prompt_version import prompt_version

try:
    from .cases import Case, cases
except ImportError:  # Direct script invocation.
    from cases import Case, cases  # type: ignore[no-redef,import-not-found]

# All subprocesses use fixed executables + argv; fixture text is never shell code.
# ruff: noqa: S603


def script_for(case: Case, command: list[str]) -> list[list[tuple[str, dict[str, Any]]]]:
    reads = [
        (
            "Read",
            {
                "file_path": p,
                "offset": case.read_offset,
                "limit": 20 if case.read_offset > 1 else 2000,
            },
        )
        for p in case.initial
    ]
    steps = [reads] if reads else []
    if case.recovery:
        steps.append(
            [
                (
                    "Edit",
                    {
                        "file_path": "app.py",
                        "old_string": "missing text",
                        "new_string": "replacement",
                    },
                )
            ]
        )
    steps.extend(
        [[("MultiEdit", {"file_path": p, "edits": edits})] for p, edits in case.edits.items()]
    )
    steps.extend(
        [[("Write", {"file_path": p, "content": content})] for p, content in case.creates.items()]
    )
    steps.append([("Bash", {"command": shlex.join(command)})])
    steps.append([])
    return steps


class ScriptedProvider:
    """A loopback-only compatible endpoint. No SDK, credentials or external transport."""

    def __init__(self) -> None:
        self.script: list[list[tuple[str, dict[str, Any]]]] = []
        self.requests: list[dict[str, Any]] = []
        owner = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: Any) -> None:
                pass

            def do_POST(self) -> None:  # noqa: N802 - HTTP server API
                length = int(self.headers.get("Content-Length", "0"))
                if self.path != "/v1/chat/completions" or not 0 < length <= 8 * 1024 * 1024:
                    self.send_error(400)
                    return
                request = json.loads(self.rfile.read(length))
                index = len(owner.requests)
                owner.requests.append(request)
                if index >= len(owner.script):
                    self.send_error(400, "script exhausted")
                    return
                calls = owner.script[index]
                message: dict[str, Any] = {
                    "role": "assistant",
                    "content": None if calls else "Finished the fixture.",
                }
                if calls:
                    message["tool_calls"] = [
                        {
                            "id": f"call_{index}_{i}",
                            "type": "function",
                            "function": {"name": name, "arguments": json.dumps(args)},
                        }
                        for i, (name, args) in enumerate(calls)
                    ]
                body = json.dumps(
                    {
                        "choices": [
                            {"finish_reason": "tool_calls" if calls else "stop", "message": message}
                        ],
                        "usage": {
                            "prompt_tokens": 100,
                            "completion_tokens": 20,
                            "prompt_tokens_details": {"cached_tokens": 50},
                        },
                    }
                ).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def close(self) -> None:
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=5)


def _invoke(argv: list[str], *, cwd: Path | None = None, env: dict[str, str] | None = None) -> str:
    return subprocess.check_output(
        argv, cwd=cwd, env=env, text=True, stderr=subprocess.PIPE
    ).strip()


def metrics(data: Path, run_id: str, repo: Path, requests: list[dict[str, Any]]) -> dict[str, Any]:
    with sqlite3.connect((data / "harness.db").as_uri() + "?mode=ro", uri=True) as db:
        usage = [
            json.loads(row[0])
            for row in db.execute(
                "SELECT u.payload FROM usage_records u JOIN leases l ON l.id=u.lease_id "
                "WHERE l.run_id=? ORDER BY u.rowid",
                (run_id,),
            )
        ]
        checks = dict(
            db.execute(
                "SELECT command_json,exit_code FROM test_results WHERE run_id=? ORDER BY id",
                (run_id,),
            ).fetchall()
        )
        artifact = db.execute(
            "SELECT task_commit_sha FROM git_artifacts WHERE run_id=?", (run_id,)
        ).fetchone()

    def total(key: str) -> int | float | None:
        values = [u.get(key) for u in usage]
        return sum(values) if values and all(v is not None for v in values) else None

    input_tokens = total("input_tokens")
    cached = total("cached_input_tokens")
    numstat = (
        _invoke(["git", "show", "--numstat", "--format=", artifact[0]], cwd=repo)
        if artifact
        else ""
    )
    changed = sum(
        int(v) for line in numstat.splitlines() for v in line.split("\t")[:2] if v.isdigit()
    )
    latest = requests[-1].get("messages", []) if requests else []
    tools = [m for m in latest if m.get("role") == "tool"]
    errors = sum(str(m.get("content", "")).startswith("[error]") for m in tools)
    return {
        "checks_pass": bool(checks) and all(code == 0 for code in checks.values()),
        "committed": artifact is not None,
        "diff_lines": changed,
        "turns": len(usage),
        "input_tokens": input_tokens,
        "output_tokens": total("output_tokens"),
        "cost_usd": total("cost_usd"),
        "cached_input_tokens": cached,
        "cache_hit_ratio": cached / input_tokens if cached is not None and input_tokens else None,
        "tool_calls": len(tools) if requests else None,
        "tool_errors": errors if requests else None,
        "tool_error_rate": errors / len(tools) if tools else None,
        "request_bytes": sum(len(json.dumps(request).encode()) for request in requests)
        if requests
        else None,
    }


def compare_reports(baseline: dict[str, Any], current: dict[str, Any]) -> dict[str, Any]:
    """V3 gate: same suite/mode; >5 points pass-rate or >15% token growth blocks."""
    before, after = baseline["cases"], current["cases"]
    if baseline["mode"] != current["mode"] or [r["name"] for r in before] != [
        r["name"] for r in after
    ]:
        raise ValueError("baseline must use the same mode and ordered case set")

    def tokens(rows: list[dict[str, Any]]) -> int | None:
        values = [r.get(key) for r in rows for key in ("input_tokens", "output_tokens")]
        return (
            sum(int(v) for v in values if v is not None)
            if values and all(v is not None for v in values)
            else None
        )

    old, new = tokens(before), tokens(after)
    growth = new / old - 1 if old is not None and new is not None and old > 0 else None
    drop = baseline["pass_rate"] - current["pass_rate"]
    return {
        "pass_rate_drop": drop,
        "token_growth": growth,
        "allowed": growth is not None and drop <= 0.05 and growth <= 0.15,
    }


def run_suite(
    bin_dir: Path,
    selected: list[Case],
    *,
    mode: str = "scripted",
    settings_dir: Path | None = None,
    task_cap: float = 0.5,
    daily_cap: float = 2.0,
    authorize_live: bool = False,
) -> dict[str, Any]:
    if mode not in ("scripted", "live"):
        raise ValueError("unknown eval mode")
    if not 0 < task_cap <= 0.5 or not 0 < daily_cap <= 2 or task_cap > daily_cap:
        raise ValueError("eval caps require task <= $0.50 and daily <= $2")
    if mode == "live" and not authorize_live:
        raise ValueError("live evaluations require explicit authorization")
    suffix = ".exe" if os.name == "nt" else ""
    cli = (bin_dir / f"nova{suffix}").resolve()
    daemon_bin = (bin_dir / f"harnessd{suffix}").resolve()
    provider = ScriptedProvider() if mode == "scripted" else None
    env = {
        k: v
        for k, v in os.environ.items()
        if mode == "live" or not any(s in k.upper() for s in ("API_KEY", "TOKEN", "SECRET"))
    }
    env["NOVA_EVAL_FIXTURE_KEY"] = "scripted-fixture-key"
    try:
        with tempfile.TemporaryDirectory(prefix="nova-evals-") as temporary:
            root = Path(temporary)
            data = root / "data"
            data.mkdir()
            prefix = [str(cli), "--daemon-dir", str(data), "--json"]

            def invoke(*args: str) -> str:
                return _invoke([*prefix, *args], env=env)

            def call(*args: str) -> Any:
                return json.loads(invoke(*args))

            if provider:
                port = provider.server.server_address[1]
                invoke(
                    "providers",
                    "add",
                    "eval",
                    "--kind",
                    "compatible",
                    "--base-url",
                    f"http://127.0.0.1:{port}/v1",
                    "--key-env",
                    "NOVA_EVAL_FIXTURE_KEY",
                    "--skip-discovery",
                )
                invoke(
                    "models",
                    "configure",
                    "eval",
                    "scripted",
                    "--context",
                    "64000",
                    "--max-output",
                    "4000",
                    "--input-price",
                    "1",
                    "--output-price",
                    "2",
                    "--cached-input-price",
                    "0.5",
                    "--structured-output",
                    "--tier",
                    "low",
                )
                invoke("routes", "set", "coding", "eval/scripted")
            else:
                if settings_dir is None:
                    raise ValueError(
                        "live mode requires --settings-dir with an existing configured provider"
                    )
                shutil.copyfile(settings_dir / "providers.json", data / "providers.json")
            invoke("config", "set", "python", sys.executable)
            invoke("budget", "set", "--run", str(task_cap), "--daily", str(daily_cap))
            daemon = subprocess.Popen(
                [str(daemon_bin), "--data-dir", str(data)],
                env=env,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            results = []
            try:
                deadline = time.monotonic() + 15
                while not (data / "daemon.json").exists():
                    if daemon.poll() is not None or time.monotonic() > deadline:
                        raise RuntimeError("eval daemon did not start")
                    time.sleep(0.05)
                for case in selected:
                    repo = root / case.name
                    repo.mkdir()
                    for path, content in {
                        "README.md": "Disposable Nova evaluation.\n",
                        **case.initial,
                    }.items():
                        target = repo / path
                        target.parent.mkdir(parents=True, exist_ok=True)
                        target.write_text(content, encoding="utf-8")
                    for args in [
                        ["init", "-q", "-b", "main"],
                        ["config", "user.name", "Nova Evals"],
                        ["config", "user.email", "eval@example.test"],
                        ["add", "."],
                        ["commit", "-qm", "fixture"],
                    ]:
                        _invoke(["git", *args], cwd=repo)
                    command = [sys.executable, "-c", case.check]
                    if provider:
                        provider.script, provider.requests = script_for(case, command), []
                    project = call("init", str(repo), "--name", case.name, "--trust-local")
                    run = call("run", project["id"])
                    plan = {
                        "schema_version": "1.0",
                        "project_id": project["id"],
                        "idea": case.instruction,
                        "assumptions": [],
                        "requirements": [case.instruction],
                        "architecture": {
                            "recommended": "Make the scoped change and run the approved check.",
                            "alternatives": [],
                            "risks": [],
                        },
                        "tasks": [
                            {
                                "id": "eval-task",
                                "title": case.name,
                                "description": case.instruction,
                                "complexity": "low",
                                "risk": "low",
                                "agent_priority": 50,
                                "manual_priority": None,
                                "dependencies": [],
                                "candidate_paths": list(case.initial) + list(case.creates),
                                "acceptance": [{"kind": "test", "command": command}],
                                "limits": {
                                    "max_tool_calls": 30,
                                    "max_output_tokens": 10000,
                                    "timeout_seconds": 120,
                                    "cost_cap_usd": task_cap,
                                },
                            }
                        ],
                    }
                    plan_path = root / "plan.json"
                    plan_path.write_text(json.dumps(plan), encoding="utf-8")
                    call("plan", run["id"], str(plan_path))
                    call("approve", run["id"], "1")
                    call(
                        "execute",
                        run["id"],
                        "--test-commands",
                        json.dumps([command]),
                        "--live",
                        "--concurrency",
                        "1",
                        "--run-cap",
                        str(task_cap),
                        "--daily-cap",
                        str(daily_cap),
                    )
                    deadline = time.monotonic() + 150
                    while True:
                        status = call("status", run["id"])
                        if status["state"] in ("completed", "failed", "blocked", "cancelled"):
                            break
                        rows = call("task", run["id"])
                        if any(row["state"] in ("blocked", "failed") for row in rows):
                            break
                        if time.monotonic() > deadline:
                            call("cancel", run["id"])
                            raise RuntimeError(f"eval deadline exceeded: {case.name}")
                        time.sleep(0.05)
                    row = {
                        "name": case.name,
                        "category": case.category,
                        **metrics(data, run["id"], repo, provider.requests if provider else []),
                    }
                    row["passed"] = (
                        row["checks_pass"] and row["committed"] and status["state"] == "completed"
                    )
                    results.append(row)
            finally:
                daemon.terminate()
                try:
                    daemon.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    daemon.kill()
                    daemon.wait(timeout=10)
    finally:
        if provider:
            provider.close()
    versions = []
    if provider:
        # Prefix hash is emitted by the actual agent and pinned in its Rust transcript.
        versions = (
            [
                m["content"].splitlines()[0]
                for m in provider.requests[0]["messages"]
                if m["role"] == "system"
            ]
            if provider.requests
            else []
        )
    return {
        "mode": mode,
        "measurement_source": "scripted fixture usage; not real model performance"
        if provider
        else "provider measurements",
        "prompt_version": versions[0].removeprefix("[Nova prompt version: ").removesuffix("]")
        if versions
        else prompt_version(
            tool_specs(["repo.read", "repo.patch", "repo.glob", "repo.search", "cmd.run"])
        ),
        "cases": results,
        "pass_rate": sum(row["passed"] for row in results) / len(results) if results else 0,
        "mean_turns": sum(row["turns"] for row in results) / len(results) if results else 0,
        "mean_input_tokens": sum(row["input_tokens"] for row in results) / len(results)
        if results and all(row["input_tokens"] is not None for row in results)
        else None,
        "mean_output_tokens": sum(row["output_tokens"] for row in results) / len(results)
        if results and all(row["output_tokens"] is not None for row in results)
        else None,
        "cache_hit_ratio": sum(row["cached_input_tokens"] for row in results)
        / sum(row["input_tokens"] for row in results)
        if results
        and all(row["cached_input_tokens"] is not None and row["input_tokens"] for row in results)
        else None,
    }


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", type=Path, default=Path("target/debug"))
    parser.add_argument("--case", action="append", default=[])
    parser.add_argument("--output", type=Path)
    parser.add_argument("--baseline", type=Path)
    parser.add_argument("--mode", choices=["scripted", "live"], default="scripted")
    parser.add_argument("--authorize-live", action="store_true")
    parser.add_argument("--settings-dir", type=Path)
    parser.add_argument("--task-cap", type=float, default=0.5)
    parser.add_argument("--daily-cap", type=float, default=2.0)
    args = parser.parse_args()
    if (
        not 0 < args.task_cap <= 0.5
        or not 0 < args.daily_cap <= 2
        or args.task_cap > args.daily_cap
    ):
        parser.error("caps must be positive, task <= $0.50 and daily <= $2, task <= daily")
    if args.mode == "live" and not args.authorize_live:
        parser.error("live evaluations require explicit --authorize-live")
    selected = [case for case in cases() if not args.case or case.name in args.case]
    if not selected or (args.case and set(args.case) - {case.name for case in selected}):
        parser.error("unknown or empty case selection")
    report = run_suite(
        args.bin_dir,
        selected,
        mode=args.mode,
        settings_dir=args.settings_dir,
        task_cap=args.task_cap,
        daily_cap=args.daily_cap,
        authorize_live=args.authorize_live,
    )
    if args.baseline:
        report["comparison"] = compare_reports(
            json.loads(args.baseline.read_text(encoding="utf-8")), report
        )
    text = json.dumps(report, indent=2, sort_keys=True)
    if args.output:
        args.output.write_text(text + "\n", encoding="utf-8")
    print(text)
    if report["pass_rate"] < 1 or not report.get("comparison", {}).get("allowed", True):
        raise SystemExit(1)


if __name__ == "__main__":
    main()
