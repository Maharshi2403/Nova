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

## Agent permission settings

The authority reads `~/.nova/settings.json`, `<repo>/.nova/settings.json`, and
`<repo>/.nova/settings.local.json`, in that order. Each file is limited to 128 KiB.
The `permissions` object accepts `mode`, `allow`, `ask`, and `deny`. Later modes
replace earlier ones; rule lists accumulate, and deny wins over ask and allow.
Invalid modes, malformed rules, unreadable settings and oversized files fail
closed. Workers cannot edit the two project settings files through edit tools.

```json
{"permissions":{"mode":"acceptEdits","allow":["Bash(cargo test:*)"],"ask":["Edit(src/public_api.rs)"],"deny":["Edit(private/**)"]}}
```

Bash prefix rules match parsed argument boundaries, so `cargo test:*` matches
`cargo test --offline` and does not match `cargo test-malicious`. Edit rules also
cover MultiEdit; Write has its own rules. Plan mode denies mutation tools even
when an allow rule or an approved task plan grants them. Trusted mode requires
trusted-local registration and still honors deny/ask rules; risky commands require
an explicit rule or exact approval. Scope and protected-path checks apply to every
allow decision. The daemon can persist a revision-checked project mode override;
see CONTROL_API.md.

## Lifecycle hooks

The same settings files may define `hooks`. Hooks from all three files run in
order: user, then project, then local. Events are `PreToolUse`, `PostToolUse`,
`Stop`, `SessionStart`, and the reserved `UserPromptSubmit`, `SubagentStop` and
`PreCompact`. A hook is `{"matcher": "Edit|Write", "command": [argv...],
"timeout_seconds": 60}`.
- `matcher` is an anchored pattern on the model-facing tool name. Empty or `*`
  matches every tool.
- `command` runs as argv without a shell, in the task worktree, with the command
  broker's environment allowlist and a timeout of at most 60 s. It receives JSON on
  stdin: `hook_event_name`, `cwd`, `tool_name`, `tool_input`, and `tool_response`
  for PostToolUse.
- Exit 0 proceeds. Its stdout, or a JSON `additionalContext`, reaches the model as a
  system reminder. JSON `{"decision":"block","reason":...}` blocks.
- Exit 2 blocks, and stderr is given to the model. Other exit codes and timeouts are
  recorded and do not block.
- A blocking Stop hook sends the finished agent back to work, at most 3 times per
  attempt. SessionStart output joins the pinned project-memory prefix.
- Hooks run only for projects registered as trusted. Each invocation is recorded as
  a `hook.run` task event.

```json
{"hooks":{"PostToolUse":[{"matcher":"Edit|Write|MultiEdit","command":["ruff","format","."]}]}}
```

## Subagents

Live agents can delegate with the Task tool. Built-in types:
- `explore`: fast tier, read-only.
- `reviewer`: read-only, returns a `VERDICT:` line.
- `debugger` and `general`: main tier, may edit within the task scope when run alone.

Rust limits:
- Depth is at most 2, and at most 4 subagents run concurrently per engine.
- Each Task batch may use a quarter of the parent's remaining spend and output,
  split evenly; the parent is charged what the children actually used.
- Parallel children in one batch are read-only.
- Read-only children may run only inspection commands (`ls`, `cat`, `grep`,
  `find` without `-exec`/`-delete`, `git status/log/diff/show/blame/grep`) or exact
  acceptance argv, and deny rules still apply.
- Only the child's final message (≤16 KB) returns to the parent.

Project-defined types live in `<repo>/.nova/agents/<name>.md`:

```markdown
---
name: docs
description: Writes and updates documentation
tools: Read, Grep, Edit
model: fast        # fast | main | strong | inherit
---
You write concise user documentation...
```

A child never runs above its parent's current tier. `nova agents list <run>` and
`nova agents show <run> <agent-id>` print stored agents and transcripts.

## Reviewer stage

After a task's acceptance checks pass, Rust can start a read-only reviewer subagent
on the uncommitted diff. `"review": "risky"` (the default) reviews medium- and
high-risk tasks, `"always"` reviews every task, and `"off"` disables the stage. The
highest-precedence settings file decides.
- The reviewer runs on the strong tier for high-risk tasks and the main tier
  otherwise. Its budget is carved from the task like any subagent's.
- `VERDICT: request_changes` items go back to the coder in the same conversation,
  for at most two rounds. The checks then run and the reviewer is asked again.
- A high-risk change that is still not approved after two rounds stops with
  `review_required` for a human. Lower-risk tasks finish, and the unresolved verdict
  is recorded.
- Each verdict is recorded as a `review.verdict` task event.
