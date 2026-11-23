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

## Answer evals for chat teams

`intelligence/evals/answers.py` runs each chat team (dev, research, explain, career)
through `nova -p --team <team>` with a loopback scripted model and a loopback page
server, in a disposable repository, data directory and home:

```sh
cargo build --locked --offline --workspace
uv run --locked --offline --project intelligence python intelligence/evals/answers.py --output /tmp/answers.json
uv run --locked --offline --project intelligence python intelligence/evals/answers.py --baseline /tmp/answers.json
```

Each case checks what Rust owns: the tools and team prompt, checker verdicts and the
number of fix rounds, computed career scores, and the `⚠ Unverified` marker on answers
that still fail. Scripted replies measure Nova's checks, not model quality. CI runs this
suite. `--team research` or `--case NAME` select cases. The loopback page server needs
`NOVA_ALLOW_PRIVATE_NETWORK_FOR_TESTS=1`, which the runner sets for the child `nova`
only. Never set it for real use.

Live answer evals are opt-in: `--mode live --authorize-live --settings-dir <Nova data dir>
--judge-model <registry id> [--max-usd 0.5]` runs each case's live prompt on your
configured models, then asks the judge model to score it 1-5 against the case's rubric.
Pick a judge from a different provider than the model under test. With `--baseline`,
the run fails on a pass-rate drop above 5 points or a mean score drop above 0.3. Live
mode has not been run as part of this build.
