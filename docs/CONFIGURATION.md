# Configuration reference

| Surface | Option | Effective behavior |
|---|---|---|
| advanced daemon | `--data-dir PATH` | Private token/discovery/SQLite/worktree directory |
| CLI | `--daemon-dir PATH` | Same directory for discovery/authentication |
| CLI | bare `nova` / `nova start` | Start or attach to background service |
| desktop | `nova ui [--print-path]` | Open installed macOS dashboard, or inspect its path |
| CLI | `nova stop` | Authenticated idle shutdown; refuses active runs |
| CLI | `--json` | JSON output; otherwise pretty JSON |
| init | `--trust-local` | Explicit unsandboxed trusted-local authorization |
| config | `nova config set python PATH` | Persist and audit the daemon's absolute worker interpreter |
| budget | `nova budget set --run USD --daily USD` | Persist and audit positive live spend ceilings |
| execute | `--test-commands JSON\|FILE` | JSON array of exact accepted test argv arrays, inline or in a file |
| execute | `--concurrency 1..2` | Default two; daemon-wide execution capacity two |
| execute | `--live [--run-cap USD] [--daily-cap USD]` | `--live` uses saved providers and prices; request caps may only lower saved ceilings |
| daemon env | `OPENAI_API_KEY` | Only for explicitly opted-in provider calls |
| tests | `HARNESS_PYTHON` | Optional test worker interpreter override |

`config/defaults.example.yaml` and `harness_core::config::Config::resolve` define the
foundational layered contract (CLI > HARNESS_* env > file > defaults). The shipped
daemon does not automatically load that YAML or apply every library setting. Use
the explicit options above. Changing the example cannot enable network, larger
concurrency or automatic push. Live mode is explicit; the pool caps capacity at two.

`config/live.example.json` illustrates the registry schema; execution builds its
registry from saved provider settings. Registry entries specify logical ID, actual provider model ID, provider, tool capabilities,
structured output, context/output limits, prices per million tokens, availability
and privacy. Routing low/medium/high fields reference logical IDs. High-risk tasks
use the high route. Missing/unavailable/incompatible routes fail closed.

Live run/daily budgets must be nonzero (integer microdollars). Enforcement uses
configured estimates: review prices/account availability before authorizing spend.
No production model ID or price is assumed.

## Bounds

Frames: 8 MiB (agent transcripts); writes: 1 MiB; diagnostics: 64 KiB; default prompt cap: 64 KiB. Live
coder prompts use up to 256 KiB (about 64k tokens) plus bounded schema/framing, fitting
the configured window, with up to 64 KiB of working memory. Acceptance is never
silently truncated.

Coder limits follow Claude Code's defaults: up to 32,000 output tokens per response
(lower if the model's maximum is lower), a 600-second timeout per model call, and
`repo.read` returning up to 2000 lines or 100 KiB (about 25k tokens) per call.
Planned subtasks allow 1000 tool calls, 1,000,000 output tokens and one hour of wall
clock, with at most three transient retries per turn. Spend is bounded by the subtask,
run and daily caps; each subtask may use half the run cap so two can
run at once, and every model-call reservation is settled to its measured cost.
Provider responses: 2 MiB. Event polling: 1000 rows, 25 seconds, 64 concurrent
waiters.

Saved provider profiles and use-case routes are documented in [PROVIDERS.md](PROVIDERS.md).
