# Agent evaluations

Build the CLI/daemon and install the locked intelligence environment first:

```sh
cargo build --locked --offline --workspace
uv sync --locked --offline --project intelligence
uv run --locked --offline --project intelligence python intelligence/evals/run.py --output /tmp/before.json
uv run --locked --offline --project intelligence python intelligence/evals/run.py --baseline /tmp/before.json --output /tmp/after.json
```

The default suite runs 21 reviewed tasks in disposable repositories through the
actual CLI, daemon, native agent loop and Rust tool brokers. It binds only a
loopback scripted provider. Rust executes acceptance commands and creates task
commits; the evaluator reads their evidence using a read-only SQLite connection.
Each user's original checkout stays untouched. CI runs this mode after building.
Use repeated `--case addition --case multi_file` options for a scoped run.

Reports include verified checks, committed status, diff lines, turns, input/output
and cached tokens, cost, tool errors and cache ratio. Scripted token/cache usage
is a declared fixture measurement, explicitly labeled in the report; it is not
real-model performance or evidence of savings. Request bytes are measured from
actual captured requests. Unknown measurements stay null. `--baseline` requires
the same ordered case set and mode and exits unsuccessfully for a pass-rate drop
above five percentage points, token growth above 15%, or unavailable token data.

Prompts live in `intelligence/prompts` and are packaged into the wheel. The stable
version hash covers the prompt template and offered tool descriptions/schemas,
excluding volatile working-directory/platform values. The agent embeds the hash
in its pinned system prefix, which the Rust transcript store preserves per run.
The eval report records the observed version.

Live evaluations are optional and require explicit human authorization. They are
never part of CI or the default suite. The operator must have configured providers
and explicitly pass `--mode live --authorize-live --settings-dir <Nova data dir>`.
Task caps must be at most $0.50 and the shared suite daily cap at most $2; both are
enforced by the Rust execution budget. The evaluator copies public provider
configuration into its temporary data directory and never modifies global settings.
Provider credentials stay in the existing vault/environment and adapter path.
Live calls, account prices and hosted CI execution are not validated by scripted
results.
